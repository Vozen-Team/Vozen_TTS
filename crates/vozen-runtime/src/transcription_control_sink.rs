//! Opt-in gateway adapter for `/transcribe revoke`.
//!
//! This leaf only withdraws the invoking user's consent row. Live receiver start/stop is handled
//! by the separate consent-gated live sink; keeping revoke independent lets operators withdraw
//! consent even when the live receiver canary is being disabled.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, RwLock},
};

use crate::ui::message_embed;
use serenity::{
    builder::{CreateInteractionResponse, CreateInteractionResponseMessage},
    client::Context,
    model::application::Interaction,
};
use vozen_discord::{
    GatewayEventDispatchError, GatewayEventSink, VoiceResponseLocalizer,
    parse_transcription_control_command,
};
use vozen_store::SqliteStore;

/// Process-local consent cache read by the 20 ms Songbird receiver. The audio callback never
/// touches SQLite; lifecycle/interaction handlers refresh this cache outside the audio thread.
#[derive(Clone, Default)]
pub struct SttConsentRegistry {
    by_guild: Arc<RwLock<BTreeMap<String, BTreeSet<u64>>>>,
}

impl SttConsentRegistry {
    #[cfg(any(feature = "voice-driver", test))]
    pub fn is_consented(&self, guild_id: &str, user_id: u64) -> bool {
        self.by_guild.read().ok().is_some_and(|all| {
            all.get(guild_id)
                .is_some_and(|users| users.contains(&user_id))
        })
    }

    #[cfg(any(feature = "voice-driver", test))]
    pub fn grant(&self, guild_id: &str, user_id: u64) {
        if let Ok(mut all) = self.by_guild.write() {
            all.entry(guild_id.to_owned()).or_default().insert(user_id);
        }
    }

    /// Returns whether the user's consent was active in the guild.
    pub fn revoke(&self, guild_id: &str, user_id: u64) -> bool {
        let Ok(mut all) = self.by_guild.write() else {
            return false;
        };
        let Some(users) = all.get_mut(guild_id) else {
            return false;
        };
        let was_consented = users.remove(&user_id);
        if users.is_empty() {
            all.remove(guild_id);
        }
        was_consented
    }

    pub fn revoke_user_everywhere(&self, user_id: u64) {
        if let Ok(mut all) = self.by_guild.write() {
            all.retain(|_, users| {
                users.remove(&user_id);
                !users.is_empty()
            });
        }
    }

    #[cfg(feature = "voice-driver")]
    pub fn clear_guild(&self, guild_id: &str) {
        if let Ok(mut all) = self.by_guild.write() {
            all.remove(guild_id);
        }
    }
}

pub struct TranscriptionControlGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    localizer: VoiceResponseLocalizer,
    consent_registry: SttConsentRegistry,
}

impl TranscriptionControlGatewaySink {
    pub fn new_with_registry(
        store: Arc<Mutex<SqliteStore>>,
        consent_registry: SttConsentRegistry,
    ) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            store,
            localizer: VoiceResponseLocalizer::from_generated_contract()
                .map_err(|_| GatewayEventDispatchError)?,
            consent_registry,
        })
    }

    /// Withdraws the consent and returns the key of the reply. A running session stops listening
    /// to the user even when the database has no row for them or cannot be written.
    fn revoke(
        &self,
        guild_id: &str,
        user_id: u64,
    ) -> Result<&'static str, GatewayEventDispatchError> {
        let removed_row = self
            .store
            .lock()
            .map_err(|_| GatewayEventDispatchError)
            .and_then(|store| {
                store
                    .revoke_stt_consent(&user_id.to_string(), guild_id)
                    .map_err(|_| GatewayEventDispatchError)
            });
        let was_live = self.consent_registry.revoke(guild_id, user_id);
        Ok(if removed_row? || was_live {
            "stt.revoked"
        } else {
            "stt.revokeNone"
        })
    }

    fn response(
        &self,
        command: &serenity::model::application::CommandInteraction,
    ) -> Result<String, GatewayEventDispatchError> {
        let Some(guild_id) = command.guild_id else {
            return self
                .localizer
                .render_key(
                    "stt.guildOnly",
                    Some(&command.locale),
                    command.guild_locale.as_deref(),
                    &BTreeMap::new(),
                )
                .ok_or(GatewayEventDispatchError);
        };
        let key = self.revoke(&guild_id.get().to_string(), command.user.id.get())?;
        self.localizer
            .render_key(
                key,
                Some(&command.locale),
                command.guild_locale.as_deref(),
                &BTreeMap::new(),
            )
            .ok_or(GatewayEventDispatchError)
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for TranscriptionControlGatewaySink {
    async fn on_message(
        &self,
        _context: Context,
        _message: serenity::model::channel::Message,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_interaction(
        &self,
        context: Context,
        interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        let Interaction::Command(command) = interaction else {
            return Ok(());
        };
        let Some(_) = parse_transcription_control_command(&command.data)
            .map_err(|_| GatewayEventDispatchError)?
        else {
            return Ok(());
        };
        let response = CreateInteractionResponseMessage::new()
            .embeds(vec![message_embed(self.response(&command)?)])
            .ephemeral(true);
        command
            .create_response(&context, CreateInteractionResponse::Message(response))
            .await
            .map_err(|_| GatewayEventDispatchError)?;
        Ok(())
    }

    async fn on_guild_delete(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoke_without_a_row_still_clears_memory_and_reports_revoked() {
        let registry = SttConsentRegistry::default();
        let sink = TranscriptionControlGatewaySink::new_with_registry(
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            registry.clone(),
        )
        .expect("sink");
        registry.grant("1", 7);
        registry.grant("1", 8);

        assert_eq!(sink.revoke("1", 7).expect("revoke"), "stt.revoked");
        assert!(!registry.is_consented("1", 7));
        assert!(registry.is_consented("1", 8));
        assert_eq!(sink.revoke("1", 7).expect("revoke"), "stt.revokeNone");
    }

    #[test]
    fn revoke_with_only_a_row_reports_revoked() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.grant_stt_consent("7", "1", 1).expect("consent");
        let sink = TranscriptionControlGatewaySink::new_with_registry(
            Arc::new(Mutex::new(store)),
            SttConsentRegistry::default(),
        )
        .expect("sink");

        assert_eq!(sink.revoke("1", 7).expect("revoke"), "stt.revoked");
        assert!(
            !sink
                .store
                .lock()
                .expect("store")
                .has_stt_consent("7", "1")
                .expect("row")
        );
    }
}
