//! Google Calendar over the proxy (G1-G3, P1-P3).

use serde_json::{Value, json};

use crate::apps::provider::{AppError, ConnectedAccount};

use super::calendar::{
    AccountProxy, CalendarCallError, CalendarData, CalendarInfo, CalendarOccurrence,
    CalendarOperation, CalendarResponse, CalendarSource, OccurrenceRecurrence, PAGE_SIZE,
    ProxyAnswer, ProxyRequest, failure, okay, optional_str, path_segment, query_params,
    required_str,
};

const GOOGLE_URL: &str = "https://www.googleapis.com/calendar/v3";

fn google_writable(role: &str) -> bool {
    role == "owner" || role == "writer"
}

struct GoogleCalendar {
    id: String,
    name: String,
    access_role: String,
    time_zone: Option<String>,
}

fn parse_google_calendar(item: &Value) -> Result<GoogleCalendar, CalendarCallError> {
    Ok(GoogleCalendar {
        id: required_str(item, "id")?,
        name: optional_str(item, "summaryOverride")
            .or_else(|| optional_str(item, "summary"))
            .unwrap_or_default()
            .to_string(),
        access_role: required_str(item, "accessRole")?,
        time_zone: optional_str(item, "timeZone").map(str::to_string),
    })
}

struct GoogleTime {
    date: Option<String>,
    date_time: Option<String>,
    time_zone: Option<String>,
}

fn parse_google_time(item: &Value, field: &str) -> Result<GoogleTime, CalendarCallError> {
    let time = item.get(field).ok_or_else(|| {
        CalendarCallError::Fatal(AppError::Unavailable(format!(
            "provider answer has no {field}"
        )))
    })?;
    if !time.is_object() {
        return Err(CalendarCallError::Fatal(
            AppError::Unavailable(format!(
                "provider answer has no {field}"
            )),
        ));
    }
    Ok(GoogleTime {
        date: optional_str(time, "date").map(str::to_string),
        date_time: optional_str(time, "dateTime").map(str::to_string),
        time_zone: optional_str(time, "timeZone").map(str::to_string),
    })
}

fn shape(message: &str) -> CalendarCallError {
    CalendarCallError::Fatal(AppError::Unavailable(
        message.to_string(),
    ))
}

struct GooglePage {
    items: Vec<Value>,
    next_page_token: Option<String>,
    time_zone: Option<String>,
}

fn parse_google_page(data: &Value) -> Result<GooglePage, CalendarCallError> {
    if !data.is_object() {
        return Err(shape("provider answer has no items"));
    }
    let items = match data.get("items") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(shape("provider answer has no items")),
    };
    Ok(GooglePage {
        items,
        next_page_token: data
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_string),
        time_zone: data
            .get("timeZone")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn truncated(token: &Option<String>) -> bool {
    token.as_ref().is_some_and(|text| !text.is_empty())
}

pub(crate) async fn google(
    proxy: &AccountProxy<'_>,
    connection: &ConnectedAccount,
    operation: &CalendarOperation,
    event_id: &str,
) -> Result<CalendarResponse, CalendarCallError> {
    if let CalendarOperation::ListCalendars { .. } = operation {
        let answer = proxy
            .call(ProxyRequest {
                method: "GET",
                endpoint: format!("{GOOGLE_URL}/users/me/calendarList"),
                parameters: query_params(&[("maxResults", "200")]),
                body: None,
            })
            .await?;
        if !okay(&answer) {
            return Ok(failure(&answer, false));
        }
        let page = parse_google_page(&answer.data)?;
        let mut calendars = Vec::with_capacity(page.items.len());
        for item in &page.items {
            let parsed = parse_google_calendar(item)?;
            calendars.push(CalendarInfo {
                source: CalendarSource::Connected,
                account_id: connection.connection_id.clone(),
                calendar_id: parsed.id.clone(),
                name: parsed.name.clone(),
                account_name: connection.display_name.clone(),
                writable: google_writable(&parsed.access_role),
                time_zone: parsed.time_zone.clone(),
            });
        }
        return Ok(CalendarResponse::Ok(CalendarData::Calendars {
            truncated: truncated(&page.next_page_token),
            calendars,
        }));
    }

    let calendar = operation.target_calendar().expect("calendar input");
    let Some(calendar_id) = path_segment(&calendar.calendar_id) else {
        return Ok(CalendarResponse::unavailable());
    };
    if calendar_id.eq_ignore_ascii_case("primary") {
        return Ok(CalendarResponse::unavailable());
    }
    let endpoint = format!("{GOOGLE_URL}/calendars/{calendar_id}/events");

    if let CalendarOperation::ListCalendarEvents { input } = operation {
        let answer = proxy
            .call(ProxyRequest {
                method: "GET",
                endpoint: endpoint.clone(),
                parameters: query_params(&[
                    ("timeMin", &input.window.from),
                    ("timeMax", &input.window.to),
                    ("singleEvents", "true"),
                    ("showDeleted", "false"),
                    ("orderBy", "startTime"),
                    ("maxResults", &PAGE_SIZE.to_string()),
                ]),
                body: None,
            })
            .await?;
        if !okay(&answer) {
            return Ok(failure(&answer, false));
        }
        let page = parse_google_page(&answer.data)?;
        let mut events = Vec::with_capacity(page.items.len());
        for item in &page.items {
            let start = parse_google_time(item, "start")?;
            let end = parse_google_time(item, "end")?;
            let all_day = start.date.is_some();
            let start_text = start
                .date
                .clone()
                .or_else(|| start.date_time.clone())
                .ok_or_else(|| shape("provider answer has no start.date"))?;
            let end_text = end
                .date
                .clone()
                .or_else(|| end.date_time.clone())
                .ok_or_else(|| shape("provider answer has no end.date"))?;
            let recurrence = optional_str(item, "recurringEventId").map(|series_id| {
                let original = item.get("originalStartTime");
                let original_start = original
                    .and_then(|time| time.get("date"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        original
                            .and_then(|time| time.get("dateTime"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                OccurrenceRecurrence {
                    series_id: series_id.to_string(),
                    original_start,
                    exception: None,
                }
            });
            events.push(CalendarOccurrence {
                id: required_str(item, "id")?,
                calendar: calendar.clone(),
                title: optional_str(item, "summary").unwrap_or_default().to_string(),
                start: start_text,
                end: end_text,
                all_day,
                time_zone: start
                    .time_zone
                    .clone()
                    .or_else(|| all_day.then(|| page.time_zone.clone()).flatten()),
                end_time_zone: end
                    .time_zone
                    .clone()
                    .or_else(|| end.date.is_some().then(|| page.time_zone.clone()).flatten()),
                recurrence,
            });
        }
        return Ok(CalendarResponse::Ok(CalendarData::Events {
            truncated: truncated(&page.next_page_token),
            events,
        }));
    }

    let CalendarOperation::CreateCalendarEvent { input } = operation else {
        return Ok(CalendarResponse::unavailable());
    };
    let target_answer = proxy
        .call(ProxyRequest {
            method: "GET",
            endpoint: format!("{GOOGLE_URL}/users/me/calendarList/{calendar_id}"),
            parameters: vec![],
            body: None,
        })
        .await?;
    if !okay(&target_answer) {
        return Ok(failure(&target_answer, false));
    }
    let resolved = parse_google_calendar(&target_answer.data)?;
    if resolved.id != calendar.calendar_id {
        return Ok(CalendarResponse::denied());
    }
    if !google_writable(&resolved.access_role) {
        return Ok(CalendarResponse::read_only());
    }
    let event = &input.event;
    let timing = &event.timing;
    let time = |value: &str| -> Value {
        if timing.all_day {
            json!({ "date": value, "timeZone": timing.time_zone })
        } else {
            json!({ "dateTime": value, "timeZone": timing.time_zone })
        }
    };
    let mut body = json!({
        "id": event_id,
        "summary": event.title,
        "start": time(&timing.start),
        "end": time(&timing.end),
        "extendedProperties": { "private": { "rakazoRequest": event_id } },
    });
    if let Some(notes) = &event.notes {
        body["description"] = Value::String(notes.clone());
    }
    if let Some(location) = &event.location {
        body["location"] = Value::String(location.clone());
    }
    if let Some(recurrence) = &event.recurrence {
        let mut rule = format!(
            "RRULE:FREQ={};INTERVAL={}",
            recurrence.frequency.to_uppercase(),
            recurrence.interval
        );
        if let Some(count) = recurrence.count {
            rule.push_str(&format!(";COUNT={count}"));
        }
        body["recurrence"] = json!([rule]);
    }
    let response = proxy
        .call(ProxyRequest {
            method: "POST",
            endpoint: endpoint.clone(),
            parameters: vec![],
            body: Some(body),
        })
        .await?;
    let saved: ProxyAnswer = if response.status == 409 {
        match proxy
            .call(ProxyRequest {
                method: "GET",
                endpoint: format!("{endpoint}/{event_id}"),
                parameters: vec![],
                body: None,
            })
            .await
        {
            Ok(answer) => answer,
            Err(error) => return Err(error),
        }
    } else {
        response
    };
    if !okay(&saved) {
        return Ok(if saved.status == 409 {
            CalendarResponse::uncertain()
        } else {
            failure(&saved, true)
        });
    }
    let saved_id = saved.data.get("id").and_then(Value::as_str);
    let saved_key = saved
        .data
        .pointer("/extendedProperties/private/rakazoRequest")
        .and_then(Value::as_str);
    if saved_id != Some(event_id) || saved_key != Some(event_id) {
        return Ok(CalendarResponse::uncertain());
    }
    Ok(CalendarResponse::Ok(CalendarData::Created {
        id: event_id.to_string(),
        calendar: calendar.clone(),
    }))
}
