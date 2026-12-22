//! Period starts, money text and refusal texts for
//! the spending limit (BIL-15 L3, T1-T3). TS root:
//! `packages/core/src/billing/spending.ts` (period
//! start, money format) and
//! `packages/adapters/src/billing/spending-gate.ts`
//! (refusal texts).

use chrono::{DateTime, Utc};
use jiff::{Span, Timestamp, tz::TimeZone};

use rakazo_contracts::billing::{SpendingCurrency, SpendingPeriod};

/// When the current period of a spending limit began:
/// midnight today, Monday's midnight or the first of
/// the month in the person's time zone (`UTC` when
/// unset), or `starts_at` for a limit that never
/// resets. A midnight that does not exist that day
/// reads as the date's UTC midnight.
pub fn spending_period_start(
    period: SpendingPeriod,
    starts_at: DateTime<Utc>,
    timezone: Option<&str>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    if period == SpendingPeriod::None_ {
        return starts_at;
    }
    let zone = timezone
        .filter(|name| !name.is_empty())
        .and_then(|name| TimeZone::get(name).ok())
        .unwrap_or(TimeZone::UTC);
    let stamp = Timestamp::from_second(now.timestamp()).unwrap_or(Timestamp::UNIX_EPOCH);
    let today = stamp.to_zoned_datetime(zone.clone()).date();
    let first = match period {
        SpendingPeriod::Day => today,
        SpendingPeriod::Week => today
            .checked_sub(Span::new().days(today.weekday().to_monday_zero_offset()))
            .unwrap_or(today),
        SpendingPeriod::Month => today.first_of_month(),
        SpendingPeriod::None_ => unreachable!("handled above"),
    };
    let midnight = first.at(0, 0, 0, 0);
    let start = zone
        .to_timestamp(midnight)
        .or_else(|_| TimeZone::UTC.to_timestamp(midnight));
    match start {
        Ok(start) => DateTime::from_timestamp(start.as_second(), 0)
            .unwrap_or(starts_at),
        Err(_) => starts_at,
    }
}

/// A currency symbol as `Intl.NumberFormat` en-US
/// prints it for the four limit currencies.
fn symbol(currency: SpendingCurrency) -> &'static str {
    match currency {
        SpendingCurrency::Usd => "$",
        SpendingCurrency::Eur => "€",
        SpendingCurrency::Gbp => "£",
        SpendingCurrency::Ils => "₪",
    }
}

fn grouped_digits(mut value: u64) -> String {
    let mut groups: Vec<String> = Vec::new();
    loop {
        let chunk = value % 1000;
        value /= 1000;
        groups.push(if value == 0 {
            chunk.to_string()
        } else {
            format!("{chunk:03}")
        });
        if value == 0 {
            break;
        }
    }
    groups.reverse();
    groups.join(",")
}

/// Minor units as money in en-US form: `$1,234.50`,
/// `€12.00`, `£5.00`, `₪50.00`.
pub fn format_minor_amount(amount: i64, currency: SpendingCurrency) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let magnitude = amount.unsigned_abs();
    format!(
        "{sign}{}{}.{:02}",
        symbol(currency),
        grouped_digits(magnitude / 100),
        magnitude % 100
    )
}

/// The fallback TS keeps for a currency code `Intl`
/// cannot read: `12.34 INVALID`. Only the four limit
/// currencies reach the refusal texts, so other codes
/// take this form here.
pub fn format_minor_amount_code(amount: i64, currency_code: &str) -> String {
    let code = currency_code.to_uppercase();
    let known = match code.as_str() {
        "USD" => Some(SpendingCurrency::Usd),
        "EUR" => Some(SpendingCurrency::Eur),
        "GBP" => Some(SpendingCurrency::Gbp),
        "ILS" => Some(SpendingCurrency::Ils),
        _ => None,
    };
    match known {
        Some(currency) => format_minor_amount(amount, currency),
        None => format!("{:.2} {code}", amount as f64 / 100.0),
    }
}

fn period_text(period: SpendingPeriod) -> &'static str {
    match period {
        SpendingPeriod::Day => "a day",
        SpendingPeriod::Week => "a week",
        SpendingPeriod::Month => "a month",
        SpendingPeriod::None_ => "in total",
    }
}

/// The `unchecked` refusal text (T1).
pub fn unchecked_text(currency: SpendingCurrency) -> String {
    let code = match currency {
        SpendingCurrency::Usd => "USD",
        SpendingCurrency::Eur => "EUR",
        SpendingCurrency::Gbp => "GBP",
        SpendingCurrency::Ils => "ILS",
    };
    format!(
        "The total couldn't be read in {code}, the currency of the user's spending \
         limit, so it can't be counted against it and nothing was paid. \
         Don't retry; tell the user."
    )
}

/// The `over_limit` refusal text (T2).
pub fn over_limit_text(
    limit_amount: i64,
    period: SpendingPeriod,
    currency: SpendingCurrency,
    spent: i64,
) -> String {
    format!(
        "This would go over the user's spending limit of {} {} ({} spent), so \
         nothing was paid. Don't retry; tell the user.",
        format_minor_amount(limit_amount, currency),
        period_text(period),
        format_minor_amount(spent, currency)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse::<DateTime<Utc>>().unwrap()
    }

    #[test]
    fn period_starts() {
        let set = utc("2026-01-01T00:00:00Z");
        let now = utc("2026-11-05T02:30:00Z");
        // A Wednesday evening in New York, already Thursday in UTC.
        assert_eq!(
            spending_period_start(SpendingPeriod::Day, set, Some("America/New_York"), now),
            utc("2026-11-04T05:00:00Z")
        );
        assert_eq!(
            spending_period_start(SpendingPeriod::Day, set, None, now),
            utc("2026-11-05T00:00:00Z")
        );
        assert_eq!(
            spending_period_start(SpendingPeriod::Week, set, Some("America/New_York"), now),
            utc("2026-11-02T05:00:00Z")
        );
        assert_eq!(
            spending_period_start(
                SpendingPeriod::Week,
                set,
                Some("UTC"),
                utc("2026-11-02T00:00:00Z")
            ),
            utc("2026-11-02T00:00:00Z")
        );
        // Sunday belongs to the week that began six days earlier.
        assert_eq!(
            spending_period_start(
                SpendingPeriod::Week,
                set,
                Some("UTC"),
                utc("2026-11-08T23:59:00Z")
            ),
            utc("2026-11-02T00:00:00Z")
        );
        assert_eq!(
            spending_period_start(SpendingPeriod::Month, set, Some("America/New_York"), now),
            utc("2026-11-01T04:00:00Z")
        );
        assert_eq!(
            spending_period_start(SpendingPeriod::Month, set, Some("Asia/Jerusalem"), now),
            utc("2026-10-31T22:00:00Z")
        );
        assert_eq!(
            spending_period_start(SpendingPeriod::None_, set, Some("Asia/Jerusalem"), now),
            set
        );
        // Empty zone reads as UTC.
        assert_eq!(
            spending_period_start(SpendingPeriod::Day, set, Some(""), now),
            utc("2026-11-05T00:00:00Z")
        );
    }

    #[test]
    fn money_text() {
        assert_eq!(format_minor_amount(2340, SpendingCurrency::Usd), "$23.40");
        assert_eq!(format_minor_amount(5000, SpendingCurrency::Ils), "₪50.00");
        assert_eq!(format_minor_amount(1200, SpendingCurrency::Eur), "€12.00");
        assert_eq!(format_minor_amount(500, SpendingCurrency::Gbp), "£5.00");
        assert_eq!(format_minor_amount(123450, SpendingCurrency::Usd), "$1,234.50");
        assert_eq!(format_minor_amount(0, SpendingCurrency::Usd), "$0.00");
        assert_eq!(format_minor_amount_code(1234, "invalid"), "12.34 INVALID");
        assert_eq!(format_minor_amount_code(2340, "usd"), "$23.40");
    }

    #[test]
    fn refusal_texts() {
        assert_eq!(
            unchecked_text(SpendingCurrency::Eur),
            "The total couldn't be read in EUR, the currency of the user's \
             spending limit, so it can't be counted against it and nothing \
             was paid. Don't retry; tell the user."
        );
        assert_eq!(
            over_limit_text(10000, SpendingPeriod::Week, SpendingCurrency::Usd, 9000),
            "This would go over the user's spending limit of $100.00 a week \
             ($90.00 spent), so nothing was paid. Don't retry; tell the user."
        );
        assert_eq!(
            over_limit_text(10000, SpendingPeriod::None_, SpendingCurrency::Gbp, 0),
            "This would go over the user's spending limit of £100.00 in total \
             (£0.00 spent), so nothing was paid. Don't retry; tell the user."
        );
    }
}
