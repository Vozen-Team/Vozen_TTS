//! Drops gateway events from accounts the operator blocked after an under-13 report.
//!
//! The block list lives in SQLite (`SqliteStore::erase_and_block_user`, owner-only
//! `POST /api/admin/privacy/block`). This filter sits in front of every promoted gateway slice, so
//! a blocked account's messages, slash commands, buttons and modals never reach a feature, and
//! nobody can run a message command (Speak, Translate, Transcribe) on its messages.
//! Voice-state and lifecycle events pass through unchanged: they keep the call map correct and
//! carry no content; the greeting and live transcription check the block themselves.
//!
//! The filter never locks SQLite per event: it matches against an in-memory snapshot of the block
//! keys, refreshed at most every `SNAPSHOT_TTL`. A new block therefore applies to gateway events
//! within that time; the erase itself is immediate.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serenity::{
    client::Context,
    model::{
        application::{CommandData, CommandType, Interaction, ResolvedTarget},
        id::UserId,
    },
};
use vozen_discord::{GatewayEventDispatchError, GatewayEventSink};
use vozen_store::{SqliteStore, processing_block_key};

const SNAPSHOT_TTL: Duration = Duration::from_secs(10);

struct Snapshot {
    keys: Arc<HashSet<String>>,
    loaded_at: Option<Instant>,
}

pub struct ProcessingBlockGatewayFilter {
    store: Arc<Mutex<SqliteStore>>,
    inner: Arc<dyn GatewayEventSink>,
    snapshot: RwLock<Snapshot>,
}

impl ProcessingBlockGatewayFilter {
    pub fn new(store: Arc<Mutex<SqliteStore>>, inner: Arc<dyn GatewayEventSink>) -> Self {
        Self {
            store,
            inner,
            snapshot: RwLock::new(Snapshot {
                keys: Arc::new(HashSet::new()),
                loaded_at: None,
            }),
        }
    }

    /// The current block keys. A failed refresh keeps the previous snapshot (logged): failing
    /// closed would silence every user.
    fn keys(&self) -> Arc<HashSet<String>> {
        if let Ok(snapshot) = self.snapshot.read()
            && snapshot
                .loaded_at
                .is_some_and(|loaded| loaded.elapsed() < SNAPSHOT_TTL)
        {
            return snapshot.keys.clone();
        }
        let fresh = self
            .store
            .lock()
            .ok()
            .and_then(|store| store.processing_block_keys().ok());
        let Ok(mut snapshot) = self.snapshot.write() else {
            return fresh.map(Arc::new).unwrap_or_default();
        };
        match fresh {
            Some(keys) => snapshot.keys = Arc::new(keys),
            None => eprintln!("[privacy-block] block list unavailable; keeping previous snapshot"),
        }
        snapshot.loaded_at = Some(Instant::now());
        snapshot.keys.clone()
    }

    fn any_blocked(&self, users: &[UserId]) -> bool {
        if users.is_empty() {
            return false;
        }
        let keys = self.keys();
        !keys.is_empty()
            && users
                .iter()
                .any(|user| keys.contains(&processing_block_key(&user.get().to_string())))
    }
}

/// The author of the message a message context-menu command targets, if Discord resolved it.
fn command_target_author(data: &CommandData) -> Option<UserId> {
    if data.kind != CommandType::Message {
        return None;
    }
    match data.target() {
        Some(ResolvedTarget::Message(message)) => Some(message.author.id),
        _ => None,
    }
}

/// Every account whose data an interaction would process: the user who triggered it and, for a
/// message command, the author of the target message.
fn interaction_subjects(interaction: &Interaction) -> Vec<UserId> {
    match interaction {
        Interaction::Command(command) | Interaction::Autocomplete(command) => {
            let mut users = vec![command.user.id];
            users.extend(command_target_author(&command.data));
            users
        }
        Interaction::Component(component) => vec![component.user.id],
        Interaction::Modal(modal) => vec![modal.user.id],
        _ => Vec::new(),
    }
}

#[async_trait]
impl GatewayEventSink for ProcessingBlockGatewayFilter {
    async fn on_ready(&self, context: Context) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_ready(context).await
    }

    async fn on_ready_guilds(
        &self,
        shard: serenity::model::gateway::ShardInfo,
        guild_ids: &[String],
    ) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_ready_guilds(shard, guild_ids).await
    }

    async fn on_entitlement_change(
        &self,
        context: Context,
    ) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_entitlement_change(context).await
    }

    async fn on_guild_create(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_guild_create(guild_id).await
    }

    async fn on_guild_create_details(
        &self,
        context: Context,
        guild: serenity::model::guild::Guild,
    ) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_guild_create_details(context, guild).await
    }

    async fn on_message(
        &self,
        context: Context,
        message: serenity::model::channel::Message,
    ) -> Result<(), GatewayEventDispatchError> {
        if self.any_blocked(&[message.author.id]) {
            return Ok(());
        }
        self.inner.on_message(context, message).await
    }

    async fn on_interaction(
        &self,
        context: Context,
        interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        if self.any_blocked(&interaction_subjects(&interaction)) {
            return Ok(());
        }
        self.inner.on_interaction(context, interaction).await
    }

    async fn on_voice_state_update(
        &self,
        context: Context,
        old: Option<serenity::model::voice::VoiceState>,
        new: serenity::model::voice::VoiceState,
    ) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_voice_state_update(context, old, new).await
    }

    async fn on_guild_role_delete(
        &self,
        guild_id: &str,
        role_id: &str,
    ) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_guild_role_delete(guild_id, role_id).await
    }

    async fn on_guild_delete(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        self.inner.on_guild_delete(guild_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(payload: serde_json::Value) -> CommandData {
        serde_json::from_value(payload).expect("valid Discord command payload")
    }

    #[test]
    fn message_commands_resolve_the_target_author() {
        let mut message = serde_json::to_value(serenity::model::channel::Message::default())
            .expect("serializable message defaults");
        message["id"] = serde_json::json!("42");
        message["channel_id"] = serde_json::json!("7");
        message["author"]["id"] = serde_json::json!("123456789012345678");
        let data = command(serde_json::json!({
            "id": "1",
            "name": "Speak",
            "type": 3,
            "target_id": "42",
            "resolved": {"messages": {"42": message}}
        }));
        assert_eq!(
            command_target_author(&data),
            Some(UserId::new(123_456_789_012_345_678))
        );
        let slash = command(serde_json::json!({"id": "1", "name": "tts", "type": 1}));
        assert_eq!(command_target_author(&slash), None);
    }

    #[test]
    fn blocked_lookup_uses_the_store_block_list() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .unwrap()
            .erase_and_block_user(
                "123456789012345678",
                vozen_store::ProcessingBlockReason::UnderAge,
                1,
            )
            .expect("block");
        struct Inert;
        #[async_trait]
        impl GatewayEventSink for Inert {
            async fn on_message(
                &self,
                _: Context,
                _: serenity::model::channel::Message,
            ) -> Result<(), GatewayEventDispatchError> {
                Ok(())
            }
            async fn on_interaction(
                &self,
                _: Context,
                _: Interaction,
            ) -> Result<(), GatewayEventDispatchError> {
                Ok(())
            }
            async fn on_guild_delete(&self, _: &str) -> Result<(), GatewayEventDispatchError> {
                Ok(())
            }
        }
        let filter = ProcessingBlockGatewayFilter::new(store, Arc::new(Inert));
        assert!(filter.any_blocked(&[UserId::new(123_456_789_012_345_678)]));
        assert!(!filter.any_blocked(&[UserId::new(223_456_789_012_345_678)]));
        assert!(filter.any_blocked(&[
            UserId::new(223_456_789_012_345_678),
            UserId::new(123_456_789_012_345_678)
        ]));
    }
}
