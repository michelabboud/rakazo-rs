//! TS source: packages/contracts/src/artifacts/artifacts.ts, board.ts, calendar.ts,
//! collections.ts, mail.ts, pages.ts, page-abilities.ts, page-live.ts, page-apps.ts,
//! page-collaboration.ts, page-reader-state.ts, sidebar-pins.ts, image-markup.ts,
//! artifacts-rpc.ts (inputs/outputs not already covered by the domain schemas).

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::ids::{Id, IsoDate};

/// Distinguishes explicit JSON `null` from an omitted field for `Option<Option<T>>`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

pub fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub id: Id,
    pub bot_id: Option<Id>,
    pub group_id: Option<Id>,
    pub run_id: Option<Id>,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: String,
    pub size: i64,
    pub version: i64,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactVersion {
    pub id: Id,
    pub version: i64,
    pub name: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactWithContent {
    #[serde(flatten)]
    pub artifact: Artifact,
    pub content_base64: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactWithVersionCount {
    #[serde(flatten)]
    pub artifact: Artifact,
    pub version_count: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    Todo,
    Doing,
    Review,
    Blocked,
    Done,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketListScope {
    Board,
    Open,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketPriority {
    Low,
    Normal,
    High,
    Urgent,
}

pub const TICKET_STATUSES: [TicketStatus; 6] = [
    TicketStatus::Todo,
    TicketStatus::Doing,
    TicketStatus::Review,
    TicketStatus::Blocked,
    TicketStatus::Done,
    TicketStatus::Closed,
];
pub const TICKET_COMPLETED_STATUSES: [TicketStatus; 2] = [TicketStatus::Done, TicketStatus::Closed];
pub const TICKET_LIST_SCOPES: [&str; 3] = ["board", "open", "archived"];
pub const TICKET_PRIORITIES: [&str; 4] = ["low", "normal", "high", "urgent"];
pub const TICKET_TITLE_MAX_LENGTH: usize = 200;
pub const TICKET_DESCRIPTION_MAX_LENGTH: usize = 20_000;
pub const TICKET_COMMENT_MAX_LENGTH: usize = 10_000;

pub fn is_ticket_completed_status(status: TicketStatus) -> bool {
    TICKET_COMPLETED_STATUSES.contains(&status)
}

pub fn ticket_ref(prefix: &str, number: i64) -> String {
    format!("{prefix}-{number}")
}

/// board.ts parseTicketRef: prefix uppercased, number within i32 range.
pub fn parse_ticket_ref(value: &str, expected_prefix: Option<&str>) -> Option<(String, i64)> {
    let trimmed = value.trim();
    let (prefix, number) = trimmed.split_once('-')?;
    if prefix.is_empty()
        || !prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        || !prefix.chars().all(|c| c.is_ascii_alphanumeric())
        || number.is_empty()
        || !number.chars().all(|c| c.is_ascii_digit())
        || number.starts_with('0')
    {
        return None;
    }
    let prefix_upper = prefix.to_uppercase();
    if expected_prefix.is_some_and(|expected| prefix_upper != expected.trim().to_uppercase()) {
        return None;
    }
    let number: i64 = number.parse().ok()?;
    if number > 2_147_483_647 {
        return None;
    }
    Some((prefix_upper, number))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Board {
    pub id: Id,
    pub space_id: Id,
    pub name: String,
    pub ticket_prefix: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameBoardInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketComment {
    pub id: Id,
    pub ticket_id: Id,
    pub body: String,
    pub author_bot_id: Option<Id>,
    pub author_user_id: Option<Id>,
    pub author_name: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ticket {
    pub id: Id,
    pub board_id: Id,
    pub space_id: Id,
    pub number: i64,
    #[serde(rename = "ref")]
    pub ref_: String,
    pub title: String,
    pub description: Option<String>,
    pub status: TicketStatus,
    pub priority: TicketPriority,
    pub assignee_bot_id: Option<Id>,
    pub created_by_bot_id: Option<Id>,
    pub created_by_user_id: Option<Id>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_at: Option<Option<String>>,
}

pub fn ticket_in_scope(ticket: &Ticket, scope: TicketListScope) -> bool {
    if ticket.archived_at.is_some() {
        return scope == TicketListScope::Archived;
    }
    scope == TicketListScope::Board
        || (scope == TicketListScope::Open && !is_ticket_completed_status(ticket.status))
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTicketsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<TicketListScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TicketStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListTicketsOutput {
    pub tickets: Vec<Ticket>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTicketInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
}

fn default_ticket_priority() -> TicketPriority {
    TicketPriority::Normal
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTicketInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<Id>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_ticket_priority")]
    pub priority: TicketPriority,
    pub assignee_bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTicketInput {
    pub id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub priority: Option<Option<TicketPriority>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TicketStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_bot_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoveTicketInput {
    pub id: Id,
    pub status: TicketStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentTicketInput {
    pub ticket_id: Id,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarEntrySource {
    Collection,
    Routine,
    Meeting,
    MeetingBooking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarEntryStatus {
    Planned,
    Done,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEntry {
    pub id: String,
    pub source: CalendarEntrySource,
    pub title: String,
    pub starts_at: IsoDate,
    pub ends_at: Option<IsoDate>,
    pub all_day: bool,
    pub status: Option<CalendarEntryStatus>,
    pub notes: Option<String>,
    pub editable: bool,
    pub collection_id: Option<Id>,
    pub record_id: Option<Id>,
    pub routine_id: Option<Id>,
    pub bot_id: Option<Id>,
    pub meeting_session_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarRangeInput {
    pub from: IsoDate,
    pub to: IsoDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_cancelled: Option<bool>,
}

fn default_planned() -> CalendarEntryStatus {
    CalendarEntryStatus::Planned
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCalendarEntryInput {
    pub title: String,
    pub starts_at: IsoDate,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ends_at: Option<Option<IsoDate>>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub notes: Option<Option<String>>,
    #[serde(default = "default_planned")]
    pub status: CalendarEntryStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCalendarEntryInput {
    pub record_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<IsoDate>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ends_at: Option<Option<IsoDate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_day: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub notes: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<CalendarEntryStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteCalendarEntryInput {
    pub record_id: Id,
}

pub const CALENDAR_COLLECTION_KIND: &str = "calendar";
pub const COLLECTION_NAME_MAX_LENGTH: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageIconColor {
    Blue,
    Indigo,
    Purple,
    Pink,
    Red,
    Orange,
    Yellow,
    Green,
    Teal,
    Gray,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionFieldType {
    Text,
    Number,
    Select,
    MultiSelect,
    Boolean,
    Date,
    Url,
    Email,
    Phone,
    Relation,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionFieldOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionField {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: CollectionFieldType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<CollectionFieldOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_collection_id: Option<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionViewType {
    Table,
    Board,
    Calendar,
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionSortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionView {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub view_type: CollectionViewType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by_field_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_by_field_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_direction: Option<CollectionSortDirection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_field_ids: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionRecordKeyKind {
    Email,
    Phone,
    Domain,
    Handle,
    Source,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionRecordKeyInput {
    pub kind: CollectionRecordKeyKind,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    pub id: Id,
    pub space_id: Id,
    pub name: String,
    pub icon: Option<String>,
    pub icon_color: Option<PageIconColor>,
    pub created_by_bot_id: Option<Id>,
    pub created_by_user_id: Option<Id>,
    pub member_user_id: Option<Id>,
    pub kind: Option<String>,
    pub fields: Vec<CollectionField>,
    pub views: Vec<CollectionView>,
    pub archived_at: Option<IsoDate>,
    pub created_at: IsoDate,
    pub updated_at: IsoDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
}

pub type CollectionRecordValues = BTreeMap<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionRelationDirection {
    Outgoing,
    Incoming,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRecordRelationLink {
    pub field_id: String,
    pub direction: CollectionRelationDirection,
    pub record_id: Id,
    pub collection_id: Id,
    pub collection_name: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRecordActivity {
    pub id: Id,
    pub record_id: Id,
    pub kind: String,
    pub source_id: String,
    pub occurred_at: IsoDate,
    pub created_at: IsoDate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRecord {
    pub id: Id,
    pub collection_id: Id,
    pub space_id: Id,
    pub values: CollectionRecordValues,
    pub starts_at: Option<IsoDate>,
    pub ends_at: Option<IsoDate>,
    pub all_day: bool,
    pub keys: Vec<CollectionRecordKeyInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relations: Option<Vec<CollectionRecordRelationLink>>,
    pub created_by_bot_id: Option<Id>,
    pub created_by_user_id: Option<Id>,
    pub archived_at: Option<IsoDate>,
    pub created_at: IsoDate,
    pub updated_at: IsoDate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCollectionInput {
    pub name: String,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon_color: Option<Option<PageIconColor>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub kind: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_only: Option<bool>,
    pub fields: Vec<CollectionField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<Vec<CollectionView>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCollectionInput {
    pub collection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon_color: Option<Option<PageIconColor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<CollectionField>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<Vec<CollectionView>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListCollectionRecordsInput {
    pub collection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveCollectionRecordInput {
    pub collection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<Id>,
    pub values: CollectionRecordValues,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub starts_at: Option<Option<IsoDate>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ends_at: Option<Option<IsoDate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_day: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<CollectionRecordKeyInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relations: Option<BTreeMap<String, Vec<Id>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unarchive: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveCollectionRecordInput {
    pub collection_id: Id,
    pub record_id: Id,
    #[serde(default = "default_true")]
    pub archived: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailFolder {
    Inbox,
    Unread,
    Sent,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailProviderKind {
    Bot,
    Gmail,
    Outlook,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMailbox {
    pub id: Id,
    pub provider: MailProviderKind,
    pub address: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_avatar_set: Option<String>,
    pub unread_count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailLabel {
    pub id: Id,
    pub mailbox_id: Id,
    pub name: String,
    pub color: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAttachment {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
    pub id: Id,
    pub thread_id: Id,
    pub mailbox_id: Id,
    pub message_id: Option<String>,
    pub references: Vec<String>,
    pub from_address: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub text: String,
    pub sent: bool,
    pub verified: bool,
    pub read_at: Option<String>,
    pub archived_at: Option<String>,
    pub received_at: String,
    pub attachments: Vec<MailAttachment>,
    pub label_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailThreadSummary {
    pub id: Id,
    pub mailbox_id: Id,
    pub subject: String,
    pub snippet: String,
    pub from_address: String,
    pub from_name: String,
    pub participants: Vec<String>,
    pub last_message_id: Id,
    pub last_message_at: String,
    pub message_count: i64,
    pub unread: bool,
    pub archived: bool,
    pub has_sent: bool,
    pub has_attachments: bool,
    pub label_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailThreadDetail {
    pub id: Id,
    pub mailbox_id: Id,
    pub subject: String,
    pub messages: Vec<MailMessage>,
    pub labels: Vec<MailLabel>,
}

fn default_inbox() -> MailFolder {
    MailFolder::Inbox
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListMailThreadsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox_id: Option<Id>,
    #[serde(default = "default_inbox")]
    pub folder: MailFolder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListMailThreadsOutput {
    pub threads: Vec<MailThreadSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetMailThreadInput {
    pub mailbox_id: Id,
    pub thread_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMailThreadStateInput {
    pub mailbox_id: Id,
    pub thread_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_message_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

/// `to`/`cc` entries mirror bots/bot-email.ts BotEmailRecipientSchema (email strings).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMailInput {
    pub mailbox_id: Id,
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to_message_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SendMailOutput {
    pub id: Id,
    pub thread_id: Id,
    pub message_id: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMailLabelInput {
    pub mailbox_id: Id,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteMailLabelInput {
    pub mailbox_id: Id,
    pub label_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMailThreadLabelsInput {
    pub mailbox_id: Id,
    pub thread_id: Id,
    pub label_ids: Vec<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageVisibility {
    Private,
    People,
    Link,
}

pub const PAGE_TITLE_MAX_LENGTH: usize = 200;
pub const PAGE_LIST_MAX_LIMIT: usize = 60;
pub const PAGE_SOURCE_MAX_BYTES: usize = 256 * 1024;
pub const PAGE_IMAGES_MAX: usize = 24;
pub const SHARED_PAGE_PATH_PREFIX: &str = "/api/v1/pages/shared/";

/// Page images map: image name -> artifact id.
pub type PageImages = BTreeMap<String, Id>;

/// page-reader-state.ts PageStateSchema.
pub type PageState = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSummary {
    pub id: Id,
    pub title: String,
    pub bot_id: Option<Id>,
    pub group_id: Option<Id>,
    pub visibility: PageVisibility,
    pub current_version: i64,
    pub pinned: bool,
    pub icon: Option<String>,
    pub icon_color: Option<PageIconColor>,
    pub created_at: IsoDate,
    pub updated_at: IsoDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageAbility {
    Ask,
    Notify,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageOwner {
    pub name: String,
    pub image: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageDetail {
    #[serde(flatten)]
    pub summary: PageSummary,
    pub version: i64,
    pub code: String,
    pub images: PageImages,
    pub abilities: Vec<PageAbility>,
    pub owner: PageOwner,
    pub share_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader_state: Option<PageState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedPage {
    pub title: String,
    pub code: String,
    pub images: PageImages,
    pub version: i64,
    pub updated_at: IsoDate,
}

pub const PAGE_ASK_MAX_LENGTH: usize = 2_000;
pub const PAGE_ANSWER_MAX_LENGTH: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageAskInput {
    pub text: String,
    #[serde(rename = "clientNonce")]
    pub client_nonce: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageAskEvent {
    Working,
    Answer { text: String },
    Failed { message: String },
}

pub const PAGE_LIVE_SOURCES_MAX: usize = 8;
pub const PAGE_SOURCE_ID_MAX_LENGTH: usize = 64;
pub const PAGE_LIVE_ARGS_MAX_BYTES: usize = 8_192;
pub const PAGE_LIVE_RESULT_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageLiveBinding {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_seconds: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSourceReadInput {
    pub page_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    pub source_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAppSourceBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    pub source_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageSourceTickType {
    Tick,
    Heartbeat,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSourceTick {
    #[serde(rename = "type")]
    pub tick_type: PageSourceTickType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_seconds: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageSourceRead {
    pub value: Value,
    #[serde(rename = "asOf")]
    pub as_of: IsoDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageSourceError {
    NotConnected,
    Forbidden,
    TooLarge,
    RateLimited,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageRevisionStatus {
    Pending,
    Ready,
    Published,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageReview {
    pub id: Id,
    pub title: String,
    pub code: String,
    pub images: PageImages,
    pub current_version: i64,
    pub version: i64,
    pub owner: bool,
    pub can_request_revision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader_state: Option<PageState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageGrant {
    pub id: Id,
    pub email: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCommentRevision {
    pub id: Id,
    pub status: PageRevisionStatus,
    pub result_version: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageComment {
    pub id: Id,
    pub version: i64,
    pub section: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_occurrence: Option<i64>,
    pub body: String,
    pub author: Option<String>,
    pub mine: bool,
    pub created_at: IsoDate,
    pub resolved_at: Option<IsoDate>,
    pub revision: Option<PageCommentRevision>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageAccessInput {
    #[serde(rename = "pageId")]
    pub page_id: Id,
}

pub const PAGE_APP_API_PATH: &str = "/api/v1/page-app";
pub const PAGE_APP_TOKEN_PREFIX: &str = "rkpa_";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAppView {
    pub app_id: Id,
    pub page: PageDetail,
    pub approved: Vec<PageAbility>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageAppStateBody {
    pub values: PageState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageAppAbilitiesBody {
    pub abilities: Vec<PageAbility>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAppInstallInput {
    pub page_id: Id,
    pub abilities: Vec<PageAbility>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAppInstall {
    pub app_id: Id,
    pub token: String,
    pub title: String,
    pub icon: Option<String>,
    pub icon_color: Option<PageIconColor>,
}

pub const PAGE_WEB_APP_SPACE_PARAM: &str = "space";

pub fn page_web_app_path(page_id: &str) -> String {
    format!("/page/{page_id}")
}

pub fn page_web_app_url(page_id: &str, space_id: Option<&str>) -> String {
    match space_id {
        Some(space) => format!("{}?space={space}", page_web_app_path(page_id)),
        None => page_web_app_path(page_id),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarPinPage {
    pub id: Id,
    pub title: String,
    pub icon: Option<String>,
    pub icon_color: Option<PageIconColor>,
    pub bot_id: Option<Id>,
    pub group_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarPinCollection {
    pub id: Id,
    pub name: String,
    pub icon: Option<String>,
    pub icon_color: Option<PageIconColor>,
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarPinTargetInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarPin {
    pub id: Id,
    pub page_id: Option<Id>,
    pub collection_id: Option<Id>,
    pub position: f64,
    pub created_at: IsoDate,
    pub page: Option<SidebarPinPage>,
    pub collection: Option<SidebarPinCollection>,
}

/// A point on a picture as fractions of width and height: `[x, y]`.
pub type ImageMarkPoint = (f64, f64);

pub const IMAGE_MARKS_MAX: usize = 20;
pub const IMAGE_MARK_NOTE_MAX_LENGTH: usize = 500;
pub const IMAGE_MARK_COLOR: &str = "#ff3b30";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageMark {
    Stroke {
        points: Vec<ImageMarkPoint>,
    },
    Box {
        from: ImageMarkPoint,
        #[serde(rename = "to")]
        to_: ImageMarkPoint,
    },
    Pin {
        at: ImageMarkPoint,
    },
}

/// artifacts-rpc.ts inputs/outputs beyond the domain schemas above.
/// `threadTarget` fields (threads/thread-send.ts, sibling-owned) are captured
/// opaquely via flatten so JSON field names survive the round-trip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSpaceArtifactsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_by_bots: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSpaceArtifactsOutput {
    pub items: Vec<ArtifactWithVersionCount>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListVersionsInput {
    pub family_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateArtifactInput {
    #[serde(flatten)]
    pub target: Map<String, Value>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub mime_type: String,
    pub content_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetArtifactInput {
    #[serde(flatten)]
    pub target: Map<String, Value>,
    pub artifact_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkUpArtifactInput {
    #[serde(flatten)]
    pub target: Map<String, Value>,
    pub artifact_id: Id,
    pub marks: Vec<ImageMark>,
    pub client_nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactIdInput {
    #[serde(rename = "artifactId")]
    pub artifact_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PagesListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PagesListOutput {
    pub items: Vec<PageSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageGetInput {
    pub page_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRenameInput {
    pub page_id: Id,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSetVisibilityInput {
    pub page_id: Id,
    pub visibility: PageVisibility,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSetVisibilityOutput {
    pub visibility: PageVisibility,
    pub share_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PagePinInput {
    pub page_id: Id,
    pub pinned: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageIdOnlyInput {
    #[serde(rename = "pageId")]
    pub page_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAskRpcInput {
    #[serde(flatten)]
    pub ask: PageAskInput,
    pub page_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageReviewsListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageReviewListItem {
    pub id: Id,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageReviewsListOutput {
    pub items: Vec<PageReviewListItem>,
    pub next_cursor: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageReviewGetInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageGrantEmailInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub email: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageGrantRevokeInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub grant_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCommentsInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCommentsOutput {
    pub items: Vec<PageComment>,
    pub next_cursor: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCommentCreateInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub submission_id: String,
    pub version: i64,
    pub section: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_occurrence: Option<i64>,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageCommentCreateOutput {
    pub id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCommentResolveInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub comment_id: Id,
    pub resolved: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAskRevisionInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub comment_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageDraftInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub request_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageDraftOutput {
    pub code: String,
    pub images: PageImages,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageImageInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub version: i64,
    pub image_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageImageSource {
    pub src: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PagePublishOutput {
    pub version: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSaveStateInput {
    #[serde(flatten)]
    pub access: PageAccessInput,
    pub values: PageState,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinsListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_collections: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinsReorderInput {
    #[serde(rename = "pinIds")]
    pub pin_ids: Vec<Id>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionsListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_archived: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionIdInput {
    #[serde(rename = "collectionId")]
    pub collection_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionArchiveInput {
    pub collection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRecordRefInput {
    pub collection_id: Id,
    pub record_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MailboxIdInput {
    #[serde(rename = "mailboxId")]
    pub mailbox_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMailThreadStateOutput {
    pub thread_id: Id,
    pub updated: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageAppRemoveInput {
    #[serde(rename = "appId")]
    pub app_id: Id,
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
    fn ticket_and_page_round_trip() {
        let json = r#"{"id":"t1","boardId":"b1","spaceId":"s1","number":7,"ref":"RK-7","title":"Fix","description":null,"status":"todo","priority":"normal","assigneeBotId":"bot1","createdByBotId":null,"createdByUserId":"u1","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","completedAt":null}"#;
        let wire = round_trip(serde_json::from_str::<Ticket>(json).unwrap());
        assert!(wire.contains(r#""ref":"RK-7""#), "{wire}");
        assert_eq!(parse_ticket_ref("rk-12", None), Some(("RK".into(), 12)));
        assert_eq!(ticket_ref("RK", 12), "RK-12");
        let page: PageSummary = serde_json::from_str(
            r#"{"id":"p1","title":"Doc","botId":null,"groupId":null,"visibility":"private","currentVersion":2,"pinned":false,"icon":null,"iconColor":null,"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        round_trip(page);
    }

    #[test]
    fn artifact_mail_collection_and_marks_round_trip() {
        let artifact: Artifact = serde_json::from_str(
            r#"{"id":"a1","botId":"b1","groupId":null,"runId":null,"name":"f.txt","description":null,"mimeType":"text/plain","size":3,"version":1,"createdAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        round_trip(artifact);
        let thread: MailThreadSummary = serde_json::from_str(
            r#"{"id":"th1","mailboxId":"m1","subject":"Hi","snippet":"x","fromAddress":"a@x.com","fromName":"A","participants":[],"lastMessageId":"msg1","lastMessageAt":"2026-01-01T00:00:00Z","messageCount":1,"unread":true,"archived":false,"hasSent":false,"hasAttachments":false,"labelIds":[]}"#,
        )
        .unwrap();
        round_trip(thread);
        let mark: ImageMark = serde_json::from_str(r#"{"kind":"pin","at":[0.5,0.25]}"#).unwrap();
        let wire = round_trip(mark);
        assert!(wire.contains(r#""at":[0.5,0.25]"#), "{wire}");
    }
}
