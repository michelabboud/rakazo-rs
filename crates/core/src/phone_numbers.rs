//! Callable-number rules (MTG-16 H3). TS source:
//! `packages/core/src/phone-calls/phone-number.ts`. Calls stay
//! within the North American numbering plan, and never reach
//! emergency, N11 service or premium-rate numbers.

const REFUSED_AREA_CODES: &[&str] = &[
    "242", "246", "264", "268", "284", "345", "441", "473", "649", "658", "664", "721", "758",
    "767", "784", "809", "829", "849", "868", "869", "876", "456", "500", "521", "522", "523",
    "524", "525", "526", "527", "528", "529", "533", "544", "566", "577", "588", "600", "622",
    "700", "710", "900",
];

/// The number a bot may call, as E.164, or why not.
pub fn callable_number(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.chars().any(|c| !(c.is_ascii_digit() || " \t\n\r()+.-".contains(c))) {
        return Err("Give the phone number as digits only.".to_owned());
    }
    let mut digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if trimmed.starts_with('+') && !digits.starts_with('1') {
        return Err("Only US and Canadian numbers can be called.".to_owned());
    }
    if digits.len() == 10 {
        digits = format!("1{digits}");
    }
    if digits.len() != 11 || !digits.starts_with('1') {
        return Err("That is not a full US or Canadian phone number with its area code.".to_owned());
    }
    let area = &digits[1..4];
    let exchange = &digits[4..7];
    let starts_2_9 = |s: &str| s.as_bytes().first().is_some_and(|b| (b'2'..=b'9').contains(b));
    if !starts_2_9(area) || !starts_2_9(exchange) {
        return Err("That is not a valid US or Canadian phone number.".to_owned());
    }
    let is_n11 = |s: &str| {
        s.len() == 3 && s.as_bytes()[1] == b'1' && s.as_bytes()[2] == b'1' && starts_2_9(s)
    };
    if is_n11(area) || is_n11(exchange) {
        return Err("Emergency and N11 service numbers cannot be called.".to_owned());
    }
    if REFUSED_AREA_CODES.contains(&area) || exchange == "976" {
        return Err("Only ordinary US and Canadian numbers can be called.".to_owned());
    }
    Ok(format!("+{digits}"))
}

/// `+18005551234` as `(800) 555-1234`, for cards and briefings.
pub fn display_phone_number(e164: &str) -> String {
    let digits = e164.strip_prefix("+1");
    match digits {
        Some(d) if d.len() == 10 && d.bytes().all(|b| b.is_ascii_digit()) => {
            format!("({}) {}-{}", &d[0..3], &d[3..6], &d[6..10])
        }
        _ => e164.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_numbers() {
        assert_eq!(callable_number("(800) 555-1234").unwrap(), "+18005551234");
        assert_eq!(callable_number("+1 416 555 0134").unwrap(), "+14165550134");
        assert_eq!(callable_number("8005551234").unwrap(), "+18005551234");
        assert_eq!(callable_number("+18005551234").unwrap(), "+18005551234");
    }

    #[test]
    fn refuses_each_class() {
        assert_eq!(callable_number("800-CALL-NOW").unwrap_err(), "Give the phone number as digits only.");
        assert_eq!(callable_number("+44 20 7946 0958").unwrap_err(), "Only US and Canadian numbers can be called.");
        assert_eq!(callable_number("555-1234").unwrap_err(), "That is not a full US or Canadian phone number with its area code.");
        assert_eq!(callable_number("1234567890").unwrap_err(), "That is not a valid US or Canadian phone number.");
        assert_eq!(callable_number("800 055 1234").unwrap_err(), "That is not a valid US or Canadian phone number.");
        assert_eq!(callable_number("9115551234").unwrap_err(), "Emergency and N11 service numbers cannot be called.");
        assert_eq!(callable_number("800 911 1234").unwrap_err(), "Emergency and N11 service numbers cannot be called.");
        assert_eq!(callable_number("809 555 1234").unwrap_err(), "Only ordinary US and Canadian numbers can be called.");
        assert_eq!(callable_number("800 976 1234").unwrap_err(), "Only ordinary US and Canadian numbers can be called.");
        assert_eq!(callable_number("900 555 1234").unwrap_err(), "Only ordinary US and Canadian numbers can be called.");
    }

    #[test]
    fn display_formats() {
        assert_eq!(display_phone_number("+18005551234"), "(800) 555-1234");
        assert_eq!(display_phone_number("+442079460958"), "+442079460958");
    }
}
