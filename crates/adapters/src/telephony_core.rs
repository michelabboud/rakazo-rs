//! The dyn-safe core telephony contract over the providers in
//! `telephony.rs` (MTG-16 step 2): boxed futures, owned
//! arguments, and a per-call deadline. The providers keep their
//! own async-fn trait for the memory router; these impls delegate
//! to it under the caller's deadline, exactly as TS layers its
//! 15 s provider timeout under the caller's signal.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use rakazo_core::telephony::{
    BoughtNumber, ObservationStatus, PhoneCallObservation, PhoneMediaCodec as CoreCodec,
    PhoneMediaEvent as CoreEvent, PhoneStreamTarget as CoreTarget, PlacePhoneCallRequest as CorePlace,
    TelephonyFuture, TelephonyProvider as CoreProvider, WebhookVerdict as CoreVerdict,
};

use crate::telephony::{
    PhoneCallStatus as ObsStatus, PhoneMediaEvent, PhoneStreamTarget, PlacePhoneCallRequest,
    TelephonyEmulator, TelephonyProvider, TwilioConfig, TwilioMediaCodec, TwilioTelephonyProvider,
    WebhookVerdict,
};

static MEDIA_CODEC: TwilioMediaCodec = TwilioMediaCodec;

impl CoreCodec for TwilioMediaCodec {
    fn parse(&self, message: &str) -> Option<CoreEvent> {
        use crate::telephony::PhoneMediaCodec as AdapterCodec;
        match AdapterCodec::parse(self, message)? {
            PhoneMediaEvent::Start {
                stream_id,
                call_external_id,
                parameters,
            } => Some(CoreEvent::Start {
                stream_id,
                call_external_id,
                parameters,
            }),
            PhoneMediaEvent::Audio { payload } => Some(CoreEvent::Audio { payload }),
            PhoneMediaEvent::Keys { digits } => Some(CoreEvent::Keys { digits }),
            PhoneMediaEvent::Stop => Some(CoreEvent::Stop),
        }
    }

    fn audio(&self, stream_id: &str, payload: &str) -> String {
        use crate::telephony::PhoneMediaCodec as AdapterCodec;
        AdapterCodec::audio(self, stream_id, payload)
    }

    fn clear(&self, stream_id: &str) -> String {
        use crate::telephony::PhoneMediaCodec as AdapterCodec;
        AdapterCodec::clear(self, stream_id)
    }

    fn keys(&self, stream_id: &str, digits: &str) -> String {
        use crate::telephony::PhoneMediaCodec as AdapterCodec;
        AdapterCodec::keys(self, stream_id, digits)
    }
}

fn to_adapter_target(target: &CoreTarget) -> PhoneStreamTarget {
    PhoneStreamTarget {
        url: target.url.clone(),
        parameters: target.parameters.clone(),
    }
}

fn to_core_status(status: ObsStatus) -> ObservationStatus {
    match status {
        ObsStatus::Ringing => ObservationStatus::Ringing,
        ObsStatus::Answered => ObservationStatus::Answered,
        ObsStatus::Completed => ObservationStatus::Completed,
        ObsStatus::Busy => ObservationStatus::Busy,
        ObsStatus::NoAnswer => ObservationStatus::NoAnswer,
        ObsStatus::Failed => ObservationStatus::Failed,
        ObsStatus::Canceled => ObservationStatus::Canceled,
    }
}

fn to_core_verdict(verdict: WebhookVerdict) -> CoreVerdict {
    match verdict {
        WebhookVerdict::Observation(obs) => CoreVerdict::Observation(PhoneCallObservation {
            external_id: obs.external_id,
            status: to_core_status(obs.status),
            duration_seconds: obs.duration_seconds,
        }),
        WebhookVerdict::Ignored => CoreVerdict::Ignored,
        WebhookVerdict::Invalid => CoreVerdict::Invalid,
    }
}

async fn within<T>(
    deadline: Duration,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    match tokio::time::timeout(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err("Telephony provider request failed".to_owned()),
    }
}

impl CoreProvider for TwilioTelephonyProvider {
    fn provider_id(&self) -> &str {
        "twilio"
    }

    fn offline(&self) -> bool {
        false
    }

    fn media(&self) -> &dyn CoreCodec {
        &MEDIA_CODEC
    }

    fn buy_number<'a>(
        &'a self,
        voice_url: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<BoughtNumber, String>> {
        Box::pin(async move {
            let (external_id, number) = within(deadline, TelephonyProvider::buy_number(self, &voice_url)).await?;
            Ok(BoughtNumber {
                external_id,
                number,
            })
        })
    }

    fn release_number<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move { within(deadline, TelephonyProvider::release_number(self, &external_id)).await })
    }

    fn place_call<'a>(
        &'a self,
        request: CorePlace,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let request = PlacePhoneCallRequest {
                from: request.from,
                to: request.to,
                stream: to_adapter_target(&request.stream),
                status_url: request.status_url,
                time_limit_seconds: u32::try_from(request.time_limit_seconds).unwrap_or(0),
                ring_seconds: u32::try_from(request.ring_seconds).unwrap_or(0),
            };
            within(deadline, TelephonyProvider::place_call(self, &request)).await
        })
    }

    fn redirect_call<'a>(
        &'a self,
        external_id: String,
        stream: CoreTarget,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let stream = to_adapter_target(&stream);
            within(deadline, TelephonyProvider::redirect_call(self, &external_id, &stream)).await
        })
    }

    fn hang_up<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move { within(deadline, TelephonyProvider::hang_up(self, &external_id)).await })
    }

    fn get_call<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<Option<PhoneCallObservation>, String>> {
        Box::pin(async move {
            let obs = within(deadline, TelephonyProvider::get_call(self, &external_id)).await?;
            Ok(obs.map(|o| PhoneCallObservation {
                external_id: o.external_id,
                status: to_core_status(o.status),
                duration_seconds: o.duration_seconds,
            }))
        })
    }

    fn inbound_response(&self, message: &str) -> (String, String) {
        TelephonyProvider::inbound_response(self, message)
    }

    fn verify_webhook(
        &self,
        url: &str,
        body: &str,
        signature: Option<&str>,
    ) -> CoreVerdict {
        to_core_verdict(TelephonyProvider::verify_webhook(
            self, url, body, signature,
        ))
    }
}

impl CoreProvider for TelephonyEmulator {
    fn provider_id(&self) -> &str {
        "emulator"
    }

    fn offline(&self) -> bool {
        true
    }

    fn media(&self) -> &dyn CoreCodec {
        &MEDIA_CODEC
    }

    fn buy_number<'a>(
        &'a self,
        voice_url: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<BoughtNumber, String>> {
        Box::pin(async move {
            let (external_id, number) = within(deadline, TelephonyProvider::buy_number(self, &voice_url)).await?;
            Ok(BoughtNumber {
                external_id,
                number,
            })
        })
    }

    fn release_number<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move { within(deadline, TelephonyProvider::release_number(self, &external_id)).await })
    }

    fn place_call<'a>(
        &'a self,
        request: CorePlace,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let request = PlacePhoneCallRequest {
                from: request.from,
                to: request.to,
                stream: to_adapter_target(&request.stream),
                status_url: request.status_url,
                time_limit_seconds: u32::try_from(request.time_limit_seconds).unwrap_or(0),
                ring_seconds: u32::try_from(request.ring_seconds).unwrap_or(0),
            };
            within(deadline, TelephonyProvider::place_call(self, &request)).await
        })
    }

    fn redirect_call<'a>(
        &'a self,
        external_id: String,
        stream: CoreTarget,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let stream = to_adapter_target(&stream);
            within(deadline, TelephonyProvider::redirect_call(self, &external_id, &stream)).await
        })
    }

    fn hang_up<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move { within(deadline, TelephonyProvider::hang_up(self, &external_id)).await })
    }

    fn get_call<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<Option<PhoneCallObservation>, String>> {
        Box::pin(async move {
            let obs = within(deadline, TelephonyProvider::get_call(self, &external_id)).await?;
            Ok(obs.map(|o| PhoneCallObservation {
                external_id: o.external_id,
                status: to_core_status(o.status),
                duration_seconds: o.duration_seconds,
            }))
        })
    }

    fn inbound_response(&self, message: &str) -> (String, String) {
        TelephonyProvider::inbound_response(self, message)
    }

    fn verify_webhook(
        &self,
        url: &str,
        body: &str,
        signature: Option<&str>,
    ) -> CoreVerdict {
        to_core_verdict(TelephonyProvider::verify_webhook(
            self, url, body, signature,
        ))
    }
}

/// TS `configuredTelephony`: no provider configured means no
/// calls; the emulator is banned in production; anything else
/// unknown is a start-up error. `env` reads one variable.
pub fn configured_telephony(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn CoreProvider>>, String> {
    let provider = env("TELEPHONY_PROVIDER")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    match provider.as_deref() {
        None => Ok(None),
        Some("emulator") => {
            crate::telephony::ensure_emulator_allowed(env("NODE_ENV").as_deref())?;
            Ok(Some(Arc::new(TelephonyEmulator::new())))
        }
        Some("twilio") => {
            let config = TwilioConfig::from_env(env)?;
            Ok(Some(Arc::new(TwilioTelephonyProvider::new(config))))
        }
        Some(_) => Err("Unknown telephony provider".to_owned()),
    }
}

/// TS `configuredTelephonySpaces`: the emulator serves every
/// space, `*` serves every space, otherwise the listed ids
/// (an empty list serves none). `None` means all spaces.
pub fn configured_telephony_spaces(
    provider: &dyn CoreProvider,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<HashSet<String>> {
    let listed = env("TELEPHONY_SPACE_IDS").unwrap_or_default();
    if provider.offline() || listed.trim() == "*" {
        return None;
    }
    Some(
        listed
            .split(',')
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect(),
    )
}
