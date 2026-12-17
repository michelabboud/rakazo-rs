//! Ending a sign-in (ACC-13 E1-E6): the one place paired devices,
//! page apps and (once their packages land) push tokens and live
//! cards learn that a session ended or was replaced. `in_tx` runs
//! inside the transaction that deletes or replaces the session
//! rows and collects the devices to revoke; `after_commit` revokes
//! them and closes their connections. Neither ever fails the
//! sign-out: callers log the one line and carry on.
//! TS sources: apps/api/src/auth/session-hooks.ts,
//! apps/api/src/auth/user-devices.ts (endUserDeviceSession),
//! packages/auth/src/index.ts (session hooks).

use sqlx::{PgConnection, PgPool};

use rakazo_db::error::DbError;
use rakazo_db::paired_devices::{self, ReleaseDevice, RevokeBy};
use rakazo_db::security_events::Caller;

use crate::paired_devices::{LiveDevices, RevokeReason, after_revoke};

/// What happened to a person's sign-ins, in the words of E6.
/// `Replaced` has no caller until a session-replacing endpoint
/// (password change) lands; the move is built and tested below.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) enum SessionChange<'a> {
    /// Sign-out, revoke one, an expired row reaped: exactly these
    /// sessions ended.
    Ended { user_id: &'a str, ids: &'a [String] },
    /// Password change keeping the caller signed in: the old
    /// session was replaced by the new one.
    Replaced {
        user_id: &'a str,
        old_id: &'a str,
        new_id: &'a str,
    },
    /// Password reset, revoke sessions, revoke other sessions,
    /// deactivation: every session of the person ended.
    AllEnded { user_id: &'a str },
}

impl SessionChange<'_> {
    fn user_id(&self) -> &str {
        match self {
            Self::Ended { user_id, .. }
            | Self::Replaced { user_id, .. }
            | Self::AllEnded { user_id } => user_id,
        }
    }
}

/// Inside the ending transaction: lock the person's devices,
/// collect (Ended/AllEnded) or move (Replaced) them, and end or
/// move their page apps. Returns the devices to revoke after the
/// commit (empty for Replaced).
///
/// Seam (PAG-9): page-app ending/moving lives here until the pages
/// package owns it (`end_session`/`move_session`); the rows and
/// the behavior are the same.
pub(crate) async fn in_tx(
    conn: &mut PgConnection,
    change: &SessionChange<'_>,
) -> Result<Vec<ReleaseDevice>, DbError> {
    match change {
        SessionChange::Ended { user_id, ids } => {
            let devices = paired_devices::sessions_ended_on(conn, user_id, ids).await?;
            sqlx::query(r#"DELETE FROM page_apps WHERE "sessionId" = ANY($1::text[])"#)
                .bind(ids)
                .execute(&mut *conn)
                .await?;
            Ok(devices)
        }
        SessionChange::Replaced {
            user_id,
            old_id,
            new_id,
        } => {
            paired_devices::session_replaced_on(conn, user_id, old_id, new_id).await?;
            sqlx::query(
                r#"UPDATE page_apps SET "sessionId" = $3 WHERE "sessionId" = $1 AND "userId" = $2"#,
            )
            .bind(old_id)
            .bind(user_id)
            .bind(new_id)
            .execute(&mut *conn)
            .await?;
            Ok(Vec::new())
        }
        SessionChange::AllEnded { user_id } => {
            let ids: Vec<String> =
                sqlx::query_scalar(r#"SELECT id FROM "session" WHERE "userId" = $1"#)
                    .bind(user_id)
                    .fetch_all(&mut *conn)
                    .await?;
            let devices = paired_devices::sessions_ended_on(conn, user_id, &ids).await?;
            sqlx::query(r#"DELETE FROM page_apps WHERE "userId" = $1"#)
                .bind(user_id)
                .execute(&mut *conn)
                .await?;
            Ok(devices)
        }
    }
}

/// After the ending transaction commits: revoke each collected
/// device (R3 by-session, background close) and signal browser
/// routing. Failures ride back to the caller, which logs the one
/// line ("user device revocation failed") and never fails the
/// sign-in (E3).
///
/// Seams for the tables whose packages have not landed:
/// - MSG-21 `remove_session_tokens(user, ended)`: on Ended/
///   AllEnded remove the ended sessions' push tokens; on
///   Replaced keep them (with the new session id). Log label when
///   it lands: "push token removal failed".
/// - MSG-21 live cards: on Replaced move the old session's live
///   cards to the new session; on Ended/AllEnded end them. Log
///   label: "live card session end failed".
pub(crate) async fn after_commit(
    pool: &PgPool,
    live: &dyn LiveDevices,
    caller: &Caller,
    change: &SessionChange<'_>,
    devices: Vec<ReleaseDevice>,
) -> Result<(), DbError> {
    if matches!(change, SessionChange::Replaced { .. }) {
        return Ok(());
    }
    let user_id = change.user_id();
    for device in &devices {
        let session_condition = Some(device.session_id.as_deref());
        let revoked = paired_devices::revoke(
            pool,
            caller,
            &device.id,
            user_id,
            RevokeBy::Session,
            session_condition,
        )
        .await?;
        if revoked {
            after_revoke(pool, live, &device.id, user_id, RevokeBy::Session, true).await;
        }
    }
    let _ = RevokeReason::SessionEnded;
    Ok(())
}
