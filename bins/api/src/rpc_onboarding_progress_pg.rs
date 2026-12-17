//! `onboarding/checklist`, `onboarding/signupSurvey`,
//! `analytics/screen` and `analytics/modelSignInStep` on Postgres
//! (ACC-9): the credit checklist, the survey row and its events, and
//! the two analytics posts. Captures never block the answer.
//! TS sources: apps/api/src/account/onboarding-checklist.ts,
//! routes/onboarding.ts, routes/account.ts,
//! models/model-connect-analytics.ts.

use std::pin::Pin;

use serde_json::{Map, Value, json};

use rakazo_adapters::experiments::Experiments;
use rakazo_adapters::product_events::{EventIdentity, ProductEvents};
use rakazo_contracts::account::{
    AnalyticsEvent, AnalyticsModelConnectMethod, AnalyticsModelSignInFlow, AnalyticsScreenInput,
    AnalyticsSurface, SignupSurveyTeamSize, SignupSurveyUse, signup_survey_asks_team_size,
};
use rakazo_contracts::models::{OPENAI_COMPATIBLE_PROVIDER_ID, canonical_pi_provider_id};
use rakazo_contracts::survey_text::{
    signup_survey_analytics_text, signup_survey_person_properties,
};
use rakazo_db::onboarding_progress::{ProgressError, SurveyAnswers, progress, save_survey};

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};

/// Whether billing is configured (the deployment has a billing
/// provider): a complete Stripe config, or the billing emulator
/// outside production. The partial-Stripe startup refusal is BIL-6's
/// env validation; here a partial config reads as not configured.
pub(crate) fn billing_configured() -> bool {
    let present = |name: &str| {
        std::env::var(name)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    };
    if present("STRIPE_SECRET_KEY") && present("STRIPE_WEBHOOK_SECRET") {
        return true;
    }
    std::env::var("BILLING_EMULATOR").as_deref() == Ok("true")
        && std::env::var("NODE_ENV").as_deref() != Ok("production")
}

fn bad_input(procedure: &str, field: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {field}"))
}

fn storage_error(detail: &str) -> RpcError {
    tracing::error!("onboarding progress storage failed: {detail}");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

fn db_error(error: &ProgressError) -> RpcError {
    match error {
        ProgressError::Tenant(tenant) => crate::rpc_space_settings_pg::tenant_error(tenant),
        ProgressError::Storage(detail) => storage_error(&detail.to_string()),
    }
}

type Result<T> = std::result::Result<T, RpcError>;

fn actor_ids<'a>(call: &Call<'a>) -> (&'a str, &'a str) {
    (
        call.context.actor.space_id.as_str(),
        call.context.actor.user_id.as_str(),
    )
}

/// Split a contract event into the sender's name + fields (the
/// sender never sees the typed event; callers build it typed).
pub(crate) fn capture_event(
    events: &ProductEvents,
    user_id: &str,
    event: AnalyticsEvent,
    identity: Option<&EventIdentity>,
    tags: &[(String, String)],
) {
    let Ok(mut value) = serde_json::to_value(&event) else {
        return;
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(name) = object
        .remove("name")
        .and_then(|v| v.as_str().map(str::to_owned))
    else {
        return;
    };
    let fields = std::mem::take(object);
    events.capture(user_id, &name, fields, identity, tags);
}

fn surface_wire(surface: AnalyticsSurface) -> &'static str {
    match surface {
        AnalyticsSurface::Web => "web",
        AnalyticsSurface::Desktop => "desktop",
        AnalyticsSurface::Ios => "ios",
        AnalyticsSurface::Android => "android",
    }
}

/// `onboarding/checklist` (L1-L7).
pub(crate) async fn checklist(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let (space_id, user_id) = actor_ids(call);
    let progress = progress(&pg.pool, space_id, user_id, billing_configured())
        .await
        .map_err(|error| db_error(&error))?;
    for (step, reward_cents) in &progress.granted {
        capture_event(
            &pg.events,
            user_id,
            AnalyticsEvent::OnboardingChecklistRewardGranted {
                step: *step,
                reward_cents: *reward_cents,
            },
            None,
            &[],
        );
    }
    serde_json::to_value(&progress.checklist).map_err(|_| storage_error("checklist encode"))
}

/// `onboarding/signupSurvey` (V1-V5).
pub(crate) async fn signup_survey(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    const PROCEDURE: &str = "onboarding.signupSurvey";
    let input = call
        .input
        .as_object()
        .ok_or_else(|| bad_input(PROCEDURE, "input"))?;
    let text_field = |field: &str, max_units: usize| -> Result<Option<String>> {
        match input.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if trimmed.encode_utf16().count() > max_units {
                    return Err(bad_input(PROCEDURE, field));
                }
                Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
            }
            Some(_) => Err(bad_input(PROCEDURE, field)),
        }
    };
    let reason = text_field("reason", 2000)?;
    let source = text_field("source", 500)?;
    let use_ = match input.get("use") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(match text.as_str() {
            "personal" => SignupSurveyUse::Personal,
            "work" => SignupSurveyUse::Work,
            "both" => SignupSurveyUse::Both,
            _ => return Err(bad_input(PROCEDURE, "use")),
        }),
        Some(_) => return Err(bad_input(PROCEDURE, "use")),
    };
    let team_size = match input.get("teamSize") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(match text.as_str() {
            "1" => SignupSurveyTeamSize::One,
            "2-10" => SignupSurveyTeamSize::TwoTo10,
            "11-50" => SignupSurveyTeamSize::ElevenTo50,
            "51-200" => SignupSurveyTeamSize::FiftyOneTo200,
            "201+" => SignupSurveyTeamSize::TwoHundredOnePlus,
            _ => return Err(bad_input(PROCEDURE, "teamSize")),
        }),
        Some(_) => return Err(bad_input(PROCEDURE, "teamSize")),
    };
    let (_space_id, user_id) = actor_ids(call);
    let answers = SurveyAnswers {
        reason: reason.clone(),
        use_: use_.map(|u| {
            match u {
                SignupSurveyUse::Personal => "personal",
                SignupSurveyUse::Work => "work",
                SignupSurveyUse::Both => "both",
            }
            .to_owned()
        }),
        team_size: if signup_survey_asks_team_size(use_) {
            team_size.map(|t| {
                match t {
                    SignupSurveyTeamSize::One => "1",
                    SignupSurveyTeamSize::TwoTo10 => "2-10",
                    SignupSurveyTeamSize::ElevenTo50 => "11-50",
                    SignupSurveyTeamSize::FiftyOneTo200 => "51-200",
                    SignupSurveyTeamSize::TwoHundredOnePlus => "201+",
                }
                .to_owned()
            })
        } else {
            None
        },
        source: source.clone(),
    };
    let created_at = save_survey(&pg.pool, user_id, &answers)
        .await
        .map_err(|error| db_error(&error))?;
    if billing_configured() {
        let text =
            signup_survey_analytics_text(answers.reason.as_deref(), answers.source.as_deref());
        let experiments = Experiments::from_env();
        let tags = experiments.tags_for_event("signup_survey_answered", None, user_id);
        capture_event(
            &pg.events,
            user_id,
            AnalyticsEvent::SignupSurveyAnswered {
                skipped: answers.skipped(),
                use_,
                team_size: if answers.team_size.is_some() {
                    team_size
                } else {
                    None
                },
                reason: text.reason.clone(),
                survey_source: text.survey_source.clone(),
            },
            Some(&EventIdentity {
                id: user_id.to_owned(),
                at: created_at,
            }),
            &tags,
        );
        if let Some(props) =
            signup_survey_person_properties(answers.reason.as_deref(), answers.source.as_deref())
        {
            let mut map = Map::new();
            if let Some(reason) = props.signup_survey_reason {
                map.insert("signupSurveyReason".to_owned(), Value::String(reason));
            }
            if let Some(source) = props.signup_survey_source {
                map.insert("signupSurveySource".to_owned(), Value::String(source));
            }
            pg.events.set_person_properties(user_id, map);
        }
    }
    Ok(json!({ "ok": true }))
}

/// `analytics/screen` (W1): exactly the two keys, or the validation answer.
pub(crate) async fn screen(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    const PROCEDURE: &str = "analytics.screen";
    let Some(object) = call.input.as_object() else {
        return Err(bad_input(PROCEDURE, "input"));
    };
    if object.len() != 2 || !object.contains_key("screen") || !object.contains_key("surface") {
        return Err(bad_input(PROCEDURE, "input"));
    }
    let parsed: AnalyticsScreenInput = serde_json::from_value(call.input.clone())
        .map_err(|error| RpcError::bad_request(format!("{PROCEDURE} input is invalid: {error}")))?;
    let (_space_id, user_id) = actor_ids(call);
    let experiments = Experiments::from_env();
    let tags =
        experiments.tags_for_event("screen_viewed", Some(surface_wire(parsed.surface)), user_id);
    capture_event(
        &pg.events,
        user_id,
        AnalyticsEvent::ScreenViewed {
            screen: parsed.screen,
            surface: parsed.surface,
        },
        None,
        &tags,
    );
    Ok(json!({ "ok": true }))
}

/// W2's measured pending sign-in, as the models area will supply it.
#[derive(Clone, Debug)]
pub(crate) struct SignInFacts {
    /// `device-code` or `auth-url` (TS `PiOAuthPending.mode`).
    pub mode: String,
    pub provider: Option<String>,
    pub surface: Option<String>,
    pub attempt: Option<i64>,
}

/// The pending OAuth sign-ins (default: none recorded).
pub(crate) trait PendingSignIns: Send + Sync {
    fn measured<'a>(
        &'a self,
        user_id: &'a str,
        login_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<SignInFacts>> + Send + 'a>>;
}

pub(crate) struct NoPendingSignIns;

impl PendingSignIns for NoPendingSignIns {
    fn measured<'a>(
        &'a self,
        _user_id: &'a str,
        _login_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<SignInFacts>> + Send + 'a>> {
        Box::pin(async move { None })
    }
}

fn sign_in_surface(surface: Option<&str>) -> Option<AnalyticsSurface> {
    match surface {
        Some("web") => Some(AnalyticsSurface::Web),
        Some("desktop") => Some(AnalyticsSurface::Desktop),
        Some("ios") => Some(AnalyticsSurface::Ios),
        Some("android") => Some(AnalyticsSurface::Android),
        _ => None,
    }
}

/// `analytics/modelSignInStep` (W2): only this person's pending
/// sign-in, and only when it was measured from its begin. Unknown,
/// another person's, or a failed lookup: nothing, still `{ok:true}`.
pub(crate) async fn model_sign_in_step(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    const PROCEDURE: &str = "analytics.modelSignInStep";
    let login_id = match call.input.get("loginId") {
        Some(Value::String(text)) => text.clone(),
        _ => return Err(bad_input(PROCEDURE, "loginId")),
    };
    let units = login_id.encode_utf16().count();
    if units == 0 || units > 64 {
        return Err(bad_input(PROCEDURE, "loginId"));
    }
    let page_opened = match call.input.get("step") {
        Some(Value::String(text)) if text == "page_opened" => true,
        Some(Value::String(text)) if text == "code_copied" => false,
        _ => return Err(bad_input(PROCEDURE, "step")),
    };
    let (_space_id, user_id) = actor_ids(call);
    if let Some(facts) = pg.pending_signins.measured(user_id, &login_id).await {
        // `modelConnectProperties(provider, "oauth")`: a compatible
        // endpoint sends no provider; a catalog id sends its
        // canonical form (catalog membership rides the models area).
        let (method, provider) = match facts.provider.as_deref() {
            Some(p) if p == OPENAI_COMPATIBLE_PROVIDER_ID => {
                (AnalyticsModelConnectMethod::Compatible, None)
            }
            Some(p) if !p.is_empty() => (
                AnalyticsModelConnectMethod::Oauth,
                Some(canonical_pi_provider_id(p).to_owned()),
            ),
            _ => (AnalyticsModelConnectMethod::Oauth, None),
        };
        let flow = if facts.mode == "device-code" {
            AnalyticsModelSignInFlow::DeviceCode
        } else {
            AnalyticsModelSignInFlow::PasteCode
        };
        let surface = sign_in_surface(facts.surface.as_deref());
        let attempt = facts.attempt;
        let event = if page_opened {
            AnalyticsEvent::ModelConnectPageOpened {
                method,
                provider,
                surface,
                attempt,
                flow,
            }
        } else {
            AnalyticsEvent::ModelConnectCodeCopied {
                method,
                provider,
                surface,
                attempt,
                flow,
            }
        };
        capture_event(&pg.events, user_id, event, None, &[]);
    }
    Ok(json!({ "ok": true }))
}
