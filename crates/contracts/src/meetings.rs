//! TS source: packages/contracts/src/meetings/meetings.ts, calendar.ts (meetingCalendarRpc).

use serde::{Deserialize, Serialize};

pub const MEETING_CALENDAR_CALLBACK_PATH: &str = "/api/meetings/calendar/oauth/callback";
pub const MEETING_CALENDAR_RETURN_PARAM: &str = "meeting-calendar";
pub const DESKTOP_MEETING_CALENDAR_LAUNCH_PATH: &str = "/api/meetings/calendar/oauth/desktop";
pub const DESKTOP_MEETING_CALENDAR_DENIED: &str = "rakazo-calendar-denied";
pub const DESKTOP_MEETING_CALENDAR_UNAVAILABLE: &str = "rakazo-calendar-unavailable";
pub const DESKTOP_MEETING_CALENDAR_FAILED: &str = "rakazo-calendar-failed";
pub const MOBILE_MEETING_CALENDAR_CALLBACK_URL: &str = "rakazo://meeting-calendar-oauth";
pub const EXACT_MEETING_CALENDAR_CALLBACK_URL: &str = "rakazo-exact://meeting-calendar-oauth";
pub const MEETING_LEFT_STATUSES: [&str; 3] = ["processing", "ready", "ended"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingPlatform {
    Zoom,
    GoogleMeet,
    MicrosoftTeams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingStatus {
    Scheduled,
    Joining,
    Waiting,
    Joined,
    Leaving,
    Processing,
    Ready,
    Failed,
    Ended,
}

pub fn has_left_meeting(status: &str) -> bool {
    MEETING_LEFT_STATUSES.contains(&status)
}

pub fn can_leave_meeting(status: MeetingStatus) -> bool {
    matches!(
        status,
        MeetingStatus::Joining | MeetingStatus::Waiting | MeetingStatus::Joined
    )
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingTurn {
    pub speaker: String,
    pub start_ms: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingAttendeeInterval {
    pub joined_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_ms: Option<i64>,
}

/// Someone the meeting provider saw in the call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingAttendee {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<bool>,
    pub intervals: Vec<MeetingAttendeeInterval>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingAttendance {
    pub attendees: Vec<MeetingAttendee>,
    pub complete: bool,
}

/// meetings.ts internal `meeting` row in the list output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingSummary {
    pub id: String,
    pub platform: MeetingPlatform,
    pub status: MeetingStatus,
    pub created_at: f64,
    pub transcript_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingsListOutput {
    pub enabled: bool,
    pub meetings: Vec<MeetingSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingBotInput {
    #[serde(rename = "botId")]
    pub bot_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinMeetingInput {
    pub bot_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_transcript: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingSessionInput {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AskMeetingInput {
    pub id: String,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AskMeetingOutput {
    pub answer: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingTranscriptOutput {
    pub turns: Vec<MeetingTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_available: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attendees: Option<Vec<MeetingAttendee>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attendees_complete: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingCalendarOAuthError {
    Denied,
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingCalendarSelection {
    None,
    Once,
    Series,
    Skipped,
    AnotherBot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarOccurrence {
    pub id: String,
    pub title: String,
    pub starts_at: f64,
    pub ends_at: f64,
    pub platform: MeetingPlatform,
    pub recurring: bool,
    pub selection: MeetingCalendarSelection,
    pub scheduled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reached: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarUpcoming {
    pub available: bool,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connecting: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disconnecting: Option<bool>,
    pub calendar_label: String,
    pub events: Vec<MeetingCalendarOccurrence>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingCalendarStatusOutput {
    pub available: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingCalendarClientKind {
    Web,
    Mobile,
    Exact,
    Desktop,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarBeginInput {
    pub bot_id: String,
    pub client: MeetingCalendarClientKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loopback_port: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarBeginOutput {
    pub authorization_url: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeetingCalendarCompleteInput {
    pub state: String,
    pub code: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarEventInput {
    pub bot_id: String,
    pub event_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingCalendarScope {
    Once,
    Series,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingCalendarSelectInput {
    pub bot_id: String,
    pub event_id: String,
    pub scope: MeetingCalendarScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_transcript: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn meeting_schemas_round_trip() {
        let summary: MeetingSummary = serde_json::from_str(
            r#"{"id":"m1","platform":"google_meet","status":"ready","createdAt":1700000000000,"transcriptAvailable":true}"#,
        )
        .unwrap();
        let wire = round_trip(summary);
        assert!(wire.contains(r#""platform":"google_meet""#), "{wire}");
        assert!(has_left_meeting("ready"));
        assert!(can_leave_meeting(MeetingStatus::Joined));
        assert!(!can_leave_meeting(MeetingStatus::Ended));
        let upcoming: MeetingCalendarUpcoming = serde_json::from_str(
            r#"{"available":true,"connected":false,"calendarLabel":"","events":[]}"#,
        )
        .unwrap();
        round_trip(upcoming);
    }
}
