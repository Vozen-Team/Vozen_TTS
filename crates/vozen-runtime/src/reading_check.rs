//! R7: "Check reading" from `/help`. Answers only the member who asks, with what stops their
//! messages from being read in this server and the action that fixes it.

use std::collections::BTreeMap;

use vozen_core::{
    MessageSpeechDecision as Decision, MessageSpeechDenial as Denial, WrongCallReason,
    classify_wrong_call,
};
use vozen_discord::{DiscordMessageFacts, VoiceResponseLocalizer, admit_discord_message};
use vozen_store::{SqliteStore, StoreError};

/// The `/help` button. It is not under the setup prefix, so a setup session never sees it.
pub const CHECK_READING_ID: &str = "vozen:help:check-reading";

/// What the member's current state means for a message written in the reading chat now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingCheck {
    pub key: &'static str,
    pub channel_id: Option<String>,
}

/// Live state of the member asking, taken from the interaction and the gateway.
#[derive(Debug, Clone, Copy)]
pub struct ReadingCheckFacts<'a> {
    pub guild_id: &'a str,
    pub user_id: &'a str,
    pub user_voice_channel_id: Option<&'a str>,
    pub bot_voice_channel_id: Option<&'a str>,
    pub member_role_ids: Option<&'a [String]>,
}

/// Runs the same admission as a real message in the reading chat. When autojoin would bring
/// Vozen into the member's call, the check assumes it did, as the message path does.
pub fn check_reading(
    store: &SqliteStore,
    facts: ReadingCheckFacts<'_>,
) -> Result<ReadingCheck, StoreError> {
    let config = store.guild_config(facts.guild_id)?;
    let Some(channel_id) = config.tts_channel_id.clone() else {
        return Ok(ReadingCheck {
            key: "readingCheck.noChannel",
            channel_id: None,
        });
    };
    let would_autojoin = config.autojoin
        && facts.bot_voice_channel_id.is_none()
        && facts.user_voice_channel_id.is_some();
    let decision = admit_discord_message(
        store,
        DiscordMessageFacts {
            guild_id: facts.guild_id,
            channel_id: &channel_id,
            author_id: facts.user_id,
            author_is_bot: false,
            mentioned_bot: false,
            replied_to_bot: false,
            author_voice_channel_id: facts.user_voice_channel_id,
            bot_voice_channel_id: if would_autojoin {
                facts.user_voice_channel_id
            } else {
                facts.bot_voice_channel_id
            },
            member_role_ids: facts.member_role_ids,
            autojoined_for_author: would_autojoin,
        },
    )?;
    let key = match decision {
        Decision::Allowed { .. } if would_autojoin => "readingCheck.readyAutojoin",
        Decision::Allowed { .. } => "readingCheck.ready",
        Decision::Denied { reason } => match reason {
            Denial::Disabled => "readingCheck.disabled",
            Denial::NotTriggered | Denial::BotsDisabled => "readingCheck.notTriggered",
            Denial::BoundVoiceMismatch => "wizard.boundCall",
            Denial::RequiredRoleMissing => "wizard.roleRequired",
            Denial::PassiveOptOut => "wizard.optedOut",
            Denial::Blocked => "readingCheck.blockedRole",
            Denial::NotInSameVoice => match classify_wrong_call(
                false,
                facts.user_voice_channel_id,
                facts.bot_voice_channel_id,
                would_autojoin,
            ) {
                WrongCallReason::AuthorNotInCall if config.autojoin => {
                    "readingCheck.authorOutAutojoin"
                }
                WrongCallReason::AuthorNotInCall => "readingCheck.authorOut",
                WrongCallReason::BotNotInCall => "readingCheck.botOut",
                WrongCallReason::DifferentCalls => "readingCheck.otherCall",
                WrongCallReason::RoleCacheMissing => "readingCheck.roleCache",
            },
        },
    };
    Ok(ReadingCheck {
        key,
        channel_id: Some(channel_id),
    })
}

/// Private replies follow the language of the person who asked.
pub fn render_reading_check(
    localizer: &VoiceResponseLocalizer,
    check: &ReadingCheck,
    locale: &str,
) -> Option<String> {
    let mut parameters = BTreeMap::new();
    if let Some(channel_id) = &check.channel_id {
        parameters.insert("channel", format!("<#{channel_id}>"));
    }
    localizer.render_key(check.key, Some(locale), None, &parameters)
}

#[cfg(test)]
mod tests {
    use vozen_store::{ChannelProfilePatch, GuildConfigPatch};

    use super::*;

    const GUILD: &str = "7";
    const USER: &str = "42";

    fn store(patch: GuildConfigPatch) -> SqliteStore {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .update_guild_config(
                GUILD,
                GuildConfigPatch {
                    tts_channel_id: Some(Some("55".into())),
                    autoread: patch.autoread.or(Some(true)),
                    ..patch
                },
            )
            .unwrap();
        store
    }

    fn check(
        store: &SqliteStore,
        user_voice: Option<&str>,
        bot_voice: Option<&str>,
        roles: Option<&[String]>,
    ) -> ReadingCheck {
        check_reading(
            store,
            ReadingCheckFacts {
                guild_id: GUILD,
                user_id: USER,
                user_voice_channel_id: user_voice,
                bot_voice_channel_id: bot_voice,
                member_role_ids: roles,
            },
        )
        .unwrap()
    }

    /// Every answer names an action: a command, the chat, a call to join or who to ask.
    fn assert_answer(check: &ReadingCheck, key: &str, action: &str) {
        assert_eq!(check.key, key);
        let localizer = VoiceResponseLocalizer::from_generated_contract().unwrap();
        let text = render_reading_check(&localizer, check, "en").unwrap();
        assert!(text.contains(action), "{key}: {text}");
        assert!(!text.contains('{'), "{key}: {text}");
        for locale in ["pt", "es"] {
            let translated = render_reading_check(&localizer, check, locale).unwrap();
            assert!(!translated.is_empty() && !translated.contains('{'));
        }
    }

    #[test]
    fn ready_answers_point_to_the_reading_chat() {
        let plain = store(GuildConfigPatch::default());
        assert_answer(
            &check(&plain, Some("v"), Some("v"), Some(&[])),
            "readingCheck.ready",
            "<#55>",
        );
        let autojoin = store(GuildConfigPatch {
            autojoin: Some(true),
            ..Default::default()
        });
        assert_answer(
            &check(&autojoin, Some("v"), None, Some(&[])),
            "readingCheck.readyAutojoin",
            "<#55>",
        );
    }

    #[test]
    fn no_reading_chat_asks_for_setup() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert_answer(
            &check(&store, Some("v"), Some("v"), Some(&[])),
            "readingCheck.noChannel",
            "/setup",
        );
    }

    #[test]
    fn call_problems_each_have_their_own_action() {
        let plain = store(GuildConfigPatch::default());
        assert_answer(
            &check(&plain, None, Some("v"), Some(&[])),
            "readingCheck.authorOut",
            "/join",
        );
        assert_answer(
            &check(&plain, Some("v"), None, Some(&[])),
            "readingCheck.botOut",
            "/join",
        );
        assert_answer(
            &check(&plain, Some("v"), Some("w"), Some(&[])),
            "readingCheck.otherCall",
            "Join that call",
        );
        let autojoin = store(GuildConfigPatch {
            autojoin: Some(true),
            ..Default::default()
        });
        assert_answer(
            &check(&autojoin, None, None, Some(&[])),
            "readingCheck.authorOutAutojoin",
            "Join one",
        );
        // With autojoin, a different call is still a different call.
        assert_answer(
            &check(&autojoin, Some("v"), Some("w"), Some(&[])),
            "readingCheck.otherCall",
            "Join that call",
        );
    }

    #[test]
    fn role_checks_say_who_can_fix_them() {
        let gated = store(GuildConfigPatch {
            tts_role_id: Some(Some("tts".into())),
            ..Default::default()
        });
        assert_answer(
            &check(&gated, Some("v"), Some("v"), Some(&[])),
            "wizard.roleRequired",
            "administrator",
        );
        let blocked = store(GuildConfigPatch {
            blocked_role_id: Some(Some("muted".into())),
            ..Default::default()
        });
        assert_answer(
            &check(&blocked, Some("v"), Some("v"), Some(&["muted".to_owned()])),
            "readingCheck.blockedRole",
            "administrator",
        );
        // Without the member's roles a role policy fails closed; the answer says to retry.
        assert_answer(
            &check(&blocked, Some("v"), Some("v"), None),
            "readingCheck.roleCache",
            "check again",
        );
    }

    #[test]
    fn server_and_member_switches_name_the_command_that_turns_them_back_on() {
        let disabled = store(GuildConfigPatch {
            enabled: Some(false),
            ..Default::default()
        });
        assert_answer(
            &check(&disabled, Some("v"), Some("v"), Some(&[])),
            "readingCheck.disabled",
            "/config enabled",
        );
        let manual = store(GuildConfigPatch {
            autoread: Some(false),
            ..Default::default()
        });
        assert_answer(
            &check(&manual, Some("v"), Some("v"), Some(&[])),
            "readingCheck.notTriggered",
            "/setup",
        );
        let plain = store(GuildConfigPatch::default());
        plain.set_opt_out(GUILD, USER).unwrap();
        assert_answer(
            &check(&plain, Some("v"), Some("v"), Some(&[])),
            "wizard.optedOut",
            "/voice opt-in",
        );
        let bound = store(GuildConfigPatch::default());
        bound
            .save_channel_profile(
                GUILD,
                "55",
                &ChannelProfilePatch {
                    auto_read: Some(true),
                    voice_channel_id: Some("bound".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_answer(
            &check(&bound, Some("v"), Some("v"), Some(&[])),
            "wizard.boundCall",
            "linked call",
        );
    }
}
