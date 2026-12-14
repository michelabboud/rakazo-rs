# Meetings, calendars, voice and calls

19 packages: 1 × A, 9 × B, 9 × C. Paths of TS files in the packages are relative to `/home/michel/projects/rakazo`.

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| MTG-1 | Named leases and transaction locks | B | 420 | nothing |
| MTG-2 | Calendar of a space | A | 800 | MEM-1, MEM-2; not beside a pages package that edits the `artifacts` contract |
| MTG-3 | Past meetings, transcripts, sharing | B | 900 | MEM-1 |
| MTG-4 | Meeting links, provider client, media address | B | 1,200 | none |
| MTG-5 | Join, leave, provider events, job `meeting.work` | B | 1,300 | MTG-1, 3, 4 |
| MTG-6 | Questions about a meeting, meeting tool of a bot | B | 700 | MTG-3, TOOL-1, MOD-1, MOD-13 |
| MTG-7 | Connecting a person's meeting calendar | C | 1,200 | MTG-1, 4 |
| MTG-8 | Calendar sync and bookings | C | 1,400 | MTG-1, 5, 7 |
| MTG-9 | Upcoming meetings, choosing and skipping | B | 450 | MTG-8 |
| MTG-10 | Calendars and reminders on the person's phone | C | 1,150 | TOOL-1, MEM-1; TOOL-5 for writing |
| MTG-11 | Clients of the voice services | B | 1,300 | MOD-2 |
| MTG-12 | Voice connections and choices | C | 1,300 | MTG-11, ACC-1, MOD-8 |
| MTG-13 | Speaking, dictation, operator's costs | C | 900 | MTG-12, BIL-10, BIL-14, ACC-7, MOD-1, MOD-13 |
| MTG-14 | A bot calls the person in a chat | B | 1,400 | TOOL-1, TOOL-2, skills area |
| MTG-15 | Ringing the person's phones | C | 900 | MTG-14, decision 3 |
| MTG-16 | Telephone calls: rows, limits, provider, tools | C | 1,450 | MTG-1, 12, TOOL-1, 2, 5 |
| MTG-17 | The voice on a telephone call | C | 1,300 | MTG-13, 16, decision 2 |
| MTG-18 | The bot's camera page and voice in a meeting | C | 900 | MTG-1, 3, 4, 12, 13, MOD-1, MOD-13, billing |
| MTG-19 | Calendar tool of a bot | B | 250 | MTG-2, TOOL-1, TOOL-5 |

Independent lines: **a** 1 → 3 and 4 → 5 → 7 → 8 → 9 · **b** 2 → 19 · **c** 11 → 12 → 13 → 18 · **d** 14 → 15 · **e** 16 → 17 (after 12) · 6 and 10 after the tool framework.
One after the other because of shared files: 3, 5, 6 (`rpc_meetings_pg.rs`); 7, 8, 9 (`rpc_meeting_calendar_pg.rs`, `meeting_calendar_http.rs`); 12, 13 (`rpc_voice_pg.rs`); 12, 13, 16 (route lines in `rpc_voice2.rs`); 10, 14 (route lines in `rpc_threads2.rs`); 2, 6, 14 (route lines in `rpc_registry_fill.rs`); 11, 17 (`crates/adapters/src/voice/`).

## Where everything is

| Procedure, route, job, tool | Package |
|---|---|
| `calendar/range`, `createEntry`, `updateEntry`, `deleteEntry` | MTG-2 |
| Tool `workspace_calendar` | MTG-19 |
| `meetings/list`, `transcript`, `shareTranscript`, `deleteTranscript` | MTG-3 |
| `meetings/join`, `leave`; `POST /api/meetings/events`; job `meeting.work` with join, leave, expire, reconcile, transcript, transcript-check, cleanup | MTG-5 |
| `meetings/ask`; tool `read_meeting_transcript` | MTG-6 |
| `meetingCalendar/status`, `begin`, `complete`; `GET /api/meetings/calendar/oauth/desktop`, `GET /api/meetings/calendar/oauth/callback` | MTG-7 |
| `meetingCalendar/disconnect`; `POST /api/meetings/calendar/webhook`; job `meeting.calendar-sync` | MTG-8 |
| `meetingCalendar/upcoming`, `select`, `skip`, `removeSeries` | MTG-9 |
| `threads/nativeCalendarPending`, `nativeCalendarClaim`, `nativeCalendarResult`; tools `list_calendars`, `list_calendar_events`, `create_calendar_event`, `list_reminders`, `create_reminder`, `complete_reminder` | MTG-10 |
| `voice/catalog`, `status`, `credentials`, `connect`, `disconnect`, `setVoice`, `setSpeechModel`, `voices`, `models` | MTG-12 |
| `voice/prepare`; `POST /api/voice/speak`, `POST /api/voice/transcribe` | MTG-13 |
| `threads/answerCall`, `confirmCallAnswer`, `releaseCallAnswer`, `declineCall`, `endCall`; `notifications/subscribeCalls`, `declineIncomingCall`; job `call.expire`; tools `call_user`, `end_call` | MTG-14 |
| `notifications/registerCallPush` | MTG-15 |
| `phoneCalls/transcript`, `end`, `say`; `POST /api/phone-calls/events`, `POST /api/phone-calls/inbound`; job `phone_call.recover`; tools `place_call`, `read_phone_call` | MTG-16 |
| WebSocket `GET /api/phone-calls/media` | MTG-17 |
| `GET /api/meetings/media`, `/tile.css`, `/mark.webp`, `/bridge.js`, `/audio-worklet.js`, `/session`; `POST /api/meetings/media/status`, `/turn` | MTG-18 |
| No procedure of their own | MTG-1, MTG-4, MTG-11 |

## Already works

Nothing of this area works on PostgreSQL. Existing Rust that is right but connected to nothing is named in "Today in Rust" of each package.

## Handed over

| What | To |
|---|---|
| Tools `collections`, `save_collection` | MEM-16 |
| Calendars of connected accounts behind the six calendar tools (trait `ConnectedCalendars` of MTG-10) | connections area |
| Calling `transcribe_inbound` (MTG-13) for voice messages | messaging area |
| `notifications/*` except the three above; `devices/phone` | account area |
| `POST /api/v1/phone/webhook` (text messages) | messaging area |
| Calling MTG-15's `end_session` at sign-out | sign-in area |
| Calling MTG-5's clean-up and MTG-8's `disconnect_scope` when a member leaves, or a bot, account or space goes | ORG-6, ORG-7, ORG-22 (they name these calls) |
| A space's own voice settings on and off | ACC-6 |
| Granting and withdrawing `ai_data_consents` | ACC-7 |
| The plan's speech allowance; the rows of `speech_costs` | BIL-10, BIL-14 |
| Confirming an operator's speech cost (no caller in TS either; BIL-14 delivers the function) | administration area |
| Check whether a chat is teaching a skill (used in MTG-14) | skills area |

## Decisions before the runs

1. **Migration**: none is needed. The base schema, an export of the TS database, has the sequence `leases_fence_seq`, the foreign keys, the partial indexes and the triggers. It must be in main before any package of this area starts.
2. **WebSockets**: the `ws` feature of axum and a client package. Blocks MTG-17, and `place_call` in practice.
3. **HTTP/2**: Apple's call push needs it; the workspace's `reqwest` is built without it. Blocks that half of MTG-15.
4. **Departure of a member**: the trigger of the base schema marks the calendar connection, but gives the Rust worker no job. Rust code that removes a member calls MTG-8's `disconnect_scope` (ORG-6, ORG-7 and ORG-20 do). For every other way, such as a cascade, MTG-8 looks for marked connections every minute and queues them (N29).
5. **Chat send**: MTG-10 needs two columns in the message insert of `bins/api/src/store_pg.rs`. Nobody else may change that statement at the same time.
6. **Both servers on one database**: leases and transaction locks use the same keys as TS. The job queues are separate: for each job name exactly one of the two workers may be responsible.
