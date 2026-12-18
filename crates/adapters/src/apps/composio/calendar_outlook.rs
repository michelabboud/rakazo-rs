//! Outlook (Microsoft Graph) over the proxy (O1-O4,
//! P1-P3): UTC-preference answers, Windows zone names
//! mapped to IANA, local-time creates that refuse a
//! repeated clock time before anything is sent.

use serde_json::{Value, json};

use jiff::{Timestamp, ZonedDateTime};

use crate::apps::provider::{AppError, ConnectedAccount};

use super::calendar::{
    AccountProxy, CalendarCallError, CalendarData, CalendarFailureStatus, CalendarInfo,
    CalendarOccurrence, CalendarOperation, CalendarResponse, CalendarSource, OccurrenceRecurrence,
    PAGE_SIZE, ProxyParam, ProxyRequest, failure, okay, optional_str, path_segment, query_params,
    required_str,
};
use super::windows_zones::iana_zone;

const GRAPH_URL: &str = "https://graph.microsoft.com/v1.0";

fn shape(message: &str) -> CalendarCallError {
    CalendarCallError::Fatal(AppError::Unavailable(message.to_string()))
}

struct GraphCalendar {
    id: String,
    name: String,
    can_edit: bool,
}

fn parse_graph_calendar(item: &Value) -> Result<GraphCalendar, CalendarCallError> {
    Ok(GraphCalendar {
        id: required_str(item, "id")?,
        name: required_str(item, "name")?,
        can_edit: item
            .get("canEdit")
            .and_then(Value::as_bool)
            .ok_or_else(|| shape("provider answer has no canEdit"))?,
    })
}

struct GraphTime {
    date_time: String,
    time_zone: String,
}

fn parse_graph_time(item: &Value, field: &str) -> Result<GraphTime, CalendarCallError> {
    let time = item
        .get(field)
        .filter(|value| value.is_object())
        .ok_or_else(|| shape("provider answer has no start"))?;
    Ok(GraphTime {
        date_time: required_str(time, "dateTime")?,
        time_zone: required_str(time, "timeZone")?,
    })
}

struct GraphPage {
    items: Vec<Value>,
    has_next: bool,
}

fn parse_graph_page(data: &Value) -> Result<GraphPage, CalendarCallError> {
    let items = data
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| shape("provider answer has no value"))?
        .clone();
    Ok(GraphPage {
        has_next: optional_str(data, "@odata.nextLink").is_some(),
        items,
    })
}

/// Format an instant in a zone as `YYYY-MM-DDTHH:MM:SS.mmm`
/// wall time (TS `graphLocal`).
fn graph_local(instant: &str, zone_name: &str) -> Result<String, CalendarCallError> {
    let timestamp: Timestamp = instant
        .parse()
        .map_err(|_| shape("provider answer has a bad instant"))?;
    let zoned = timestamp
        .in_tz(zone_name)
        .map_err(|_| shape("provider answer has an unknown zone"))?;
    Ok(format_wall(zoned))
}

fn format_wall(zoned: ZonedDateTime) -> String {
    let dt = zoned.datetime();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.subsec_nanosecond() / 1_000_000,
    )
}

fn format_instant_ms(timestamp: Timestamp) -> String {
    format!("{}Z", format_wall(timestamp.to_zoned_datetime(jiff::tz::TimeZone::UTC)))
}

/// The UTC instant text of a Graph time value (O2): the
/// answer must honor the UTC preference, else an error.
fn graph_utc(value: &GraphTime) -> Result<String, CalendarCallError> {
    if value.time_zone != "UTC" {
        return Err(CalendarCallError::Fatal(AppError::Unavailable(
            "Calendar response did not honor the UTC preference".to_string(),
        )));
    }
    let civil: jiff::civil::DateTime = value
        .date_time
        .parse()
        .map_err(|_| shape("provider answer has a bad instant"))?;
    let zoned = civil
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .map_err(|_| shape("provider answer has a bad instant"))?;
    Ok(format_instant_ms(zoned.timestamp()))
}

/// The local date of an instant in a zone; an unknown zone
/// keeps the instant text itself (O2).
fn graph_date(instant: &str, zone_name: &str) -> String {
    match graph_local(instant, zone_name) {
        Ok(wall) => wall[..10].to_string(),
        Err(_) => instant.to_string(),
    }
}

/// Whether the wall time occurs twice in the zone (the
/// autumn repeated hour). Mirrors TS `ambiguousGraphTime`.
fn ambiguous_graph_time(instant_text: &str, zone_name: &str, local: &str) -> bool {
    let Ok(timestamp) = instant_text.parse::<Timestamp>() else {
        return false;
    };
    let offset_at = |ms: i64| -> Option<i64> {
        let ts = Timestamp::from_millisecond(ms).ok()?;
        let wall = format_wall(ts.in_tz(zone_name).ok()?);
        let wall_ts: Timestamp = format!("{wall}Z").parse().ok()?;
        Some(wall_ts.as_millisecond() - ms)
    };
    let time = timestamp.as_millisecond();
    let Some(offset) = offset_at(time) else {
        return false;
    };
    const DAY: i64 = 86_400_000;
    for other in [time - DAY, time + DAY] {
        let Some(alternate) = offset_at(other) else {
            continue;
        };
        if alternate == offset {
            continue;
        }
        let Ok(shifted) = Timestamp::from_millisecond(time + offset - alternate) else {
            continue;
        };
        let Ok(shifted_zoned) = shifted.in_tz(zone_name) else {
            continue;
        };
        if format_wall(shifted_zoned) == local {
            return true;
        }
    }
    false
}

fn graph_recurrence(
    event: &super::calendar::EventDraft,
    first_day: &str,
) -> Result<Option<Value>, CalendarCallError> {
    let Some(recurrence) = &event.recurrence else {
        return Ok(None);
    };
    let date: jiff::civil::Date = first_day
        .parse()
        .map_err(|_| shape("event start has no day"))?;
    let weekday = match date.weekday() {
        jiff::civil::Weekday::Monday => "monday",
        jiff::civil::Weekday::Tuesday => "tuesday",
        jiff::civil::Weekday::Wednesday => "wednesday",
        jiff::civil::Weekday::Thursday => "thursday",
        jiff::civil::Weekday::Friday => "friday",
        jiff::civil::Weekday::Saturday => "saturday",
        jiff::civil::Weekday::Sunday => "sunday",
    };
    let weekly = recurrence.frequency == "weekly";
    let mut pattern = json!({
        "type": recurrence.frequency,
        "interval": recurrence.interval,
    });
    if weekly {
        pattern["daysOfWeek"] = json!([weekday]);
        pattern["firstDayOfWeek"] = json!(weekday);
    }
    let mut range = json!({
        "type": if recurrence.count.is_some() { "numbered" } else { "noEnd" },
        "startDate": first_day,
        "recurrenceTimeZone": event.timing.time_zone,
    });
    if let Some(count) = recurrence.count {
        range["numberOfOccurrences"] = json!(count);
    }
    Ok(Some(json!({ "pattern": pattern, "range": range })))
}

pub(crate) async fn outlook(
    proxy: &AccountProxy<'_>,
    connection: &ConnectedAccount,
    operation: &CalendarOperation,
    write_key: &str,
) -> Result<CalendarResponse, CalendarCallError> {
    let endpoint = format!("{GRAPH_URL}/me/calendars");
    if let CalendarOperation::ListCalendars { .. } = operation {
        let answer = proxy
            .call(ProxyRequest {
                method: "GET",
                endpoint: endpoint.clone(),
                parameters: query_params(&[("$top", "200")]),
                body: None,
            })
            .await?;
        if !okay(&answer) {
            return Ok(failure(&answer, false));
        }
        let page = parse_graph_page(&answer.data)?;
        let mut calendars = Vec::with_capacity(page.items.len());
        for item in &page.items {
            let parsed = parse_graph_calendar(item)?;
            calendars.push(CalendarInfo {
                source: CalendarSource::Connected,
                account_id: connection.connection_id.clone(),
                calendar_id: parsed.id.clone(),
                name: parsed.name.clone(),
                account_name: connection.display_name.clone(),
                writable: parsed.can_edit,
                time_zone: None,
            });
        }
        return Ok(CalendarResponse::Ok(CalendarData::Calendars {
            truncated: page.has_next,
            calendars,
        }));
    }

    let calendar = operation.target_calendar().expect("calendar input");
    let Some(calendar_id) = path_segment(&calendar.calendar_id) else {
        return Ok(CalendarResponse::unavailable());
    };
    let target = format!("{endpoint}/{calendar_id}");

    if let CalendarOperation::ListCalendarEvents { input } = operation {
        let mut parameters = query_params(&[
            ("startDateTime", &input.window.from),
            ("endDateTime", &input.window.to),
            ("$orderby", "start/dateTime"),
            ("$top", &PAGE_SIZE.to_string()),
        ]);
        parameters.push(ProxyParam {
            in_kind: "header",
            name: "Prefer".to_string(),
            value: "outlook.timezone=\"UTC\"".to_string(),
        });
        let answer = proxy
            .call(ProxyRequest {
                method: "GET",
                endpoint: format!("{target}/calendarView"),
                parameters,
                body: None,
            })
            .await?;
        if !okay(&answer) {
            return Ok(failure(&answer, false));
        }
        let page = parse_graph_page(&answer.data)?;
        let mut events = Vec::new();
        for item in &page.items {
            if item
                .get("isCancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let start_time = parse_graph_time(item, "start")?;
            let end_time = parse_graph_time(item, "end")?;
            let all_day = item
                .get("isAllDay")
                .and_then(Value::as_bool)
                .ok_or_else(|| shape("provider answer has no isAllDay"))?;
            let start = graph_utc(&start_time)?;
            let end = graph_utc(&end_time)?;
            let start_zone = iana_zone(
                optional_str(item, "originalStartTimeZone")
                    .unwrap_or(&start_time.time_zone),
            )
            .to_string();
            let end_zone = iana_zone(
                optional_str(item, "originalEndTimeZone").unwrap_or(&end_time.time_zone),
            )
            .to_string();
            let recurrence = optional_str(item, "seriesMasterId").map(|series_id| {
                OccurrenceRecurrence {
                    series_id: series_id.to_string(),
                    original_start: optional_str(item, "originalStart").map(str::to_string),
                    exception: Some(optional_str(item, "type") == Some("exception")),
                }
            });
            events.push(CalendarOccurrence {
                id: required_str(item, "id")?,
                calendar: calendar.clone(),
                title: optional_str(item, "subject").unwrap_or_default().to_string(),
                start: if all_day {
                    graph_date(&start, &start_zone)
                } else {
                    start.clone()
                },
                end: if all_day {
                    graph_date(&end, &end_zone)
                } else {
                    end.clone()
                },
                all_day,
                time_zone: Some(start_zone),
                end_time_zone: Some(end_zone),
                recurrence,
            });
        }
        return Ok(CalendarResponse::Ok(CalendarData::Events {
            truncated: page.has_next,
            events,
        }));
    }

    let CalendarOperation::CreateCalendarEvent { input } = operation else {
        return Ok(CalendarResponse::unavailable());
    };
    let details = proxy
        .call(ProxyRequest {
            method: "GET",
            endpoint: target.clone(),
            parameters: vec![],
            body: None,
        })
        .await?;
    if !okay(&details) {
        return Ok(failure(&details, false));
    }
    let resolved = parse_graph_calendar(&details.data)?;
    if resolved.id != calendar.calendar_id {
        return Ok(CalendarResponse::denied());
    }
    if !resolved.can_edit {
        return Ok(CalendarResponse::read_only());
    }
    let event = &input.event;
    let timing = &event.timing;
    let local = |value: &str| -> Result<String, CalendarCallError> {
        if timing.all_day {
            Ok(format!("{value}T00:00:00"))
        } else {
            graph_local(value, &timing.time_zone)
        }
    };
    let wall_start = local(&timing.start)?;
    let wall_end = local(&timing.end)?;
    // Graph accepts a local datetime and a timezone. A
    // repeated clock time cannot carry the offset choice,
    // so refuse it before posting (O3).
    if !timing.all_day
        && (ambiguous_graph_time(&timing.start, &timing.time_zone, &wall_start)
            || ambiguous_graph_time(&timing.end, &timing.time_zone, &wall_end))
    {
        return Ok(CalendarResponse::Failure(super::calendar::CalendarFailure {
            status: CalendarFailureStatus::Unsupported,
            detail: None,
        }));
    }
    let mut body = json!({
        "subject": event.title,
        "isAllDay": timing.all_day,
        "start": { "dateTime": wall_start, "timeZone": timing.time_zone },
        "end": { "dateTime": wall_end, "timeZone": timing.time_zone },
        "transactionId": write_key,
    });
    if let Some(notes) = &event.notes {
        body["body"] = json!({ "contentType": "text", "content": notes });
    }
    if let Some(location) = &event.location {
        body["location"] = json!({ "displayName": location });
    }
    if let Some(recurrence) = graph_recurrence(event, &wall_start[..10])? {
        body["recurrence"] = recurrence;
    }
    let response = proxy
        .call(ProxyRequest {
            method: "POST",
            endpoint: format!("{target}/events"),
            body: Some(body),
            parameters: vec![],
        })
        .await?;
    if !okay(&response) {
        return Ok(failure(&response, true));
    }
    match response.data.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => Ok(CalendarResponse::Ok(CalendarData::Created {
            id: id.to_string(),
            calendar: calendar.clone(),
        })),
        _ => Ok(CalendarResponse::uncertain()),
    }
}

