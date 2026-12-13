//! Port of `packages/core/src/runs/run-state.ts`.
//! Source: ~/projects/rakazo/packages/core/src/runs/run-state.ts
//!
//! The run lifecycle state machine: status groups (working / waiting /
//! active / queue-holding), the legal-transition table, conversational-run
//! and steering rules, helper-card state, and the lease fence counter.
//! Trigger arguments mirror the TS `string | null | undefined` parameters
//! as `Option<&str>`; status arguments use the contracts `RunStatus`.

use std::time::SystemTime;

pub use rakazo_contracts::ids::RunStatus;
use thiserror::Error;

/// Runs the bot is working on, which the chat shows as working.
pub const WORKING_RUN_STATUSES: &[RunStatus] =
    &[RunStatus::Queued, RunStatus::Leased, RunStatus::Running];

/// Runs paused on the user: an answer, an approval, or a computer takeover.
/// Their card is the state.
pub const WAITING_ON_USER_RUN_STATUSES: &[RunStatus] =
    &[RunStatus::WaitingInput, RunStatus::WaitingTakeover];

/// Working plus waiting-on-user: every run that has not finished.
pub const ACTIVE_RUN_STATUSES: &[RunStatus] = &[
    RunStatus::Queued,
    RunStatus::Leased,
    RunStatus::Running,
    RunStatus::WaitingInput,
    RunStatus::WaitingTakeover,
];

/// Runs that hold new work in the queue. A pending card holds no compute.
/// Mirrors `ACTIVE_RUN_STATUSES` without `waiting_input`, order preserved.
pub const QUEUE_HOLDING_RUN_STATUSES: &[RunStatus] = &[
    RunStatus::Queued,
    RunStatus::Leased,
    RunStatus::Running,
    RunStatus::WaitingTakeover,
];

/// Terminal statuses (TS `TERMINAL`): a run leaves `failed` only to retry.
pub const TERMINAL_RUN_STATUSES: &[RunStatus] = &[
    RunStatus::Completed,
    RunStatus::Failed,
    RunStatus::Cancelled,
];

/// Client-nonce prefix for the follow-up a run starts when an app button
/// connects a computer (TS `APP_CONNECTION_FOLLOW_UP_NONCE_PREFIX`).
pub const APP_CONNECTION_FOLLOW_UP_NONCE_PREFIX: &str = "app-connected:";

/// Turns that wait for their chat to be free instead of joining the run
/// working in it.
pub const CHAT_WAITING_RUN_TRIGGERS: &[&str] = &["routine", "bot_message"];

/// Background triggers do internal work that must not leak into the chat:
/// the sidebar must not show them as activity and the bot transcript must
/// not render their steps/text. Ticket work reports through board comments
/// and its status. Existing ask and approval cards can still request input.
pub const BACKGROUND_RUN_TRIGGERS: &[&str] = &["tickets"];

/// Turns started by a person talking to the bot right now, who is waiting
/// for its answer.
pub const PERSON_RUN_TRIGGERS: &[&str] = &["user", "follow_up", "reaction", "messaging"];

/// Triggers that carry their own prompt and must not take a user message
/// as steering (TS `NON_CONVERSATIONAL_RUN_TRIGGERS`).
const NON_CONVERSATIONAL_RUN_TRIGGERS: &[&str] = &[
    "routine",
    "webhook",
    "created",
    "tickets",
    "bot_message",
    "helper",
];

/// Whether a run is the app-connection follow-up: a `follow_up` turn whose
/// client nonce carries the app-connected prefix.
pub fn is_app_connection_follow_up(trigger: &str, client_nonce: Option<&str>) -> bool {
    trigger == "follow_up"
        && client_nonce
            .is_some_and(|nonce| nonce.starts_with(APP_CONNECTION_FOLLOW_UP_NONCE_PREFIX))
}

/// Whether a trigger is background work that stays out of the chat.
pub fn is_background_run_trigger(trigger: Option<&str>) -> bool {
    BACKGROUND_RUN_TRIGGERS.contains(&trigger.unwrap_or(""))
}

/// The legal run-status moves (TS `allowed`, copied exactly, in TS order).
/// A queued schedule can complete by handing off to the run already
/// working in its chat as steering; a failed run may only retry to queued.
pub const ALLOWED_TRANSITIONS: &[(RunStatus, &[RunStatus])] = &[
    (
        RunStatus::Queued,
        &[
            RunStatus::Leased,
            RunStatus::Completed,
            RunStatus::Cancelled,
        ],
    ),
    (
        RunStatus::Leased,
        &[RunStatus::Running, RunStatus::Queued, RunStatus::Cancelled],
    ),
    (
        RunStatus::Running,
        &[
            RunStatus::WaitingInput,
            RunStatus::WaitingTakeover,
            RunStatus::Completed,
            RunStatus::Failed,
            RunStatus::Cancelled,
            RunStatus::Leased,
            RunStatus::Queued,
        ],
    ),
    (
        RunStatus::WaitingInput,
        &[RunStatus::Queued, RunStatus::Leased, RunStatus::Cancelled],
    ),
    (
        RunStatus::WaitingTakeover,
        &[RunStatus::Queued, RunStatus::Leased, RunStatus::Cancelled],
    ),
    (RunStatus::Completed, &[]),
    (RunStatus::Failed, &[RunStatus::Queued]),
    (RunStatus::Cancelled, &[]),
];

/// Wire name of a status, as in the contracts Zod enum.
pub fn status_name(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Leased => "leased",
        RunStatus::Running => "running",
        RunStatus::WaitingInput => "waiting_input",
        RunStatus::WaitingTakeover => "waiting_takeover",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

pub fn status_from_name(name: &str) -> Option<RunStatus> {
    ALLOWED_TRANSITIONS
        .iter()
        .map(|(status, _)| *status)
        .find(|status| status_name(*status) == name)
}

/// The statuses a run in `from` may move to, in TS table order.
pub fn allowed_transitions(from: RunStatus) -> &'static [RunStatus] {
    ALLOWED_TRANSITIONS
        .iter()
        .find(|(status, _)| *status == from)
        .map_or(&[], |(_, targets)| targets)
}

/// Whether a run may move from `from` to `to`.
pub fn can_transition(from: RunStatus, to: RunStatus) -> bool {
    allowed_transitions(from).contains(&to)
}

/// The statuses a run may move to `to` from, for the `where` of a write
/// that sets its status (TS `runStatusSources`, returning the `in` list).
pub fn run_status_sources(to: RunStatus) -> Vec<RunStatus> {
    ALLOWED_TRANSITIONS
        .iter()
        .filter(|(_, targets)| targets.contains(&to))
        .map(|(status, _)| *status)
        .collect()
}

/// An illegal run-status move. The message matches the TS error exactly:
/// `Illegal run transition <from> -> <to>`.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("Illegal run transition {from} -> {to}")]
pub struct IllegalRunTransition {
    pub from: &'static str,
    pub to: &'static str,
}

/// Assert a legal move, mirroring TS `assertTransition`.
pub fn assert_transition(from: RunStatus, to: RunStatus) -> Result<(), IllegalRunTransition> {
    if can_transition(from, to) {
        Ok(())
    } else {
        Err(IllegalRunTransition {
            from: status_name(from),
            to: status_name(to),
        })
    }
}

/// Whether a status is active (working or waiting on the user).
pub fn is_active(status: RunStatus) -> bool {
    ACTIVE_RUN_STATUSES.contains(&status)
}

/// Whether a status-name is one the bot is working on. Mirrors the TS
/// `string | null | undefined` parameter as `Option<&str>`.
pub fn is_run_working(status: Option<&str>) -> bool {
    matches!(status, Some("queued" | "leased" | "running"))
}

/// One run as [`working_routine_name`] reads it (TS object argument).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingRoutineRun<'a> {
    pub status: &'a str,
    pub bot_id: Option<&'a str>,
    pub trigger: Option<&'a str>,
    pub routine_name: Option<&'a str>,
}

/// Name the routine only when it is the one run in progress for one bot:
/// exactly one `running` run, a routine trigger, and no other bot working.
pub fn working_routine_name(runs: &[WorkingRoutineRun<'_>]) -> Option<String> {
    let running: Vec<&WorkingRoutineRun<'_>> =
        runs.iter().filter(|run| run.status == "running").collect();
    if running.len() != 1 {
        return None;
    }
    let run = running[0];
    if run.trigger != Some("routine") {
        return None;
    }
    let other_bot_working = runs
        .iter()
        .any(|candidate| is_run_working(Some(candidate.status)) && candidate.bot_id != run.bot_id);
    if other_bot_working {
        return None;
    }
    let name = run.routine_name?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Whether a status-name is paused on the user (same parameter as
/// [`is_run_working`]).
pub fn is_run_waiting_on_user(status: Option<&str>) -> bool {
    matches!(status, Some("waiting_input" | "waiting_takeover"))
}

/// Whether a status is terminal: completed, failed, or cancelled.
pub fn is_terminal(status: RunStatus) -> bool {
    TERMINAL_RUN_STATUSES.contains(&status)
}

/// One run as [`can_retry_run`] reads it (TS object argument).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryableRun<'a> {
    pub status: &'a str,
    pub trigger: Option<&'a str>,
    pub user_id: Option<&'a str>,
    pub retryable: bool,
}

/// A failed reply to a typed message, which its sender can run again.
pub fn can_retry_run(run: Option<&RetryableRun<'_>>, user_id: Option<&str>) -> bool {
    let Some(run) = run else {
        return false;
    };
    let Some(user_id) = user_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    run.status == "failed"
        && run.trigger == Some("user")
        && run.retryable
        && run.user_id == Some(user_id)
}

/// A helper the bot started in the background (TS `BACKGROUND_HELPER_TRIGGER`).
pub const BACKGROUND_HELPER_TRIGGER: &str = "helper";

/// The trigger of the run a background helper's result comes back as.
pub const HELPER_RESULT_TRIGGER: &str = "helper_result";

/// The result a stopped background helper's card settles with, beside
/// status "failed".
pub const STOPPED_HELPER_RESULT: &str = "stopped";

/// How a helper card reads (TS `helperCardState` return value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperCardState {
    pub stopped: bool,
    pub failed: bool,
    pub body: String,
}

/// A stopped helper settles as failed but did not fail, and shows no body;
/// otherwise the body is its result, or its progress while it works.
pub fn helper_card_state(
    status: &str,
    result: Option<&str>,
    progress: Option<&str>,
) -> HelperCardState {
    let stopped = status == "failed" && result == Some(STOPPED_HELPER_RESULT);
    let body = if stopped {
        String::new()
    } else {
        match result {
            Some(result) if !result.is_empty() => result.to_string(),
            _ => progress.unwrap_or("").to_string(),
        }
    };
    HelperCardState {
        stopped,
        failed: status == "failed" && !stopped,
        body,
    }
}

/// One branch of the TS `computerUsingRuns` Prisma `OR` filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputerUsingRunsCondition {
    /// `{ trigger: { not: "helper" } }`
    TriggerNot(&'static str),
    /// `{ computerUseStartedAt: { not: null }, leaseExpiresAt: { gt: now } }`
    ComputerUseStarted { lease_expires_after: SystemTime },
}

/// Typed mirror of the TS `computerUsingRuns` filter: a helper only holds
/// up computer operations after a worker claimed that computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerUsingRunsFilter {
    pub or: Vec<ComputerUsingRunsCondition>,
}

pub fn computer_using_runs(now: SystemTime) -> ComputerUsingRunsFilter {
    ComputerUsingRunsFilter {
        or: vec![
            ComputerUsingRunsCondition::TriggerNot(BACKGROUND_HELPER_TRIGGER),
            ComputerUsingRunsCondition::ComputerUseStarted {
                lease_expires_after: now,
            },
        ],
    }
}

/// Prompt of a run created to answer messages that waited behind another turn.
pub const STEERING_CONTINUATION_PROMPT: &str = "Respond to the user's steering context.";

/// Whether a run reads its chat's whole history from this trigger alone.
/// The creation intro reads none; a routine reads only what its owner and
/// this bot said, as its routine allows.
pub fn run_reads_thread_history(trigger: Option<&str>) -> bool {
    trigger != Some("created") && trigger != Some("routine")
}

/// Whether a run's turn is part of the thread's conversation and may take
/// user steering.
pub fn is_conversational_run(trigger: Option<&str>) -> bool {
    !NON_CONVERSATIONAL_RUN_TRIGGERS.contains(&trigger.unwrap_or(""))
}

/// Whether a message joins a busy run as steering. A webhook delivery
/// never does, nothing steers a non-conversational run, and a connected
/// chat's message steers only a run started from a connected chat in the
/// same channel (or both in the bot's direct chat, both channel ids
/// absent); otherwise it waits for its own run.
pub fn message_steers_run(
    message_trigger: &str,
    run_trigger: Option<&str>,
    message_channel_id: Option<&str>,
    run_channel_id: Option<&str>,
) -> bool {
    if message_trigger == "webhook" || !is_conversational_run(run_trigger) {
        return false;
    }
    message_trigger != "messaging"
        || (run_trigger == Some("messaging") && message_channel_id == run_channel_id)
}

/// A takeover wait holds only a conversational message it can take as
/// steering. Any other message passes it and gets its own run; the
/// dispatcher then ends a wait the user has not acted on so that run can
/// start. `steerable` is false for messages that would not steer this run
/// (see [`message_steers_run`]); TS defaults it to true.
pub fn message_bypasses_takeover_wait(
    status: Option<&str>,
    trigger: Option<&str>,
    steerable: bool,
) -> bool {
    status == Some("waiting_takeover") && !(steerable && is_conversational_run(trigger))
}

/// The next lease fence generation for a run (TS `nextFence`).
pub fn next_fence(current: i64) -> i64 {
    current + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every status, in contracts enum order (TS `RunStatus.options`).
    const ALL_STATUSES: [RunStatus; 8] = [
        RunStatus::Queued,
        RunStatus::Leased,
        RunStatus::Running,
        RunStatus::WaitingInput,
        RunStatus::WaitingTakeover,
        RunStatus::Completed,
        RunStatus::Failed,
        RunStatus::Cancelled,
    ];

    /// The TS transition table restated as the test oracle.
    const EXPECTED: &[(RunStatus, &[RunStatus])] = &[
        (
            RunStatus::Queued,
            &[
                RunStatus::Leased,
                RunStatus::Completed,
                RunStatus::Cancelled,
            ],
        ),
        (
            RunStatus::Leased,
            &[RunStatus::Running, RunStatus::Queued, RunStatus::Cancelled],
        ),
        (
            RunStatus::Running,
            &[
                RunStatus::WaitingInput,
                RunStatus::WaitingTakeover,
                RunStatus::Completed,
                RunStatus::Failed,
                RunStatus::Cancelled,
                RunStatus::Leased,
                RunStatus::Queued,
            ],
        ),
        (
            RunStatus::WaitingInput,
            &[RunStatus::Queued, RunStatus::Leased, RunStatus::Cancelled],
        ),
        (
            RunStatus::WaitingTakeover,
            &[RunStatus::Queued, RunStatus::Leased, RunStatus::Cancelled],
        ),
        (RunStatus::Completed, &[]),
        (RunStatus::Failed, &[RunStatus::Queued]),
        (RunStatus::Cancelled, &[]),
    ];

    fn expected_allowed(from: RunStatus) -> &'static [RunStatus] {
        EXPECTED
            .iter()
            .find(|(status, _)| *status == from)
            .map_or(&[], |(_, targets)| targets)
    }

    /// Every legal and illegal move: all 64 (from, to) pairs.
    #[test]
    fn transition_matrix_covers_every_move() {
        assert_eq!(ALLOWED_TRANSITIONS, EXPECTED);
        let mut legal = 0;
        let mut illegal = 0;
        for from in ALL_STATUSES {
            assert_eq!(allowed_transitions(from), expected_allowed(from));
            for to in ALL_STATUSES {
                let expect_legal = expected_allowed(from).contains(&to);
                assert_eq!(can_transition(from, to), expect_legal, "{from:?} -> {to:?}");
                match assert_transition(from, to) {
                    Ok(()) => {
                        assert!(expect_legal, "{from:?} -> {to:?} unexpectedly ok");
                        legal += 1;
                    }
                    Err(error) => {
                        assert!(!expect_legal, "{from:?} -> {to:?} unexpectedly err");
                        assert_eq!(error.from, status_name(from));
                        assert_eq!(error.to, status_name(to));
                        assert_eq!(
                            error.to_string(),
                            format!(
                                "Illegal run transition {} -> {}",
                                status_name(from),
                                status_name(to)
                            )
                        );
                        illegal += 1;
                    }
                }
            }
        }
        assert_eq!(legal, 20);
        assert_eq!(illegal, 44);
        assert_eq!(legal + illegal, 64);
    }

    /// TS property test, made exhaustive: no walk of allowed transitions
    /// leaves a terminal state except a failed run retrying to queued.
    /// Walks only traverse edges of the transition graph, so checking
    /// every reachable edge out of every start covers every walk.
    #[test]
    fn terminal_states_never_leave_except_failed_retry() {
        for from in [RunStatus::Completed, RunStatus::Cancelled] {
            for to in ALL_STATUSES {
                assert!(!can_transition(from, to), "{from:?} -> {to:?}");
            }
        }
        for start in ALL_STATUSES {
            let mut seen: Vec<RunStatus> = Vec::new();
            let mut stack = vec![start];
            while let Some(current) = stack.pop() {
                if seen.contains(&current) {
                    continue;
                }
                seen.push(current);
                for to in ALL_STATUSES {
                    if !can_transition(current, to) {
                        continue;
                    }
                    if is_terminal(current) {
                        assert_eq!(
                            (current, to),
                            (RunStatus::Failed, RunStatus::Queued),
                            "walk from {start:?} leaves {current:?}"
                        );
                    }
                    stack.push(to);
                }
            }
        }
    }

    #[test]
    fn paused_cards_active_without_holding_admission() {
        assert!(is_active(RunStatus::WaitingInput));
        assert_eq!(
            QUEUE_HOLDING_RUN_STATUSES,
            &[
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::WaitingTakeover
            ]
        );
        for status in ALL_STATUSES {
            assert_eq!(is_active(status), ACTIVE_RUN_STATUSES.contains(&status));
        }
    }

    #[test]
    fn active_splits_into_working_and_waiting_on_user() {
        assert!(
            WORKING_RUN_STATUSES
                .iter()
                .all(|status| !is_run_waiting_on_user(Some(status_name(*status))))
        );
        let mut merged: Vec<RunStatus> = WORKING_RUN_STATUSES.to_vec();
        merged.extend_from_slice(WAITING_ON_USER_RUN_STATUSES);
        merged.sort_by_key(|status| status_name(*status));
        let mut active = ACTIVE_RUN_STATUSES.to_vec();
        active.sort_by_key(|status| status_name(*status));
        assert_eq!(merged, active);
        // A card waiting on the user is not the bot working.
        assert!(!is_run_working(Some("waiting_input")));
        assert!(!is_run_working(Some("waiting_takeover")));
        assert!(is_run_waiting_on_user(Some("waiting_takeover")));
        assert!(is_run_working(Some("running")));
        assert!(!is_run_working(Some("idle")));
        assert!(!is_run_working(None));
    }

    #[test]
    fn takeover_wait_holds_only_steering_it_can_take() {
        // TS default steerable = true; Rust passes it explicitly.
        assert!(!message_bypasses_takeover_wait(
            Some("waiting_takeover"),
            Some("user"),
            true
        ));
        assert!(message_bypasses_takeover_wait(
            Some("waiting_takeover"),
            Some("user"),
            false
        ));
        assert!(message_bypasses_takeover_wait(
            Some("waiting_takeover"),
            Some("routine"),
            true
        ));
        assert!(message_bypasses_takeover_wait(
            Some("waiting_takeover"),
            Some("bot_message"),
            true
        ));
        assert!(!message_bypasses_takeover_wait(
            Some("running"),
            Some("routine"),
            true
        ));
        assert!(!message_bypasses_takeover_wait(None, Some("user"), true));
    }

    #[test]
    fn messaging_steering_isolated_by_chat() {
        assert!(message_steers_run(
            "messaging",
            Some("messaging"),
            None,
            None
        ));
        assert!(message_steers_run(
            "messaging",
            Some("messaging"),
            Some("group-1"),
            Some("group-1")
        ));
        assert!(!message_steers_run(
            "messaging",
            Some("messaging"),
            Some("group-1"),
            None
        ));
        assert!(!message_steers_run(
            "messaging",
            Some("messaging"),
            None,
            Some("group-1")
        ));
        assert!(!message_steers_run(
            "messaging",
            Some("messaging"),
            Some("group-1"),
            Some("group-2")
        ));
        assert!(!message_steers_run("messaging", Some("user"), None, None));
        assert!(message_steers_run(
            "user",
            Some("messaging"),
            None,
            Some("group-1")
        ));
        assert!(!message_steers_run(
            "webhook",
            Some("messaging"),
            None,
            None
        ));
        assert!(!message_steers_run("user", Some("routine"), None, None));
        // A webhook message never steers, even a conversational run.
        assert!(!message_steers_run("user", Some("webhook"), None, None));
        assert!(!message_steers_run("user", Some("helper"), None, None));
        assert!(message_steers_run("user", Some("user"), None, None));
        assert!(message_steers_run("follow_up", None, None, None));
    }

    #[test]
    fn working_routine_name_only_for_solo_routine_run() {
        let routine = WorkingRoutineRun {
            status: "running",
            bot_id: Some("bot-1"),
            trigger: Some("routine"),
            routine_name: Some("Weekly sample report"),
        };
        let waiting = WorkingRoutineRun {
            status: "queued",
            routine_name: Some("Hourly sample sync"),
            ..routine
        };
        let waiting_reply = WorkingRoutineRun {
            status: "queued",
            bot_id: Some("bot-1"),
            trigger: Some("user"),
            routine_name: None,
        };
        let named = Some("Weekly sample report".to_string());
        assert_eq!(working_routine_name(&[routine]), named);
        assert_eq!(
            working_routine_name(&[waiting, routine, waiting_reply]),
            named
        );
        assert_eq!(
            working_routine_name(&[
                WorkingRoutineRun {
                    status: "waiting_input",
                    ..waiting_reply
                },
                routine
            ]),
            named
        );
        assert_eq!(
            working_routine_name(&[
                routine,
                WorkingRoutineRun {
                    bot_id: Some("bot-2"),
                    ..waiting_reply
                }
            ]),
            None
        );
        assert_eq!(
            working_routine_name(&[
                routine,
                WorkingRoutineRun {
                    bot_id: Some("bot-2"),
                    status: "leased",
                    ..waiting_reply
                }
            ]),
            None
        );
        assert_eq!(
            working_routine_name(&[
                routine,
                WorkingRoutineRun {
                    bot_id: Some("bot-2"),
                    status: "waiting_input",
                    ..waiting_reply
                }
            ]),
            named
        );
        assert_eq!(working_routine_name(&[waiting]), None);
        assert_eq!(
            working_routine_name(&[WorkingRoutineRun {
                status: "leased",
                ..waiting
            }]),
            None
        );
        assert_eq!(
            working_routine_name(&[
                routine,
                WorkingRoutineRun {
                    status: "running",
                    ..waiting
                }
            ]),
            None
        );
        assert_eq!(
            working_routine_name(&[
                WorkingRoutineRun {
                    status: "running",
                    bot_id: Some("bot-1"),
                    trigger: Some("user"),
                    routine_name: None,
                },
                routine
            ]),
            None
        );
        assert_eq!(
            working_routine_name(&[WorkingRoutineRun {
                status: "completed",
                ..routine
            }]),
            None
        );
        assert_eq!(
            working_routine_name(&[WorkingRoutineRun {
                routine_name: None,
                ..routine
            }]),
            None
        );
        assert_eq!(
            working_routine_name(&[WorkingRoutineRun {
                routine_name: Some("  "),
                ..routine
            }]),
            None
        );
        assert_eq!(working_routine_name(&[]), None);
    }

    #[test]
    fn takeover_resume_and_interrupted_attempt_moves() {
        assert!(can_transition(
            RunStatus::WaitingTakeover,
            RunStatus::Leased
        ));
        assert!(!can_transition(
            RunStatus::WaitingTakeover,
            RunStatus::Running
        ));
        assert!(can_transition(RunStatus::Running, RunStatus::Queued));
    }

    #[test]
    fn conversational_triggers_withhold_steering() {
        assert!(is_conversational_run(Some("user")));
        assert!(is_conversational_run(Some("follow_up")));
        assert!(is_conversational_run(Some("messaging")));
        assert!(is_conversational_run(Some("reaction")));
        assert!(is_conversational_run(None));
        assert!(!is_conversational_run(Some("routine")));
        assert!(!is_conversational_run(Some("webhook")));
        assert!(!is_conversational_run(Some("created")));
        assert!(!is_conversational_run(Some("tickets")));
        assert!(!is_conversational_run(Some("bot_message")));
        assert!(!is_conversational_run(Some("helper")));
    }

    #[test]
    fn ticket_runs_are_background() {
        assert!(is_background_run_trigger(Some("tickets")));
        assert!(!is_background_run_trigger(Some("reaction")));
        assert!(!is_background_run_trigger(Some("user")));
        assert!(!is_background_run_trigger(Some("routine")));
        assert!(!is_background_run_trigger(None));
        assert_eq!(BACKGROUND_RUN_TRIGGERS, &["tickets"]);
        assert_eq!(
            PERSON_RUN_TRIGGERS,
            &["user", "follow_up", "reaction", "messaging"]
        );
        assert_eq!(CHAT_WAITING_RUN_TRIGGERS, &["routine", "bot_message"]);
    }

    #[test]
    fn cancelled_sources_are_exactly_active_statuses() {
        assert_eq!(
            run_status_sources(RunStatus::Cancelled),
            ACTIVE_RUN_STATUSES
        );
        assert_eq!(
            run_status_sources(RunStatus::Queued),
            [
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::WaitingInput,
                RunStatus::WaitingTakeover,
                RunStatus::Failed,
            ]
        );
        assert_eq!(run_status_sources(RunStatus::Running), [RunStatus::Leased]);
        assert_eq!(
            run_status_sources(RunStatus::Completed),
            [RunStatus::Queued, RunStatus::Running]
        );
        assert_eq!(
            run_status_sources(RunStatus::WaitingInput),
            [RunStatus::Running]
        );
    }

    #[test]
    fn assert_transition_rejects_rewriting_completed() {
        let error = assert_transition(RunStatus::Completed, RunStatus::Running)
            .expect_err("completed -> running must be illegal");
        assert_eq!(
            error.to_string(),
            "Illegal run transition completed -> running"
        );
        assert!(error.to_string().to_lowercase().contains("illegal"));
        assert_eq!(
            error,
            IllegalRunTransition {
                from: "completed",
                to: "running"
            }
        );
    }

    #[test]
    fn terminal_statuses() {
        assert!(is_terminal(RunStatus::Completed));
        assert!(is_terminal(RunStatus::Failed));
        assert!(is_terminal(RunStatus::Cancelled));
        assert!(!is_terminal(RunStatus::Queued));
        assert!(!is_terminal(RunStatus::Running));
        assert!(!is_terminal(RunStatus::WaitingInput));
    }

    #[test]
    fn status_names_match_wire_values() {
        let names: Vec<&str> = ALL_STATUSES
            .iter()
            .map(|status| status_name(*status))
            .collect();
        assert_eq!(
            names,
            [
                "queued",
                "leased",
                "running",
                "waiting_input",
                "waiting_takeover",
                "completed",
                "failed",
                "cancelled"
            ]
        );
    }

    #[test]
    fn sender_can_retry_failed_typed_reply() {
        let failed = RetryableRun {
            status: "failed",
            trigger: Some("user"),
            user_id: Some("u1"),
            retryable: true,
        };
        assert!(can_retry_run(Some(&failed), Some("u1")));
        assert!(!can_retry_run(
            Some(&RetryableRun {
                status: "completed",
                ..failed
            }),
            Some("u1")
        ));
        assert!(!can_retry_run(
            Some(&RetryableRun {
                trigger: Some("routine"),
                ..failed
            }),
            Some("u1")
        ));
        assert!(!can_retry_run(Some(&failed), Some("u2")));
        assert!(!can_retry_run(
            Some(&RetryableRun {
                retryable: false,
                ..failed
            }),
            Some("u1")
        ));
        assert!(!can_retry_run(Some(&failed), None));
        assert!(!can_retry_run(Some(&failed), Some("")));
        assert!(!can_retry_run(None, Some("u1")));
    }

    #[test]
    fn helper_card_state_reads_stopped_failed_and_working() {
        assert_eq!(
            helper_card_state("failed", Some(STOPPED_HELPER_RESULT), None),
            HelperCardState {
                stopped: true,
                failed: false,
                body: String::new()
            }
        );
        assert_eq!(
            helper_card_state("failed", Some("no access"), None),
            HelperCardState {
                stopped: false,
                failed: true,
                body: "no access".to_string()
            }
        );
        assert_eq!(
            helper_card_state("running", None, Some("reading")),
            HelperCardState {
                stopped: false,
                failed: false,
                body: "reading".to_string()
            }
        );
        // TS `result || progress || ""`: an empty result falls to progress,
        // and a stopped helper shows no body even with progress behind it.
        assert_eq!(
            helper_card_state("running", Some(""), Some("reading")).body,
            "reading"
        );
        assert_eq!(
            helper_card_state("failed", Some(STOPPED_HELPER_RESULT), Some("reading")).body,
            ""
        );
        assert_eq!(helper_card_state("running", None, None).body, "");
        assert_eq!(BACKGROUND_HELPER_TRIGGER, "helper");
        assert_eq!(HELPER_RESULT_TRIGGER, "helper_result");
        assert_eq!(STOPPED_HELPER_RESULT, "stopped");
    }

    #[test]
    fn next_fence_increments() {
        assert_eq!(next_fence(0), 1);
        assert_eq!(next_fence(41), 42);
        assert_eq!(next_fence(-1), 0);
        let mut fence = 7;
        for expected in 8..12 {
            fence = next_fence(fence);
            assert_eq!(fence, expected);
        }
    }

    #[test]
    fn app_connection_follow_up_detection() {
        assert!(is_app_connection_follow_up(
            "follow_up",
            Some("app-connected:abc")
        ));
        assert!(!is_app_connection_follow_up(
            "user",
            Some("app-connected:abc")
        ));
        assert!(!is_app_connection_follow_up("follow_up", None));
        assert!(!is_app_connection_follow_up("follow_up", Some("other")));
        assert_eq!(APP_CONNECTION_FOLLOW_UP_NONCE_PREFIX, "app-connected:");
    }

    #[test]
    fn thread_history_reads_by_trigger() {
        assert!(!run_reads_thread_history(Some("created")));
        assert!(!run_reads_thread_history(Some("routine")));
        assert!(run_reads_thread_history(Some("user")));
        assert!(run_reads_thread_history(None));
    }

    #[test]
    fn computer_using_runs_filter_shape() {
        let now = SystemTime::UNIX_EPOCH;
        assert_eq!(
            computer_using_runs(now),
            ComputerUsingRunsFilter {
                or: vec![
                    ComputerUsingRunsCondition::TriggerNot("helper"),
                    ComputerUsingRunsCondition::ComputerUseStarted {
                        lease_expires_after: now
                    },
                ]
            }
        );
        assert_eq!(
            STEERING_CONTINUATION_PROMPT,
            "Respond to the user's steering context."
        );
    }
}
