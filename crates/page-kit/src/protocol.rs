//! Length-framed JSON (PAG-5 H4): a 4-byte big-endian header
//! length, the header JSON, then the binary payloads the
//! header names. Request: `{id, op, args, parts:[n...]}`.
//! Reply: `{id, ok, value|error, parts:[n...]}`. A header over
//! 1 MiB or a frame over 64 MiB is a protocol failure.

use serde_json::{Value, json};

pub const MAX_HEADER_BYTES: usize = 1024 * 1024;
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("render frame header too large")]
    HeaderTooLarge,
    #[error("render frame too large")]
    FrameTooLarge,
    #[error("render frame malformed: {0}")]
    Malformed(String),
}

/// One decoded reply frame.
#[derive(Clone, Debug)]
pub struct Frame {
    pub id: u64,
    pub ok: bool,
    pub value: Value,
    pub error: Option<String>,
    pub parts: Vec<Vec<u8>>,
}

/// Encode one request frame.
pub fn encode_request(id: u64, op: &str, args: &Value, parts: &[Vec<u8>]) -> Vec<u8> {
    let lengths: Vec<usize> = parts.iter().map(Vec::len).collect();
    let header = json!({ "id": id, "op": op, "args": args, "parts": lengths });
    encode_frame(&header, parts)
}

fn encode_frame(header: &Value, parts: &[Vec<u8>]) -> Vec<u8> {
    let header_bytes = serde_json::to_vec(header).expect("frame header serializes");
    let mut out = Vec::with_capacity(4 + header_bytes.len() + parts.iter().map(Vec::len).sum::<usize>());
    out.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&header_bytes);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// Incremental frame reader over the child's stdout.
#[derive(Default)]
pub struct FrameReader {
    buffer: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns the next complete frame if one landed.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Option<Frame>, ProtocolError> {
        self.buffer.extend_from_slice(bytes);
        self.next_frame()
    }

    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let header_len = u32::from_be_bytes(self.buffer[..4].try_into().unwrap()) as usize;
        if header_len > MAX_HEADER_BYTES {
            return Err(ProtocolError::HeaderTooLarge);
        }
        if self.buffer.len() < 4 + header_len {
            return Ok(None);
        }
        let header: Value = serde_json::from_slice(&self.buffer[4..4 + header_len])
            .map_err(|err| ProtocolError::Malformed(err.to_string()))?;
        let lengths = header
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut total = 4 + header_len;
        let mut part_lengths: Vec<usize> = Vec::with_capacity(lengths.len());
        for length in &lengths {
            let Some(length) = length.as_u64() else {
                return Err(ProtocolError::Malformed("part length is not a number".into()));
            };
            let length = usize::try_from(length)
                .map_err(|_| ProtocolError::FrameTooLarge)?;
            total = total.checked_add(length).ok_or(ProtocolError::FrameTooLarge)?;
            if total > MAX_FRAME_BYTES {
                return Err(ProtocolError::FrameTooLarge);
            }
            part_lengths.push(length);
        }
        if self.buffer.len() < total {
            return Ok(None);
        }
        let id = header
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| ProtocolError::Malformed("frame id missing".into()))?;
        let ok = header
            .get("ok")
            .and_then(Value::as_bool)
            .ok_or_else(|| ProtocolError::Malformed("frame ok missing".into()))?;
        let mut parts: Vec<Vec<u8>> = Vec::with_capacity(part_lengths.len());
        let mut offset = 4 + header_len;
        for length in part_lengths {
            parts.push(self.buffer[offset..offset + length].to_vec());
            offset += length;
        }
        let value = header.get("value").cloned().unwrap_or(Value::Null);
        let error = header
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.buffer.drain(..total);
        Ok(Some(Frame {
            id,
            ok,
            value,
            error,
            parts,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_frame_layout() {
        let frame = encode_request(7, "check_page", &json!({"source": "x"}), &[vec![1, 2, 3]]);
        let header_len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        let header: Value = serde_json::from_slice(&frame[4..4 + header_len]).unwrap();
        assert_eq!(header["id"], 7);
        assert_eq!(header["op"], "check_page");
        assert_eq!(header["parts"], json!([3]));
        assert_eq!(&frame[4 + header_len..], &[1, 2, 3]);
    }

    #[test]
    fn reply_round_trips() {
        let header = json!({"id": 3, "ok": true, "value": "hi", "parts": [2]});
        let bytes = encode_frame(&header, &[vec![9, 8]]);
        let mut reader = FrameReader::new();
        let frame = reader.push(&bytes).unwrap().expect("frame");
        assert_eq!(frame.id, 3);
        assert!(frame.ok);
        assert_eq!(frame.value, json!("hi"));
        assert_eq!(frame.parts, vec![vec![9, 8]]);
    }

    #[test]
    fn oversize_header_is_protocol_error() {
        let mut reader = FrameReader::new();
        let prefix = ((MAX_HEADER_BYTES + 1) as u32).to_be_bytes();
        assert!(matches!(
            reader.push(&prefix),
            Err(ProtocolError::HeaderTooLarge)
        ));
    }
}
