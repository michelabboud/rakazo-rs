//! Planning a live sign-in sync (CON-24 M3/M4): TS
//! `planLiveConnectionSync` in
//! `composio-connection-state.ts`. Pure: rows in the
//! order the caller read them (newest first), the
//! provider's live slugs and account refs, and `now` in
//! milliseconds.

/// How long an unfinished authorization may still be
/// open (TS `AUTHORIZATION_WINDOW_MS`).
pub const AUTHORIZATION_WINDOW_MS: i64 = 15 * 60 * 1000;

/// The row fields the plan reads (TS
/// `PluginConnectionRow`).
#[derive(Clone, Debug)]
pub struct SyncRow {
    pub id: String,
    pub provider: String,
    pub status: String,
    pub updated_at_ms: Option<i64>,
    pub provider_ref: Option<String>,
}

fn slug_key(slug: &str) -> String {
    slug.trim().to_lowercase()
}

fn still_authorizing(row: &SyncRow, now_ms: i64) -> bool {
    row.status == "pending"
        && row.updated_at_ms.is_some_and(|updated| now_ms - updated < AUTHORIZATION_WINDOW_MS)
}

/// The row to connect for one live app (TS
/// `signedInRow`): with a known account list, the newest
/// whose own ref is live, else the newest without its
/// own account; without a list, the newest pending/error.
fn signed_in_row<'a>(
    rows: &'a [SyncRow],
    slug: &str,
    live_refs: Option<&[String]>,
) -> Option<&'a SyncRow> {
    let mut candidates: Vec<&SyncRow> = rows
        .iter()
        .filter(|row| matches!(row.status.as_str(), "pending" | "error"))
        .collect();
    // Stable, newest first; a missing age sorts as 0.
    candidates.sort_by(|a, b| {
        b.updated_at_ms
            .unwrap_or(0)
            .cmp(&a.updated_at_ms.unwrap_or(0))
    });
    let Some(live_refs) = live_refs else {
        return candidates.first().copied();
    };
    let live_set: std::collections::HashSet<&str> = live_refs.iter().map(String::as_str).collect();
    if let Some(row) = candidates
        .iter()
        .find(|row| row.provider_ref.as_deref().is_some_and(|r| live_set.contains(r)))
    {
        return Some(row);
    }
    candidates.iter().find(|row| {
        row.provider_ref
            .as_deref()
            .is_none_or(|reference| slug_key(reference) == slug)
    })
    .copied()
}

/// Plan the connects and revokes of one sync pass
/// (M3/M4). Returns `(connect_ids, revoke_ids)`.
pub fn plan_live_connection_sync(
    rows: &[SyncRow],
    live_slugs: &[String],
    now_ms: i64,
    live_refs: Option<&[String]>,
) -> (Vec<String>, Vec<String>) {
    let live: Vec<String> = live_slugs
        .iter()
        .map(|slug| slug_key(slug))
        .filter(|slug| !slug.is_empty())
        .collect();
    let mut connect_ids: Vec<String> = Vec::new();
    let mut connected_providers: std::collections::HashSet<String> = rows
        .iter()
        .filter(|row| row.status == "connected")
        .map(|row| slug_key(&row.provider))
        .collect();
    for slug in &live {
        if connected_providers.contains(slug) {
            continue;
        }
        let matches: Vec<SyncRow> = rows
            .iter()
            .filter(|row| slug_key(&row.provider) == *slug)
            .cloned()
            .collect();
        let Some(reusable) = signed_in_row(&matches, slug, live_refs) else {
            continue;
        };
        connect_ids.push(reusable.id.clone());
        connected_providers.insert(slug.clone());
    }
    // Further pending rows whose own sign-in finished.
    if let Some(live_refs) = live_refs {
        let live_set: std::collections::HashSet<&str> =
            live_refs.iter().map(String::as_str).collect();
        for row in rows {
            if row.status != "pending" || connect_ids.contains(&row.id) {
                continue;
            }
            if row
                .provider_ref
                .as_deref()
                .is_some_and(|reference| live_set.contains(reference))
            {
                connect_ids.push(row.id.clone());
            }
        }
    }
    let connect_set: std::collections::HashSet<&str> =
        connect_ids.iter().map(String::as_str).collect();
    let previously_connected: std::collections::HashSet<String> = rows
        .iter()
        .filter(|row| row.status == "connected")
        .map(|row| slug_key(&row.provider))
        .collect();
    let revoke_ids: Vec<String> = rows
        .iter()
        .filter(|row| {
            if row.status != "pending" && row.status != "error" {
                return false;
            }
            if connect_set.contains(row.id.as_str()) {
                return false;
            }
            if still_authorizing(row, now_ms) {
                return false;
            }
            if row.status == "pending"
                && row.updated_at_ms.is_none()
                && previously_connected.contains(&slug_key(&row.provider))
            {
                return false;
            }
            true
        })
        .map(|row| row.id.clone())
        .collect();
    (connect_ids, revoke_ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, provider: &str, status: &str, updated: Option<i64>, reference: Option<&str>) -> SyncRow {
        SyncRow {
            id: id.to_string(),
            provider: provider.to_string(),
            status: status.to_string(),
            updated_at_ms: updated,
            provider_ref: reference.map(str::to_string),
        }
    }

    #[test]
    fn plan_matches_ts_cases() {
        let now = 100 * AUTHORIZATION_WINDOW_MS;
        // One pending with a live ref connects.
        let rows = vec![row("a", "gmail", "pending", Some(now - 60_000), Some("acct-1"))];
        let (connect, revoke) = plan_live_connection_sync(&rows, &["gmail".into()], now, Some(&["acct-1".to_string()]));
        assert_eq!(connect, vec!["a".to_string()]);
        assert!(revoke.is_empty());

        // Two pending rows, no list: newest connects, the
        // older (past the window) revokes.
        let rows = vec![
            row("new", "gmail", "pending", Some(now - 60_000), None),
            row("old", "gmail", "pending", Some(now - 16 * 60_000), None),
        ];
        let (connect, revoke) = plan_live_connection_sync(&rows, &["gmail".into()], now, None);
        assert_eq!(connect, vec!["new".to_string()]);
        assert_eq!(revoke, vec!["old".to_string()]);

        // With a list, the row holding a live account
        // wins over a newer slug-ref row.
        let rows = vec![
            row("new", "gmail", "pending", Some(now - 60_000), Some("gmail")),
            row("live", "gmail", "pending", Some(now - 120_000), Some("acct-9")),
        ];
        let (connect, revoke) =
            plan_live_connection_sync(&rows, &["gmail".into()], now, Some(&["acct-9".to_string()]));
        assert_eq!(connect, vec!["live".to_string()]);
        // The newer slug row is within the window: kept.
        assert!(revoke.is_empty(), "{revoke:?}");

        // A connected row for the app: nothing connects;
        // a further pending with a live ref connects too.
        let rows = vec![
            row("c", "gmail", "connected", Some(now), Some("acct-1")),
            row("p", "gmail", "pending", Some(now - 60_000), Some("acct-2")),
        ];
        let (connect, revoke) =
            plan_live_connection_sync(&rows, &["gmail".into()], now, Some(&["acct-2".to_string()]));
        assert_eq!(connect, vec!["p".to_string()]);
        assert!(revoke.is_empty());

        // Unknown-age pending of a previously connected
        // app is kept; an error row is revoked.
        let mut rows = vec![
            row("c", "gmail", "connected", Some(now), Some("acct-1")),
            row("p", "gmail", "pending", None, Some("acct-2")),
        ];
        let (_, revoke) = plan_live_connection_sync(&rows, &["gmail".into()], now, None);
        assert!(revoke.is_empty(), "{revoke:?}");
        rows.push(row("e", "slack", "error", Some(now), None));
        let (_, revoke) = plan_live_connection_sync(&rows, &["gmail".into()], now, None);
        assert_eq!(revoke, vec!["e".to_string()]);
    }
}
