//! MSG-12: the API side of group events (TS
//! `handleChannelEvent` in `messaging-channel-events.ts`).
//!
//! The messaging sink that will call this (MSG-8) has not landed
//! in Rust yet, so the handler is a plain function over the
//! parsed inbound message, exercised directly by
//! `pg_messaging_groups`. All membership and fan-out work lives
//! in `rakazo_db::messaging_groups`.

use rakazo_adapters::messaging_twa::MessagingInboundMessage;
use rakazo_db::error::Result;
use rakazo_db::messaging_groups::{
    GroupAttachment, GroupChannelEvent, GroupDepartures, MessagingGroupsRepository,
};
use rakazo_db::space_keys::SharedKeyRing;

/// Handler state (TS `deps`): the pool and the content key ring.
pub struct MessagingGroupsState {
    repo: MessagingGroupsRepository,
}

impl MessagingGroupsState {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            repo: MessagingGroupsRepository::new(pool),
        }
    }

    pub fn with_keyring(pool: sqlx::PgPool, ring: SharedKeyRing) -> Self {
        Self {
            repo: MessagingGroupsRepository::with_keyring(pool, ring),
        }
    }

    /// Handle one parsed group message. Direct messages are
    /// MSG-10's path and are ignored here. Returns the channel
    /// id when the event was processed.
    pub async fn handle_channel_event(
        &self,
        message: &MessagingInboundMessage,
    ) -> Result<Option<String>> {
        if message.is_direct {
            return Ok(None);
        }
        let attachments: Vec<GroupAttachment> = message
            .attachments
            .iter()
            .map(|attachment| GroupAttachment {
                name: attachment.name.clone(),
                mime_type: attachment.mime_type.clone(),
                size: attachment.size,
                // Voice transcripts arrive with MSG-11's stored
                // artifacts; the parser does not carry them yet.
                transcript: None,
            })
            .collect();
        let departures = message
            .departures
            .as_ref()
            .map(|departures| GroupDepartures {
                addresses: departures.addresses.clone(),
                bot_left: departures.bot_left,
            });
        let event = GroupChannelEvent {
            provider: &message.provider,
            thread_id: &message.thread_id,
            from: &message.from,
            channel_name: message.channel_name.as_deref(),
            participants: &message.participants,
            roster_at_ms: message
                .roster_at_ms
                .or_else(|| message.roster_at_secs.map(|secs| secs * 1000)),
            departures,
            content: &message.content,
            media_url: message.media_url.as_deref(),
            transport: message.transport.as_deref(),
            handle: &message.handle,
            from_label: message.from_label.as_deref(),
            attachments: &attachments,
        };
        self.repo.handle_channel_event(&event).await
    }
}
