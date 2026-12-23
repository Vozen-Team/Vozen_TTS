//! Opt-in gateway adapter for the public `/help` command.

use std::collections::BTreeMap;

use serenity::{
    builder::{
        CreateEmbed, CreateEmbedFooter, CreateInteractionResponse, CreateInteractionResponseMessage,
    },
    client::Context,
    model::application::Interaction,
};
use vozen_contracts::DiscordCommandCatalog;
use vozen_discord::{
    GatewayEventDispatchError, GatewayEventSink, VoiceResponseLocalizer, parse_help_command,
};

const COMMANDS: &str = include_str!("../../../contracts/discord-commands.json");
const SOURCE_URL: &str = "https://github.com/Rexy40407/vozen";
const BRAND_COLOR: u32 = 0x5865F2;

pub struct HelpGatewaySink {
    support_url: String,
    localizer: VoiceResponseLocalizer,
}

impl HelpGatewaySink {
    pub fn new(support_url: String) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            support_url,
            localizer: VoiceResponseLocalizer::from_generated_contract()
                .map_err(|_| GatewayEventDispatchError)?,
        })
    }

    fn message(
        &self,
        (locale, guild_locale): (&str, Option<&str>),
        key: &str,
        parameters: &BTreeMap<&str, String>,
    ) -> Result<String, GatewayEventDispatchError> {
        self.localizer
            .render_key(key, Some(locale), guild_locale, parameters)
            .ok_or(GatewayEventDispatchError)
    }

    fn response(
        &self,
        locales: (&str, Option<&str>),
    ) -> Result<CreateEmbed, GatewayEventDispatchError> {
        let quick_start = self.message(locales, "help.quickStartBody", &BTreeMap::new())?;
        let started = self.message(locales, "help.groupStartedBody", &BTreeMap::new())?;
        let voice = self.message(locales, "help.groupVoiceBody", &BTreeMap::new())?;
        let fun = self.message(locales, "help.groupFunBody", &BTreeMap::new())?;
        let admin = self.message(locales, "help.groupAdminBody", &BTreeMap::new())?;
        let mut more = self.message(locales, "help.groupMoreBody", &BTreeMap::new())?;

        if let Ok(catalog) = DiscordCommandCatalog::from_json(COMMANDS) {
            let mentioned = [
                quick_start.as_str(),
                started.as_str(),
                voice.as_str(),
                fun.as_str(),
                admin.as_str(),
                more.as_str(),
            ]
            .join("\n");
            // Owner commands exist only in the control server, and message actions have no slash:
            // `help.contextMenu` tells where those are.
            let missing = catalog
                .public_commands
                .iter()
                .filter(|command| command.kind.unwrap_or(1) == 1)
                .map(|command| command.name.as_str())
                .filter(|name| !mentioned.contains(&format!("/{name}")))
                .map(|name| format!("• /{name}"))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                more.push('\n');
                more.push_str(&missing.join("\n"));
            }
        }
        more.push('\n');
        more.push_str(&self.message(locales, "help.contextMenu", &BTreeMap::new())?);

        let mut support = BTreeMap::new();
        support.insert("url", self.support_url.clone());
        let support = self.message(locales, "help.support", &support)?;
        let mut source = BTreeMap::new();
        source.insert("url", SOURCE_URL.to_owned());
        let source = self.message(locales, "help.source", &source)?;
        let mut footer = BTreeMap::new();
        footer.insert("command", "/setup".to_owned());

        Ok(CreateEmbed::new()
            .color(BRAND_COLOR)
            .title(self.message(locales, "help.embedTitle", &BTreeMap::new())?)
            .description(format!(
                "{}\n{}\n{}\n\n{}\n\n{}\n{}",
                self.message(locales, "help.title", &BTreeMap::new())?,
                self.message(locales, "help.intro", &BTreeMap::new())?,
                // AI Act art. 50: tell users the voices are synthetic.
                self.message(locales, "welcome.aiVoices", &BTreeMap::new())?,
                self.message(locales, "welcome.enginePlans", &BTreeMap::new())?,
                support,
                source,
            ))
            .field(
                self.message(locales, "help.quickStartTitle", &BTreeMap::new())?,
                quick_start,
                false,
            )
            .field(
                self.message(locales, "help.groupStarted", &BTreeMap::new())?,
                started,
                false,
            )
            .field(
                self.message(locales, "help.groupVoice", &BTreeMap::new())?,
                voice,
                false,
            )
            .field(
                self.message(locales, "help.groupFun", &BTreeMap::new())?,
                fun,
                false,
            )
            .field(
                self.message(locales, "help.groupAdmin", &BTreeMap::new())?,
                admin,
                false,
            )
            .field(
                self.message(locales, "help.groupMore", &BTreeMap::new())?,
                more,
                false,
            )
            .footer(CreateEmbedFooter::new(self.message(
                locales,
                "help.footer",
                &footer,
            )?)))
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for HelpGatewaySink {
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
        if parse_help_command(&command.data)
            .map_err(|_| GatewayEventDispatchError)?
            .is_none()
        {
            return Ok(());
        }
        let response = CreateInteractionResponseMessage::new()
            .embeds(vec![self.response((
                command.locale.as_str(),
                command.guild_locale.as_deref(),
            ))?])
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
    use vozen_contracts::VoiceResponseCatalog;

    #[test]
    fn source_and_support_urls_are_stable_inputs() {
        assert_eq!(SOURCE_URL, "https://github.com/Rexy40407/vozen");
        assert!(COMMANDS.contains("\"name\": \"help\""));
    }

    #[test]
    fn help_embed_uses_the_typescript_brand_blurple() {
        assert_eq!(BRAND_COLOR, 0x5865F2);
    }

    /// The help embed of every supported language, as sent to Discord.
    fn help_embeds() -> Vec<(String, serde_json::Value)> {
        let sink =
            HelpGatewaySink::new("https://discord.gg/4kYw2WUbNN".to_owned()).expect("help sink");
        help_messages()
            .supported_locales
            .into_iter()
            .map(|locale| {
                let embed = sink.response((locale.as_str(), None)).expect("help embed");
                (locale, serde_json::to_value(embed).expect("embed json"))
            })
            .collect()
    }

    fn help_messages() -> VoiceResponseCatalog {
        VoiceResponseCatalog::from_json(include_str!("../../../contracts/voice-response-i18n.json"))
            .expect("messages")
    }

    #[test]
    fn help_never_lists_owner_or_context_menu_commands() {
        let catalog = DiscordCommandCatalog::from_json(COMMANDS).expect("commands");
        let (slash, actions) = catalog
            .public_commands
            .iter()
            .partition::<Vec<_>, _>(|command| command.kind.unwrap_or(1) == 1);
        assert_eq!(actions.len(), 3);
        for (locale, embed) in help_embeds() {
            let text = embed["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .map(|field| field["value"].as_str().expect("field text"))
                .collect::<Vec<_>>()
                .join("\n");
            for command in &catalog.owner_commands {
                assert!(!text.contains(&command.name), "{locale}: {}", command.name);
            }
            for command in &slash {
                let name = format!("/{}", command.name);
                assert!(text.contains(&name), "{locale} lacks {name}");
            }
            let menu = text.lines().last().expect("context menu line");
            assert!(menu.contains("Apps"), "{locale}: {menu}");
            for command in &actions {
                let name = format!("/{}", command.name);
                assert!(!text.contains(&name), "{locale} lists {name}");
                assert!(menu.contains(&command.name), "{locale}: {menu}");
            }
        }
    }

    #[test]
    fn help_fields_fit_discord_limits() {
        let length =
            |text: &serde_json::Value| text.as_str().expect("embed text").encode_utf16().count();
        for (locale, embed) in help_embeds() {
            let mut total = length(&embed["title"])
                + length(&embed["description"])
                + length(&embed["footer"]["text"]);
            for field in embed["fields"].as_array().expect("fields") {
                assert!(length(&field["name"]) <= 256, "{locale}: {}", field["name"]);
                assert!(
                    length(&field["value"]) <= 1_024,
                    "{locale}: {}",
                    field["name"]
                );
                total += length(&field["name"]) + length(&field["value"]);
            }
            assert!(total <= 6_000, "{locale}: {total}");
        }
    }

    /// Arabic and Persian describe the options in words, so only the literal names are compared.
    #[test]
    fn help_names_only_existing_config_options() {
        let catalog = DiscordCommandCatalog::from_json(COMMANDS).expect("commands");
        let options = catalog
            .public_commands
            .iter()
            .find(|command| command.name == "config")
            .and_then(|command| command.options.as_deref())
            .expect("config options");
        let messages = help_messages();
        for locale in &messages.supported_locales {
            let admin = messages
                .message("help.groupAdminBody", locale)
                .expect("admin help");
            let listed = admin
                .split_once("/config")
                .and_then(|(_, rest)| rest.split_once(" · "))
                .expect("config line")
                .0;
            for name in listed
                .split([',', '、', '،', '—', '\n'])
                .map(str::trim)
                .filter(|name| !name.is_empty() && name.is_ascii())
            {
                assert!(
                    options.iter().any(|option| option.name == name),
                    "{locale}: /config {name}"
                );
            }
            assert!(
                !listed.contains("النطق") && !listed.contains("تلفظ"),
                "{locale}"
            );
        }
    }
}
