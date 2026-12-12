//! Wave 9 batch 2 — missing `meetings.*` (6), `meetingCalendar.*` (8) and
//! `calendar.createEntry|updateEntry|deleteEntry` procedures (3) from the
//! wave-7 gaps table. Rows flipped to Implemented in batch 1 are untouched;
//! `calendar.range` and the deprecated `meetings.ask` are not in this batch.
//! TS sources: apps/api/src/meetings/meeting-routes.ts,
//! apps/api/src/meetings/calendar/calendar-routes.ts and
//! apps/api/src/routes/calendar.ts against
//! packages/contracts/src/meetings/{meetings,calendar}.ts and
//! packages/contracts/src/artifacts/{artifacts-rpc,calendar}.ts; behavior
//! follows adapters meeting-service.ts, calendar-service.ts (+
//! calendar-authorization.ts, calendar-rules.ts) and db artifacts/calendar.ts.
//!
//! Store: module-scoped in-memory [`Meetings2Store`] seeded with meeting
//! sessions (one ready+shared with attendees, one ready private, one joined,
//! one failed, one scheduled reservation hidden from `meetings.list`), a
//! connected stub calendar with seeded events/rules/bookings, and one
//! calendar entry. TODO(wave-8+): swap for Postgres stores + actor/bot
//! resolution; the webhook mounts stay integrator work.
//!
//! Providers sit behind traits ([`MeetingProvider`],
//! [`MeetingCalendarProvider`]) with deterministic offline stubs mirroring
//! the TS emulator: calendar `authorizationUrl` carries the stub code
//! `offline-calendar-code`, `connect` accepts only it, and selecting an
//! occurrence synchronously reconciles bookings/reservations (TS instead
//! runs an async sync job; `disconnect` here removes the connection at
//! once instead of exposing the intermediate `disconnecting` state).
//!
//! Wiring: [`router`] registers one static `/rpc/<domain>/<procedure>`
//! route per procedure; static segments shadow the generic route in rpc.rs.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    artifacts::{
        CalendarEntry, CalendarEntrySource, CalendarEntryStatus, CreateCalendarEntryInput,
        DeleteCalendarEntryInput, OkOutput, UpdateCalendarEntryInput,
    },
    ids::{Id, IsoDate},
    meetings::{
        DESKTOP_MEETING_CALENDAR_LAUNCH_PATH, JoinMeetingInput, MeetingAttendance, MeetingAttendee,
        MeetingAttendeeInterval, MeetingBotInput, MeetingCalendarBeginInput,
        MeetingCalendarClientKind, MeetingCalendarCompleteInput, MeetingCalendarEventInput,
        MeetingCalendarOccurrence, MeetingCalendarScope, MeetingCalendarSelectInput,
        MeetingCalendarSelection, MeetingCalendarStatusOutput, MeetingCalendarUpcoming,
        MeetingPlatform, MeetingSessionInput, MeetingStatus, MeetingSummary,
        MeetingTranscriptOutput, MeetingTurn, MeetingsListOutput, has_left_meeting,
    },
};
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

/// Fixed offline clock (2026-01-01T00:00:00Z) so seeded calendar windows and
/// daily-limit counts are deterministic. TS uses the wall clock + a provider.
const SEED_NOW_MS: i64 = 1_767_225_600_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// TS `MEETING_DAILY_LIMIT` (meeting-service.ts).
const MEETING_DAILY_LIMIT: usize = 20;
/// TS `CALENDAR_LOOKAHEAD_MS`: upcoming lists 14 days ahead.
const CALENDAR_LOOKAHEAD_MS: i64 = 14 * DAY_MS;
/// TS calendar-authorization `OAUTH_SESSION_MS` (10 min; stub never expires
/// within a test run because the clock is fixed, kept for parity).
const OAUTH_SESSION_MS: i64 = 10 * 60_000;
/// Stub web origin (mirrors the TS calendar-service test fixture).
const WEB_ORIGIN: &str = "https://rakazo.example.test";
const CALENDAR_COLLECTION_ID: &str = "collection_calendar_stub";
const BOT_CHIEF: &str = "bot_fixture_chief";
const BOT_HELPER: &str = "bot_fixture_helper";

fn sid(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("contracts value serializes")
}

fn err(code: &'static str, kind: ClientErrorKind, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        status: client_error_status(kind),
    }
}

fn bad_request(message: impl Into<String>) -> RpcError {
    err("BAD_REQUEST", ClientErrorKind::BadRequest, message)
}

fn not_found(message: impl Into<String>) -> RpcError {
    err("NOT_FOUND", ClientErrorKind::NotFound, message)
}

fn conflict(message: impl Into<String>) -> RpcError {
    err("CONFLICT", ClientErrorKind::Conflict, message)
}

fn forbidden(message: impl Into<String>) -> RpcError {
    err("FORBIDDEN", ClientErrorKind::Forbidden, message)
}

/// Zod length bounds the contracts crate does not enforce on plain strings
/// (`botId`/`id`: min 1 max 128, `eventId`: max 256, `url`: max 2048, ...).
fn check_len(value: &str, field: &str, max: usize) -> Result<(), RpcError> {
    if value.is_empty() || value.chars().count() > max {
        return Err(bad_request(format!(
            "{field} must be between 1 and {max} characters"
        )));
    }
    Ok(())
}

fn check_bot_id(bot_id: &str) -> Result<(), RpcError> {
    check_len(bot_id, "botId", 128)
}

fn meeting_utc_day_start(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS) * DAY_MS
}

// ---------------------------------------------------------------------------
// Meeting link parsing (TS adapters/meetings/meeting-link.ts + the three
// provider recognizers under providers/meeting-link/)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedMeeting {
    pub platform: MeetingPlatform,
    /// Normalized join URL, as the TS recognizers rebuild it.
    pub url: String,
    /// Dedupe key (zoom digits / meet path / teams code or thread key).
    pub key: String,
}

fn invalid_meeting_link() -> RpcError {
    bad_request("Enter a valid Zoom, Google Meet, or Microsoft Teams link.")
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// TS `parseMeetingUrl`: https only, no credentials/port, then the Google
/// Meet / Zoom / Teams recognizers. Hand-parsed (no regex dependency).
pub fn parse_meeting_url(input: &str) -> Result<ParsedMeeting, RpcError> {
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(invalid_meeting_link)?;
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return Err(invalid_meeting_link());
    }
    let host = authority.to_ascii_lowercase();
    let (path, query) = match tail.find('?') {
        Some(idx) => (&tail[..idx], &tail[idx + 1..]),
        None => (tail, ""),
    };
    let path = path.strip_suffix('/').unwrap_or(path);

    // googleMeetLink: meet.google.com/<abc-defg-hij>
    if host == "meet.google.com" {
        let segment = path.strip_prefix('/').unwrap_or(path);
        let parts: Vec<&str> = segment.split('-').collect();
        let lengths = [3usize, 4, 3];
        if parts.len() == 3
            && parts.iter().zip(lengths).all(|(part, len)| {
                part.len() == len && part.bytes().all(|b| b.is_ascii_alphabetic())
            })
        {
            let key = format!("/{segment}").to_ascii_lowercase();
            return Ok(ParsedMeeting {
                platform: MeetingPlatform::GoogleMeet,
                url: format!("https://meet.google.com{key}"),
                key,
            });
        }
        return Err(invalid_meeting_link());
    }

    // zoomMeetingLink: <host>.zoom.us/j/<9-11 digits> (or /wc/join/<digits>)
    if host == "zoom.us" || host.ends_with(".zoom.us") {
        let segments: Vec<&str> = path.split('/').collect();
        let digits = match segments.as_slice() {
            ["", "j", digits] | ["", "wc", "join", digits] => Some(*digits),
            _ => None,
        };
        if let Some(digits) = digits
            && (9..=11).contains(&digits.len())
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let mut url = format!("https://{host}/j/{digits}");
            if let Some(pwd) = query_param(query, "pwd") {
                url.push_str(&format!("?pwd={pwd}"));
            }
            return Ok(ParsedMeeting {
                platform: MeetingPlatform::Zoom,
                url,
                key: digits.to_owned(),
            });
        }
        return Err(invalid_meeting_link());
    }

    // microsoftTeamsLink: /meet/<9-20 digits> or /l/meetup-join/19:meeting_<thread>@thread.<v2|skype>/<n>
    if host == "teams.microsoft.com" || host == "teams.cloud.microsoft" {
        let normalized_tail = path.to_owned();
        let mut extra = String::new();
        for name in ["p", "context"] {
            if let Some(value) = query_param(query, name) {
                extra.push_str(&format!(
                    "{}{name}={value}",
                    if extra.is_empty() { "?" } else { "&" }
                ));
            }
        }
        let code_form = path
            .strip_prefix("/meet/")
            .filter(|d| (9..=20).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()));
        if let Some(code) = code_form {
            return Ok(ParsedMeeting {
                platform: MeetingPlatform::MicrosoftTeams,
                url: format!("https://{host}{normalized_tail}{extra}"),
                key: code.to_owned(),
            });
        }
        let lower = path.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("/l/meetup-join/19") {
            let after_sep = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix("%3a"))
                .and_then(|r| r.strip_prefix("meeting_"));
            if let Some(after) = after_sep {
                // Split "<thread>@thread.<v2|skype>/<digits>" (`@` may be %40).
                let (thread_enc, suffix) = match after.find('@') {
                    Some(idx) => (&after[..idx], &after[idx + 1..]),
                    None => match after.find("%40") {
                        Some(idx) => (&after[..idx], &after[idx + 3..]),
                        None => ("", ""),
                    },
                };
                let valid_suffix = ["thread.v2/", "thread.skype/"].iter().any(|prefix| {
                    suffix
                        .strip_prefix(prefix)
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                });
                if !thread_enc.is_empty()
                    && thread_enc.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'=' | b'-' | b'%')
                    })
                    && valid_suffix
                {
                    let version = if suffix.contains("thread.v2") {
                        "v2"
                    } else {
                        "skype"
                    };
                    let thread = percent_decode(thread_enc);
                    let key = format!("19:meeting_{thread}@thread.{version}");
                    // TS keeps the input pathname and re-adds p/context.
                    return Ok(ParsedMeeting {
                        platform: MeetingPlatform::MicrosoftTeams,
                        url: format!("https://{host}{path}{extra}"),
                        key,
                    });
                }
            }
        }
        return Err(invalid_meeting_link());
    }

    Err(invalid_meeting_link())
}

// ---------------------------------------------------------------------------
// Provider traits + offline stubs (TS `MeetingProvider` /
// `MeetingCalendarProvider` adapters; emulator behavior in
// providers/meeting/emulator + recall/calendar-emulator.ts)
// ---------------------------------------------------------------------------

/// A meeting bot provider (join/leave), stubbed offline.
pub trait MeetingProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn platforms(&self) -> &[MeetingPlatform];
    fn enabled(&self) -> bool;
    /// Returns the observed status after dispatch (stub: `Joined`).
    fn join(&self, meeting: &ParsedMeeting) -> Result<MeetingStatus, String>;
    fn leave(&self, meeting: &ParsedMeeting) -> Result<(), String>;
}

pub struct StubMeetingProvider;

impl MeetingProvider for StubMeetingProvider {
    fn provider_id(&self) -> &str {
        "stub-meetings"
    }
    fn platforms(&self) -> &[MeetingPlatform] {
        &[
            MeetingPlatform::Zoom,
            MeetingPlatform::GoogleMeet,
            MeetingPlatform::MicrosoftTeams,
        ]
    }
    fn enabled(&self) -> bool {
        true
    }
    fn join(&self, _meeting: &ParsedMeeting) -> Result<MeetingStatus, String> {
        Ok(MeetingStatus::Joined)
    }
    fn leave(&self, _meeting: &ParsedMeeting) -> Result<(), String> {
        Ok(())
    }
}

/// One provider calendar event (TS `MeetingCalendarEvent` subset).
#[derive(Clone, Debug, PartialEq)]
pub struct CalendarSourceEvent {
    pub id: String,
    pub series_id: Option<String>,
    pub title: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub meeting_url: String,
    pub cancelled: bool,
    pub declined: bool,
}

/// A meeting-calendar provider (OAuth connect + event listing), stubbed.
pub trait MeetingCalendarProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn calendar_label(&self) -> &str;
    fn available(&self) -> bool;
    fn authorization_url(&self, state: &str, redirect_uri: &str) -> String;
    /// Exchange the stub code; returns the provider calendar id.
    fn connect(&self, code: &str) -> Result<String, String>;
    fn list_events(&self) -> Vec<CalendarSourceEvent>;
}

/// Emulator parity: the authorization URL is the redirect URI plus
/// `state` and the fixed code `offline-calendar-code`; only that code
/// connects.
pub const STUB_OAUTH_CODE: &str = "offline-calendar-code";

pub struct StubMeetingCalendarProvider {
    events: Vec<CalendarSourceEvent>,
}

impl MeetingCalendarProvider for StubMeetingCalendarProvider {
    fn provider_id(&self) -> &str {
        "stub-calendar"
    }
    fn calendar_label(&self) -> &str {
        "Google Calendar"
    }
    fn available(&self) -> bool {
        true
    }
    fn authorization_url(&self, state: &str, redirect_uri: &str) -> String {
        let sep = if redirect_uri.contains('?') { '&' } else { '?' };
        format!("{redirect_uri}{sep}state={state}&code={STUB_OAUTH_CODE}")
    }
    fn connect(&self, code: &str) -> Result<String, String> {
        if code == STUB_OAUTH_CODE {
            Ok("calendar_stub_1".to_owned())
        } else {
            Err("Calendar sign-in was rejected.".to_owned())
        }
    }
    fn list_events(&self) -> Vec<CalendarSourceEvent> {
        self.events.clone()
    }
}

fn seed_calendar_events() -> Vec<CalendarSourceEvent> {
    let now = SEED_NOW_MS;
    let ev = |id: &str,
              series_id: Option<&str>,
              title: &str,
              starts_at: i64,
              ends_at: i64,
              meeting_url: &str| CalendarSourceEvent {
        id: id.to_owned(),
        series_id: series_id.map(str::to_owned),
        title: title.to_owned(),
        starts_at,
        ends_at,
        meeting_url: meeting_url.to_owned(),
        cancelled: false,
        declined: false,
    };
    vec![
        ev(
            "evt_review_1",
            Some("series_review"),
            "Weekly review",
            now + DAY_MS,
            now + DAY_MS + 3_600_000,
            "https://zoom.us/j/987654321?pwd=stubpwd",
        ),
        ev(
            "evt_design_1",
            None,
            "Design sync",
            now + 2 * DAY_MS,
            now + 2 * DAY_MS + 1_800_000,
            "https://meet.google.com/abc-defg-hij",
        ),
        ev(
            "evt_planning_1",
            Some("series_planning"),
            "Planning",
            now + 3 * DAY_MS,
            now + 3 * DAY_MS + 3_600_000,
            "https://teams.microsoft.com/meet/123456789012",
        ),
        ev(
            "evt_focus_1",
            None,
            "Focus call",
            now + 4 * DAY_MS,
            now + 4 * DAY_MS + 1_800_000,
            "https://zoom.us/j/123456789",
        ),
        ev(
            "evt_review_2",
            Some("series_review"),
            "Weekly review",
            now + 8 * DAY_MS,
            now + 8 * DAY_MS + 3_600_000,
            "https://zoom.us/j/987654321?pwd=stubpwd",
        ),
        // Ineligible: past, beyond the 14-day window, unparsable link, cancelled.
        ev(
            "evt_old_1",
            None,
            "Past call",
            now - 3_600_000,
            now,
            "https://zoom.us/j/123456789",
        ),
        ev(
            "evt_far_1",
            None,
            "Far call",
            now + 20 * DAY_MS,
            now + 20 * DAY_MS + 3_600_000,
            "https://zoom.us/j/123456789",
        ),
        ev(
            "evt_badlink_1",
            None,
            "No meeting link",
            now + DAY_MS,
            now + DAY_MS + 3_600_000,
            "https://example.com/nope",
        ),
        CalendarSourceEvent {
            cancelled: true,
            ..ev(
                "evt_cancelled_1",
                None,
                "Cancelled call",
                now + DAY_MS,
                now + DAY_MS + 3_600_000,
                "https://zoom.us/j/123456789",
            )
        },
    ]
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MeetingRow {
    id: String,
    bot_id: String,
    platform: MeetingPlatform,
    status: MeetingStatus,
    created_at: i64,
    scheduled_for: Option<i64>,
    /// Normalized URL + dedupe key from the source link (internal).
    url: String,
    key: String,
    closed: bool,
    share_transcript: bool,
    artifact_available: bool,
    transcript: Option<Vec<MeetingTurn>>,
    attendees: Option<MeetingAttendance>,
    error: Option<String>,
}

/// TS `meetingCalendarRule` row: scope `event` (one occurrence) or `series`.
#[derive(Clone, Debug, PartialEq)]
struct CalendarRule {
    scope: &'static str,
    target_id: String,
    bot_id: Option<String>,
    share_transcript: bool,
    series_id: Option<String>,
    event_starts_at: Option<i64>,
}

#[derive(Clone)]
#[allow(dead_code)]
struct CalendarConnection {
    id: String,
    external_calendar_id: Option<String>,
    disconnecting: bool,
}

#[derive(Clone)]
#[allow(dead_code)]
struct PendingAuthorization {
    state: String,
    bot_id: Option<String>,
    expires_at: i64,
}

#[derive(Default)]
struct Inner {
    bots: HashSet<String>,
    meetings: Vec<MeetingRow>,
    /// Session ids created by calendar reconciliation (removable on deselect).
    reservation_ids: HashSet<String>,
    connection: Option<CalendarConnection>,
    pending_auth: Option<PendingAuthorization>,
    rules: Vec<CalendarRule>,
    /// eventId -> reservation session id (TS linked bookings).
    bookings: HashMap<String, String>,
    entries: Vec<CalendarEntry>,
    next_meeting: u64,
    next_entry: u64,
    next_auth: u64,
    next_connection: u64,
}

/// In-memory meetings/calendar store. TODO(wave-8+): Postgres stores.
pub struct Meetings2Store {
    inner: Mutex<Inner>,
    meeting_provider: Option<Arc<dyn MeetingProvider>>,
    calendar_provider: Option<Arc<dyn MeetingCalendarProvider>>,
}

impl Default for Meetings2Store {
    fn default() -> Self {
        Self::new_seeded()
    }
}

fn seed_turns() -> Vec<MeetingTurn> {
    vec![
        MeetingTurn {
            speaker: "Ada".to_owned(),
            start_ms: 0,
            text: "Welcome everyone.".to_owned(),
        },
        MeetingTurn {
            speaker: "Ben".to_owned(),
            start_ms: 65_000,
            text: "Sharing the plan now.".to_owned(),
        },
    ]
}

fn seed_attendance() -> MeetingAttendance {
    MeetingAttendance {
        attendees: vec![
            MeetingAttendee {
                name: "Ada".to_owned(),
                host: Some(true),
                intervals: vec![MeetingAttendeeInterval {
                    joined_ms: 0,
                    left_ms: Some(600_000),
                }],
            },
            MeetingAttendee {
                name: "Ben".to_owned(),
                host: None,
                intervals: vec![MeetingAttendeeInterval {
                    joined_ms: 5_000,
                    left_ms: None,
                }],
            },
        ],
        complete: true,
    }
}

fn seed_meetings() -> Vec<MeetingRow> {
    let now = SEED_NOW_MS;
    let row = |id: &str,
               platform: MeetingPlatform,
               status: MeetingStatus,
               created_at: i64,
               url: &str,
               key: &str| MeetingRow {
        id: id.to_owned(),
        bot_id: BOT_CHIEF.to_owned(),
        platform,
        status,
        created_at,
        scheduled_for: None,
        url: url.to_owned(),
        key: key.to_owned(),
        closed: false,
        share_transcript: false,
        artifact_available: false,
        transcript: None,
        attendees: None,
        error: None,
    };
    let mut ready_shared = row(
        "meeting_fixture_ready",
        MeetingPlatform::Zoom,
        MeetingStatus::Ready,
        now - 2 * DAY_MS,
        "https://zoom.us/j/987654321",
        "987654321",
    );
    ready_shared.closed = true;
    ready_shared.share_transcript = true;
    ready_shared.artifact_available = true;
    ready_shared.transcript = Some(seed_turns());
    ready_shared.attendees = Some(seed_attendance());

    let mut ready_private = row(
        "meeting_fixture_ready_private",
        MeetingPlatform::GoogleMeet,
        MeetingStatus::Ready,
        now - DAY_MS,
        "https://meet.google.com/abc-defg-hij",
        "/abc-defg-hij",
    );
    ready_private.closed = true;
    ready_private.transcript = Some(seed_turns());

    let joined = row(
        "meeting_fixture_joined",
        MeetingPlatform::MicrosoftTeams,
        MeetingStatus::Joined,
        now - 3_600_000,
        "https://teams.microsoft.com/meet/123456789012",
        "123456789012",
    );

    let mut failed = row(
        "meeting_fixture_failed",
        MeetingPlatform::GoogleMeet,
        MeetingStatus::Failed,
        now - 3 * DAY_MS,
        "https://meet.google.com/xyz-abcd-efg",
        "/xyz-abcd-efg",
    );
    failed.closed = true;
    failed.error = Some("The bot couldn’t join the meeting.".to_owned());

    let mut scheduled = row(
        "meeting_fixture_scheduled",
        MeetingPlatform::Zoom,
        MeetingStatus::Scheduled,
        now - 7_200_000,
        "https://zoom.us/j/555123456",
        "555123456",
    );
    scheduled.scheduled_for = Some(now + DAY_MS);

    vec![ready_shared, ready_private, joined, failed, scheduled]
}

fn seed_entry() -> CalendarEntry {
    CalendarEntry {
        id: "rec:calrec_fixture_1".to_owned(),
        source: CalendarEntrySource::Collection,
        title: "Fixture entry".to_owned(),
        starts_at: IsoDate::new("2026-01-05T09:00:00+00:00").expect("seed ISO date"),
        ends_at: Some(IsoDate::new("2026-01-05T10:00:00+00:00").expect("seed ISO date")),
        all_day: false,
        status: Some(CalendarEntryStatus::Planned),
        notes: Some("Seeded note".to_owned()),
        editable: true,
        collection_id: Some(sid(CALENDAR_COLLECTION_ID)),
        record_id: Some(sid("calrec_fixture_1")),
        routine_id: None,
        bot_id: None,
        meeting_session_id: None,
    }
}

impl Meetings2Store {
    pub fn new_seeded() -> Self {
        let calendar_provider: Arc<dyn MeetingCalendarProvider> =
            Arc::new(StubMeetingCalendarProvider {
                events: seed_calendar_events(),
            });
        let inner = Inner {
            bots: [BOT_CHIEF.to_owned(), BOT_HELPER.to_owned()]
                .into_iter()
                .collect(),
            meetings: seed_meetings(),
            connection: Some(CalendarConnection {
                id: "calconn_fixture_1".to_owned(),
                external_calendar_id: Some("calendar_stub_1".to_owned()),
                disconnecting: false,
            }),
            rules: vec![
                CalendarRule {
                    scope: "series",
                    target_id: "series_review".to_owned(),
                    bot_id: Some(BOT_CHIEF.to_owned()),
                    share_transcript: false,
                    series_id: None,
                    event_starts_at: None,
                },
                CalendarRule {
                    scope: "event",
                    target_id: "evt_planning_1".to_owned(),
                    bot_id: None,
                    share_transcript: false,
                    series_id: Some("series_planning".to_owned()),
                    event_starts_at: Some(SEED_NOW_MS + 3 * DAY_MS),
                },
                CalendarRule {
                    scope: "event",
                    target_id: "evt_focus_1".to_owned(),
                    bot_id: Some(BOT_HELPER.to_owned()),
                    share_transcript: false,
                    series_id: None,
                    event_starts_at: Some(SEED_NOW_MS + 4 * DAY_MS),
                },
            ],
            entries: vec![seed_entry()],
            next_meeting: 1,
            next_entry: 1,
            next_auth: 1,
            next_connection: 2,
            ..Default::default()
        };
        let store = Self {
            inner: Mutex::new(inner),
            meeting_provider: Some(Arc::new(StubMeetingProvider)),
            calendar_provider: Some(calendar_provider),
        };
        store.reconcile_bookings();
        store
    }

    /// No providers: mirrors the TS route fallbacks (meetings list returns
    /// `enabled: false`, calendar status/upcoming answer unavailable).
    pub fn without_providers() -> Self {
        Self {
            inner: Mutex::new(Inner {
                bots: [BOT_CHIEF.to_owned()].into_iter().collect(),
                ..Default::default()
            }),
            meeting_provider: None,
            calendar_provider: None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn require_bot(inner: &Inner, bot_id: &str) -> Result<(), RpcError> {
        if inner.bots.contains(bot_id) {
            Ok(())
        } else {
            Err(not_found("Bot not found."))
        }
    }

    fn find_meeting<'a>(inner: &'a Inner, id: &str) -> Result<&'a MeetingRow, RpcError> {
        inner
            .meetings
            .iter()
            .find(|row| row.id == id)
            .ok_or_else(|| not_found("Meeting not found."))
    }

    /// TS `eligibleLink`: not cancelled/declined, starts in (now, now+14d],
    /// ends after starts, and the meeting URL parses.
    fn eligible_link(event: &CalendarSourceEvent) -> Option<ParsedMeeting> {
        if event.cancelled
            || event.declined
            || event.starts_at <= SEED_NOW_MS
            || event.starts_at > SEED_NOW_MS + CALENDAR_LOOKAHEAD_MS
            || event.ends_at <= event.starts_at
        {
            return None;
        }
        parse_meeting_url(&event.meeting_url).ok()
    }

    /// TS `matchCalendarRule`: the event rule wins over the series rule.
    fn match_rule<'a>(
        rules: &'a [CalendarRule],
        event: &CalendarSourceEvent,
    ) -> Option<&'a CalendarRule> {
        rules
            .iter()
            .find(|rule| rule.scope == "event" && rule.target_id == event.id)
            .or_else(|| {
                rules.iter().find(|rule| {
                    rule.scope == "series"
                        && event.series_id.as_deref() == Some(rule.target_id.as_str())
                })
            })
    }

    fn selection_for(rule: Option<&CalendarRule>, bot_id: &str) -> MeetingCalendarSelection {
        match rule {
            None => MeetingCalendarSelection::None,
            Some(rule) => match &rule.bot_id {
                None => MeetingCalendarSelection::Skipped,
                Some(selected) if selected != bot_id => MeetingCalendarSelection::AnotherBot,
                Some(_) if rule.scope == "event" => MeetingCalendarSelection::Once,
                Some(_) => MeetingCalendarSelection::Series,
            },
        }
    }

    /// Synchronous stand-in for the TS calendar sync job: every eligible
    /// event with a selected bot gets a `scheduled` reservation row +
    /// booking; stale reservations from earlier reconciles are removed.
    fn reconcile_bookings(&self) {
        let Some(provider) = &self.calendar_provider else {
            return;
        };
        let events = provider.list_events();
        let mut inner = self.lock();
        if inner
            .connection
            .as_ref()
            .and_then(|c| c.external_calendar_id.as_deref())
            .is_none()
            || inner.connection.as_ref().is_some_and(|c| c.disconnecting)
        {
            inner.bookings.clear();
            let stale = std::mem::take(&mut inner.reservation_ids);
            inner.meetings.retain(|row| !stale.contains(&row.id));
            return;
        }
        let mut bookings: HashMap<String, String> = HashMap::new();
        let mut reservation_ids: HashSet<String> = HashSet::new();
        let mut rows: Vec<MeetingRow> = Vec::new();
        let mut sorted: Vec<&CalendarSourceEvent> = events.iter().collect();
        sorted.sort_by_key(|event| event.starts_at);
        for event in sorted {
            let Some(link) = Self::eligible_link(event) else {
                continue;
            };
            let Some(rule) = Self::match_rule(&inner.rules, event) else {
                continue;
            };
            let Some(bot_id) = rule.bot_id.clone() else {
                continue;
            };
            let share_transcript = rule.share_transcript;
            let session_id = inner
                .bookings
                .get(&event.id)
                .cloned()
                .unwrap_or_else(|| format!("meeting_stub_{}", inner.next_meeting));
            if !inner.bookings.contains_key(&event.id) {
                inner.next_meeting += 1;
            }
            reservation_ids.insert(session_id.clone());
            bookings.insert(event.id.clone(), session_id.clone());
            // Reuse the existing reservation row when present.
            if let Some(existing) = inner.meetings.iter().find(|row| row.id == session_id) {
                let mut row = existing.clone();
                row.bot_id = bot_id.clone();
                row.share_transcript = share_transcript;
                rows.push(row);
                continue;
            }
            rows.push(MeetingRow {
                id: session_id,
                bot_id: bot_id.clone(),
                platform: link.platform,
                status: MeetingStatus::Scheduled,
                created_at: SEED_NOW_MS,
                scheduled_for: Some(event.starts_at),
                url: link.url,
                key: link.key,
                closed: false,
                share_transcript,
                artifact_available: false,
                transcript: None,
                attendees: None,
                error: None,
            });
        }
        let stale = std::mem::take(&mut inner.reservation_ids);
        inner.meetings.retain(|row| !stale.contains(&row.id));
        inner.meetings.extend(rows);
        inner.bookings = bookings;
        inner.reservation_ids = reservation_ids;
    }

    /// Meetings counted against a UTC day (created that day or scheduled
    /// that day), for the daily limit and `quotaReached`.
    fn count_for_day(inner: &Inner, day_start: i64) -> usize {
        inner
            .meetings
            .iter()
            .filter(|row| {
                meeting_utc_day_start(row.created_at) == day_start
                    || row
                        .scheduled_for
                        .is_some_and(|at| meeting_utc_day_start(at) == day_start)
            })
            .count()
    }
}

impl Meetings2Store {
    /// Dispatch one meetings/meetingCalendar/calendar procedure.
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match domain {
            "meetings" => match procedure {
                "list" => self.meetings_list(input),
                "join" => self.meetings_join(input),
                "leave" => self.meetings_leave(input),
                "transcript" => self.meetings_transcript(input),
                "shareTranscript" => self.meetings_share_transcript(input),
                "deleteTranscript" => self.meetings_delete_transcript(input),
                _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
            },
            "meetingCalendar" => match procedure {
                "status" => self.calendar_status(input),
                "upcoming" => self.calendar_upcoming(input),
                "begin" => self.calendar_begin(input),
                "complete" => self.calendar_complete(input),
                "select" => self.calendar_select(input),
                "skip" => self.calendar_skip(input),
                "removeSeries" => self.calendar_remove_series(input),
                "disconnect" => self.calendar_disconnect(),
                _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
            },
            "calendar" => match procedure {
                "createEntry" => self.calendar_create_entry(input),
                "updateEntry" => self.calendar_update_entry(input),
                "deleteEntry" => self.calendar_delete_entry(input),
                _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
            },
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn require_meeting_provider(&self) -> Result<&Arc<dyn MeetingProvider>, RpcError> {
        self.meeting_provider
            .as_ref()
            .ok_or_else(|| not_found("Meetings are unavailable."))
    }

    fn require_calendar_provider(&self) -> Result<&Arc<dyn MeetingCalendarProvider>, RpcError> {
        self.calendar_provider
            .as_ref()
            .ok_or_else(|| not_found("Calendar scheduling is unavailable."))
    }

    // -- meetings.* --------------------------------------------------------

    fn meetings_list(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingBotInput = parse(input, "meetings.list")?;
        check_bot_id(&parsed.bot_id)?;
        // Route fallback when no service is mounted: no bot check.
        let Some(provider) = &self.meeting_provider else {
            return Ok(to_value(MeetingsListOutput {
                enabled: false,
                meetings: Vec::new(),
            }));
        };
        let inner = self.lock();
        Self::require_bot(&inner, &parsed.bot_id)?;
        let mut rows: Vec<&MeetingRow> = inner
            .meetings
            .iter()
            .filter(|row| row.bot_id == parsed.bot_id)
            // Scheduled calendar reservations have their own view (TS list).
            .filter(|row| {
                row.scheduled_for.is_none()
                    || (row.status != MeetingStatus::Scheduled && !row.closed)
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.created_at));
        let meetings = rows
            .into_iter()
            .take(50)
            .map(|row| MeetingSummary {
                id: row.id.clone(),
                platform: row.platform,
                status: row.status,
                created_at: row.created_at as f64,
                transcript_available: row.status == MeetingStatus::Ready,
                error: row.error.clone(),
            })
            .collect();
        Ok(to_value(MeetingsListOutput {
            enabled: provider.enabled(),
            meetings,
        }))
    }

    fn meetings_join(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: JoinMeetingInput = parse(input, "meetings.join")?;
        check_bot_id(&parsed.bot_id)?;
        check_len(&parsed.url, "url", 2048)?;
        let provider = self.require_meeting_provider()?;
        if !provider.enabled() {
            return Err(forbidden("Meetings are unavailable in this Space."));
        }
        {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        let meeting = parse_meeting_url(&parsed.url)?;
        if !provider.platforms().contains(&meeting.platform) {
            return Err(bad_request("This meeting platform is unavailable."));
        }
        let mut inner = self.lock();
        Self::require_bot(&inner, &parsed.bot_id)?;
        let day_start = meeting_utc_day_start(SEED_NOW_MS);
        let past_day = inner
            .meetings
            .iter()
            .filter(|row| row.created_at > SEED_NOW_MS - DAY_MS && row.created_at <= SEED_NOW_MS)
            .count();
        if Self::count_for_day(&inner, day_start) >= MEETING_DAILY_LIMIT
            || past_day >= MEETING_DAILY_LIMIT
        {
            return Err(err(
                "TOO_MANY_REQUESTS",
                ClientErrorKind::TooManyRequests,
                "This Space reached its daily meeting limit.",
            ));
        }
        let active = inner.meetings.iter().any(|row| {
            row.bot_id == parsed.bot_id
                && row.platform == meeting.platform
                && row.key == meeting.key
                && !row.closed
                && !matches!(
                    row.status,
                    MeetingStatus::Ready
                        | MeetingStatus::Failed
                        | MeetingStatus::Ended
                        | MeetingStatus::Processing
                )
        });
        if active {
            return Err(conflict("This bot has already been sent to that meeting."));
        }
        // TS dispatch is best-effort after admission; the stub always joins.
        let observed = provider
            .join(&meeting)
            .map_err(|_| bad_request("The bot couldn’t join the meeting."))?;
        let n = inner.next_meeting;
        inner.next_meeting += 1;
        inner.meetings.push(MeetingRow {
            id: format!("meeting_stub_{n}"),
            bot_id: parsed.bot_id.clone(),
            platform: meeting.platform,
            status: observed,
            created_at: SEED_NOW_MS + i64::try_from(n).unwrap_or(0) * 1_000,
            scheduled_for: None,
            url: meeting.url.clone(),
            key: meeting.key.clone(),
            closed: false,
            share_transcript: parsed.share_transcript.unwrap_or(false),
            artifact_available: false,
            transcript: None,
            attendees: None,
            error: None,
        });
        Ok(Value::Null)
    }

    fn meetings_leave(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingSessionInput = parse(input, "meetings.leave")?;
        check_len(&parsed.id, "id", 128)?;
        let provider = self.require_meeting_provider()?;
        let mut inner = self.lock();
        let (url, key, platform, status, closed) = {
            let row = Self::find_meeting(&inner, &parsed.id)?;
            (
                row.url.clone(),
                row.key.clone(),
                row.platform,
                row.status,
                row.closed,
            )
        };
        if closed || has_left_meeting(&status_wire(status)) {
            return Ok(Value::Null);
        }
        let meeting = ParsedMeeting { platform, url, key };
        provider
            .leave(&meeting)
            .map_err(|_| bad_request("Remove the bot from the meeting directly."))?;
        if let Some(row) = inner.meetings.iter_mut().find(|row| row.id == parsed.id) {
            row.status = MeetingStatus::Ended;
            row.closed = true;
        }
        Ok(Value::Null)
    }

    fn ready_transcript_row<'a>(inner: &'a Inner, id: &str) -> Result<&'a MeetingRow, RpcError> {
        let row = Self::find_meeting(inner, id)?;
        if row.status != MeetingStatus::Ready || row.transcript.is_none() {
            return Err(not_found("The meeting transcript is unavailable."));
        }
        Ok(row)
    }

    /// Bot owning a ready meeting (TS service `transcript()` returns
    /// `botId` internally; the RPC output schema strips it, so the ask
    /// handler reads it through here instead).
    pub fn ready_meeting_bot_id(&self, id: &str) -> Option<String> {
        let inner = self.lock();
        Self::ready_transcript_row(&inner, id)
            .ok()
            .map(|row| row.bot_id.clone())
    }

    fn meetings_transcript(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingSessionInput = parse(input, "meetings.transcript")?;
        check_len(&parsed.id, "id", 128)?;
        self.require_meeting_provider()?;
        let inner = self.lock();
        let row = Self::ready_transcript_row(&inner, &parsed.id)?;
        let (attendees, complete) = match &row.attendees {
            Some(attendance) => (
                Some(attendance.attendees.clone()),
                Some(attendance.complete),
            ),
            None => (None, None),
        };
        Ok(to_value(MeetingTranscriptOutput {
            turns: row.transcript.clone().unwrap_or_default(),
            artifact_available: Some(row.share_transcript && row.artifact_available),
            attendees,
            attendees_complete: complete,
        }))
    }

    fn meetings_share_transcript(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingSessionInput = parse(input, "meetings.shareTranscript")?;
        check_len(&parsed.id, "id", 128)?;
        self.require_meeting_provider()?;
        let mut inner = self.lock();
        Self::ready_transcript_row(&inner, &parsed.id)?;
        if let Some(row) = inner.meetings.iter_mut().find(|row| row.id == parsed.id) {
            row.share_transcript = true;
            row.artifact_available = true;
        }
        Ok(Value::Null)
    }

    fn meetings_delete_transcript(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingSessionInput = parse(input, "meetings.deleteTranscript")?;
        check_len(&parsed.id, "id", 128)?;
        self.require_meeting_provider()?;
        let mut inner = self.lock();
        let row = Self::find_meeting(&inner, &parsed.id)?;
        if row.status != MeetingStatus::Ready {
            return Ok(Value::Null);
        }
        if let Some(row) = inner.meetings.iter_mut().find(|row| row.id == parsed.id) {
            row.transcript = None;
            row.attendees = None;
            row.artifact_available = false;
            row.status = MeetingStatus::Ended;
        }
        Ok(Value::Null)
    }
}

/// Wire spelling of a status, for `has_left_meeting` on the string form.
fn status_wire(status: MeetingStatus) -> String {
    match status {
        MeetingStatus::Scheduled => "scheduled",
        MeetingStatus::Joining => "joining",
        MeetingStatus::Waiting => "waiting",
        MeetingStatus::Joined => "joined",
        MeetingStatus::Leaving => "leaving",
        MeetingStatus::Processing => "processing",
        MeetingStatus::Ready => "ready",
        MeetingStatus::Failed => "failed",
        MeetingStatus::Ended => "ended",
    }
    .to_owned()
}

impl Meetings2Store {
    // -- meetingCalendar.* --------------------------------------------------

    fn calendar_available(&self) -> bool {
        self.calendar_provider
            .as_ref()
            .is_some_and(|provider| provider.available())
    }

    fn calendar_status(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingBotInput = parse(input, "meetingCalendar.status")?;
        check_bot_id(&parsed.bot_id)?;
        let available = self.calendar_available();
        if available {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        Ok(to_value(MeetingCalendarStatusOutput { available }))
    }

    fn calendar_upcoming(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingBotInput = parse(input, "meetingCalendar.upcoming")?;
        check_bot_id(&parsed.bot_id)?;
        let Some(provider) = &self.calendar_provider else {
            return Ok(to_value(MeetingCalendarUpcoming {
                available: false,
                connected: false,
                connecting: None,
                disconnecting: None,
                calendar_label: String::new(),
                events: Vec::new(),
            }));
        };
        if !provider.available() {
            return Ok(to_value(MeetingCalendarUpcoming {
                available: false,
                connected: false,
                connecting: None,
                disconnecting: None,
                calendar_label: String::new(),
                events: Vec::new(),
            }));
        }
        let occurrences: Vec<MeetingCalendarOccurrence> = {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
            let connection = inner.connection.clone();
            let connected = connection
                .as_ref()
                .is_some_and(|c| c.external_calendar_id.is_some() && !c.disconnecting);
            let connecting = connection
                .as_ref()
                .is_some_and(|c| c.external_calendar_id.is_none() && !c.disconnecting);
            let disconnecting = connection.as_ref().is_some_and(|c| c.disconnecting);
            if !connected {
                return Ok(to_value(MeetingCalendarUpcoming {
                    available: true,
                    connected: false,
                    connecting: Some(connecting),
                    disconnecting: Some(disconnecting),
                    calendar_label: provider.calendar_label().to_owned(),
                    events: Vec::new(),
                }));
            }
            let mut events: Vec<MeetingCalendarOccurrence> = Vec::new();
            for event in provider.list_events() {
                let Some(link) = Self::eligible_link(&event) else {
                    continue;
                };
                let rule = Self::match_rule(&inner.rules, &event);
                let selection = Self::selection_for(rule, &parsed.bot_id);
                let scheduled = inner.bookings.contains_key(&event.id);
                let waiting = !scheduled
                    && matches!(
                        selection,
                        MeetingCalendarSelection::Once | MeetingCalendarSelection::Series
                    );
                let quota_reached = waiting
                    && Self::count_for_day(&inner, meeting_utc_day_start(event.starts_at))
                        >= MEETING_DAILY_LIMIT;
                events.push(MeetingCalendarOccurrence {
                    id: event.id.clone(),
                    title: event.title.clone(),
                    starts_at: event.starts_at as f64,
                    ends_at: event.ends_at as f64,
                    platform: link.platform,
                    recurring: event.series_id.is_some(),
                    selection,
                    scheduled,
                    quota_reached: Some(quota_reached),
                });
            }
            events.sort_by(|a, b| a.starts_at.total_cmp(&b.starts_at));
            events
        };
        Ok(to_value(MeetingCalendarUpcoming {
            available: true,
            connected: true,
            connecting: Some(false),
            disconnecting: Some(false),
            calendar_label: provider.calendar_label().to_owned(),
            events: occurrences,
        }))
    }

    fn calendar_begin(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingCalendarBeginInput = parse(input, "meetingCalendar.begin")?;
        check_bot_id(&parsed.bot_id)?;
        if parsed.client == MeetingCalendarClientKind::Desktop {
            match parsed.loopback_port {
                Some(port) if (49_152..=65_535).contains(&port) => {}
                _ => {
                    return Err(bad_request(
                        "loopbackPort must be between 49152 and 65535 for desktop",
                    ));
                }
            }
        }
        {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        let provider = self.require_calendar_provider()?;
        if !provider.available() {
            return Err(forbidden(
                "Calendar scheduling is unavailable in this Space.",
            ));
        }
        let mut inner = self.lock();
        if inner.connection.is_some() {
            return Err(conflict(
                "Disconnect the current calendar before connecting another.",
            ));
        }
        let n = inner.next_auth;
        inner.next_auth += 1;
        let uuid = format!("00000000-0000-4000-8000-{n:012}");
        let state = match parsed.client {
            MeetingCalendarClientKind::Desktop => {
                format!(
                    "desktop-{}-{uuid}",
                    parsed.loopback_port.unwrap_or_default()
                )
            }
            MeetingCalendarClientKind::Web => format!("web-{uuid}"),
            MeetingCalendarClientKind::Mobile => format!("mobile-{uuid}"),
            MeetingCalendarClientKind::Exact => format!("exact-{uuid}"),
        };
        inner.pending_auth = Some(PendingAuthorization {
            state: state.clone(),
            bot_id: Some(parsed.bot_id.clone()),
            expires_at: SEED_NOW_MS + OAUTH_SESSION_MS,
        });
        drop(inner);
        let authorization_url = if parsed.client == MeetingCalendarClientKind::Desktop {
            // TS begin returns the desktop launch URL; the provider URL is
            // only resolved by the launch handoff.
            let port = parsed.loopback_port.unwrap_or_default();
            format!(
                "{WEB_ORIGIN}{DESKTOP_MEETING_CALENDAR_LAUNCH_PATH}?state={state}&redirect_uri=http://127.0.0.1:{port}/meeting-calendar/callback"
            )
        } else {
            let redirect_uri = format!("{WEB_ORIGIN}/api/meetings/calendar/oauth/callback");
            provider.authorization_url(&state, &redirect_uri)
        };
        Ok(to_value(json!({
            "authorizationUrl": authorization_url,
            "state": state,
        })))
    }

    fn calendar_complete(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingCalendarCompleteInput = parse(input, "meetingCalendar.complete")?;
        check_len(&parsed.state, "state", 128)?;
        check_len(&parsed.code, "code", 8192)?;
        let provider = self.require_calendar_provider()?;
        if !provider.available() {
            return Err(forbidden(
                "Calendar scheduling is unavailable in this Space.",
            ));
        }
        {
            let inner = self.lock();
            let valid = inner.pending_auth.as_ref().is_some_and(|pending| {
                pending.state == parsed.state && pending.expires_at > SEED_NOW_MS
            });
            if !valid {
                return Err(bad_request("Start the calendar sign-in again."));
            }
            if inner.connection.is_some() {
                return Err(conflict("A calendar is already connected in this Space."));
            }
        }
        let calendar_id = provider.connect(&parsed.code).map_err(bad_request)?;
        let mut inner = self.lock();
        // Consume the pending authorization (single use, as in TS).
        inner.pending_auth = None;
        let n = inner.next_connection;
        inner.next_connection += 1;
        inner.connection = Some(CalendarConnection {
            id: format!("calconn_stub_{n}"),
            external_calendar_id: Some(calendar_id),
            disconnecting: false,
        });
        drop(inner);
        self.reconcile_bookings();
        Ok(Value::Null)
    }

    fn calendar_event_for_action(&self, event_id: &str) -> Result<CalendarSourceEvent, RpcError> {
        let provider = self.require_calendar_provider()?;
        provider
            .list_events()
            .into_iter()
            .find(|event| event.id == event_id && Self::eligible_link(event).is_some())
            .ok_or_else(|| not_found("This calendar meeting is no longer available."))
    }

    fn update_selection(
        &self,
        bot_id: &str,
        event_id: &str,
        action: &str,
        share_transcript: bool,
    ) -> Result<Value, RpcError> {
        let provider = self.require_calendar_provider()?;
        if !provider.available() {
            return Err(forbidden(
                "Calendar scheduling is unavailable in this Space.",
            ));
        }
        let event = {
            let inner = self.lock();
            let connected = inner
                .connection
                .as_ref()
                .is_some_and(|c| c.external_calendar_id.is_some() && !c.disconnecting);
            if !connected {
                return Err(conflict("Connect a calendar first."));
            }
            self.calendar_event_for_action(event_id)?
        };
        let scope: &'static str = if action == "series" || action == "removeSeries" {
            "series"
        } else {
            "event"
        };
        let target_id = if scope == "series" {
            event.series_id.clone()
        } else {
            Some(event.id.clone())
        };
        let Some(target_id) = target_id else {
            return Err(bad_request("This meeting does not repeat."));
        };
        {
            let mut inner = self.lock();
            if action == "removeSeries" {
                inner.rules.retain(|rule| {
                    !(rule.bot_id.as_deref() == Some(bot_id)
                        && ((rule.scope == scope && rule.target_id == target_id)
                            || (rule.scope == "event"
                                && rule.series_id.as_deref() == Some(target_id.as_str()))))
                });
            } else {
                let new_rule = CalendarRule {
                    scope,
                    target_id: target_id.clone(),
                    bot_id: if action == "skip" {
                        None
                    } else {
                        Some(bot_id.to_owned())
                    },
                    share_transcript: action != "skip" && share_transcript,
                    event_starts_at: if scope == "event" {
                        Some(event.starts_at)
                    } else {
                        None
                    },
                    series_id: if scope == "event" {
                        event.series_id.clone()
                    } else {
                        None
                    },
                };
                if let Some(existing) = inner
                    .rules
                    .iter_mut()
                    .find(|rule| rule.scope == scope && rule.target_id == target_id)
                {
                    *existing = new_rule;
                } else {
                    inner.rules.push(new_rule);
                }
                // Selecting the series re-enables an occurrence skipped earlier.
                if action == "series" {
                    inner
                        .rules
                        .retain(|rule| !(rule.scope == "event" && rule.target_id == event.id));
                }
            }
        }
        self.reconcile_bookings();
        Ok(Value::Null)
    }

    fn calendar_select(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingCalendarSelectInput = parse(input, "meetingCalendar.select")?;
        check_bot_id(&parsed.bot_id)?;
        check_len(&parsed.event_id, "eventId", 256)?;
        {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        let action = match parsed.scope {
            MeetingCalendarScope::Once => "once",
            MeetingCalendarScope::Series => "series",
        };
        self.update_selection(
            &parsed.bot_id,
            &parsed.event_id,
            action,
            parsed.share_transcript.unwrap_or(false),
        )
    }

    fn calendar_skip(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingCalendarEventInput = parse(input, "meetingCalendar.skip")?;
        check_bot_id(&parsed.bot_id)?;
        check_len(&parsed.event_id, "eventId", 256)?;
        {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        self.update_selection(&parsed.bot_id, &parsed.event_id, "skip", false)
    }

    fn calendar_remove_series(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MeetingCalendarEventInput = parse(input, "meetingCalendar.removeSeries")?;
        check_bot_id(&parsed.bot_id)?;
        check_len(&parsed.event_id, "eventId", 256)?;
        {
            let inner = self.lock();
            Self::require_bot(&inner, &parsed.bot_id)?;
        }
        self.update_selection(&parsed.bot_id, &parsed.event_id, "removeSeries", false)
    }

    fn calendar_disconnect(&self) -> Result<Value, RpcError> {
        self.require_calendar_provider()?;
        {
            let mut inner = self.lock();
            // Stub sync runs inline: connection, rules and bookings go away
            // now instead of passing through TS's `disconnecting` state.
            inner.connection = None;
            inner.pending_auth = None;
            inner.rules.clear();
        }
        self.reconcile_bookings();
        Ok(Value::Null)
    }

    // -- calendar entries (createEntry/updateEntry/deleteEntry) ------------

    fn calendar_create_entry(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateCalendarEntryInput = parse(input, "calendar.createEntry")?;
        let title = parsed.title.trim().to_owned();
        if title.is_empty() || title.chars().count() > 200 {
            return Err(bad_request("title must be between 1 and 200 characters"));
        }
        let ends_at = parsed.ends_at.flatten();
        if let Some(ends) = &ends_at
            && ends.to_chrono() < parsed.starts_at.to_chrono()
        {
            return Err(bad_request("End time must be after start time"));
        }
        if let Some(notes) = parsed.notes.as_ref().and_then(|n| n.as_ref())
            && notes.chars().count() > 4000
        {
            return Err(bad_request("notes must be at most 4000 characters"));
        }
        let notes = parsed
            .notes
            .flatten()
            .filter(|note| !note.trim().is_empty());
        let mut inner = self.lock();
        let n = inner.next_entry;
        inner.next_entry += 1;
        let record_id = format!("calrec_stub_{n}");
        let entry = CalendarEntry {
            id: format!("rec:{record_id}"),
            source: CalendarEntrySource::Collection,
            title,
            starts_at: parsed.starts_at.clone(),
            ends_at,
            all_day: parsed.all_day,
            status: Some(parsed.status),
            notes,
            editable: true,
            collection_id: Some(sid(CALENDAR_COLLECTION_ID)),
            record_id: Some(sid(&record_id)),
            routine_id: None,
            bot_id: None,
            meeting_session_id: None,
        };
        inner.entries.push(entry.clone());
        Ok(to_value(entry))
    }

    fn calendar_update_entry(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateCalendarEntryInput = parse(input, "calendar.updateEntry")?;
        if let Some(title) = &parsed.title {
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 200 {
                return Err(bad_request("title must be between 1 and 200 characters"));
            }
        }
        if let Some(Some(notes)) = &parsed.notes
            && notes.chars().count() > 4000
        {
            return Err(bad_request("notes must be at most 4000 characters"));
        }
        let mut inner = self.lock();
        let Some(entry) = inner
            .entries
            .iter_mut()
            .find(|entry| entry.record_id.as_ref() == Some(&parsed.record_id))
        else {
            return Err(not_found("Calendar entry not found"));
        };
        let next_starts = parsed
            .starts_at
            .clone()
            .unwrap_or_else(|| entry.starts_at.clone());
        let next_ends = match &parsed.ends_at {
            Some(Some(ends)) => Some(ends.clone()),
            Some(None) => None,
            None => entry.ends_at.clone(),
        };
        if let Some(ends) = &next_ends
            && ends.to_chrono() < next_starts.to_chrono()
        {
            return Err(bad_request("End time must be after start time"));
        }
        if let Some(title) = &parsed.title {
            entry.title = title.trim().to_owned();
        }
        entry.starts_at = next_starts;
        entry.ends_at = next_ends;
        if let Some(all_day) = parsed.all_day {
            entry.all_day = all_day;
        }
        if let Some(notes) = &parsed.notes {
            entry.notes = notes.clone().filter(|note| !note.trim().is_empty());
        }
        if let Some(status) = parsed.status {
            entry.status = Some(status);
        }
        Ok(to_value(entry.clone()))
    }

    fn calendar_delete_entry(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeleteCalendarEntryInput = parse(input, "calendar.deleteEntry")?;
        let mut inner = self.lock();
        let Some(pos) = inner
            .entries
            .iter()
            .position(|entry| entry.record_id.as_ref() == Some(&parsed.record_id))
        else {
            return Err(not_found("Calendar entry not found"));
        };
        inner.entries.remove(pos);
        Ok(to_value(OkOutput { ok: true }))
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` param route in rpc.rs (matchit priority).
fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Meetings2Store>> {
    post(
        move |State(store): State<Arc<Meetings2Store>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Meetings2Store>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the meetings2 procedures with a freshly seeded store baked in.
pub fn router() -> Router {
    router_with_store(Arc::new(Meetings2Store::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<Meetings2Store>) -> Router {
    Router::new()
        .route("/rpc/meetings/list", procedure_route("meetings", "list"))
        .route("/rpc/meetings/join", procedure_route("meetings", "join"))
        .route("/rpc/meetings/leave", procedure_route("meetings", "leave"))
        .route(
            "/rpc/meetings/transcript",
            procedure_route("meetings", "transcript"),
        )
        .route(
            "/rpc/meetings/shareTranscript",
            procedure_route("meetings", "shareTranscript"),
        )
        .route(
            "/rpc/meetings/deleteTranscript",
            procedure_route("meetings", "deleteTranscript"),
        )
        .route(
            "/rpc/meetingCalendar/status",
            procedure_route("meetingCalendar", "status"),
        )
        .route(
            "/rpc/meetingCalendar/upcoming",
            procedure_route("meetingCalendar", "upcoming"),
        )
        .route(
            "/rpc/meetingCalendar/begin",
            procedure_route("meetingCalendar", "begin"),
        )
        .route(
            "/rpc/meetingCalendar/complete",
            procedure_route("meetingCalendar", "complete"),
        )
        .route(
            "/rpc/meetingCalendar/select",
            procedure_route("meetingCalendar", "select"),
        )
        .route(
            "/rpc/meetingCalendar/skip",
            procedure_route("meetingCalendar", "skip"),
        )
        .route(
            "/rpc/meetingCalendar/removeSeries",
            procedure_route("meetingCalendar", "removeSeries"),
        )
        .route(
            "/rpc/meetingCalendar/disconnect",
            procedure_route("meetingCalendar", "disconnect"),
        )
        .route(
            "/rpc/calendar/createEntry",
            procedure_route("calendar", "createEntry"),
        )
        .route(
            "/rpc/calendar/updateEntry",
            procedure_route("calendar", "updateEntry"),
        )
        .route(
            "/rpc/calendar/deleteEntry",
            procedure_route("calendar", "deleteEntry"),
        )
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> Meetings2Store {
        Meetings2Store::new_seeded()
    }

    fn call(store: &Meetings2Store, domain: &str, procedure: &str, input: Value) -> Value {
        store.dispatch(domain, procedure, &input).unwrap()
    }

    fn call_err(store: &Meetings2Store, domain: &str, procedure: &str, input: Value) -> RpcError {
        store.dispatch(domain, procedure, &input).unwrap_err()
    }

    fn upcoming(store: &Meetings2Store, bot_id: &str) -> Value {
        call(
            store,
            "meetingCalendar",
            "upcoming",
            json!({ "botId": bot_id }),
        )
    }

    fn meeting_row<'a>(list_out: &'a Value, id: &str) -> &'a Value {
        list_out["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("meeting {id} missing from {list_out}"))
    }

    fn occurrence<'a>(upcoming: &'a Value, id: &str) -> &'a Value {
        upcoming["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["id"] == id)
            .unwrap_or_else(|| panic!("event {id} missing from {upcoming}"))
    }

    #[test]
    fn meetings_list_seeded_shape_skips_scheduled_reservation() {
        let store = store();
        let out = call(&store, "meetings", "list", json!({ "botId": BOT_CHIEF }));
        assert_eq!(out["enabled"], true);
        let meetings = out["meetings"].as_array().unwrap();
        let ids: Vec<&str> = meetings
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        // Newest first; the scheduled reservation is hidden from this list.
        assert_eq!(
            ids,
            vec![
                "meeting_fixture_joined",
                "meeting_fixture_ready_private",
                "meeting_fixture_ready",
                "meeting_fixture_failed",
            ]
        );
        let ready = meeting_row(&out, "meeting_fixture_ready");
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["transcriptAvailable"], true);
        assert_eq!(ready["platform"], "zoom");
        let failed = meeting_row(&out, "meeting_fixture_failed");
        assert_eq!(failed["error"], "The bot couldn’t join the meeting.");
        let err = call_err(&store, "meetings", "list", json!({ "botId": "bot_nope" }));
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
        let err = call_err(&store, "meetings", "list", json!({ "botId": "" }));
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn meetings_join_leave_and_duplicate_conflict() {
        let store = store();
        let joined = call(
            &store,
            "meetings",
            "join",
            json!({ "botId": BOT_CHIEF, "url": "https://meet.google.com/xyz-abcd-efg" }),
        );
        assert_eq!(joined, Value::Null);
        let out = call(&store, "meetings", "list", json!({ "botId": BOT_CHIEF }));
        let first = out["meetings"].as_array().unwrap()[0].clone();
        assert_eq!(first["status"], "joined");
        assert_eq!(first["platform"], "google_meet");
        // Same bot + same meeting while active conflicts.
        let err = call_err(
            &store,
            "meetings",
            "join",
            json!({ "botId": BOT_CHIEF, "url": "https://meet.google.com/xyz-abcd-efg/" }),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.status, 409);
        // Leaving ends it; a second leave is a no-op (already left).
        call(
            &store,
            "meetings",
            "leave",
            json!({ "id": first["id"].clone() }),
        );
        call(
            &store,
            "meetings",
            "leave",
            json!({ "id": first["id"].clone() }),
        );
        let out = call(&store, "meetings", "list", json!({ "botId": BOT_CHIEF }));
        assert_eq!(out["meetings"][0]["status"], "ended");
        // After leaving, the same meeting can be joined again.
        call(
            &store,
            "meetings",
            "join",
            json!({ "botId": BOT_CHIEF, "url": "https://meet.google.com/xyz-abcd-efg" }),
        );
        assert_eq!(
            call_err(&store, "meetings", "leave", json!({ "id": "meeting_nope" })).code,
            "NOT_FOUND"
        );
    }

    #[test]
    fn meetings_join_validation_and_link_forms() {
        let store = store();
        for url in [
            "http://zoom.us/j/123456789",
            "https://example.com/j/123456789",
            "https://zoom.us/j/123",
            "https://user:pass@zoom.us/j/123456789",
            "https://zoom.us:8443/j/123456789",
            "https://meet.google.com/abcd-efg",
            "not a url",
        ] {
            let err = call_err(
                &store,
                "meetings",
                "join",
                json!({ "botId": BOT_CHIEF, "url": url }),
            );
            assert_eq!(err.code, "BAD_REQUEST", "{url}");
            assert_eq!(err.status, 400, "{url}");
        }
        let err = call_err(
            &store,
            "meetings",
            "join",
            json!({ "botId": "bot_nope", "url": "https://zoom.us/j/123456789" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        // Zoom wc/join + pwd, Teams code and meetup-join forms parse.
        for (url, platform) in [
            ("https://acme.zoom.us/wc/join/555987654?pwd=secret", "zoom"),
            (
                "https://teams.cloud.microsoft/meet/123456789012",
                "microsoft_teams",
            ),
            (
                "https://teams.microsoft.com/l/meetup-join/19%3Ameeting_AbC%2Bthread%40thread.v2/0?context=%7B%22Tid%22%3A%22t%22%7D",
                "microsoft_teams",
            ),
        ] {
            call(
                &store,
                "meetings",
                "join",
                json!({ "botId": BOT_HELPER, "url": url }),
            );
            let out = call(&store, "meetings", "list", json!({ "botId": BOT_HELPER }));
            assert_eq!(out["meetings"][0]["platform"], platform, "{url}");
            call(
                &store,
                "meetings",
                "leave",
                json!({ "id": out["meetings"][0]["id"].clone() }),
            );
        }
    }

    #[test]
    fn transcript_share_and_delete_artifacts() {
        let store = store();
        let out = call(
            &store,
            "meetings",
            "transcript",
            json!({ "id": "meeting_fixture_ready" }),
        );
        assert_eq!(out["turns"].as_array().unwrap().len(), 2);
        assert_eq!(out["turns"][0]["speaker"], "Ada");
        assert_eq!(out["artifactAvailable"], true);
        assert_eq!(out["attendeesComplete"], true);
        assert_eq!(out["attendees"][0]["name"], "Ada");
        assert_eq!(out["attendees"][0]["host"], true);
        assert_eq!(out["attendees"][1]["intervals"][0]["joinedMs"], 5_000);
        assert!(out["attendees"][1]["intervals"][0].get("leftMs").is_none());

        // Private ready meeting: no artifact until shared.
        let out = call(
            &store,
            "meetings",
            "transcript",
            json!({ "id": "meeting_fixture_ready_private" }),
        );
        assert_eq!(out["artifactAvailable"], false);
        assert!(out.get("attendees").is_none_or(Value::is_null));
        call(
            &store,
            "meetings",
            "shareTranscript",
            json!({ "id": "meeting_fixture_ready_private" }),
        );
        let out = call(
            &store,
            "meetings",
            "transcript",
            json!({ "id": "meeting_fixture_ready_private" }),
        );
        assert_eq!(out["artifactAvailable"], true);
        // Sharing is idempotent.
        call(
            &store,
            "meetings",
            "shareTranscript",
            json!({ "id": "meeting_fixture_ready_private" }),
        );

        // Joined (not ready) has no transcript.
        let err = call_err(
            &store,
            "meetings",
            "transcript",
            json!({ "id": "meeting_fixture_joined" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "The meeting transcript is unavailable.");

        // Delete clears the transcript and ends the session.
        call(
            &store,
            "meetings",
            "deleteTranscript",
            json!({ "id": "meeting_fixture_ready" }),
        );
        let err = call_err(
            &store,
            "meetings",
            "transcript",
            json!({ "id": "meeting_fixture_ready" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let out = call(&store, "meetings", "list", json!({ "botId": BOT_CHIEF }));
        let deleted = meeting_row(&out, "meeting_fixture_ready");
        assert_eq!(deleted["status"], "ended");
        assert_eq!(deleted["transcriptAvailable"], false);
        // Deleting a non-ready transcript is a no-op success.
        call(
            &store,
            "meetings",
            "deleteTranscript",
            json!({ "id": "meeting_fixture_joined" }),
        );
    }

    #[test]
    fn calendar_upcoming_seeded_selections_and_filters() {
        let store = store();
        let status = call(
            &store,
            "meetingCalendar",
            "status",
            json!({ "botId": BOT_CHIEF }),
        );
        assert_eq!(status, json!({ "available": true }));
        let err = call_err(
            &store,
            "meetingCalendar",
            "status",
            json!({ "botId": "bot_nope" }),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(out["available"], true);
        assert_eq!(out["connected"], true);
        assert_eq!(out["connecting"], false);
        assert_eq!(out["disconnecting"], false);
        assert_eq!(out["calendarLabel"], "Google Calendar");
        let ids: Vec<&str> = out["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "evt_review_1",
                "evt_design_1",
                "evt_planning_1",
                "evt_focus_1",
                "evt_review_2",
            ]
        );
        let review = occurrence(&out, "evt_review_1");
        assert_eq!(review["selection"], "series");
        assert_eq!(review["scheduled"], true);
        assert_eq!(review["recurring"], true);
        assert_eq!(review["platform"], "zoom");
        assert_eq!(review["quotaReached"], false);
        let design = occurrence(&out, "evt_design_1");
        assert_eq!(design["selection"], "none");
        assert_eq!(design["scheduled"], false);
        assert_eq!(design["platform"], "google_meet");
        assert_eq!(occurrence(&out, "evt_planning_1")["selection"], "skipped");
        assert_eq!(occurrence(&out, "evt_focus_1")["selection"], "another_bot");
        assert_eq!(occurrence(&out, "evt_focus_1")["platform"], "zoom");
        // The other bot sees its own once-selection on the focus call.
        let helper_out = upcoming(&store, BOT_HELPER);
        assert_eq!(occurrence(&helper_out, "evt_focus_1")["selection"], "once");
        assert_eq!(
            occurrence(&helper_out, "evt_review_1")["selection"],
            "another_bot"
        );
    }

    #[test]
    fn calendar_auto_join_series_shapes() {
        let store = store();
        // Once on a non-recurring event schedules just it.
        call(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_design_1", "scope": "once", "shareTranscript": true }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_design_1")["selection"], "once");
        assert_eq!(occurrence(&out, "evt_design_1")["scheduled"], true);
        // Series scope on a non-recurring event is a bad request.
        let err = call_err(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_design_1", "scope": "series" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "This meeting does not repeat.");
        // Skipping the occurrence unschedules it.
        call(
            &store,
            "meetingCalendar",
            "skip",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_design_1" }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_design_1")["selection"], "skipped");
        assert_eq!(occurrence(&out, "evt_design_1")["scheduled"], false);

        // Skipping one occurrence of a series-selected event leaves the
        // rest of the series scheduled.
        call(
            &store,
            "meetingCalendar",
            "skip",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_review_2" }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_review_1")["selection"], "series");
        assert_eq!(occurrence(&out, "evt_review_1")["scheduled"], true);
        assert_eq!(occurrence(&out, "evt_review_2")["selection"], "skipped");
        assert_eq!(occurrence(&out, "evt_review_2")["scheduled"], false);
        // Selecting the series from the skipped occurrence re-enables it.
        call(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_review_2", "scope": "series" }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_review_2")["selection"], "series");
        assert_eq!(occurrence(&out, "evt_review_2")["scheduled"], true);

        // removeSeries drops the series rule and its bookings everywhere.
        call(
            &store,
            "meetingCalendar",
            "removeSeries",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_review_1" }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_review_1")["selection"], "none");
        assert_eq!(occurrence(&out, "evt_review_1")["scheduled"], false);
        assert_eq!(occurrence(&out, "evt_review_2")["selection"], "none");
        assert_eq!(occurrence(&out, "evt_review_2")["scheduled"], false);
        // Re-selecting the series from any occurrence restores both.
        call(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_review_2", "scope": "series", "shareTranscript": true }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(occurrence(&out, "evt_review_1")["selection"], "series");
        assert_eq!(occurrence(&out, "evt_review_1")["scheduled"], true);
        assert_eq!(occurrence(&out, "evt_review_2")["scheduled"], true);

        // Unknown / ineligible events are not found.
        for event_id in ["evt_nope", "evt_old_1", "evt_far_1", "evt_badlink_1"] {
            let err = call_err(
                &store,
                "meetingCalendar",
                "select",
                json!({ "botId": BOT_CHIEF, "eventId": event_id, "scope": "once" }),
            );
            assert_eq!(err.code, "NOT_FOUND", "{event_id}");
        }
        let err = call_err(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": "bot_nope", "eventId": "evt_review_1", "scope": "once" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn calendar_begin_complete_disconnect_flow() {
        let store = store();
        // Already connected: begin conflicts.
        let err = call_err(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "web" }),
        );
        assert_eq!(err.code, "CONFLICT");
        // Desktop validation happens before the connection check.
        let err = call_err(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "desktop" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "desktop", "loopbackPort": 52133 }),
        );
        assert_eq!(err.code, "CONFLICT");

        call(&store, "meetingCalendar", "disconnect", json!({}));
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(out["connected"], false);
        assert_eq!(out["connecting"], false);
        assert_eq!(out["events"].as_array().unwrap().len(), 0);
        // Selections require a connected calendar.
        let err = call_err(
            &store,
            "meetingCalendar",
            "select",
            json!({ "botId": BOT_CHIEF, "eventId": "evt_review_1", "scope": "once" }),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "Connect a calendar first.");

        // Web begin -> stub code in the authorization URL -> complete.
        let began = call(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "web" }),
        );
        let state = began["state"].as_str().unwrap().to_owned();
        assert!(state.starts_with("web-"), "{state}");
        let url = began["authorizationUrl"].as_str().unwrap();
        assert!(url.contains("code=offline-calendar-code"), "{url}");
        assert!(url.contains(&format!("state={state}")), "{url}");
        // Wrong code is rejected and the pending state survives.
        let err = call_err(
            &store,
            "meetingCalendar",
            "complete",
            json!({ "state": state, "code": "bogus" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        call(
            &store,
            "meetingCalendar",
            "complete",
            json!({ "state": state, "code": "offline-calendar-code" }),
        );
        let out = upcoming(&store, BOT_CHIEF);
        assert_eq!(out["connected"], true);
        assert_eq!(out["calendarLabel"], "Google Calendar");
        // Disconnect cleared the seeded rules: nothing is pre-selected.
        assert_eq!(occurrence(&out, "evt_review_1")["selection"], "none");
        assert_eq!(occurrence(&out, "evt_review_1")["scheduled"], false);
        // The consumed state cannot be replayed.
        let err = call_err(
            &store,
            "meetingCalendar",
            "complete",
            json!({ "state": state, "code": "offline-calendar-code" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        // Desktop begin returns the launch URL with the loopback redirect.
        call(&store, "meetingCalendar", "disconnect", json!({}));
        let began = call(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "desktop", "loopbackPort": 52133 }),
        );
        let state = began["state"].as_str().unwrap();
        assert!(state.starts_with("desktop-52133-"), "{state}");
        let url = began["authorizationUrl"].as_str().unwrap();
        assert!(
            url.contains("/api/meetings/calendar/oauth/desktop"),
            "{url}"
        );
        assert!(
            url.contains("redirect_uri=http://127.0.0.1:52133/meeting-calendar/callback"),
            "{url}"
        );
        // Unknown state cannot complete.
        let err = call_err(
            &store,
            "meetingCalendar",
            "complete",
            json!({ "state": "web-unknown", "code": "offline-calendar-code" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Start the calendar sign-in again.");
        // Disconnect with nothing connected is a no-op success.
        call(&store, "meetingCalendar", "disconnect", json!({}));
        call(&store, "meetingCalendar", "disconnect", json!({}));
    }

    #[test]
    fn calendar_entry_crud_and_validation() {
        let store = store();
        let created = call(
            &store,
            "calendar",
            "createEntry",
            json!({
                "title": "  Sprint planning  ",
                "startsAt": "2026-01-06T09:00:00+00:00",
                "endsAt": "2026-01-06T10:00:00+00:00",
                "notes": "Bring the roadmap",
            }),
        );
        assert_eq!(created["title"], "Sprint planning");
        assert_eq!(created["status"], "planned");
        assert_eq!(created["allDay"], false);
        assert_eq!(created["source"], "collection");
        assert_eq!(created["editable"], true);
        assert_eq!(created["notes"], "Bring the roadmap");
        assert_eq!(created["endsAt"], "2026-01-06T10:00:00+00:00");
        let record_id = created["recordId"].as_str().unwrap().to_owned();
        assert_eq!(created["id"], format!("rec:{record_id}"));

        // Defaults: blank notes read back as null, explicit null endsAt stays null.
        let created2 = call(
            &store,
            "calendar",
            "createEntry",
            json!({
                "title": "All day offsite",
                "startsAt": "2026-01-07T00:00:00+00:00",
                "endsAt": null,
                "allDay": true,
                "notes": "   ",
                "status": "done",
            }),
        );
        assert_eq!(created2["status"], "done");
        assert_eq!(created2["allDay"], true);
        assert!(created2["notes"].is_null());
        assert!(created2["endsAt"].is_null());

        // Validation: blank title, end before start, bad status, bad date.
        for input in [
            json!({ "title": "   ", "startsAt": "2026-01-06T09:00:00+00:00" }),
            json!({
                "title": "Backwards",
                "startsAt": "2026-01-06T10:00:00+00:00",
                "endsAt": "2026-01-06T09:00:00+00:00",
            }),
            json!({ "title": "X", "startsAt": "2026-01-06T09:00:00+00:00", "status": "nope" }),
            json!({ "title": "X", "startsAt": "tomorrow" }),
        ] {
            let err = call_err(&store, "calendar", "createEntry", input.clone());
            assert_eq!(err.code, "BAD_REQUEST", "{input}");
            assert_eq!(err.status, 400, "{input}");
        }

        // Update: partial fields merge; explicit nulls clear endsAt/notes.
        let updated = call(
            &store,
            "calendar",
            "updateEntry",
            json!({
                "recordId": record_id,
                "title": "Sprint planning (moved)",
                "status": "done",
                "endsAt": null,
                "notes": null,
            }),
        );
        assert_eq!(updated["title"], "Sprint planning (moved)");
        assert_eq!(updated["status"], "done");
        assert_eq!(updated["startsAt"], "2026-01-06T09:00:00+00:00");
        assert!(updated["endsAt"].is_null());
        assert!(updated["notes"].is_null());
        // Clearing notes with an empty string also reads back null.
        let updated = call(
            &store,
            "calendar",
            "updateEntry",
            json!({ "recordId": record_id, "notes": "  " }),
        );
        assert!(updated["notes"].is_null());

        // The seeded entry updates by its record id too.
        let seeded = call(
            &store,
            "calendar",
            "updateEntry",
            json!({ "recordId": "calrec_fixture_1", "allDay": true }),
        );
        assert_eq!(seeded["id"], "rec:calrec_fixture_1");
        assert_eq!(seeded["allDay"], true);
        assert_eq!(seeded["title"], "Fixture entry");

        // Update errors: unknown record, moving endsAt before startsAt.
        let err = call_err(
            &store,
            "calendar",
            "updateEntry",
            json!({ "recordId": "calrec_nope", "title": "X" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Calendar entry not found");
        let err = call_err(
            &store,
            "calendar",
            "updateEntry",
            json!({ "recordId": record_id, "endsAt": "2026-01-06T08:00:00+00:00" }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "End time must be after start time");

        // Delete: ok once, then not found for delete and update alike.
        let deleted = call(
            &store,
            "calendar",
            "deleteEntry",
            json!({ "recordId": record_id }),
        );
        assert_eq!(deleted, json!({ "ok": true }));
        let err = call_err(
            &store,
            "calendar",
            "deleteEntry",
            json!({ "recordId": record_id }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let err = call_err(
            &store,
            "calendar",
            "updateEntry",
            json!({ "recordId": record_id, "title": "Zombie" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn without_providers_matches_route_fallbacks() {
        let store = Meetings2Store::without_providers();
        let out = call(&store, "meetings", "list", json!({ "botId": "bot_nope" }));
        assert_eq!(out, json!({ "enabled": false, "meetings": [] }));
        let err = call_err(
            &store,
            "meetings",
            "join",
            json!({ "botId": BOT_CHIEF, "url": "https://zoom.us/j/123456789" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Meetings are unavailable.");
        let status = call(
            &store,
            "meetingCalendar",
            "status",
            json!({ "botId": "bot_nope" }),
        );
        assert_eq!(status, json!({ "available": false }));
        let out = upcoming(&store, "bot_nope");
        assert_eq!(out["available"], false);
        assert_eq!(out["connected"], false);
        assert_eq!(out["calendarLabel"], "");
        let err = call_err(
            &store,
            "meetingCalendar",
            "begin",
            json!({ "botId": BOT_CHIEF, "client": "web" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Calendar scheduling is unavailable.");
    }

    #[test]
    fn unknown_procedure_and_domain_are_typed_not_found() {
        let store = store();
        let err = call_err(
            &store,
            "meetings",
            "ask",
            json!({ "id": "m1", "question": "q" }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let err = call_err(&store, "calendar", "range", json!({}));
        assert_eq!(err.code, "NOT_FOUND");
        let err = call_err(&store, "voice", "list", json!({}));
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router_with_store(Arc::new(store()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/meetings/list")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{"botId":"bot_fixture_chief"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["enabled"], true);
        assert_eq!(body["json"]["meetings"][0]["id"], "meeting_fixture_joined");

        let app = router_with_store(Arc::new(store()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/calendar/createEntry")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"title":"  ","startsAt":"2026-01-06T09:00:00+00:00"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "BAD_REQUEST");
        assert_eq!(body["status"], 400);
    }
}
