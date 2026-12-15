//! Text limits counted in UTF-16 code units, matching the TS reference's
//! JavaScript string length and slicing semantics. A supplementary-plane
//! character counts as two units and is never split.

pub(crate) fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

pub(crate) fn take_utf16(value: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if used + width > max_units {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_cuts_in_utf16_units() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("\u{1F511}"), 2);
        assert_eq!(take_utf16("abcdef", 3), "abc");
        assert_eq!(take_utf16("\u{1F511}\u{1F511}", 3), "\u{1F511}");
        assert_eq!(take_utf16("\u{1F511}\u{1F511}", 4), "\u{1F511}\u{1F511}");
        assert_eq!(take_utf16("a\u{1F511}b", 2), "a");
    }
}
