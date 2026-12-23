//! Opt-in `GUILD_CREATE` onboarding message.
//!
//! This keeps the migration's welcome behaviour behind its own flag. A Rust shadow process can
//! therefore observe guild lifecycle events without posting a duplicate message while Node is
//! still authoritative.

use async_trait::async_trait;
use serenity::{
    builder::{CreateAllowedMentions, CreateEmbed, CreateEmbedFooter, CreateMessage},
    client::Context,
    model::{
        Permissions,
        application::Interaction,
        channel::{ChannelType, GuildChannel},
        guild::{Guild, Member},
    },
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use vozen_discord::{GatewayEventDispatchError, GatewayEventSink, VoiceResponseLocalizer};
use vozen_store::SqliteStore;

pub struct GuildWelcomeGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    localizer: VoiceResponseLocalizer,
}

impl GuildWelcomeGatewaySink {
    pub fn new(store: Arc<Mutex<SqliteStore>>) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            store,
            localizer: VoiceResponseLocalizer::from_generated_contract()
                .map_err(|_| GatewayEventDispatchError)?,
        })
    }

    fn welcome_embed(&self, locale: &str) -> CreateEmbed {
        let text = |key| {
            self.localizer
                .render_key(key, None, Some(locale), &BTreeMap::new())
                .expect("welcome keys exist in the checked translation contract")
        };
        CreateEmbed::new()
            .color(0x5865F2)
            .title(text("welcome.title"))
            // AI Act art. 50: the first message in a server says the voices are synthetic.
            .description(format!(
                "{}\n\n-# {}",
                text("welcome.description"),
                text("welcome.aiVoices")
            ))
            .footer(CreateEmbedFooter::new(text("welcome.footer")))
    }

    fn can_post(guild: &Guild, channel: &GuildChannel, member: &Member) -> bool {
        channel.kind == ChannelType::Text
            && guild.user_permissions_in(channel, member).contains(
                Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES | Permissions::EMBED_LINKS,
            )
    }

    fn pick_channel<'a>(guild: &'a Guild, member: &Member) -> Option<&'a GuildChannel> {
        if let Some(channel_id) = guild.system_channel_id
            && let Some(channel) = guild.channels.get(&channel_id)
            && Self::can_post(guild, channel, member)
        {
            return Some(channel);
        }
        guild
            .channels
            .values()
            .filter(|channel| Self::can_post(guild, channel, member))
            .min_by_key(|channel| (channel.position, channel.id.get()))
    }
}

#[async_trait]
impl GatewayEventSink for GuildWelcomeGatewaySink {
    async fn on_message(
        &self,
        _context: Context,
        _message: serenity::model::channel::Message,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_interaction(
        &self,
        _context: Context,
        _interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_guild_create_details(
        &self,
        context: Context,
        guild: Guild,
    ) -> Result<(), GatewayEventDispatchError> {
        let bot = context
            .http
            .get_current_user()
            .await
            .map_err(|_| GatewayEventDispatchError)?;
        let member = match guild.members.get(&bot.id).cloned() {
            Some(member) => member,
            None => guild
                .id
                .member(&context.http, bot.id)
                .await
                .map_err(|_| GatewayEventDispatchError)?,
        };
        let Some(channel) = Self::pick_channel(&guild, &member) else {
            return Ok(());
        };
        let locale = crate::ui::guild_locale(&self.store, Some(guild.id))?;
        let message = CreateMessage::new()
            .embed(self.welcome_embed(&locale))
            .components(crate::setup_wizard::welcome_components(
                &self.localizer,
                &locale,
            ))
            .allowed_mentions(no_mentions());
        channel
            .id
            .send_message(&context.http, message)
            .await
            .map_err(|_| GatewayEventDispatchError)?;
        Ok(())
    }

    async fn on_guild_delete(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .all_users(false)
        .all_roles(false)
        .everyone(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::model::{
        channel::GuildChannel,
        guild::Guild,
        guild::Member,
        id::{ChannelId, GuildId, UserId},
    };

    #[test]
    fn welcome_preview_payload_has_three_steps_and_shared_setup_button() {
        let sink = GuildWelcomeGatewaySink::new(Arc::new(Mutex::new(
            SqliteStore::open_in_memory().unwrap(),
        )))
        .unwrap();
        let payload = serde_json::to_value(
            CreateMessage::new()
                .embed(sink.welcome_embed("en"))
                .components(crate::setup_wizard::welcome_components(
                    &sink.localizer,
                    "en",
                ))
                .allowed_mentions(no_mentions()),
        )
        .unwrap();
        assert_eq!(payload["embeds"][0]["title"], "Welcome to Vozen");
        assert!(payload["embeds"][0]["fields"].is_null());
        let description = payload["embeds"][0]["description"].as_str().unwrap();
        let (steps, ai_notice) = description
            .split_once("\n\n-# ")
            .expect("steps followed by the AI notice");
        assert!(steps.contains("`/setup`") && steps.contains("`/join`"));
        assert!(steps.split_whitespace().count() <= 35);
        assert_eq!(
            ai_notice,
            "Vozen voices are AI-generated (synthetic speech)."
        );
        assert_eq!(
            payload["components"][1]["components"][0]["custom_id"],
            crate::setup_wizard::OPEN_ID
        );
        println!("WELCOME_PREVIEW={payload}");
    }

    /// Discord shows an embed footer as plain text.
    #[test]
    fn welcome_footer_has_no_markdown() {
        let sink = GuildWelcomeGatewaySink::new(Arc::new(Mutex::new(
            SqliteStore::open_in_memory().unwrap(),
        )))
        .unwrap();
        let catalog: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/voice-response-i18n.json"))
                .unwrap();
        for locale in catalog["supported_locales"].as_array().unwrap() {
            let locale = locale.as_str().unwrap();
            let embed = serde_json::to_value(sink.welcome_embed(locale)).unwrap();
            let footer = embed["footer"]["text"].as_str().unwrap();
            assert!(!footer.is_empty(), "{locale}");
            assert!(!footer.contains(['*', '_', '`']), "{locale}: {footer}");
        }
    }

    #[test]
    fn welcome_copy_and_buttons_follow_the_configured_public_language() {
        let sink = GuildWelcomeGatewaySink::new(Arc::new(Mutex::new(
            SqliteStore::open_in_memory().unwrap(),
        )))
        .unwrap();
        let embed = serde_json::to_value(sink.welcome_embed("pt")).unwrap();
        assert_eq!(embed["title"], "Bem-vindo ao Vozen");
        let buttons = serde_json::to_value(crate::setup_wizard::welcome_components(
            &sink.localizer,
            "pt",
        ))
        .unwrap();
        assert_eq!(buttons[1]["components"][0]["label"], "Configurar Vozen");
    }

    #[test]
    fn welcome_channel_falls_back_to_lowest_visible_text_channel() {
        let mut guild = Guild::default();
        guild.id = GuildId::new(7);
        guild.owner_id = UserId::new(42);
        let mut member = Member::default();
        member.user.id = UserId::new(42);

        let mut later = GuildChannel::default();
        later.id = ChannelId::new(20);
        later.kind = ChannelType::Text;
        later.position = 5;
        let mut first = GuildChannel::default();
        first.id = ChannelId::new(10);
        first.kind = ChannelType::Text;
        first.position = 1;
        guild.channels.insert(later.id, later);
        guild.channels.insert(first.id, first);

        assert_eq!(
            GuildWelcomeGatewaySink::pick_channel(&guild, &member).map(|channel| channel.id),
            Some(ChannelId::new(10))
        );
    }

    #[test]
    fn welcome_messages_disable_every_kind_of_mention() {
        let encoded = serde_json::to_value(no_mentions()).expect("allowed mentions json");
        assert_eq!(
            encoded
                .get("parse")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            encoded
                .get("users")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            encoded
                .get("roles")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );
    }
}
