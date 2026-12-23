//! Localised rendering for promoted voice command responses.
//!
//! The source strings are generated from the Node catalogue. This adapter owns no user content
//! and makes no network request; callers pass only already-sanitised display values for the small
//! set of existing placeholders.

use std::collections::BTreeMap;

use thiserror::Error;
use vozen_contracts::{VoiceResponseCatalog, VoiceResponseContractError};

use crate::{
    CoreVoiceResponse,
    command_outcome::{note_key, note_voice_response},
};

const VOICE_RESPONSE_I18N: &str = include_str!("../../../contracts/voice-response-i18n.json");

#[derive(Debug, Error)]
pub enum VoiceResponseLocalizerError {
    #[error("generated voice response i18n contract is invalid: {0}")]
    Contract(#[from] VoiceResponseContractError),
}

#[derive(Clone)]
pub struct VoiceResponseLocalizer {
    catalog: VoiceResponseCatalog,
}

impl VoiceResponseLocalizer {
    pub fn from_generated_contract() -> Result<Self, VoiceResponseLocalizerError> {
        Ok(Self {
            catalog: VoiceResponseCatalog::from_json(VOICE_RESPONSE_I18N)?,
        })
    }

    /// Uses Node's locale ordering and keeps an unresolved placeholder literal, matching the
    /// existing TypeScript `t()` function. A `NotPromoted` response intentionally renders no
    /// text so an event handler cannot accidentally claim ownership of it.
    #[must_use]
    pub fn render(
        &self,
        response: CoreVoiceResponse,
        interaction_locale: Option<&str>,
        guild_locale: Option<&str>,
        parameters: &BTreeMap<&str, String>,
    ) -> Option<String> {
        let key = response.catalog_key()?;
        note_voice_response(response);
        self.render_key(key, interaction_locale, guild_locale, parameters)
    }

    /// Renders a generated Node catalogue key for a separately promoted voice-adjacent feature.
    /// Callers still need a typed outcome before selecting a key; this function never accepts
    /// user-provided key material.
    #[must_use]
    pub fn render_key(
        &self,
        key: &str,
        interaction_locale: Option<&str>,
        guild_locale: Option<&str>,
        parameters: &BTreeMap<&str, String>,
    ) -> Option<String> {
        note_key(key);
        let locale = self
            .catalog
            .resolve_locale(interaction_locale, guild_locale);
        self.catalog
            .message(key, locale)
            .map(|template| interpolate(template, parameters))
    }

    /// Checks an explicit command locale exactly, matching Node's command validation. Discord
    /// client locales may contain a region variant, but an explicit `/translate locale:pt-BR`
    /// is intentionally rejected because the command contract stores base locale ids only.
    #[must_use]
    pub fn supports_explicit_locale(&self, locale: &str) -> bool {
        self.catalog
            .supported_locales
            .iter()
            .any(|supported| supported == locale)
    }

    /// Resolves a Discord client locale to a supported base code or canonical English. This is
    /// used only when a command omits its target locale; it never broadens explicit input.
    #[must_use]
    pub fn default_for_discord_locale(&self, locale: Option<&str>) -> String {
        self.catalog.resolve_locale(locale, None).to_owned()
    }
}

fn interpolate(template: &str, parameters: &BTreeMap<&str, String>) -> String {
    let mut output = String::with_capacity(template.len());
    let mut remaining = template;
    while let Some(open) = remaining.find('{') {
        output.push_str(&remaining[..open]);
        let after_open = &remaining[open + 1..];
        let Some(close) = after_open.find('}') else {
            output.push_str(&remaining[open..]);
            return output;
        };
        let key = &after_open[..close];
        if !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            if let Some(value) = parameters.get(key) {
                output.push_str(value);
            } else {
                output.push_str(&remaining[open..open + close + 2]);
            }
        } else {
            output.push_str(&remaining[open..open + close + 2]);
        }
        remaining = &after_open[close + 1..];
    }
    output.push_str(remaining);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localizer_uses_node_locale_fallback_and_preserves_missing_placeholders() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let mut parameters = BTreeMap::new();
        parameters.insert("channel", "#general".into());

        let french = localizer
            .render(
                CoreVoiceResponse::JoinPermissionDenied,
                Some("fr-CA"),
                Some("pt"),
                &parameters,
            )
            .expect("French response");
        assert!(french.contains("#general"));

        let fallback = localizer
            .render(
                CoreVoiceResponse::JoinPermissionDenied,
                Some("ko"),
                Some("pt-BR"),
                &BTreeMap::new(),
            )
            .expect("Portuguese fallback");
        assert!(fallback.contains("{channel}"));
    }

    #[test]
    fn localizer_renders_the_generated_private_file_messages() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let mut parameters = BTreeMap::new();
        parameters.insert("max", "500".into());
        let french = localizer
            .render_key("ttsFile.tooLong", Some("fr-CA"), None, &parameters)
            .expect("French file message");
        assert!(french.contains("500"));
        assert_ne!(
            french,
            "Your text is too long for a file (max 500 characters)."
        );
    }

    #[test]
    fn distinguishes_explicit_locale_validation_from_discord_locale_fallback() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        assert!(localizer.supports_explicit_locale("pt"));
        assert!(!localizer.supports_explicit_locale("pt-BR"));
        assert_eq!(localizer.default_for_discord_locale(Some("pt-BR")), "pt");
        assert_eq!(localizer.default_for_discord_locale(Some("unknown")), "en");
    }

    #[test]
    fn localizer_renders_the_generated_private_translation_message() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let mut parameters = BTreeMap::new();
        parameters.insert("locale", "pt".into());
        parameters.insert("text", "olá".into());
        assert_eq!(
            localizer.render_key("translation.ready", Some("en-US"), None, &parameters),
            Some("**Translation · pt**\nolá".into())
        );
    }

    #[test]
    fn every_locale_uses_the_same_placeholders_as_english() {
        fn placeholders(copy: &str) -> std::collections::BTreeSet<&str> {
            copy.split('{')
                .skip(1)
                .filter_map(|rest| rest.split_once('}'))
                .map(|(name, _)| name)
                .collect()
        }
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let english = &localizer.catalog.messages["en"];
        assert!(placeholders(&english["voice.set"]).contains("engine"));
        for locale in &localizer.catalog.supported_locales {
            for (key, copy) in &localizer.catalog.messages[locale] {
                assert_eq!(
                    placeholders(copy),
                    placeholders(&english[key]),
                    "{locale}/{key}: {copy}"
                );
            }
        }
    }

    /// Discord rejects a whole message when one button label or menu placeholder is too long.
    #[test]
    fn cast_controls_fit_discord_limits_in_every_locale() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            for (key, limit) in [
                ("cast.reveal", 80),
                ("voice.config.cancel", 80),
                ("cast.pickTheme", 150),
                ("voice.config.pickLanguage", 150),
                ("voice.config.pickEngine", 150),
            ] {
                let copy = localizer.catalog.message(key, locale).expect("cast copy");
                assert!(copy.chars().count() <= limit, "{locale}/{key}: {copy}");
            }
        }
    }

    #[test]
    fn help_and_game_plan_labels_include_personal_plus() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            let message = |key| localizer.catalog.message(key, locale).expect("message");
            for key in ["welcome.enginePlans", "premium.enginePerks"] {
                let copy = message(key);
                assert!(copy.contains("Kokoro") && copy.contains("Plus"));
                assert!(!copy.contains("Google HD"), "{locale}/{key}");
            }
            for key in [
                "game.wordle.desc",
                "game.chess.desc",
                "game.wordChain.descr",
            ] {
                let copy = message(key);
                assert!(
                    copy.contains("Plus") && copy.contains("Premium"),
                    "{locale}/{key}"
                );
            }
            for key in ["help.groupFunBody", "help.groupAdminBody"] {
                let copy = message(key);
                assert!(copy.encode_utf16().count() <= 1024);
                for line in copy.lines().filter(|line| {
                    ["/rizz", "/server-stats", "/transcribe"]
                        .iter()
                        .any(|name| line.contains(name))
                }) {
                    assert!(
                        line.contains("Plus") && line.contains("Premium"),
                        "{locale}/{key}"
                    );
                }
            }
        }
    }

    #[test]
    fn portuguese_copy_keeps_its_accents() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for (key, copy) in &localizer.catalog.messages["pt"] {
            for word in copy.split(|character: char| !character.is_alphabetic()) {
                let word = word.to_lowercase();
                assert!(
                    !["cao", "coes", "nao", "sao", "soes"]
                        .iter()
                        .any(|ending| word.ends_with(ending)),
                    "{key}: {word}"
                );
            }
        }
    }

    /// Personal Plus unlocks live transcription too, with more minutes than server Premium.
    #[test]
    fn transcription_lock_message_names_plus_and_premium() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            let copy = localizer
                .catalog
                .message("stt.notPremium", locale)
                .expect("transcription lock message");
            assert!(
                copy.contains("Plus") && copy.contains("**Premium"),
                "{locale}: {copy}"
            );
        }
    }

    /// Prices are published only on the site: a copy in a message would silently go stale.
    #[test]
    fn premium_copy_has_no_currency_amounts() {
        let quotes_a_price = |copy: &str| {
            copy.contains('€')
                || copy.as_bytes().windows(4).any(|part| {
                    part[0].is_ascii_digit()
                        && matches!(part[1], b'.' | b',')
                        && part[2].is_ascii_digit()
                        && part[3].is_ascii_digit()
                })
        };
        assert!(quotes_a_price("€3") && quotes_a_price("3.99") && quotes_a_price("3,99"));
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            for (key, copy) in &localizer.catalog.messages[locale] {
                assert!(!quotes_a_price(copy), "{locale}/{key}: {copy}");
            }
            let hint = localizer
                .catalog
                .message("premium.buyHint", locale)
                .expect("buy hint");
            assert!(hint.contains("{link}"), "{locale}: {hint}");
        }
    }

    #[test]
    fn no_message_offers_the_retired_google_hd_voice() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            for (key, copy) in &localizer.catalog.messages[locale] {
                assert!(
                    !copy.to_lowercase().contains("google hd"),
                    "{locale}/{key}: {copy}"
                );
            }
        }
    }

    /// Plus is personal and never keeps the bot in an empty call; only server Premium does.
    #[test]
    fn premium_pitch_lists_plus_and_premium_separately_in_every_locale() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            let pitch = localizer
                .catalog
                .message("premium.pitch", locale)
                .expect("premium pitch");
            let lines = pitch.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 3, "{locale}: {pitch}");
            assert!(lines[1].contains("**Vozen Premium**"), "{locale}: {pitch}");
            assert!(lines[2].contains("**Vozen Plus**"), "{locale}: {pitch}");
            for line in &lines[1..] {
                assert!(line.contains("/rizz"), "{locale}: {pitch}");
            }
            // The reply is sent as is, so a placeholder here would be shown to the user.
            assert!(!pitch.contains('{'), "{locale}: {pitch}");
            assert!(pitch.chars().count() <= 1_000, "{locale}: {pitch}");
        }
    }

    #[test]
    fn vote_copy_uses_the_current_rolling_reward_policy_for_all_locales() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let mut parameters = BTreeMap::new();
        parameters.insert("url", "https://top.gg/bot/123/vote".to_owned());
        for locale in [
            "en", "pt", "es", "fr", "de", "tr", "ru", "ar", "zh", "ja", "nl",
        ] {
            let copy = localizer
                .render_key("vote.link", Some(locale), None, &parameters)
                .expect("vote copy");
            assert!(copy.contains("24") || copy.contains("٢٤"));
            assert!(copy.contains("4") || copy.contains("４"));
            assert!(!copy.to_ascii_lowercase().contains("once per account"));
        }
        let portuguese = localizer
            .render_key("vote.cooldownStatus", Some("pt-PT"), None, &parameters)
            .expect("cooldown copy");
        assert!(portuguese.contains("4 recompensas"));
    }

    #[test]
    fn streak_notice_and_automatic_leaderboard_title_render_in_every_locale() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let parameters = BTreeMap::from([("user", "42".to_owned()), ("n", "7".to_owned())]);
        for locale in &localizer.catalog.supported_locales {
            let render = |key: &str| {
                localizer
                    .render_key(key, Some(locale), None, &parameters)
                    .unwrap_or_else(|| panic!("{locale} lacks {key}"))
            };
            let streak = render("streak.day");
            assert!(
                streak.contains("<@42>") && streak.contains('7') && streak.contains('🔥'),
                "{locale}: {streak}"
            );
            let title = render("leaderboard.autoTitle");
            assert!(!title.contains('{'), "{locale}: {title}");
        }
    }

    /// Legal notices must exist in every locale and fit Discord's limits there too: a single
    /// long translation would otherwise break `/help`, `/join` or `/transcribe start` only in
    /// that language.
    #[test]
    fn legal_notices_exist_in_every_locale_within_discord_limits() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        let chars = |text: &str| text.chars().count();
        for locale in &localizer.catalog.supported_locales {
            let message = |key: &str| {
                localizer
                    .catalog
                    .message(key, locale)
                    .unwrap_or_else(|| panic!("{locale} lacks {key}"))
                    .to_owned()
            };
            let ai = message("welcome.aiVoices");
            assert!(ai.contains("Vozen") && chars(&ai) <= 200, "{locale}: {ai}");
            let help = [
                "help.title",
                "help.intro",
                "welcome.aiVoices",
                "welcome.enginePlans",
                "help.support",
                "help.source",
            ]
            .map(message)
            .join("\n");
            assert!(chars(&help) + 200 <= 4_096, "{locale} help description");
            let welcome = message("welcome.description") + &ai;
            assert!(chars(&welcome) + 10 <= 4_096, "{locale} welcome");
            let joined = message("join.joinedAutoread") + &ai;
            assert!(chars(&joined) + 200 <= 2_000, "{locale} join reply");
            let opted_out = message("speak.authorOptedOut");
            assert!(
                opted_out.contains("/voice opt-out"),
                "{locale}: {opted_out}"
            );
            let announcement = message("stt.announceStart");
            assert!(
                announcement.contains("13") && announcement.contains("16"),
                "{locale} consent lacks the age statement: {announcement}"
            );
            assert!(chars(&announcement) <= 2_000, "{locale} announcement");
            let join = message("stt.joinNotice");
            assert!(
                join.contains("{user}") && join.contains("{link}"),
                "{locale} join notice placeholders: {join}"
            );
            // Ten mentions and a message link still fit in one Discord message.
            assert!(
                chars(&join) + 10 * 24 + 100 <= 2_000,
                "{locale} join notice"
            );
            let spoken = message("stt.voiceNotice");
            assert!(
                !spoken.contains(['*', '`', '{']),
                "{locale} spoken notice must be plain text: {spoken}"
            );
            let status = message("stt.voiceStatus");
            assert!(chars(&status) <= 500, "{locale} voice channel status");
        }
    }

    #[test]
    fn generated_vote_catalog_contains_the_current_policy_in_every_locale() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for locale in &localizer.catalog.supported_locales {
            for key in ["vote.upsell", "vote.link"] {
                let copy = localizer.catalog.message(key, locale).expect("vote copy");
                assert!(
                    copy.contains("24"),
                    "{locale}/{key} lacks 24h policy: {copy}"
                );
                assert!(
                    copy.contains("4"),
                    "{locale}/{key} lacks 4-vote cap: {copy}"
                );
                assert!(
                    copy.contains("30"),
                    "{locale}/{key} lacks 30-day window: {copy}"
                );
                assert!(copy.contains("48"), "{locale}/{key} lacks 48h cap: {copy}");
            }
            let cooldown = localizer
                .catalog
                .message("vote.cooldownStatus", locale)
                .expect("cooldown copy");
            assert!(
                cooldown.contains("4"),
                "{locale} cooldown lacks cap: {cooldown}"
            );
            assert!(
                cooldown.contains("30"),
                "{locale} cooldown lacks window: {cooldown}"
            );
        }
    }
}
