//! Opt-in gateway adapter for the destructive `/privacy erase` flow.

use std::{
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{transcription_control_sink::SttConsentRegistry, ui::message_embed};
use serenity::{
    builder::{
        CreateActionRow, CreateButton, CreateInteractionResponse, CreateInteractionResponseMessage,
    },
    client::Context,
    model::application::{ButtonStyle, Interaction},
};
use vozen_discord::{
    GatewayEventDispatchError, GatewayEventSink, VoiceResponseLocalizer,
    parse_privacy_erase_command,
};
use vozen_store::{SqliteStore, VOTE_REWARD_MS};

const CONFIRMATION_TTL_SECONDS: i64 = 30;

fn confirmation_is_fresh(issued_at: i64, now: i64) -> bool {
    issued_at <= now && now.saturating_sub(issued_at) <= CONFIRMATION_TTL_SECONDS
}

pub struct PrivacyGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    localizer: VoiceResponseLocalizer,
    consent_registry: SttConsentRegistry,
}

impl PrivacyGatewaySink {
    pub fn new(
        store: Arc<Mutex<SqliteStore>>,
        consent_registry: SttConsentRegistry,
    ) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            store,
            consent_registry,
            localizer: VoiceResponseLocalizer::from_generated_contract()
                .map_err(|_| GatewayEventDispatchError)?,
        })
    }

    fn message(
        &self,
        key: &str,
        locale: &str,
        guild_locale: Option<&str>,
    ) -> Result<String, GatewayEventDispatchError> {
        self.localizer
            .render_key(key, Some(locale), guild_locale, &Default::default())
            .ok_or(GatewayEventDispatchError)
    }

    fn warning(
        &self,
        command: &serenity::model::application::CommandInteraction,
    ) -> Result<String, GatewayEventDispatchError> {
        let user_id = command.user.id.to_string();
        let now_ms = now_ms();
        let store = self.store.lock().map_err(|_| GatewayEventDispatchError)?;
        let keeps_premium = store
            .has_kept_premium(&user_id, now_ms)
            .map_err(|_| GatewayEventDispatchError)?;
        let loses_vote_plus = store
            .vote_reward_at(&user_id)
            .map_err(|_| GatewayEventDispatchError)?
            .is_some_and(|rewarded_at| rewarded_at.saturating_add(VOTE_REWARD_MS) > now_ms);
        let mut keys = vec!["privacy.eraseConfirm"];
        if keeps_premium {
            keys.push("privacy.erasePremiumNote");
        }
        if loses_vote_plus {
            keys.push("privacy.eraseVoteNote");
        }
        let paragraphs = keys
            .into_iter()
            .map(|key| self.message(key, &command.locale, command.guild_locale.as_deref()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(paragraphs.join("\n\n"))
    }

    /// Erases the user's data and withdraws their transcription consent from running sessions.
    /// Returns false, with nothing withdrawn, when the database refuses the erasure.
    fn erase(&self, user_id: u64) -> Result<bool, GatewayEventDispatchError> {
        let store = self.store.lock().map_err(|_| GatewayEventDispatchError)?;
        let erased = store.erase_user_data(&user_id.to_string()).is_ok();
        if erased {
            self.consent_registry.revoke_user_everywhere(user_id);
        }
        Ok(erased)
    }

    fn confirmation_id(action: &str, user_id: &str, issued_at: i64) -> String {
        format!("privacy:{action}:{user_id}:{issued_at}")
    }

    fn parse_confirmation(id: &str) -> Option<(&str, &str, i64)> {
        let mut parts = id.split(':');
        if parts.next()? != "privacy" {
            return None;
        }
        let action = parts.next()?;
        let user_id = parts.next()?;
        let issued_at = parts.next()?.parse().ok()?;
        (parts.next().is_none() && matches!(action, "yes" | "no"))
            .then_some((action, user_id, issued_at))
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for PrivacyGatewaySink {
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
        match interaction {
            Interaction::Command(command) => {
                if parse_privacy_erase_command(&command.data)
                    .map_err(|_| GatewayEventDispatchError)?
                    .is_none()
                {
                    return Ok(());
                }
                let issued_at = now_seconds();
                let user_id = command.user.id.to_string();
                let response = CreateInteractionResponseMessage::new()
                    .embeds(vec![message_embed(self.warning(&command)?)])
                    .components(vec![CreateActionRow::Buttons(vec![
                        CreateButton::new(Self::confirmation_id("yes", &user_id, issued_at))
                            .label(self.message(
                                "privacy.eraseYes",
                                &command.locale,
                                command.guild_locale.as_deref(),
                            )?)
                            .style(ButtonStyle::Danger)
                            .emoji('🗑'),
                        CreateButton::new(Self::confirmation_id("no", &user_id, issued_at))
                            .label(self.message(
                                "privacy.eraseNo",
                                &command.locale,
                                command.guild_locale.as_deref(),
                            )?)
                            .style(ButtonStyle::Secondary),
                    ])])
                    .ephemeral(true);
                command
                    .create_response(&context, CreateInteractionResponse::Message(response))
                    .await
                    .map_err(|_| GatewayEventDispatchError)?;
            }
            Interaction::Component(component) => {
                let Some((action, expected_user, issued_at)) =
                    Self::parse_confirmation(&component.data.custom_id)
                else {
                    return Ok(());
                };
                let current_user = component.user.id.to_string();
                let now = now_seconds();
                if expected_user != current_user || !confirmation_is_fresh(issued_at, now) {
                    let response = CreateInteractionResponseMessage::new()
                        .embeds(vec![message_embed(self.message(
                            "privacy.eraseCancelled",
                            &component.locale,
                            component.guild_locale.as_deref(),
                        )?)])
                        .ephemeral(true);
                    component
                        .create_response(&context, CreateInteractionResponse::Message(response))
                        .await
                        .map_err(|_| GatewayEventDispatchError)?;
                    return Ok(());
                }
                let content = if action == "yes" {
                    let key = if self.erase(component.user.id.get())? {
                        "privacy.eraseDone"
                    } else {
                        "error.generic"
                    };
                    self.message(key, &component.locale, component.guild_locale.as_deref())?
                } else {
                    self.message(
                        "privacy.eraseCancelled",
                        &component.locale,
                        component.guild_locale.as_deref(),
                    )?
                };
                let response = CreateInteractionResponseMessage::new()
                    .embeds(vec![message_embed(content)])
                    .components(Vec::new())
                    .ephemeral(true);
                component
                    .create_response(&context, CreateInteractionResponse::UpdateMessage(response))
                    .await
                    .map_err(|_| GatewayEventDispatchError)?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_guild_delete(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}

#[cfg(test)]
mod tests {
    use serenity::model::application::CommandInteraction;

    use super::*;

    #[test]
    fn erasing_user_data_revokes_live_consent_in_every_guild() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.grant_stt_consent("7", "1", 1).expect("consent");
        let registry = SttConsentRegistry::default();
        registry.grant("1", 7);
        registry.grant("2", 7);
        registry.grant("2", 8);
        let sink =
            PrivacyGatewaySink::new(Arc::new(Mutex::new(store)), registry.clone()).expect("sink");

        assert!(sink.erase(7).expect("erase"));
        assert!(!registry.is_consented("1", 7));
        assert!(!registry.is_consented("2", 7));
        assert!(registry.is_consented("2", 8));
        assert!(
            !sink
                .store
                .lock()
                .expect("store")
                .has_stt_consent("7", "1")
                .expect("row")
        );
    }

    #[test]
    fn the_erase_warning_says_what_happens_to_each_kind_of_premium() {
        const KEPT: &str = "your paid Premium/Plus and its purchase history are kept";
        const VOTE: &str = "the Plus you got by voting on top.gg is deleted too";
        let now = now_ms();
        let store = SqliteStore::open_in_memory().expect("store");
        let vote = store
            .claim_vote_reward("10001", now, "a-test-secret-with-at-least-32-characters")
            .expect("vote");
        assert!(vote.granted);
        store
            .grant_user_premium("10002", 30, "test", now)
            .expect("plus");
        store
            .grant_guild_premium("2", 30, "test", now)
            .expect("server");
        let sink =
            PrivacyGatewaySink::new(Arc::new(Mutex::new(store)), SttConsentRegistry::default())
                .expect("sink");
        let warning = |user_id: &str| {
            let payload = serde_json::json!({
                "id": "1", "application_id": "1", "token": "token", "version": 1,
                "guild_id": "2", "channel_id": "3", "member": null,
                "user": {"id": user_id, "username": "user", "discriminator": "0"},
                "data": {"id": "1", "name": "privacy", "type": 1, "options": []},
                "app_permissions": null, "locale": "en-US", "guild_locale": null,
                "entitlements": [], "authorizing_integration_owners": {}, "context": null,
                "attachment_size_limit": 0
            });
            let command: CommandInteraction =
                serde_json::from_str(&payload.to_string()).expect("Discord command payload");
            sink.warning(&command).expect("warning")
        };

        let voter = warning("10001");
        assert!(voter.contains(VOTE), "{voter}");
        assert!(!voter.contains(KEPT), "{voter}");
        let paid = warning("10002");
        assert!(paid.contains(KEPT), "{paid}");
        assert!(!paid.contains(VOTE), "{paid}");
        // The server has Premium, but this member did not pay for it.
        let member = warning("10003");
        assert!(member.starts_with("⚠️"), "{member}");
        assert!(!member.contains(KEPT), "{member}");
        assert!(!member.contains(VOTE), "{member}");
    }

    #[test]
    fn confirmation_ids_bind_action_user_and_expiry() {
        let id = PrivacyGatewaySink::confirmation_id("yes", "123", 456);
        assert_eq!(
            PrivacyGatewaySink::parse_confirmation(&id),
            Some(("yes", "123", 456))
        );
        assert!(PrivacyGatewaySink::parse_confirmation("privacy:yes:123:not-a-time").is_none());
        assert!(PrivacyGatewaySink::parse_confirmation("privacy:yes:123:456:extra").is_none());
    }

    #[test]
    fn future_and_expired_confirmations_are_not_fresh() {
        assert!(super::confirmation_is_fresh(100, 100));
        assert!(super::confirmation_is_fresh(70, 100));
        assert!(!super::confirmation_is_fresh(69, 100));
        assert!(!super::confirmation_is_fresh(101, 100));
    }
}
