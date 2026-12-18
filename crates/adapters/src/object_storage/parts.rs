//! Stream regrouping and bounded-concurrency part upload
//! (T47-3). TS: `object-storage-common.ts:74-144` (`parts`,
//! `uploadParts`, `PART_BYTES`, `PART_CONCURRENCY`).

use std::{future::Future, sync::Arc};

use futures_util::StreamExt;
use tokio::task::JoinSet;

use super::{ByteStream, StorageError};

/// Upload part size: large enough that most objects are one
/// request, small enough (with the concurrency window) to hold
/// in memory.
pub const PART_BYTES: usize = 16 * 1024 * 1024;
/// Parts of one object sent at once.
pub const PART_CONCURRENCY: usize = 3;

/// Regroups a byte stream into buffers of exactly `PART_BYTES`,
/// except a shorter last one. A part is held whole in memory
/// until it is acknowledged, because a stream that is used up
/// cannot be replayed (T47-7).
pub struct PartReader {
    stream: ByteStream,
    held: Vec<u8>,
    exhausted: bool,
}

impl PartReader {
    pub fn new(stream: ByteStream) -> Self {
        Self {
            stream,
            held: Vec::new(),
            exhausted: false,
        }
    }

    /// The next part, or `None` at the end of the stream. Only a
    /// final part may be shorter than `PART_BYTES`.
    pub async fn next_part(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        while self.held.len() < PART_BYTES && !self.exhausted {
            match self.stream.next().await {
                Some(Ok(chunk)) => self.held.extend_from_slice(&chunk),
                Some(Err(err)) => return Err(err),
                None => self.exhausted = true,
            }
        }
        if self.held.is_empty() {
            return Ok(None);
        }
        if self.held.len() >= PART_BYTES {
            let rest = self.held.split_off(PART_BYTES);
            let part = std::mem::replace(&mut self.held, rest);
            return Ok(Some(part));
        }
        Ok(Some(std::mem::take(&mut self.held)))
    }
}

/// Uploads the already-read `first` parts, then parts read from
/// `reader`, numbered in stream order, with at most
/// `PART_CONCURRENCY` sending at once. Answers come back in part
/// order whatever order they finish in. After a failure no
/// further part starts; in-flight parts settle before the first
/// failure is returned, so the caller can abort with nothing
/// still in flight.
pub async fn upload_parts<F, Fut, T>(
    first: Vec<Vec<u8>>,
    reader: &mut PartReader,
    upload: Arc<F>,
) -> Result<Vec<T>, StorageError>
where
    F: Fn(Vec<u8>, usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<T, StorageError>> + Send + 'static,
    T: Send + 'static,
{
    let mut answers: Vec<Option<T>> = Vec::new();
    let mut sending: JoinSet<Result<(usize, T), StorageError>> = JoinSet::new();
    let mut failure: Option<StorageError> = None;
    let mut part_number = 0usize;
    let mut first_iter = first.into_iter();

    loop {
        while sending.len() >= PART_CONCURRENCY && failure.is_none() {
            match sending.join_next().await {
                Some(Ok(Ok((number, answer)))) => {
                    if answers.len() < number {
                        answers.resize_with(number, || None);
                    }
                    answers[number - 1] = Some(answer);
                }
                Some(Ok(Err(err))) => failure = failure.or(Some(err)),
                Some(Err(join_err)) => {
                    failure = failure.or(Some(StorageError::Source(join_err.to_string())));
                }
                None => break,
            }
        }
        if failure.is_some() {
            break;
        }
        part_number += 1;
        let next = match first_iter.next() {
            Some(bytes) => Some(bytes),
            None => match reader.next_part().await {
                Ok(part) => part,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            },
        };
        let Some(bytes) = next else { break };
        let number = part_number;
        let upload = Arc::clone(&upload);
        sending.spawn(async move { upload(bytes, number).await.map(|answer| (number, answer)) });
    }
    // Parts already sending settle before the failure surfaces;
    // their answers still count when nothing failed.
    while let Some(joined) = sending.join_next().await {
        match joined {
            Ok(Ok((number, answer))) => {
                if answers.len() < number {
                    answers.resize_with(number, || None);
                }
                answers[number - 1] = Some(answer);
            }
            Ok(Err(err)) => failure = failure.or(Some(err)),
            Err(join_err) => {
                failure = failure.or(Some(StorageError::Source(join_err.to_string())));
            }
        }
    }
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(answers
        .into_iter()
        .map(|answer| answer.expect("every started part answered"))
        .collect())
}
