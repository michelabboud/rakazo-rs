//! Reading a money amount out of page text (BIL-15
//! P1/P2): `parse_page_amount` for checkout pages and
//! `parse_limit_input` for a typed limit. TS root:
//! `packages/core/src/billing/spending.ts`. The TS
//! patterns use lookahead and a backreference, which
//! Rust's regex engine has neither, so the number
//! matching is a hand scanner with the same results.

use rakazo_contracts::billing::{MAX_SPENDING_LIMIT, SpendingCurrency};

/// The payments table stores amounts as a 32-bit int.
const MAX_AMOUNT: i64 = 2_147_483_647;

/// A reading of a checkout amount: minor units plus
/// the one currency the page named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageAmount {
    pub amount: i64,
    pub currency: SpendingCurrency,
}

fn is_space_sep(c: char) -> bool {
    c == ' ' || c == '\u{a0}' || c == '\u{202f}'
}

/// One match of the TS number pattern
/// `[.,]*\d(?:[\d.,]|[ \u00a0\u202f](?=\d{3}))*/`
/// starting at `chars[start]`, if it starts there.
fn number_at(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start;
    while i < chars.len() && (chars[i] == '.' || chars[i] == ',') {
        i += 1;
    }
    if i >= chars.len() || !chars[i].is_ascii_digit() {
        return None;
    }
    i += 1;
    loop {
        if i >= chars.len() {
            break;
        }
        let c = chars[i];
        let continues = c.is_ascii_digit()
            || c == '.'
            || c == ','
            || (is_space_sep(c)
                && chars.get(i + 1..i + 4).is_some_and(|group| {
                    group.len() == 3 && group.iter().all(|c| c.is_ascii_digit())
                }));
        if !continues {
            break;
        }
        i += 1;
    }
    Some(i)
}

/// Every match of the number pattern, left to right,
/// resuming after each match (JS `/g` semantics).
fn numbers_in(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match number_at(&chars, i) {
            Some(end) => {
                out.push(chars[i..end].iter().collect());
                i = end;
            }
            None => i += 1,
        }
    }
    out
}

/// `minorUnits`: grouped `1,234,567` with an optional
/// decimal part after the other separator (`1.234,56`),
/// or plain digits with an optional 1-2 digit decimal
/// part whose whole part may be missing (`.99`).
fn minor_units(number: &str) -> Option<i64> {
    let text: String = number
        .chars()
        .map(|c| if is_space_sep(c) && c != ' ' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned();
    let text = match text.strip_suffix(['.', ',']) {
        Some(stripped) => stripped.to_owned(),
        None => text,
    };
    let (whole, fraction) = grouped(&text).or_else(|| plain(&text))?;
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let fraction: i64 = if fraction.is_empty() {
        0
    } else {
        let padded = format!("{fraction}0");
        padded[..2].parse().ok()?
    };
    let amount = whole.checked_mul(100)?.checked_add(fraction)?;
    (amount <= MAX_AMOUNT).then_some(amount)
}

/// `1,234,567` or `1.234,56`: groups of three behind
/// one separator, then an optional 1-2 digit decimal
/// part behind the other separator.
fn grouped(text: &str) -> Option<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let first_len = chars.iter().take_while(|c| c.is_ascii_digit()).count();
    if !(1..=3).contains(&first_len) || first_len == chars.len() {
        return None;
    }
    let sep = chars[first_len];
    if !matches!(sep, '.' | ',') && !is_space_sep(sep) {
        return None;
    }
    let mut i = first_len;
    let mut groups = 1;
    while i < chars.len() && chars[i] == sep {
        let digit_start = i + 1;
        let mut j = digit_start;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j - digit_start != 3 {
            break;
        }
        groups += 1;
        i = j;
    }
    if groups < 2 {
        return None;
    }
    let fraction = if i < chars.len() {
        let dec_sep = chars[i];
        if dec_sep == sep || !matches!(dec_sep, '.' | ',') {
            return None;
        }
        let digits: String = chars[i + 1..].iter().collect();
        if digits.is_empty() || digits.len() > 2 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        digits
    } else {
        String::new()
    };
    let whole: String = chars[..i]
        .iter()
        .filter(|c| c.is_ascii_digit())
        .collect();
    Some((whole, fraction))
}

/// Plain digits with an optional 1-2 digit decimal
/// part; the whole part may be missing (`.99`, `,50`).
fn plain(text: &str) -> Option<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let first_digit = chars.iter().position(|c| c.is_ascii_digit())?;
    if first_digit > 1 || (first_digit == 1 && !matches!(chars[0], '.' | ',')) {
        return None;
    }
    if first_digit == 1 {
        // ".99": no whole part, the rest is the fraction.
        let fraction: String = chars[first_digit..].iter().collect();
        if fraction.is_empty()
            || fraction.len() > 2
            || !fraction.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        return Some((String::new(), fraction));
    }
    let whole_end = chars
        .iter()
        .position(|c| !c.is_ascii_digit())
        .unwrap_or(chars.len());
    let whole: String = chars[..whole_end].iter().collect();
    if whole_end == chars.len() {
        return Some((whole, String::new()));
    }
    if !matches!(chars[whole_end], '.' | ',') {
        return None;
    }
    let fraction: String = chars[whole_end + 1..].iter().collect();
    if fraction.is_empty() || fraction.len() > 2 || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((whole, fraction))
}

/// Whether `text` names a currency mark. Word marks
/// need word boundaries, as in TS `\bUSD\b`.
fn names_usd(text: &str) -> bool {
    text.contains('$') || word(text, "usd")
}
fn names_eur(text: &str) -> bool {
    text.contains('€') || word(text, "eur")
}
fn names_gbp(text: &str) -> bool {
    text.contains('£') || word(text, "gbp")
}
fn names_ils(text: &str) -> bool {
    text.contains('₪')
        || word(text, "ils")
        || word(text, "nis")
        || text.contains("ש\"ח")
        || text.contains("ש״ח")
}

fn word(text: &str, needle: &str) -> bool {
    let hay: Vec<char> = text.chars().collect();
    let needle: Vec<char> = needle.chars().collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return false;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    (0..=hay.len() - needle.len()).any(|i| {
        hay[i..i + needle.len()]
            .iter()
            .zip(&needle)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
            && (i == 0 || !is_word(hay[i - 1]))
            && (i + needle.len() == hay.len() || !is_word(hay[i + needle.len()]))
    })
}

/// `parsePageAmount` (P1/P2): exactly one of the four
/// currencies named, no other currency sign beside it,
/// exactly one number that reads as an amount.
pub fn parse_page_amount(text: &str) -> Option<PageAmount> {
    if text.chars().count() > 1000 {
        return None;
    }
    let mut marks: Vec<SpendingCurrency> = Vec::new();
    for (present, currency) in [
        (names_usd(text), SpendingCurrency::Usd),
        (names_eur(text), SpendingCurrency::Eur),
        (names_gbp(text), SpendingCurrency::Gbp),
        (names_ils(text), SpendingCurrency::Ils),
    ] {
        if present {
            marks.push(currency);
        }
    }
    if marks.len() != 1 {
        return None;
    }
    let currency = marks[0];
    if text.chars().any(|c| "¥₩₹₽₺₴฿₫".contains(c)) {
        return None;
    }
    let numbers = numbers_in(text);
    if numbers.len() != 1 {
        return None;
    }
    minor_units(&numbers[0]).map(|amount| PageAmount { amount, currency })
}

/// `parseLimitInput`: a typed limit such as "200",
/// "1,000", "12,50" or ".99", in minor units. Null for
/// anything else, zero, or over the largest limit.
pub fn parse_limit_input(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let leading_decimal = {
        let body = trimmed.strip_prefix(['.', ',']);
        body.is_some_and(|d| {
            !d.is_empty() && d.len() <= 2 && d.chars().all(|c| c.is_ascii_digit())
        })
    };
    if !leading_decimal {
        let chars: Vec<char> = trimmed.chars().collect();
        let shape_ok = !chars.is_empty()
            && chars[0].is_ascii_digit()
            && chars
                .iter()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',') || is_space_sep(*c))
            && chars[chars.len() - 1].is_ascii_digit();
        if !shape_ok {
            // TS also allows one trailing separator.
            let no_trail = trimmed.strip_suffix(['.', ',']).unwrap_or(trimmed);
            let body: Vec<char> = no_trail.chars().collect();
            let ok = !body.is_empty()
                && body[0].is_ascii_digit()
                && body
                    .iter()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',') || is_space_sep(*c))
                && body[body.len() - 1].is_ascii_digit();
            if !ok {
                return None;
            }
        }
    }
    let amount = minor_units(trimmed)?;
    (amount != 0 && amount <= MAX_SPENDING_LIMIT).then_some(amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_amount_reads() {
        let cases: [(&str, i64, SpendingCurrency); 22] = [
            ("$23.40", 2340, SpendingCurrency::Usd),
            ("$5", 500, SpendingCurrency::Usd),
            ("US$1,234.56", 123456, SpendingCurrency::Usd),
            ("1 234,56 €", 123456, SpendingCurrency::Eur),
            ("€12,5", 1250, SpendingCurrency::Eur),
            ("£0.99", 99, SpendingCurrency::Gbp),
            ("₪50", 5000, SpendingCurrency::Ils),
            ("120 ש\"ח", 12000, SpendingCurrency::Ils),
            ("NIS 7.90", 790, SpendingCurrency::Ils),
            ("EUR 1.234,00", 123400, SpendingCurrency::Eur),
            ("USD 10", 1000, SpendingCurrency::Usd),
            ("CA$10.00", 1000, SpendingCurrency::Usd),
            ("$1.234", 123400, SpendingCurrency::Usd),
            ("$1,000,000", 100000000, SpendingCurrency::Usd),
            ("$.99", 99, SpendingCurrency::Usd),
            ("€,50", 50, SpendingCurrency::Eur),
            (".99 USD", 99, SpendingCurrency::Usd),
            (",50 €", 50, SpendingCurrency::Eur),
            ("$.5", 50, SpendingCurrency::Usd),
            ("$0.99", 99, SpendingCurrency::Usd),
            ("€0,50", 50, SpendingCurrency::Eur),
            ("$00.99", 99, SpendingCurrency::Usd),
        ];
        for (text, amount, currency) in cases {
            assert_eq!(
                parse_page_amount(text),
                Some(PageAmount { amount, currency }),
                "{text:?}"
            );
        }
    }

    #[test]
    fn page_amount_refuses() {
        for text in [
            "",
            "Total",
            "¥1,200",
            "12.00",
            "$1 or €2",
            "$5 and $6",
            "₹500",
            "$",
            "$1,2,3",
            "$1.2345",
            "$1,234,56",
            "$30,000,000",
            "$..99",
            "$,.99",
            "$.999",
            "€,500",
            "$.1,234",
        ] {
            assert_eq!(parse_page_amount(text), None, "{text:?}");
        }
        assert_eq!(parse_page_amount(&format!("${}", "9".repeat(1001))), None);
    }

    #[test]
    fn limit_input_reads_and_refuses() {
        let reads: [(&str, i64); 12] = [
            ("200", 20000),
            ("200.5", 20050),
            ("12,50", 1250),
            (".99", 99),
            (",50", 50),
            (".5", 50),
            (" ,5 ", 50),
            (".01", 1),
            ("1,000", 100000),
            ("1 000", 100000),
            (" 75 ", 7500),
            ("1000000", 100000000),
        ];
        for (text, amount) in reads {
            assert_eq!(parse_limit_input(text), Some(amount), "{text:?}");
        }
        for text in [
            "", "0", ".00", ",0", ".", ",", "-5", "-.5", "abc", "$20", "$.99", "1e3",
            "1000001", "1,000,000.01", "1,2,3", "1.2345", "..99", ",.99", ".999", ",500",
            ".99.", ",50.", ".1,234",
        ] {
            assert_eq!(parse_limit_input(text), None, "{text:?}");
        }
    }
}
