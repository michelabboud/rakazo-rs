//! The service operations (MTG-16): placing a call, its
//! status line, ending it, and recovering a call whose
//! holder stopped. Split from `phone_call_service` along
//! method responsibilities (ratchet).

use chrono::{NaiveDateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;

use rakazo_core::telephony::{
    CallEndReason, CallStatus, ObservationStatus, PhoneCallLine, PhoneCallObservation,
    PhoneStreamTarget, PlacePhoneCallRequest,
};

use crate::phone_call_cards;
use crate::phone_call_service::*;
use crate::phone_calls as repo;
use crate::queue::PgJobQueue;
use crate::run_history::{NewMessage, Role, RunWrite};

impl PhoneCallService {
    /// Places an approved call. A refusal the bot should hear
    /// is a value; storage failures are errors (H9-H14).
    pub async fn place(
        &self,
        run: &PlaceCallRun,
        input: &PlaceCallInput,
        effect_key: &str,
        write: &RunWrite<'_>,
    ) -> ServiceResult<PlaceOutcome> {
        if !self.enabled(&run.space_id) {
            return Ok(PlaceOutcome::Refused(
                "Phone calls are not available here.".to_owned(),
            ));
        }
        let call_id = repo::call_id_for(effect_key);
        {
            let mut conn = self.pool.acquire().await?;
            if let Some(existing) = repo::find_by_id(&mut conn, self.ring_ref(), &call_id).await? {
                return Ok(PlaceOutcome::Placed {
                    call_id,
                    status: existing.status,
                });
            }
        }
        if let Some(refused) = self.daily_limit_refusal(None, &run.user_id).await? {
            return Ok(PlaceOutcome::Refused(refused));
        }
        let line = match self.line_for(run).await? {
            Ok(line) => line,
            Err(refusal) => return Ok(PlaceOutcome::Refused(refusal)),
        };
        let token = new_token()?;
        let max_seconds = (self.limits.max_call_minutes.min(100_000) * 60) as i32;
        let block = phone_call_cards::initial_block(&call_id, &input.to, &input.name, &input.goal);
        // One transaction: the call, its card and event, and
        // the recover job, under the daily lock and the run's
        // lease (H10, H12).
        let mut tx = self.pool.begin().await?;
        repo::daily_lock(&mut tx, &run.user_id).await?;
        if let Some(existing) = repo::find_by_id(&mut tx, self.ring_ref(), &call_id).await? {
            tx.commit().await?;
            return Ok(PlaceOutcome::Placed {
                call_id,
                status: existing.status,
            });
        }
        {
            let since = Utc::now().naive_utc() - chrono::Duration::hours(24);
            let today = repo::count_calls_since(&mut tx, &run.user_id, since).await?;
            if today >= i64::from(self.limits.daily_calls) {
                tx.rollback().await?;
                return Ok(PlaceOutcome::Refused(format!(
                    "You can place at most {} calls a day.",
                    self.limits.daily_calls
                )));
            }
        }
        repo::insert_call(
            &mut tx,
            self.ring_ref(),
            &repo::NewPhoneCall {
                id: &call_id,
                space_id: &run.space_id,
                user_id: &run.user_id,
                bot_id: &run.bot_id,
                thread_id: &run.thread_id,
                run_id: &run.id,
                line_id: Some(&line.id),
                provider: &self.provider_id,
                to_number: &input.to,
                to_label: &input.name,
                goal: &input.goal,
                facts: &input.facts,
                language: input.language.as_deref(),
                stream_token_hash: &repo::hash_token(&token),
                max_seconds,
            },
        )
        .await?;
        let written = crate::run_history::add_message_in(
            &mut tx,
            self.ring.as_ref(),
            write,
            &NewMessage {
                role: Role::Bot,
                blocks: vec![block],
                tool_history: None,
                mark_unread: Some(true),
                client_nonce: Some(phone_call_cards::card_nonce(&call_id)),
            },
        )
        .await
        .map_err(|error| PhoneCallError::Storage(storage_of(error)))?;
        let recover_at = Utc::now() + chrono::Duration::seconds(i64::from(RING_SECONDS) + 60);
        PgJobQueue::enqueue_in(&mut tx, &repo::recover_job(&call_id, recover_at)).await?;
        tx.commit().await?;
        if let Some(seq) = written.event_seq {
            crate::chat_blocks::notify_thread(&self.pool, &run.thread_id, seq).await;
        }
        let placed = self
            .telephony
            .place_call(
                PlacePhoneCallRequest {
                    from: line.number.clone(),
                    to: input.to.clone(),
                    stream: PhoneStreamTarget {
                        url: self.stream_url(),
                        parameters: vec![
                            ("callId".to_owned(), call_id.clone()),
                            ("token".to_owned(), token),
                        ],
                    },
                    status_url: self.status_url(),
                    time_limit_seconds: max_seconds,
                    ring_seconds: RING_SECONDS,
                },
                PLACE_DEADLINE,
            )
            .await;
        let external_id = match placed {
            Ok(external_id) => external_id,
            Err(error) => {
                tracing::warn!(call_id = %call_id, "phone call place failed");
                let _ = error;
                self.finish(
                    &call_id,
                    CallEndReason::Failed,
                    None,
                    None,
                    false,
                )
                .await?;
                return Ok(PlaceOutcome::Refused(
                    "The call could not be placed. Try again later.".to_owned(),
                ));
            }
        };
        if let Err(error) = self.started(&call_id, &external_id).await {
            // Without its id on the row nothing could settle
            // the call, so it must not go on (H14).
            let _ = self.telephony.hang_up(external_id, CALL_DEADLINE).await;
            return Err(error);
        }
        Ok(PlaceOutcome::Placed {
            call_id,
            status: "dialing".to_owned(),
        })
    }

    async fn daily_limit_refusal(
        &self,
        conn: Option<&mut PgConnection>,
        user_id: &str,
    ) -> ServiceResult<Option<String>> {
        let since = Utc::now().naive_utc() - chrono::Duration::hours(24);
        let today = match conn {
            Some(conn) => repo::count_calls_since(conn, user_id, since).await?,
            None => {
                let mut owned = self.pool.acquire().await?;
                repo::count_calls_since(&mut owned, user_id, since).await?
            }
        };
        if today < i64::from(self.limits.daily_calls) {
            return Ok(None);
        }
        Ok(Some(format!(
            "You can place at most {} calls a day.",
            self.limits.daily_calls
        )))
    }

    /// The user's line, bought on their first call (H11).
    async fn line_for(&self, run: &PlaceCallRun) -> ServiceResult<Result<repo::PhoneLine, String>> {
        {
            let mut conn = self.pool.acquire().await?;
            if let Some(line) = repo::find_line(&mut conn, &run.user_id, &self.provider_id).await? {
                return Ok(Ok(line));
            }
            let lines = repo::count_lines(&mut conn, &self.provider_id).await?;
            if lines >= i64::from(self.limits.max_numbers) {
                return Ok(Err(
                    "This deployment has no phone numbers left to give out.".to_owned(),
                ));
            }
        }
        let bought = match self
            .telephony
            .buy_number(self.inbound_url(), PLACE_DEADLINE)
            .await
        {
            Ok(bought) => bought,
            Err(error) => {
                tracing::warn!(error = %error, "phone number buy failed");
                return Ok(Err(
                    "A phone number could not be set up. Try again later.".to_owned(),
                ));
            }
        };
        let mut conn = self.pool.acquire().await?;
        match repo::insert_line(
            &mut conn,
            &run.space_id,
            &run.user_id,
            &self.provider_id,
            &bought.external_id,
            &bought.number,
        )
        .await
        {
            Ok(line) => Ok(Ok(line)),
            Err(error) => {
                // Another call bought one first: keep theirs
                // and give this number back.
                let raced = repo::find_line(&mut conn, &run.user_id, &self.provider_id).await?;
                if let Err(release) = self
                    .telephony
                    .release_number(bought.external_id.clone(), PLACE_DEADLINE)
                    .await
                {
                    tracing::error!(error = %release, "phone number release failed");
                }
                match raced {
                    Some(line) => Ok(Ok(line)),
                    None => Err(PhoneCallError::Storage(error)),
                }
            }
        }
    }

    /// Records the provider's id for the call. The media
    /// stream can start before the placing process saves it,
    /// so whichever comes first does (H14).
    pub async fn started(&self, call_id: &str, external_id: &str) -> ServiceResult<()> {
        let status = {
            let mut conn = self.pool.acquire().await?;
            repo::set_external_id_if_null(&mut conn, call_id, external_id).await?;
            let row = sqlx::query_scalar::<_, Option<String>>(
                r#"SELECT status FROM phone_calls WHERE id = $1"#,
            )
            .bind(call_id)
            .fetch_optional(&mut *conn)
            .await?;
            row.flatten()
        };
        // The user ended it before the provider answered the
        // request, so nothing hung it up.
        if status.as_deref() != Some("dialing")
            && status.as_deref() != Some("connected")
            && status.as_deref() != Some("on_hold")
        {
            let _ = self.telephony.hang_up(external_id.to_owned(), CALL_DEADLINE).await;
        }
        Ok(())
    }

    /// Applies a provider status callback (H15).
    pub async fn observe(&self, observation: &PhoneCallObservation) -> ServiceResult<()> {
        let call = {
            let mut conn = self.pool.acquire().await?;
            repo::find_by_provider_external(
                &mut conn,
                self.ring_ref(),
                &self.provider_id,
                &observation.external_id,
            )
            .await?
        };
        let Some(call) = call else {
            return Ok(());
        };
        if call.status == "ended" || observation.status == ObservationStatus::Ringing {
            return Ok(());
        }
        if observation.status == ObservationStatus::Answered {
            if call.status != "dialing" {
                return Ok(());
            }
            return self.answered(&call.id, &call.thread_id, Utc::now().naive_utc()).await;
        }
        self.finish(
            &call.id,
            ended_reason(observation.status),
            None,
            observation.duration_seconds,
            true,
        )
        .await
    }

    /// Moves a live call between connected and on hold, on
    /// its row and its card.
    pub async fn set_status(
        &self,
        call_id: &str,
        thread_id: &str,
        status: CallStatus,
    ) -> ServiceResult<()> {
        {
            let mut conn = self.pool.acquire().await?;
            repo::set_status_not_ended(&mut conn, call_id, status).await?;
        }
        let _ = phone_call_cards::update(
            &self.pool,
            self.ring.as_ref(),
            &self.space_of(call_id).await?,
            call_id,
            thread_id,
            false,
            &|block| {
                if block.get("status").and_then(Value::as_str) == Some(status.as_str()) {
                    None
                } else {
                    let mut next = block.clone();
                    if let Some(object) = next.as_object_mut() {
                        object.insert("status".to_owned(), json!(status.as_str()));
                    }
                    Some(next)
                }
            },
        )
        .await;
        Ok(())
    }

    async fn space_of(&self, call_id: &str) -> ServiceResult<String> {
        let mut conn = self.pool.acquire().await?;
        let space: Option<String> =
            sqlx::query_scalar(r#"SELECT "spaceId" FROM phone_calls WHERE id = $1"#)
                .bind(call_id)
                .fetch_optional(&mut *conn)
                .await?;
        Ok(space.unwrap_or_default())
    }

    /// The far end answered. Only a dialing call moves, so a
    /// late answered status never undoes a hold.
    pub async fn answered(
        &self,
        call_id: &str,
        thread_id: &str,
        at: NaiveDateTime,
    ) -> ServiceResult<()> {
        let moved = {
            let mut conn = self.pool.acquire().await?;
            repo::mark_answered(&mut conn, call_id, at).await?
        };
        if moved == 0 {
            return Ok(());
        }
        let _ = phone_call_cards::update(
            &self.pool,
            self.ring.as_ref(),
            &self.space_of(call_id).await?,
            call_id,
            thread_id,
            false,
            &|block| {
                if block.get("status").and_then(Value::as_str) == Some("dialing") {
                    let mut next = block.clone();
                    if let Some(object) = next.as_object_mut() {
                        object.insert("status".to_owned(), json!("connected"));
                    }
                    Some(next)
                } else {
                    None
                }
            },
        )
        .await;
        Ok(())
    }

    /// Records transcript lines, refreshes the card's count,
    /// and returns how many fit (H20).
    pub async fn add_lines(
        &self,
        call_id: &str,
        thread_id: &str,
        lines: &[PhoneCallLine],
        live_only: bool,
    ) -> ServiceResult<usize> {
        let (length, added) = {
            let mut tx = self.pool.begin().await?;
            let result = repo::append_lines_in(&mut tx, self.ring_ref(), call_id, lines, live_only).await?;
            tx.commit().await?;
            result
        };
        let _ = phone_call_cards::update(
            &self.pool,
            self.ring.as_ref(),
            &self.space_of(call_id).await?,
            call_id,
            thread_id,
            true,
            &|block| {
                let current = block.get("lines").and_then(Value::as_i64).unwrap_or(0);
                if current >= length as i64 {
                    None
                } else {
                    let mut next = block.clone();
                    if let Some(object) = next.as_object_mut() {
                        object.insert("lines".to_owned(), json!(length));
                    }
                    Some(next)
                }
            },
        )
        .await;
        Ok(added)
    }

    /// Shows or clears what the call agent is waiting on the
    /// user for; the push alert has no Rust provider surface
    /// yet, so the card carries it alone (recorded seam).
    pub async fn set_question(
        &self,
        call_id: &str,
        thread_id: &str,
        question: Option<&str>,
    ) -> ServiceResult<()> {
        let text = question
            .map(|q| slice_well_formed(q.trim(), 300))
            .filter(|q| !q.is_empty());
        let _ = phone_call_cards::update(
            &self.pool,
            self.ring.as_ref(),
            &self.space_of(call_id).await?,
            call_id,
            thread_id,
            false,
            &|block| {
                let current = block.get("question").and_then(Value::as_str);
                if current == text.as_deref() {
                    return None;
                }
                let mut next = block.clone();
                if let Some(object) = next.as_object_mut() {
                    match &text {
                        Some(text) => {
                            object.insert("question".to_owned(), json!(text));
                        }
                        None => {
                            object.remove("question");
                        }
                    }
                }
                Some(next)
            },
        )
        .await;
        Ok(())
    }

    /// Ends the call on the row and its card once, wakes the
    /// bot with the outcome, and drops the recover job. A
    /// user who ended it keeps that as the reason (H16). In a
    /// paused space the run insert is refused: the end is
    /// repeated once without the wake, so a call that is over
    /// is never shown as live (the MTG-16 decided difference).
    pub async fn finish(
        &self,
        call_id: &str,
        reason: CallEndReason,
        outcome: Option<&str>,
        duration_seconds: Option<i64>,
        wake: bool,
    ) -> ServiceResult<()> {
        let outcome = outcome.map(|text| slice_well_formed(text, 2000));
        let outcome_ref = outcome.as_deref().filter(|text| !text.is_empty());
        let result = repo::finish(
            &self.pool,
            self.ring_ref(),
            call_id,
            reason,
            outcome_ref,
            duration_seconds,
            wake,
            &phone_call_wake_prompt,
        )
        .await;
        let finished = match result {
            Ok(finished) => finished,
            Err(crate::error::DbError::Sqlx(ref error)) if wake && crate::error::is_space_paused(error) => {
                repo::finish(
                    &self.pool,
                    self.ring_ref(),
                    call_id,
                    reason,
                    outcome_ref,
                    duration_seconds,
                    false,
                    &phone_call_wake_prompt,
                )
                .await?
            }
            Err(error) => return Err(error.into()),
        };
        let Some(finished) = finished else {
            return Ok(());
        };
        if let Some(seq) = finished.card_seq {
            crate::chat_blocks::notify_thread(&self.pool, &finished.thread_id, seq).await;
        }
        self.signal(call_id).await;
        if let Some(run_id) = &finished.wake_run_id {
            crate::chat_blocks::wake_run(&self.pool, run_id).await;
        }
        Ok(())
    }

    /// Tells the process holding the call to re-read it.
    pub async fn signal(&self, call_id: &str) {
        let payload = json!({
            "topic": repo::topic(call_id),
            "payload": "",
        })
        .to_string();
        if let Err(error) = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
            .bind(&payload)
            .execute(&self.pool)
            .await
        {
            tracing::warn!(error = %error, "phone call signal failed");
        }
    }

    /// The user hangs up a call from its card (H17).
    pub async fn end(&self, actor: &PhoneCallActor, call_id: &str) -> ServiceResult<()> {
        let stamped = {
            let mut conn = self.pool.acquire().await?;
            repo::set_end_reason(
                &mut conn,
                call_id,
                &actor.user_id,
                &actor.space_id,
                CallEndReason::EndedByUser,
            )
            .await?
        };
        if stamped == 0 {
            return Ok(());
        }
        let external_id = {
            let mut conn = self.pool.acquire().await?;
            repo::find_external_for_end(&mut conn, call_id, &actor.user_id, &actor.space_id).await?
        };
        // A failed hang-up throws with the call still live, so
        // the user can end it again; until then it is not
        // marked as theirs (H17).
        if let Some(external_id) = external_id
            && let Err(error) = self.telephony.hang_up(external_id, CALL_DEADLINE).await
        {
            let mut conn = self.pool.acquire().await?;
            let _ = repo::clear_end_reason(&mut conn, call_id, CallEndReason::EndedByUser).await;
            return Err(PhoneCallError::Provider(error));
        }
        self.finish(call_id, CallEndReason::EndedByUser, None, None, true)
            .await
    }

    /// The call's transcript for its owner (H18).
    pub async fn transcript(
        &self,
        actor: &PhoneCallActor,
        call_id: &str,
    ) -> ServiceResult<(String, Vec<PhoneCallLine>)> {
        let mut conn = self.pool.acquire().await?;
        let call = repo::find_for_actor(&mut conn, self.ring_ref(), call_id, &actor.user_id, &actor.space_id)
            .await?
            .ok_or(PhoneCallError::NotFound)?;
        Ok((call.status, call.transcript))
    }

    /// A call as its bot reads it: only the chat it was placed
    /// from, of the same bot and person (H22).
    pub async fn read_for_bot(
        &self,
        user_id: &str,
        bot_id: &str,
        thread_id: &str,
        call_id: &str,
    ) -> ServiceResult<Option<BotCallView>> {
        if !is_uuid(call_id) {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await?;
        let call = repo::find_for_bot(&mut conn, self.ring_ref(), call_id, user_id, bot_id, thread_id).await?;
        let Some(call) = call else {
            return Ok(None);
        };
        let duration_seconds = match (call.connected_at, call.ended_at) {
            (Some(start), Some(end)) => Some((end - start).num_seconds().max(0)),
            _ => None,
        };
        Ok(Some(BotCallView {
            call_id: call.id.clone(),
            to: format!("{} ({})", call.to_label, call.to_number),
            goal: call.goal.clone(),
            status: call.status.clone(),
            end_reason: call.end_reason.clone(),
            outcome: call.outcome.clone(),
            duration_seconds,
            transcript: call
                .transcript
                .iter()
                .map(|line| format!("{}: {}", line.speaker.as_str(), line.text))
                .collect(),
        }))
    }

    /// Keeps the call agent's summary before the line drops.
    pub async fn save_outcome(&self, call_id: &str, outcome: &str) -> ServiceResult<()> {
        let row = {
            let mut conn = self.pool.acquire().await?;
            repo::find_by_id(&mut conn, self.ring_ref(), call_id).await?
        };
        let Some(row) = row else {
            return Ok(());
        };
        let sliced = slice_well_formed(outcome, 2000);
        let mut conn = self.pool.acquire().await?;
        repo::save_outcome_not_ended(&mut conn, self.ring_ref(), &row, &sliced).await?;
        Ok(())
    }

    /// Passes the user's message to the AI on their live call
    /// (H19).
    pub async fn say(&self, actor: &PhoneCallActor, call_id: &str, text: &str) -> ServiceResult<()> {
        let call = {
            let mut conn = self.pool.acquire().await?;
            repo::find_for_actor(&mut conn, self.ring_ref(), call_id, &actor.user_id, &actor.space_id)
                .await?
                .ok_or(PhoneCallError::NotFound)?
        };
        if call.status == "ended" {
            return Err(PhoneCallError::ConflictEnded);
        }
        let started_at = call.connected_at.unwrap_or(call.created_at);
        let at_ms = (Utc::now().naive_utc() - started_at).num_milliseconds().max(0);
        let added = self
            .add_lines(
                &call.id,
                &call.thread_id,
                &[PhoneCallLine {
                    speaker: rakazo_core::telephony::LineSpeaker::User,
                    text: text.to_owned(),
                    at_ms,
                }],
                true,
            )
            .await?;
        // The call may have ended since it was read.
        if added == 0 {
            return Err(PhoneCallError::ConflictFull);
        }
        self.signal(&call.id).await;
        Ok(())
    }

    /// Gives a call whose holder stopped renewing to a live
    /// process, or settles it if the provider says it is over
    /// (H23). The token rotates on hand-over, so the old
    /// holder's stream cannot come back.
    pub async fn recover(&self, call_id: &str) -> ServiceResult<()> {
        let call = {
            let mut conn = self.pool.acquire().await?;
            repo::find_by_id(&mut conn, self.ring_ref(), call_id).await?
        };
        let Some(call) = call else {
            return Ok(());
        };
        if call.status == "ended" {
            return Ok(());
        }
        // The user ended it, but the process hanging up stopped
        // first: finish the hang-up.
        if call.end_reason_enum() == Some(CallEndReason::EndedByUser) {
            if let Some(external_id) = &call.external_id {
                self.telephony
                    .hang_up(external_id.clone(), CALL_DEADLINE)
                    .await
                    .map_err(PhoneCallError::Provider)?;
            }
            return self
                .finish(call_id, CallEndReason::EndedByUser, None, None, true)
                .await;
        }
        // A holder still renewing pushed this job forward; one
        // that ran anyway leaves it alone.
        if repo::lease_live(&self.pool, &repo::lease_key(call_id)).await? {
            self.queue
                .enqueue(&repo::recover_job(call_id, recover_at(Utc::now())))
                .await?;
            return Ok(());
        }
        let Some(external_id) = call.external_id.clone() else {
            return self.finish(call_id, CallEndReason::Failed, None, None, true).await;
        };
        let live = self
            .telephony
            .get_call(external_id.clone(), CALL_DEADLINE)
            .await
            .map_err(PhoneCallError::Provider)?;
        let Some(live) = live else {
            return self
                .finish(call_id, CallEndReason::Completed, None, None, true)
                .await;
        };
        if live.status != ObservationStatus::Ringing && live.status != ObservationStatus::Answered {
            return self
                .finish(
                    call_id,
                    ended_reason(live.status),
                    None,
                    live.duration_seconds,
                    true,
                )
                .await;
        }
        if live.status == ObservationStatus::Ringing {
            self.queue
                .enqueue(&repo::recover_job(call_id, recover_at(Utc::now())))
                .await?;
            return Ok(());
        }
        self.redirect(call_id, &external_id).await
    }

    /// Points the call's audio back at this deployment under
    /// a fresh token (H23, B14).
    pub async fn redirect(&self, call_id: &str, external_id: &str) -> ServiceResult<()> {
        let token = new_token()?;
        {
            let mut conn = self.pool.acquire().await?;
            repo::rotate_token(&mut conn, call_id, &repo::hash_token(&token)).await?;
        }
        self.queue
            .enqueue(&repo::recover_job(call_id, recover_at(Utc::now())))
            .await?;
        self.telephony
            .redirect_call(
                external_id.to_owned(),
                PhoneStreamTarget {
                    url: self.stream_url(),
                    parameters: vec![
                        ("callId".to_owned(), call_id.to_owned()),
                        ("token".to_owned(), token),
                    ],
                },
                CALL_DEADLINE,
            )
            .await
            .map_err(PhoneCallError::Provider)
    }
}
