//! TS source: ~/projects/rakazo/packages/core/src/routines/schedule.ts
//!
//! Cron schedule semantics: presets <-> expressions, human formatting with
//! caller-supplied labels, next-run computation, and anchored uneven
//! intervals. Pure logic over epoch milliseconds; zone offsets are injected
//! (`ZoneOffsetFn`, see `primitives::time`) exactly where TS converts through
//! the zone's wall clock, so clock-change behavior (repeated/skipped local
//! times) ports without a tz database in this crate.
//!
//! Recorded gaps vs TS: `croner` extensions (`L`, `W`, `#`, `?`) are rejected
//! as invalid instead of matched, and `localizedClock` covers English plus
//! 24-hour locales without the full ICU surface (see its docs).

use crate::primitives::time::{
    DAY_MS, ZoneOffsetFn, civil_from_days, instant_of_wall_time, valid_timezone_or_utc, wall_time,
    weekday_from_days,
};

const WEEKDAYS: &str = "1-5";
const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
// Monday first, so Friday to Sunday reads as one run.
const WEEK_ORDER: [u32; 7] = [1, 2, 3, 4, 5, 6, 0];

/// TS `ONCE_ROUTINE_CRON`.
pub const ONCE_ROUTINE_CRON: &str = "@once";

pub fn is_one_shot_routine_cron(cron: &str) -> bool {
    cron.trim() == ONCE_ROUTINE_CRON
}

pub fn is_one_shot_routine_crons(crons: &[&str]) -> bool {
    crons.len() == 1 && is_one_shot_routine_cron(crons.first().copied().unwrap_or(""))
}

/// True when @once is combined with any other schedule — never valid, since
/// the one-shot slot has no "next run" to compute and would sit inert
/// forever (TS `hasMixedOneShotSchedule`).
pub fn has_mixed_one_shot_schedule(crons: &[&str]) -> bool {
    crons.len() > 1 && crons.iter().any(|c| is_one_shot_routine_cron(c))
}

/// TS `CRON_FREQS` values, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronFreq {
    EveryHour,
    EveryDay,
    Weekdays,
    EveryWeek,
    EveryMonth,
    Interval,
    Advanced,
}

impl CronFreq {
    pub const ALL: [CronFreq; 7] = [
        CronFreq::EveryHour,
        CronFreq::EveryDay,
        CronFreq::Weekdays,
        CronFreq::EveryWeek,
        CronFreq::EveryMonth,
        CronFreq::Interval,
        CronFreq::Advanced,
    ];

    /// The TS string value of this frequency.
    pub fn ts_name(&self) -> &'static str {
        match self {
            CronFreq::EveryHour => "Every hour",
            CronFreq::EveryDay => "Every day",
            CronFreq::Weekdays => "Weekdays",
            CronFreq::EveryWeek => "Every week",
            CronFreq::EveryMonth => "Every month",
            CronFreq::Interval => "Interval",
            CronFreq::Advanced => "Advanced",
        }
    }

    /// How schedule menus name each frequency; a fixed day goes in the label
    /// (TS `CRON_FREQ_LABELS`).
    pub fn label(&self) -> &'static str {
        match self {
            CronFreq::EveryWeek => "Every Monday",
            CronFreq::EveryMonth => "Monthly on the 1st",
            other => other.ts_name(),
        }
    }
}

/// TS `CronUnit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronUnit {
    Minutes,
    Hours,
    Days,
}

impl CronUnit {
    pub fn ts_name(&self) -> &'static str {
        match self {
            CronUnit::Minutes => "minutes",
            CronUnit::Hours => "hours",
            CronUnit::Days => "days",
        }
    }
    fn singular(&self) -> &'static str {
        match self {
            CronUnit::Minutes => "minute",
            CronUnit::Hours => "hour",
            CronUnit::Days => "day",
        }
    }
}

/// TS `CronPreset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronPreset {
    pub freq: CronFreq,
    pub n: i64,
    pub unit: CronUnit,
    pub time: String,
    pub cron: String,
}

/// TS `defaultCronPreset()` — also the base `presetFromCron` spreads over.
pub fn default_cron_preset() -> CronPreset {
    CronPreset {
        freq: CronFreq::EveryDay,
        n: 3,
        unit: CronUnit::Minutes,
        time: "9:00 AM".to_string(),
        cron: String::new(),
    }
}

impl Default for CronPreset {
    fn default() -> Self {
        default_cron_preset()
    }
}

/// TS `CronPresetInput` (every field optional except freq).
#[derive(Debug, Clone, Default)]
pub struct CronPresetInput {
    pub freq: Option<CronFreq>,
    pub n: Option<i64>,
    pub unit: Option<CronUnit>,
    pub time: Option<&'static str>,
    pub cron: Option<String>,
}

/// TS `ROUTINE_SCHEDULE_TIMES`.
pub const ROUTINE_SCHEDULE_TIMES: [&str; 8] = [
    "6:00 AM", "7:00 AM", "8:00 AM", "9:00 AM", "12:00 PM", "3:00 PM", "6:00 PM", "9:00 PM",
];

pub fn routine_schedule_uses_time(frequency: CronFreq) -> bool {
    !matches!(
        frequency,
        CronFreq::EveryHour | CronFreq::Interval | CronFreq::Advanced
    )
}

const INTERVAL_AMOUNTS: [i64; 8] = [1, 2, 3, 5, 10, 15, 30, 45];

/// TS `CRON_INTERVAL_MAX`.
pub fn cron_interval_max(unit: CronUnit) -> i64 {
    match unit {
        CronUnit::Minutes => 59,
        CronUnit::Hours => 23,
        CronUnit::Days => 31,
    }
}

// Cron steps cannot exceed the field's range, so offer only amounts that fit.
pub fn cron_interval_amounts(unit: CronUnit, current: Option<i64>) -> Vec<i64> {
    let max = cron_interval_max(unit);
    let mut amounts: Vec<i64> = INTERVAL_AMOUNTS
        .iter()
        .copied()
        .filter(|n| *n <= max)
        .collect();
    if let Some(current) = current
        && current <= max && !amounts.contains(&current) {
            amounts.push(current);
            amounts.sort_unstable();
        }
    amounts
}

pub fn clamp_interval_amount(n: i64, unit: CronUnit) -> i64 {
    if n <= cron_interval_max(unit) {
        return n;
    }
    cron_interval_amounts(unit, None)
        .last()
        .copied()
        .unwrap_or(1)
}

pub fn cron_from_preset(input: &CronPresetInput) -> String {
    let freq = input.freq.unwrap_or(CronFreq::EveryDay);
    let advanced = input.cron.as_deref().unwrap_or("").trim();
    if freq == CronFreq::Advanced {
        if !advanced.is_empty() && is_one_shot_routine_cron(advanced) {
            return ONCE_ROUTINE_CRON.to_string();
        }
        if advanced.is_empty() {
            return "*/3 * * * *".to_string();
        }
        return advanced.to_string();
    }
    if freq == CronFreq::EveryHour {
        return "0 * * * *".to_string();
    }
    if freq == CronFreq::Interval {
        let n = match input.n {
            Some(n) if n > 0 => n,
            _ => 5,
        };
        return match input.unit {
            Some(CronUnit::Days) => format!("0 0 */{n} * *"),
            Some(CronUnit::Hours) => format!("0 */{n} * * *"),
            _ => format!("*/{n} * * * *"),
        };
    }
    let (hour, minute) = parse_clock(input.time.unwrap_or("9:00 AM"));
    match freq {
        CronFreq::Weekdays => format!("{minute} {hour} * * {WEEKDAYS}"),
        CronFreq::EveryWeek => format!("{minute} {hour} * * 1"),
        CronFreq::EveryMonth => format!("{minute} {hour} 1 * *"),
        _ => format!("{minute} {hour} * * *"),
    }
}

pub fn preset_from_cron(cron: &str) -> CronPreset {
    let base = default_cron_preset();
    let trimmed = cron.trim();
    if is_one_shot_routine_cron(trimmed) {
        return CronPreset {
            freq: CronFreq::Advanced,
            cron: ONCE_ROUTINE_CRON.to_string(),
            ..base
        };
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 5 {
        return CronPreset {
            freq: CronFreq::Advanced,
            cron: trimmed.to_string(),
            ..base
        };
    }
    let minute = parts[0];
    let hour = parts[1];
    let day = parts[2];
    let month = parts[3];
    let dow = parts[4];
    if month != "*" {
        return CronPreset {
            freq: CronFreq::Advanced,
            cron: trimmed.to_string(),
            ..base
        };
    }
    let minute_step = step_value(minute);
    let hour_step = step_value(hour);
    let day_step = step_value(day);

    if minute == "0" && hour == "*" && day == "*" && dow == "*" {
        return CronPreset {
            freq: CronFreq::EveryHour,
            ..base
        };
    }
    if let Some(n) = minute_step
        && hour == "*"
        && day == "*"
        && dow == "*"
    {
        return CronPreset {
            freq: CronFreq::Interval,
            n,
            unit: CronUnit::Minutes,
            ..base
        };
    }
    if minute == "0"
        && let Some(n) = hour_step
        && day == "*"
        && dow == "*"
    {
        return CronPreset {
            freq: CronFreq::Interval,
            n,
            unit: CronUnit::Hours,
            ..base
        };
    }
    if minute == "0"
        && hour == "0"
        && let Some(n) = day_step
        && dow == "*"
    {
        return CronPreset {
            freq: CronFreq::Interval,
            n,
            unit: CronUnit::Days,
            ..base
        };
    }
    if !is_cron_clock(minute, hour) {
        return CronPreset {
            freq: CronFreq::Advanced,
            cron: trimmed.to_string(),
            ..base
        };
    }
    let time = format_clock(hour.parse().unwrap_or(0), minute.parse().unwrap_or(0));
    if day == "*" && dow == WEEKDAYS {
        return CronPreset {
            freq: CronFreq::Weekdays,
            time,
            ..base
        };
    }
    if day == "*" && dow == "1" {
        return CronPreset {
            freq: CronFreq::EveryWeek,
            time,
            ..base
        };
    }
    if day == "1" && dow == "*" {
        return CronPreset {
            freq: CronFreq::EveryMonth,
            time,
            ..base
        };
    }
    if day == "*" && dow == "*" {
        return CronPreset {
            freq: CronFreq::EveryDay,
            time,
            ..base
        };
    }
    CronPreset {
        freq: CronFreq::Advanced,
        cron: trimmed.to_string(),
        ..base
    }
}

fn parse_clock(time: &str) -> (i64, i64) {
    let mut split = time.split(':');
    let raw_h = split.next().unwrap_or("");
    let rest = split.next().unwrap_or("00");
    let minute: i64 = rest
        .chars()
        .take(2)
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    let mut hour: i64 = raw_h.trim().parse().unwrap_or(0);
    let lower = time.to_ascii_lowercase();
    if lower.contains("pm") && hour < 12 {
        hour += 12;
    }
    if lower.contains("am") && hour == 12 {
        hour = 0;
    }
    (hour, minute)
}

/// A schedule time ("9:00 PM") the way `locale` writes clock times ("21:00").
/// Presets keep the English form as their value (TS `localizedClock`).
///
/// Without ICU this covers English locales (`9:00 PM`) and renders other
/// valid locales in 24-hour form (`21:00`, `6:30`), matching the TS examples
/// for es/de; exotic locale shapes are the recorded gap.
pub fn localized_clock(time: &str, locale: &str) -> String {
    // TS shape: ^\d{1,2}:\d{2}(?:\s[AP]M)?$ (case-insensitive).
    let valid_shape = match time.split_once(':') {
        Some((hour_part, tail)) => {
            (1..=2).contains(&hour_part.len())
                && hour_part.bytes().all(|b| b.is_ascii_digit())
                && tail.len() >= 2
                && tail[..2].bytes().all(|b| b.is_ascii_digit())
                && (tail.len() == 2
                    || (tail.len() == 5
                        && &tail[2..3] == " "
                        && (tail[2..].eq_ignore_ascii_case(" AM")
                            || tail[2..].eq_ignore_ascii_case(" PM"))))
        }
        None => false,
    };
    if !valid_shape {
        return time.to_string();
    }
    let (hour, minute) = parse_clock(time);
    let raw_hour: i64 = time.split(':').next().unwrap_or("").parse().unwrap_or(0);
    let has_period =
        time.to_ascii_lowercase().contains("am") || time.to_ascii_lowercase().contains("pm");
    if minute > 59 || hour > 23 || (has_period && !(1..=12).contains(&raw_hour)) {
        return time.to_string();
    }
    if !is_plausible_locale(locale) {
        return time.to_string();
    }
    if locale.to_ascii_lowercase().starts_with("en") {
        format_clock(hour, minute)
    } else {
        format!("{hour}:{minute:02}")
    }
}

fn is_plausible_locale(locale: &str) -> bool {
    !locale.is_empty()
        && locale
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic())
        && locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn format_clock(hour: i64, minute: i64) -> String {
    let period = if hour >= 12 { "PM" } else { "AM" };
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    format!("{h12}:{minute:02} {period}")
}

fn step_value(expr: &str) -> Option<i64> {
    let n: i64 = expr.strip_prefix("*/")?.parse().ok()?;
    if n > 0 { Some(n) } else { None }
}

fn is_int(expr: &str) -> bool {
    !expr.is_empty() && expr.bytes().all(|b| b.is_ascii_digit())
}

fn is_cron_clock(minute: &str, hour: &str) -> bool {
    is_int(minute)
        && minute.parse::<i64>().is_ok_and(|m| m <= 59)
        && is_int(hour)
        && hour.parse::<i64>().is_ok_and(|h| h <= 23)
}

/// The words `formatCron` puts on screen, so translated surfaces can supply
/// their own (TS `CronLabels`). Functions own the language-specific grammar
/// while schedule parsing stays here.
pub trait CronLabels {
    fn one_time(&self) -> String;
    fn every_hour(&self) -> String;
    fn cron(&self) -> String;
    fn every_day(&self) -> String;
    fn weekdays(&self) -> String;
    fn weekends(&self) -> String;
    fn every_monday(&self) -> String;
    fn monthly(&self) -> String;
    /// Seven names, index 0 = Sunday.
    fn weekday_names(&self) -> Vec<String>;
    fn interval(&self, n: i64, unit: CronUnit) -> (String, String);
    fn at_time(&self, time: &str) -> String;
    /// Several times of day, in order; without it such schedules keep the cron fallback.
    fn at_times(&self, _times: &[String]) -> Option<String> {
        None
    }
    /// The monthly preset always runs on the 1st, so it gets its own phrase.
    fn on_the_1st_at(&self, time: &str) -> String;
    fn on_day_at(&self, day: i64, time: &str) -> String;
    fn hour_at_minute(&self, minute: i64) -> String;
    /// Every few hours at a fixed minute; without it such schedules keep the cron fallback.
    fn hours_at_minute(&self, _hours: i64, _minute: i64) -> Option<String> {
        None
    }
    fn day_span(&self, from_name: &str, to_name: &str) -> String;
    fn every_days(&self, names: &[String]) -> String;
}

/// TS `ENGLISH_CRON_LABELS`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnglishCronLabels;

impl CronLabels for EnglishCronLabels {
    fn one_time(&self) -> String {
        "One-time".into()
    }
    fn every_hour(&self) -> String {
        "Every hour".into()
    }
    fn cron(&self) -> String {
        "Cron".into()
    }
    fn every_day(&self) -> String {
        "Every day".into()
    }
    fn weekdays(&self) -> String {
        "Weekdays".into()
    }
    fn weekends(&self) -> String {
        "Weekends".into()
    }
    fn every_monday(&self) -> String {
        "Every Monday".into()
    }
    fn monthly(&self) -> String {
        "Monthly".into()
    }
    fn weekday_names(&self) -> Vec<String> {
        WEEKDAY_NAMES.iter().map(|s| s.to_string()).collect()
    }
    fn interval(&self, n: i64, unit: CronUnit) -> (String, String) {
        let detail = if n == 1 {
            format!("{n} {}", unit.singular())
        } else {
            format!("{n} {}", unit.ts_name())
        };
        ("Every".into(), detail)
    }
    fn at_time(&self, time: &str) -> String {
        format!("at {time}")
    }
    fn at_times(&self, times: &[String]) -> Option<String> {
        let (last, head) = times.split_last()?;
        Some(format!("at {} and {last}", head.join(", ")))
    }
    fn on_the_1st_at(&self, time: &str) -> String {
        format!("on the 1st at {time}")
    }
    fn on_day_at(&self, day: i64, time: &str) -> String {
        format!("on the {} at {time}", ordinal(day))
    }
    fn hour_at_minute(&self, minute: i64) -> String {
        format!("Every hour at :{minute:02}")
    }
    fn hours_at_minute(&self, hours: i64, minute: i64) -> Option<String> {
        Some(format!("Every {hours} hours at :{minute:02}"))
    }
    fn day_span(&self, from_name: &str, to_name: &str) -> String {
        format!("{from_name} to {to_name}")
    }
    fn every_days(&self, names: &[String]) -> String {
        match names {
            [only] => format!("Every {only}"),
            _ => {
                let (last, head) = names.split_last().unwrap();
                format!("Every {} and {last}", head.join(", "))
            }
        }
    }
}

/// TS `russianPluralForm`.
pub fn russian_plural_form(value: i64, one: &str, few: &str, many: &str) -> String {
    let absolute = value.abs();
    let mod10 = absolute % 10;
    let mod100 = absolute % 100;
    if mod10 == 1 && mod100 != 11 {
        return one.to_string();
    }
    if (2..=4).contains(&mod10) && !(10..20).contains(&mod100) {
        return few.to_string();
    }
    many.to_string()
}

/// TS `russianIntervalUnit`.
pub fn russian_interval_unit(value: i64, unit: CronUnit) -> String {
    match unit {
        CronUnit::Minutes => russian_plural_form(value, "минуту", "минуты", "минут"),
        CronUnit::Hours => russian_plural_form(value, "час", "часа", "часов"),
        CronUnit::Days => russian_plural_form(value, "день", "дня", "дней"),
    }
}

/// TS `russianInterval`.
pub fn russian_interval(value: i64, unit: CronUnit) -> (String, String) {
    let lead = if value == 1 {
        if unit == CronUnit::Minutes {
            "Каждую"
        } else {
            "Каждый"
        }
    } else {
        "Каждые"
    };
    let detail = if value == 1 {
        russian_interval_unit(value, unit)
    } else {
        format!("{value} {}", russian_interval_unit(value, unit))
    };
    (lead.to_string(), detail)
}

/// Polish cardinal categories without depending on Intl.PluralRules on native
/// runtimes (TS `polishPluralCategory`): "one" | "few" | "many" | "other".
pub fn polish_plural_category(count: f64) -> &'static str {
    let absolute = count.abs();
    if absolute.fract() != 0.0 {
        return "other";
    }
    if absolute == 1.0 {
        return "one";
    }
    let n = absolute as i64;
    let mod10 = n % 10;
    let mod100 = n % 100;
    if (2..=4).contains(&mod10) && !(12..=14).contains(&mod100) {
        "few"
    } else {
        "many"
    }
}

/// Polish intervals use the accusative singular and counted plural case forms
/// (TS `polishInterval`).
pub fn polish_interval(value: i64, unit: CronUnit) -> (String, String) {
    let category = polish_plural_category(value as f64);
    let form = match unit {
        CronUnit::Minutes => match category {
            "one" => "minutę",
            "few" => "minuty",
            "many" => "minut",
            _ => "minuty",
        },
        CronUnit::Hours => match category {
            "one" => "godzinę",
            "few" => "godziny",
            "many" => "godzin",
            _ => "godziny",
        },
        CronUnit::Days => match category {
            "one" => "dzień",
            "few" => "dni",
            "many" => "dni",
            _ => "dnia",
        },
    };
    let detail = if value == 1 {
        form.to_string()
    } else {
        format!("{value} {form}")
    };
    ("Co".to_string(), detail)
}

pub fn describe_cron_preset_with<L: CronLabels>(
    preset: &CronPreset,
    labels: &L,
) -> (String, String) {
    if preset.freq == CronFreq::Interval {
        return labels.interval(preset.n, preset.unit);
    }
    if preset.freq == CronFreq::EveryHour {
        return (labels.every_hour(), String::new());
    }
    if preset.freq == CronFreq::Advanced {
        let cron = if preset.cron.is_empty() {
            "*/3 * * * *".to_string()
        } else {
            preset.cron.clone()
        };
        return (labels.cron(), cron);
    }
    if preset.freq == CronFreq::Weekdays {
        return (labels.weekdays(), labels.at_time(&preset.time));
    }
    if preset.freq == CronFreq::EveryWeek {
        return (labels.every_monday(), labels.at_time(&preset.time));
    }
    if preset.freq == CronFreq::EveryMonth {
        return (labels.monthly(), labels.on_the_1st_at(&preset.time));
    }
    (labels.every_day(), labels.at_time(&preset.time))
}

pub fn describe_cron_preset(preset: &CronPreset) -> (String, String) {
    describe_cron_preset_with(preset, &EnglishCronLabels)
}

pub fn format_schedule_with<L: CronLabels>(preset: &CronPreset, labels: &L) -> String {
    let (lead, detail) = describe_cron_preset_with(preset, labels);
    [lead, detail]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn format_cron_with<L: CronLabels>(cron: &str, labels: &L) -> String {
    if is_one_shot_routine_cron(cron) {
        return labels.one_time();
    }
    describe_cron_fields(cron, labels)
        .unwrap_or_else(|| format_schedule_with(&preset_from_cron(cron), labels))
}

pub fn format_cron(cron: &str) -> String {
    format_cron_with(cron, &EnglishCronLabels)
}

// Shapes the editor presets can't represent (they open as "Advanced"), so
// lists and pickers still read as a sentence. Anything else returns None and
// keeps the "Cron …" fallback (TS `describeCronFields`).
fn describe_cron_fields<L: CronLabels>(cron: &str, labels: &L) -> Option<String> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    let (minute, hour, day, month, dow) = (
        parts.first().copied().unwrap_or(""),
        parts.get(1).copied().unwrap_or(""),
        parts.get(2).copied().unwrap_or(""),
        parts.get(3).copied().unwrap_or(""),
        parts.get(4).copied().unwrap_or(""),
    );
    let rest = if parts.len() > 5 {
        &parts[5..]
    } else {
        &[][..]
    };
    let m: i64 = minute.parse().ok()?;
    if !rest.is_empty() || month != "*" || !is_int(minute) || m > 59 {
        return None;
    }
    if hour == "*" && day == "*" && dow == "*" {
        return if m >= 1 {
            Some(labels.hour_at_minute(m))
        } else {
            None
        };
    }
    // Only steps that divide the day repeat evenly; "*/5" restarts at midnight after four hours.
    if let Some(step) = step_value(hour)
        && day == "*" && dow == "*" {
            return if (2..24).contains(&step) && 24 % step == 0 && m >= 1 {
                labels.hours_at_minute(step, m)
            } else {
                None
            };
        }
    if day == "*" {
        let hours = cron_hours(hour)?;
        let first_hour = *hours.first()?;
        let days = if dow == "*" {
            None
        } else {
            Some(cron_weekdays(dow)?)
        };
        let lead = match &days {
            Some(set) => describe_weekdays(set, labels),
            None => labels.every_day(),
        };
        let detail = if hours.len() == 1 {
            Some(labels.at_time(&format_clock(first_hour, m)))
        } else {
            labels.at_times(
                &hours
                    .iter()
                    .map(|h| format_clock(*h, m))
                    .collect::<Vec<_>>(),
            )
        }?;
        return Some(if days.is_some() {
            format!("{lead} {detail}")
        } else {
            [lead, detail]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        });
    }
    if dow == "*" && is_int(day) {
        let day_n: i64 = day.parse().ok()?;
        if (1..=31).contains(&day_n) && is_cron_clock(minute, hour) {
            return Some(format!(
                "{} {}",
                labels.monthly(),
                labels.on_day_at(day_n, &format_clock(hour.parse().ok()?, m))
            ));
        }
    }
    None
}

fn cron_hours(field: &str) -> Option<Vec<i64>> {
    let mut hours = std::collections::BTreeSet::new();
    for part in field.split(',') {
        if !is_int(part) {
            return None;
        }
        let hour: i64 = part.parse().ok()?;
        if hour > 23 {
            return None;
        }
        hours.insert(hour);
    }
    Some(hours.into_iter().collect())
}

// The day-of-week field as a set of days (0 = Sunday) from single days, lists
// and ranges. Cron also aliases Sunday as 7. Steps and names return None
// (TS `cronWeekdays`).
fn cron_weekdays(field: &str) -> Option<std::collections::BTreeSet<u32>> {
    let mut days = std::collections::BTreeSet::new();
    for part in field.split(',') {
        let (from_s, to_s) = match part.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (part, None),
        };
        if !is_int(from_s) || to_s.is_some_and(|b| !is_int(b)) {
            return None;
        }
        let from: u32 = from_s.parse().ok()?;
        let to: u32 = match to_s {
            Some(b) => b.parse().ok()?,
            None => from,
        };
        if from > to || to > 7 {
            return None;
        }
        for d in from..=to {
            days.insert(d % 7);
        }
    }
    Some(days)
}

fn describe_weekdays<L: CronLabels>(days: &std::collections::BTreeSet<u32>, labels: &L) -> String {
    if days.len() == 7 {
        return labels.every_day();
    }
    if days.len() == 5 && !days.contains(&0) && !days.contains(&6) {
        return labels.weekdays();
    }
    if days.len() == 2 && days.contains(&0) && days.contains(&6) {
        return labels.weekends();
    }
    let names_pool = labels.weekday_names();
    let ordered: Vec<u32> = WEEK_ORDER
        .iter()
        .copied()
        .filter(|d| days.contains(d))
        .collect();
    let names: Vec<String> = ordered
        .iter()
        .map(|d| {
            names_pool
                .get(*d as usize)
                .cloned()
                .unwrap_or_else(|| WEEKDAY_NAMES[*d as usize].to_string())
        })
        .collect();
    let first_pos = WEEK_ORDER
        .iter()
        .position(|d| Some(*d) == ordered.first().copied())
        .unwrap_or(0);
    let last_pos = WEEK_ORDER
        .iter()
        .position(|d| Some(*d) == ordered.last().copied())
        .unwrap_or(0);
    let span = last_pos as i64 - first_pos as i64;
    if names.len() >= 3 && span == names.len() as i64 - 1 {
        return labels.day_span(&names[0], names.last().unwrap());
    }
    labels.every_days(&names)
}

fn ordinal(n: i64) -> String {
    if (11..=13).contains(&n) {
        return format!("{n}th");
    }
    let suffix = match n % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// TS `InvalidRecurringCronError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidRecurringCronError(pub String);

fn invalid(message: impl Into<String>) -> InvalidRecurringCronError {
    InvalidRecurringCronError(message.into())
}

// --- Cron matching (the `croner` subset TS schedules with) -----------------
// Supports `*`, lists, ranges, steps (`*/n`, `a-b/n`, `a/n`), month/weekday
// names, and dow 7 = Sunday. `L`/`W`/`#`/`?` extensions are rejected.

struct CronField {
    values: Vec<bool>, // indexed by field value
    restricted: bool,
}

struct CronSchedule {
    minute: CronField,
    hour: CronField,
    dom: CronField,
    month: CronField,
    dow: CronField, // values 0..=7, 7 folded to 0 at match time
}

type NameLookup<'a> = Option<&'a dyn Fn(&str) -> Option<i64>>;

fn field_value(token: &str, names: NameLookup<'_>) -> Result<i64, String> {
    if let Ok(n) = token.parse::<i64>() {
        return Ok(n);
    }
    if let Some(names) = names
        && let Some(n) = names(token) {
            return Ok(n);
        }
    Err(format!("invalid cron field value: {token}"))
}

fn parse_cron_field(
    text: &str,
    min: i64,
    max: i64,
    names: NameLookup<'_>,
) -> Result<CronField, String> {
    let mut values = vec![false; (max + 1) as usize];
    if text == "*" {
        for v in min..=max {
            values[v as usize] = true;
        }
        return Ok(CronField {
            values,
            restricted: false,
        });
    }
    for part in text.split(',') {
        let (base, step) = match part.split_once('/') {
            Some((base, step_s)) => {
                let step: i64 = step_s
                    .parse()
                    .map_err(|_| format!("invalid cron step: {part}"))?;
                if step <= 0 || step > max - min + 1 {
                    // Croner rejects steps larger than the field (e.g. `*/90` minutes).
                    return Err(format!("invalid cron step: {part}"));
                }
                (base, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            (field_value(a, names)?, field_value(b, names)?)
        } else {
            let v = field_value(base, names)?;
            // `a/n` steps from a to the field maximum (croner semantics).
            (v, if part.contains('/') { max } else { v })
        };
        if lo < min || hi > max || lo > hi {
            return Err(format!("cron field out of range: {text}"));
        }
        let mut v = lo;
        while v <= hi {
            values[v as usize] = true;
            v += step.max(1);
        }
    }
    Ok(CronField {
        values,
        restricted: true,
    })
}

fn month_name(token: &str) -> Option<i64> {
    Some(match token.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    })
}

fn weekday_name(token: &str) -> Option<i64> {
    Some(match token.to_ascii_lowercase().as_str() {
        "sun" => 0,
        "mon" => 1,
        "tue" => 2,
        "wed" => 3,
        "thu" => 4,
        "fri" => 5,
        "sat" => 6,
        _ => return None,
    })
}

fn parse_cron_schedule(cron: &str) -> Result<CronSchedule, InvalidRecurringCronError> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(invalid("Cron expressions must contain five fields"));
    }
    let parse = |text: &str, min: i64, max: i64, names: NameLookup<'_>| {
        parse_cron_field(text, min, max, names).map_err(invalid)
    };
    Ok(CronSchedule {
        minute: parse(parts[0], 0, 59, None)?,
        hour: parse(parts[1], 0, 23, None)?,
        dom: parse(parts[2], 1, 31, None)?,
        month: parse(parts[3], 1, 12, Some(&month_name))?,
        dow: parse(parts[4], 0, 7, Some(&weekday_name))?,
    })
}

impl CronSchedule {
    fn day_matches(&self, month: u32, dom: u32, dow: u32) -> bool {
        if !self.month.values[month as usize] {
            return false;
        }
        let dom_ok = self.dom.values[dom as usize];
        let dow_ok = self.dow.values[dow as usize] || (dow == 0 && self.dow.values[7]);
        // Vixie/croner: when both day fields are restricted, either may match.
        if self.dom.restricted && self.dow.restricted {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    /// Smallest wall-clock candidate (minute-aligned) strictly after `wall_exclusive`.
    fn next_candidate_after(&self, wall_exclusive: i64, limit_wall: i64) -> Option<i64> {
        let start_day = wall_exclusive.div_euclid(DAY_MS);
        let mut day = start_day;
        loop {
            let day_start = day * DAY_MS;
            if day_start > limit_wall {
                return None;
            }
            let (_, month, dom) = civil_from_days(day);
            let dow = weekday_from_days(day);
            if self.day_matches(month, dom, dow) {
                for hour in 0..24_i64 {
                    if !self.hour.values[hour as usize] {
                        continue;
                    }
                    for minute in 0..60_i64 {
                        if !self.minute.values[minute as usize] {
                            continue;
                        }
                        let candidate = day_start + (hour * 60 + minute) * 60_000;
                        if candidate > wall_exclusive {
                            return Some(candidate);
                        }
                    }
                }
            }
            day += 1;
        }
    }
}

/// TS `nextCronDate` with an explicit zone-offset lookup. The schedule only
/// matches fields, on a clock that never changes; each match is then placed
/// in the zone, and matches already past in a repeated hour are skipped —
/// so a repeated time runs once, the first time it comes round, and a
/// skipped time runs as soon as the clocks have moved.
pub fn next_cron_date_with_offset(
    cron: &str,
    from_ms: i64,
    offset_at: ZoneOffsetFn<'_>,
) -> Result<i64, InvalidRecurringCronError> {
    if is_one_shot_routine_cron(cron) {
        return Err(invalid("nextCronDate does not apply to one-shot routines"));
    }
    let schedule = parse_cron_schedule(cron)?;
    let limit_wall = wall_time(from_ms, offset_at) + 8 * 366 * DAY_MS;
    let mut wall_cursor = wall_time(from_ms, offset_at) - 1;
    loop {
        let Some(wall) = schedule.next_candidate_after(wall_cursor, limit_wall) else {
            return Err(invalid(format!(
                "Cron expression has no future run: {cron}"
            )));
        };
        let next = instant_of_wall_time(wall, offset_at);
        if next > from_ms {
            return Ok(next);
        }
        wall_cursor = wall;
    }
}

/// TS `nextCronDate` in `timezone` (invalid zones fall back to UTC). Without
/// a tz database the offset lookup is zero (UTC) — see `primitives::time`.
pub fn next_cron_date(
    cron: &str,
    from_ms: i64,
    timezone: &str,
) -> Result<i64, InvalidRecurringCronError> {
    let _zone = valid_timezone_or_utc(timezone);
    let utc = |_: i64| 0;
    next_cron_date_with_offset(cron, from_ms, &utc)
}

/// TS `resolveRoutineNextRunAt`: a one-shot keeps its existing run time.
pub fn resolve_routine_next_run_at(
    cron: &str,
    from_ms: i64,
    timezone: &str,
    existing: Option<i64>,
) -> Result<Option<i64>, InvalidRecurringCronError> {
    if is_one_shot_routine_cron(cron) {
        return Ok(existing);
    }
    Ok(Some(next_cron_date(cron, from_ms, timezone)?))
}

/// Nearest next calendar match, ignoring one-shot and malformed schedules
/// (TS `nextCronDateAcross`).
pub fn next_cron_date_across_with_offset(
    crons: &[&str],
    from_ms: i64,
    offset_at: ZoneOffsetFn<'_>,
) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    for cron in crons {
        if is_one_shot_routine_cron(cron) {
            continue;
        }
        if let Ok(next) = next_cron_date_with_offset(cron, from_ms, offset_at) {
            earliest = Some(earliest.map_or(next, |e: i64| e.min(next)));
        }
    }
    earliest
}

pub fn next_cron_date_across(crons: &[&str], from_ms: i64, timezone: &str) -> Option<i64> {
    let _zone = valid_timezone_or_utc(timezone);
    let utc = |_: i64| 0;
    next_cron_date_across_with_offset(crons, from_ms, &utc)
}

/// Throws on the first malformed recurring cron instead of skipping it, so a
/// persisted routine never keeps a bad entry that silently never fires
/// (TS `nextCronDateAcrossStrict`).
pub fn next_cron_date_across_strict(
    crons: &[&str],
    from_ms: i64,
    timezone: &str,
) -> Result<Option<i64>, InvalidRecurringCronError> {
    let _zone = valid_timezone_or_utc(timezone);
    let utc = |_: i64| 0;
    let mut earliest: Option<i64> = None;
    for cron in crons {
        if is_one_shot_routine_cron(cron) {
            continue;
        }
        let next = next_cron_date_with_offset(cron, from_ms, &utc)?;
        earliest = Some(earliest.map_or(next, |e: i64| e.min(next)));
    }
    Ok(earliest)
}

/// The preset of an interval step that recurs from the scheduled fire, or
/// None (TS `unevenInterval`).
pub fn uneven_interval(cron: &str) -> Option<CronPreset> {
    let preset = preset_from_cron(cron);
    if cron.split_whitespace().count() != 5
        || preset.freq != CronFreq::Interval
        || preset.n > cron_interval_max(preset.unit)
        || (preset.unit == CronUnit::Minutes && 60 % preset.n == 0)
        || (preset.unit == CronUnit::Hours && 24 % preset.n == 0)
        || (preset.unit == CronUnit::Days && preset.n == 1)
    {
        return None;
    }
    Some(preset)
}

/// TS `nextRoutineRunDate` with an explicit zone-offset lookup. Uneven
/// interval steps recur from the scheduled fire instead of resetting at
/// cron field boundaries; even steps keep cron's local wall-clock positions.
pub fn next_routine_run_date_with_offset(
    cron: &str,
    anchor_ms: i64,
    now_ms: i64,
    offset_at: ZoneOffsetFn<'_>,
) -> Result<i64, InvalidRecurringCronError> {
    let from_ms = anchor_ms.max(now_ms);
    let Some(preset) = uneven_interval(cron) else {
        return next_cron_date_with_offset(cron, from_ms, offset_at);
    };
    if preset.unit != CronUnit::Days {
        let gap = preset.n
            * if preset.unit == CronUnit::Hours {
                3_600_000
            } else {
                60_000
            };
        let steps = (from_ms - anchor_ms).div_euclid(gap) + 1;
        return Ok(anchor_ms + steps * gap);
    }
    let start_of_day = |wall: i64| wall.div_euclid(DAY_MS) * DAY_MS;
    let anchor_wall = wall_time(anchor_ms, offset_at);
    let anchor_day = start_of_day(anchor_wall);
    // Day intervals are written for midnight. A run that a clock change moved
    // off midnight still counts from it, so later runs return there; any
    // other anchor keeps its own time of day.
    let time_of_day = if instant_of_wall_time(anchor_day, offset_at) == anchor_ms {
        0
    } else {
        anchor_wall - anchor_day
    };
    let gap = preset.n * DAY_MS;
    let from_day = start_of_day(wall_time(from_ms, offset_at));
    let mut steps = ((from_day - anchor_day) / gap).max(1);
    loop {
        let next = instant_of_wall_time(anchor_day + steps * gap + time_of_day, offset_at);
        if next > from_ms {
            return Ok(next);
        }
        steps += 1;
    }
}

/// TS `nextRoutineRunDate` (UTC offset lookup; see `primitives::time`).
pub fn next_routine_run_date(
    cron: &str,
    anchor_ms: i64,
    now_ms: i64,
    timezone: &str,
) -> Result<i64, InvalidRecurringCronError> {
    let _zone = valid_timezone_or_utc(timezone);
    let utc = |_: i64| 0;
    next_routine_run_date_with_offset(cron, anchor_ms, now_ms, &utc)
}

/// TS `nextRoutineRunDateAcross`: the shared anchor belongs to an interval
/// only with one recurring schedule; multiple schedules keep cron matches
/// because their individual anchors are unknown.
pub fn next_routine_run_date_across_with_offset(
    crons: &[&str],
    anchor_ms: i64,
    now_ms: i64,
    offset_at: ZoneOffsetFn<'_>,
) -> Option<i64> {
    let from_ms = anchor_ms.max(now_ms);
    let mut recurring: Vec<&str> = Vec::new();
    let mut earliest: Option<i64> = None;
    for cron in crons {
        if is_one_shot_routine_cron(cron) {
            continue;
        }
        let Ok(next) = next_cron_date_with_offset(cron, from_ms, offset_at) else {
            continue;
        };
        recurring.push(cron);
        earliest = Some(earliest.map_or(next, |e: i64| e.min(next)));
    }
    if recurring.len() == 1 {
        return next_routine_run_date_with_offset(recurring[0], anchor_ms, now_ms, offset_at).ok();
    }
    earliest
}

pub fn next_routine_run_date_across(
    crons: &[&str],
    anchor_ms: i64,
    now_ms: i64,
    timezone: &str,
) -> Option<i64> {
    let _zone = valid_timezone_or_utc(timezone);
    let utc = |_: i64| 0;
    next_routine_run_date_across_with_offset(crons, anchor_ms, now_ms, &utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::time::days_from_civil;

    fn ms(year: i64, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
        days_from_civil(year, month, day) * DAY_MS + (hour * 60 + minute) * 60_000
    }

    fn preset(freq: CronFreq) -> CronPreset {
        CronPreset {
            freq,
            ..default_cron_preset()
        }
    }

    fn input(freq: CronFreq) -> CronPresetInput {
        CronPresetInput {
            freq: Some(freq),
            ..Default::default()
        }
    }

    #[test]
    fn cron_from_preset_maps_everyday_language() {
        let at = |freq: CronFreq, time: &'static str| {
            let mut i = input(freq);
            i.time = Some(time);
            cron_from_preset(&i)
        };
        assert_eq!(at(CronFreq::EveryDay, "9:00 AM"), "0 9 * * *");
        assert_eq!(at(CronFreq::Weekdays, "8:00 AM"), "0 8 * * 1-5");
        assert_eq!(at(CronFreq::EveryWeek, "9:00 AM"), "0 9 * * 1");
        assert_eq!(at(CronFreq::EveryMonth, "12:00 PM"), "0 12 1 * *");
        assert_eq!(cron_from_preset(&input(CronFreq::EveryHour)), "0 * * * *");
        assert_eq!(at(CronFreq::EveryDay, "12:00 AM"), "0 0 * * *");
        assert_eq!(at(CronFreq::EveryDay, "3:00 PM"), "0 15 * * *");
    }

    #[test]
    fn cron_from_preset_maps_intervals_and_advanced() {
        let mut i = input(CronFreq::Interval);
        i.n = Some(15);
        i.unit = Some(CronUnit::Minutes);
        assert_eq!(cron_from_preset(&i), "*/15 * * * *");
        i.n = Some(2);
        i.unit = Some(CronUnit::Hours);
        assert_eq!(cron_from_preset(&i), "0 */2 * * *");
        i.n = Some(3);
        i.unit = Some(CronUnit::Days);
        assert_eq!(cron_from_preset(&i), "0 0 */3 * *");

        let mut a = input(CronFreq::Advanced);
        a.cron = Some("0 10 15 * *".into());
        assert_eq!(cron_from_preset(&a), "0 10 15 * *");
        let mut empty = input(CronFreq::Advanced);
        empty.cron = Some(String::new());
        assert_eq!(cron_from_preset(&empty), "*/3 * * * *");
        let mut once = input(CronFreq::Advanced);
        once.cron = Some(ONCE_ROUTINE_CRON.into());
        assert_eq!(cron_from_preset(&once), ONCE_ROUTINE_CRON);
    }

    #[test]
    fn preset_round_trips_named_presets() {
        let cases = [
            preset(CronFreq::EveryHour),
            CronPreset {
                time: "6:00 PM".into(),
                ..preset(CronFreq::EveryDay)
            },
            CronPreset {
                time: "7:00 AM".into(),
                ..preset(CronFreq::Weekdays)
            },
            preset(CronFreq::EveryWeek),
            CronPreset {
                n: 10,
                unit: CronUnit::Minutes,
                ..preset(CronFreq::Interval)
            },
            CronPreset {
                n: 5,
                unit: CronUnit::Hours,
                ..preset(CronFreq::Interval)
            },
            CronPreset {
                n: 2,
                unit: CronUnit::Days,
                ..preset(CronFreq::Interval)
            },
            CronPreset {
                cron: "0 10 15 * *".into(),
                ..preset(CronFreq::Advanced)
            },
        ];
        for case in &cases {
            let mut i = input(case.freq);
            i.n = Some(case.n);
            i.unit = Some(case.unit);
            i.time = Some(leak(case.time.clone()));
            i.cron = Some(case.cron.clone());
            let cron = cron_from_preset(&i);
            let parsed = preset_from_cron(&cron);
            assert_eq!(parsed.freq, case.freq, "cron {cron}");
            if case.freq == CronFreq::Interval {
                assert_eq!((parsed.n, parsed.unit), (case.n, case.unit));
            }
            if matches!(
                case.freq,
                CronFreq::EveryDay
                    | CronFreq::Weekdays
                    | CronFreq::EveryWeek
                    | CronFreq::EveryMonth
            ) {
                assert_eq!(parsed.time, case.time);
            }
            if case.freq == CronFreq::Advanced {
                assert_eq!(parsed.cron, case.cron);
            }
        }
        // Previous Monday-morning default reads as weekly.
        let p = preset_from_cron("0 9 * * 1");
        assert_eq!(p.freq, CronFreq::EveryWeek);
        assert_eq!(p.time, "9:00 AM");
        for cron in [
            "0 9 * * 0",
            "0 9 * 3 *",
            "0 * * * 1",
            "*/5 * * * 1",
            "0 9 * *",
            "30 14 15 * *",
        ] {
            let p = preset_from_cron(cron);
            assert_eq!(p.freq, CronFreq::Advanced, "{cron}");
            assert_eq!(p.cron, cron.trim());
        }
    }

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[test]
    fn format_cron_humanizes_schedules() {
        assert_eq!(format_cron("0 9 * * 1"), "Every Monday at 9:00 AM");
        assert_eq!(format_cron("0 8 * * 1-5"), "Weekdays at 8:00 AM");
        assert_eq!(format_cron("*/15 * * * *"), "Every 15 minutes");
        assert_eq!(format_cron(ONCE_ROUTINE_CRON), "One-time");
        assert_eq!(
            describe_cron_preset(&preset(CronFreq::EveryHour)),
            ("Every hour".into(), String::new())
        );
        assert_eq!(format_cron("0 6 * * 0"), "Every Sunday at 6:00 AM");
        assert_eq!(format_cron("0 6 * * 7"), "Every Sunday at 6:00 AM");
        assert_eq!(format_cron("30 18 * * 2"), "Every Tuesday at 6:30 PM");
        assert_eq!(format_cron("0 6 * * *"), "Every day at 6:00 AM");
        assert_eq!(format_cron("0 9 1 * *"), "Monthly on the 1st at 9:00 AM");
        assert_eq!(format_cron("0 6 1 * 0"), "Cron 0 6 1 * 0");
    }

    #[test]
    fn format_cron_describes_weekends_lists_and_ranges() {
        assert_eq!(format_cron("0 6 * * 6,0"), "Weekends at 6:00 AM");
        assert_eq!(format_cron("0 9 * * 0,6"), "Weekends at 9:00 AM");
        assert_eq!(format_cron("0 9 * * 6,7"), "Weekends at 9:00 AM");
        assert_eq!(
            format_cron("0 9 * * 1,3,5"),
            "Every Monday, Wednesday and Friday at 9:00 AM"
        );
        assert_eq!(
            format_cron("30 7 * * 2,4"),
            "Every Tuesday and Thursday at 7:30 AM"
        );
        assert_eq!(format_cron("0 9 * * 2-4"), "Tuesday to Thursday at 9:00 AM");
        assert_eq!(format_cron("0 9 * * 5-7"), "Friday to Sunday at 9:00 AM");
        assert_eq!(format_cron("0 8 * * 1,2,3,4,5"), "Weekdays at 8:00 AM");
        assert_eq!(format_cron("0 9 * * 0-6"), "Every day at 9:00 AM");
    }

    #[test]
    fn format_cron_lists_times_and_fallbacks() {
        assert_eq!(
            format_cron("0 11,17,23 * * *"),
            "Every day at 11:00 AM, 5:00 PM and 11:00 PM"
        );
        assert_eq!(
            format_cron("30 21,9,21 * * *"),
            "Every day at 9:30 AM and 9:30 PM"
        );
        assert_eq!(format_cron("*/1 * * * *"), "Every 1 minute");
        assert_eq!(format_cron("0 */1 * * *"), "Every 1 hour");
        assert_eq!(format_cron("0 0 */1 * *"), "Every 1 day");
        assert_eq!(format_cron("15 * * * *"), "Every hour at :15");
        assert_eq!(format_cron("43 */2 * * *"), "Every 2 hours at :43");
        assert_eq!(format_cron("15 */5 * * *"), "Cron 15 */5 * * *");
        for cron in [
            "0 9 * * 1-5/2",
            "0 9 * * MON",
            "0 9 * * 5-1",
            "0 9 * * 8",
            "0 9 1,15 * *",
            "0 9-17 * * *",
            "60 * * * *",
            "0 9 32 * *",
        ] {
            assert_eq!(format_cron(cron), format!("Cron {cron}"), "{cron}");
        }
    }

    #[test]
    fn format_cron_monthly_ordinals() {
        assert_eq!(format_cron("0 9 15 * *"), "Monthly on the 15th at 9:00 AM");
        assert_eq!(format_cron("0 9 2 * *"), "Monthly on the 2nd at 9:00 AM");
        assert_eq!(format_cron("0 9 3 * *"), "Monthly on the 3rd at 9:00 AM");
        assert_eq!(format_cron("0 9 11 * *"), "Monthly on the 11th at 9:00 AM");
        assert_eq!(format_cron("0 9 22 * *"), "Monthly on the 22nd at 9:00 AM");
        assert_eq!(
            format_cron("30 18 31 * *"),
            "Monthly on the 31st at 6:30 PM"
        );
        assert_eq!(format_cron("0 0 * * 2"), "Every Tuesday at 12:00 AM");
        assert_eq!(format_cron("59 23 * * 2"), "Every Tuesday at 11:59 PM");
    }

    #[test]
    fn russian_and_polish_intervals() {
        assert_eq!(
            russian_interval(1, CronUnit::Minutes),
            ("Каждую".into(), "минуту".into())
        );
        assert_eq!(
            russian_interval(1, CronUnit::Hours),
            ("Каждый".into(), "час".into())
        );
        assert_eq!(
            russian_interval(5, CronUnit::Minutes),
            ("Каждые".into(), "5 минут".into())
        );
        assert_eq!(
            russian_interval(3, CronUnit::Days),
            ("Каждые".into(), "3 дня".into())
        );
        assert_eq!(
            polish_interval(1, CronUnit::Minutes),
            ("Co".into(), "minutę".into())
        );
        assert_eq!(
            polish_interval(2, CronUnit::Minutes),
            ("Co".into(), "2 minuty".into())
        );
        assert_eq!(
            polish_interval(5, CronUnit::Minutes),
            ("Co".into(), "5 minut".into())
        );
        assert_eq!(
            polish_interval(13, CronUnit::Hours),
            ("Co".into(), "13 godzin".into())
        );
        assert_eq!(
            polish_interval(1, CronUnit::Days),
            ("Co".into(), "dzień".into())
        );
        assert_eq!(polish_plural_category(1.0), "one");
        assert_eq!(polish_plural_category(-22.0), "few");
        assert_eq!(polish_plural_category(112.0), "many");
        assert_eq!(polish_plural_category(-1.5), "other");
    }

    #[test]
    fn interval_amounts_clamp_to_unit() {
        assert_eq!(clamp_interval_amount(45, CronUnit::Hours), 15);
        assert_eq!(clamp_interval_amount(45, CronUnit::Days), 30);
        assert_eq!(clamp_interval_amount(45, CronUnit::Minutes), 45);
        assert_eq!(clamp_interval_amount(7, CronUnit::Hours), 7);
        assert_eq!(
            cron_interval_amounts(CronUnit::Hours, Some(4)),
            [1, 2, 3, 4, 5, 10, 15]
        );
        assert!(!cron_interval_amounts(CronUnit::Hours, Some(45)).contains(&45));
        assert!(cron_interval_amounts(CronUnit::Minutes, Some(59)).contains(&59));
        assert!(!cron_interval_amounts(CronUnit::Minutes, Some(60)).contains(&60));
    }

    #[test]
    fn next_cron_date_daily_weekly_and_strictly_after() {
        // 2026-08-24 is a Monday.
        assert_eq!(
            next_cron_date("0 11 * * *", ms(2026, 8, 24, 10, 30), "UTC").unwrap(),
            ms(2026, 8, 24, 11, 0)
        );
        assert_eq!(
            next_cron_date("0 13 * * 1", ms(2026, 8, 24, 13, 52), "UTC").unwrap(),
            ms(2026, 8, 31, 13, 0)
        );
        // Exactly at the slot: the next run is strictly after.
        assert_eq!(
            next_cron_date("30 10 * * *", ms(2026, 8, 24, 10, 30), "UTC").unwrap(),
            ms(2026, 8, 25, 10, 30)
        );
    }

    #[test]
    fn next_cron_date_day_seven_and_composites() {
        // 2026-08-26 is a Wednesday; dow 7 = Sunday.
        let from = ms(2026, 8, 26, 12, 0);
        assert_eq!(
            next_cron_date("0 9 * * 7", from, "UTC").unwrap(),
            ms(2026, 8, 30, 9, 0)
        );
        assert_eq!(
            next_cron_date("0 9 * * 1,7", from, "UTC").unwrap(),
            ms(2026, 8, 30, 9, 0)
        );
        assert_eq!(
            next_cron_date("0 9 * * 5-7", from, "UTC").unwrap(),
            ms(2026, 8, 28, 9, 0)
        );
        assert_eq!(
            next_cron_date("0 9 * * 0-7", from, "UTC").unwrap(),
            ms(2026, 8, 27, 9, 0)
        );
    }

    #[test]
    fn next_cron_date_dom_month_and_leap_day() {
        let from = ms(2026, 8, 24, 10, 30);
        assert_eq!(
            next_cron_date("0 9 1 * *", from, "UTC").unwrap(),
            ms(2026, 9, 1, 9, 0)
        );
        assert_eq!(
            next_cron_date("0 9 1 10 *", from, "UTC").unwrap(),
            ms(2026, 10, 1, 9, 0)
        );
        assert_eq!(
            next_cron_date("0 0 29 2 *", ms(2026, 1, 1, 0, 0), "UTC").unwrap(),
            ms(2028, 2, 29, 0, 0)
        );
        assert_eq!(
            next_cron_date("0 9 * * MON", ms(2026, 8, 24, 13, 52), "UTC").unwrap(),
            ms(2026, 8, 31, 9, 0)
        );
    }

    #[test]
    fn next_cron_date_rejects_malformed() {
        let from = ms(2026, 8, 24, 10, 0);
        for cron in [
            "61 25 * * *",
            "not-a-cron",
            "0 0 9 * * *",
            "*/90 * * * *",
            "0 9 * * 8",
            "0 9 31 2 *",
        ] {
            assert!(
                next_cron_date(cron, from, "UTC").is_err(),
                "{cron} must be rejected"
            );
        }
        assert!(next_cron_date(ONCE_ROUTINE_CRON, from, "UTC").is_err());
    }

    #[test]
    fn across_and_strict_variants() {
        let from = ms(2026, 8, 24, 0, 0);
        assert_eq!(
            next_cron_date_across(&["0 9 * * *", "0 15 * * *"], from, "UTC"),
            Some(ms(2026, 8, 24, 9, 0))
        );
        assert_eq!(
            next_cron_date_across(&[ONCE_ROUTINE_CRON, "0 9 * * *", "not-a-cron"], from, "UTC"),
            Some(ms(2026, 8, 24, 9, 0))
        );
        assert_eq!(
            next_cron_date_across(&[ONCE_ROUTINE_CRON], from, "UTC"),
            None
        );
        assert_eq!(next_cron_date_across(&["not-a-cron"], from, "UTC"), None);
        assert_eq!(
            next_cron_date_across_strict(&["0 9 * * *", "0 15 * * *"], from, "UTC").unwrap(),
            Some(ms(2026, 8, 24, 9, 0))
        );
        assert!(next_cron_date_across_strict(&["0 9 * * *", "not-a-cron"], from, "UTC").is_err());
        assert_eq!(
            next_cron_date_across_strict(&[ONCE_ROUTINE_CRON], from, "UTC").unwrap(),
            None
        );
    }

    #[test]
    fn one_shot_helpers_and_resolve() {
        assert!(is_one_shot_routine_crons(&[ONCE_ROUTINE_CRON]));
        assert!(!is_one_shot_routine_crons(&["0 9 * * *"]));
        assert!(!is_one_shot_routine_crons(&[
            ONCE_ROUTINE_CRON,
            "0 9 * * *"
        ]));
        assert!(!is_one_shot_routine_crons(&[]));
        assert!(has_mixed_one_shot_schedule(&[
            ONCE_ROUTINE_CRON,
            "0 9 * * *"
        ]));
        assert!(has_mixed_one_shot_schedule(&[
            "0 9 * * *",
            ONCE_ROUTINE_CRON
        ]));
        assert!(!has_mixed_one_shot_schedule(&[ONCE_ROUTINE_CRON]));
        assert!(!has_mixed_one_shot_schedule(&["0 9 * * *", "0 15 * * *"]));
        let existing = ms(2030, 1, 1, 9, 0);
        assert_eq!(
            resolve_routine_next_run_at(ONCE_ROUTINE_CRON, 0, "UTC", Some(existing)).unwrap(),
            Some(existing)
        );
        assert_eq!(
            resolve_routine_next_run_at(ONCE_ROUTINE_CRON, 0, "UTC", None).unwrap(),
            None
        );
    }

    #[test]
    fn localized_clock_cases() {
        for time in ["invalid", "25:00", "9:60 PM", "0:30 AM", "13:00 PM", ""] {
            assert_eq!(localized_clock(time, "es"), time, "{time}");
        }
        assert_eq!(localized_clock("9:00 PM", "_"), "9:00 PM");
        assert_eq!(localized_clock("9:00 PM", "es"), "21:00");
        assert_eq!(localized_clock("12:00 AM", "es"), "0:00");
        assert_eq!(localized_clock("6:30 AM", "de"), "6:30");
        assert_eq!(localized_clock("9:00 PM", "en"), "9:00 PM");
    }

    /// America/New_York 2026 offsets without a tz database: EST (-5h) until
    /// 2026-03-08T07:00Z, EDT (-4h) until 2026-11-01T06:00Z, then EST.
    fn ny_offset(t: i64) -> i64 {
        let spring = ms(2026, 3, 8, 7, 0);
        let fall = ms(2026, 11, 1, 6, 0);
        if t < spring {
            -5 * 3_600_000
        } else if t < fall {
            -4 * 3_600_000
        } else {
            -5 * 3_600_000
        }
    }

    #[test]
    fn next_cron_date_skips_second_pass_of_repeated_hour() {
        let offset = ny_offset;
        // TS: every-minute from inside the repeated hour lands at 07:00Z.
        assert_eq!(
            next_cron_date_with_offset("* * * * *", ms(2026, 11, 1, 6, 0), &offset).unwrap(),
            ms(2026, 11, 1, 7, 0)
        );
        assert_eq!(
            next_cron_date_with_offset("* * * * *", ms(2026, 11, 1, 6, 30), &offset).unwrap(),
            ms(2026, 11, 1, 7, 0)
        );
        // 01:30 runs once (first pass 05:30Z), then next day 06:30Z.
        let first =
            next_cron_date_with_offset("30 1 * * *", ms(2026, 10, 31, 12, 0), &offset).unwrap();
        assert_eq!(first, ms(2026, 11, 1, 5, 30));
        assert_eq!(
            next_cron_date_with_offset("30 1 * * *", first, &offset).unwrap(),
            ms(2026, 11, 2, 6, 30)
        );
    }

    #[test]
    fn next_cron_date_runs_skipped_time_after_clocks_move() {
        let offset = ny_offset;
        // 02:30 does not exist on 2026-03-08 in New York; runs at 03:00 EDT = 07:00Z.
        let first =
            next_cron_date_with_offset("30 2 * * *", ms(2026, 3, 7, 12, 0), &offset).unwrap();
        assert_eq!(first, ms(2026, 3, 8, 7, 0));
        assert_eq!(
            next_cron_date_with_offset("30 2 * * *", first, &offset).unwrap(),
            ms(2026, 3, 9, 6, 30)
        );
        // Every 20 minutes in the skipped hour resolves to the gap end once.
        let mut at = ms(2026, 3, 8, 6, 30);
        let mut runs = Vec::new();
        for _ in 0..3 {
            at = next_cron_date_with_offset("*/20 * * * *", at, &offset).unwrap();
            runs.push(at);
        }
        assert_eq!(
            runs,
            [
                ms(2026, 3, 8, 6, 40),
                ms(2026, 3, 8, 7, 0),
                ms(2026, 3, 8, 7, 20)
            ]
        );
    }

    #[test]
    fn anchored_uneven_intervals_keep_fixed_gaps() {
        // Minutes: */45 from the anchor, not cron field resets.
        let mut anchor = ms(2026, 1, 1, 0, 0);
        for expected in [
            ms(2026, 1, 1, 0, 45),
            ms(2026, 1, 1, 1, 30),
            ms(2026, 1, 1, 2, 15),
        ] {
            anchor = next_routine_run_date("*/45 * * * *", anchor, anchor, "UTC").unwrap();
            assert_eq!(anchor, expected);
        }
        // Days: */30 and */31 anchored day counts (2026 is not a leap year).
        let mut anchor = ms(2026, 1, 1, 0, 0);
        for expected in [
            ms(2026, 1, 31, 0, 0),
            ms(2026, 3, 2, 0, 0),
            ms(2026, 4, 1, 0, 0),
            ms(2026, 5, 1, 0, 0),
        ] {
            anchor = next_routine_run_date("0 0 */30 * *", anchor, anchor, "UTC").unwrap();
            assert_eq!(anchor, expected);
        }
        let mut anchor = ms(2026, 1, 31, 0, 0);
        for expected in [ms(2026, 2, 2, 0, 0), ms(2026, 2, 4, 0, 0)] {
            anchor = next_routine_run_date("0 0 */2 * *", anchor, anchor, "UTC").unwrap();
            assert_eq!(anchor, expected);
        }
        // First run of a day interval is its existing cron match.
        assert_eq!(
            next_cron_date("0 0 */30 * *", ms(2026, 1, 1, 0, 0), "UTC").unwrap(),
            ms(2026, 1, 31, 0, 0)
        );
        // A step larger than its field is rejected, not anchored.
        let a = ms(2026, 1, 1, 0, 0);
        assert!(next_routine_run_date("*/90 * * * *", a, a, "UTC").is_err());
    }

    #[test]
    fn uneven_interval_classification() {
        assert!(uneven_interval("*/45 * * * *").is_some());
        assert!(
            uneven_interval("*/15 * * * *").is_none(),
            "60 % 15 == 0 is even"
        );
        assert!(uneven_interval("0 */15 * * *").is_some());
        assert!(
            uneven_interval("0 */6 * * *").is_none(),
            "24 % 6 == 0 is even"
        );
        assert!(uneven_interval("0 0 */2 * *").is_some());
        assert!(uneven_interval("0 0 */1 * *").is_none());
        assert!(uneven_interval("0 9 * * *").is_none());
        assert!(uneven_interval("not-a-cron").is_none());
    }

    #[test]
    fn routine_across_anchors_only_single_recurring_schedule() {
        let anchor = ms(2026, 1, 31, 0, 0);
        assert_eq!(
            next_routine_run_date_across(
                &[
                    ONCE_ROUTINE_CRON,
                    "invalid",
                    "*/0 * * * *",
                    "*/99 * * * *",
                    "0 0 */30 * *"
                ],
                anchor,
                anchor,
                "UTC"
            ),
            Some(ms(2026, 3, 2, 0, 0))
        );
        assert_eq!(
            next_routine_run_date_across(&[ONCE_ROUTINE_CRON, "invalid"], anchor, anchor, "UTC"),
            None
        );
        // Two recurring schedules keep plain cron matches (30-day fires Jan 31).
        let crons = &["0 0 */30 * *", "0 9 * * 1"];
        let mut anchor = ms(2026, 1, 26, 9, 0);
        for expected in [
            ms(2026, 1, 31, 0, 0),
            ms(2026, 2, 1, 0, 0),
            ms(2026, 2, 2, 9, 0),
        ] {
            let next = next_routine_run_date_across(crons, anchor, anchor, "UTC").unwrap();
            assert_eq!(next, expected);
            anchor = next;
        }
    }

    #[test]
    fn day_interval_catch_up_stays_in_phase() {
        // Anchored at 2026-03-05T05:00Z (midnight EST), catching up at
        // 2026-03-10T12:00Z lands on 2026-03-11T04:00Z (midnight EDT) via the
        // injected New York offsets — the TS America/New_York case.
        let offset = ny_offset;
        assert_eq!(
            next_routine_run_date_with_offset(
                "0 0 */2 * *",
                ms(2026, 3, 5, 5, 0),
                ms(2026, 3, 10, 12, 0),
                &offset
            )
            .unwrap(),
            ms(2026, 3, 11, 4, 0)
        );
    }
}
