//! Photon sends (MSG-30 V5): TS sends through
//! spectrum-ts over gRPC (`sendMultipart` on the
//! AdvancedIMessage client, cloud tokens from the
//! Spectrum REST token endpoint). That client is not
//! built (owner decision pending on the transport), so
//! a Photon send fails permanently with that reason
//! instead of queueing retries that can never land;
//! receiving by signed webhook (V7) is unaffected.

use crate::messaging_receive::photon::decode_photon_thread_id;
use crate::messaging_registry::ResolvedThread;

use super::{PlatformSender, SendError, SendFile, SentMessage};

const UNAVAILABLE: &str =
    "Photon iMessage sending is unavailable: it needs the Spectrum gRPC client, which is not built";

impl PlatformSender {
    pub(super) async fn photon_send(
        &self,
        resolved: &ResolvedThread,
        _body: &str,
        _file: Option<&SendFile>,
    ) -> Result<SentMessage, SendError> {
        if decode_photon_thread_id(&resolved.native_thread_id).is_none() {
            return Err(SendError::transient("invalid imessage thread id"));
        }
        Err(SendError::permanent(UNAVAILABLE))
    }

    /// Typing needs the same gRPC client; the receipt
    /// caller swallows failures either way.
    pub(super) async fn photon_typing(&self, _resolved: &ResolvedThread) -> Result<(), SendError> {
        Err(SendError::transient("provider request failed"))
    }

    pub(super) async fn photon_open_direct(
        &self,
        _mount: &crate::messaging_rest::MountedPlatform,
        _address: &str,
    ) -> Result<String, SendError> {
        Err(SendError::permanent(UNAVAILABLE))
    }
}
