//! Retention hints posted in a server's reading chat. Each one is behind a switch that is off by
//! default, respects quiet mode, never mentions anyone and is never sent by DM.

use vozen_store::{GuildConfig, SESSION_CLOSE_HINT, SqliteStore, StoreError};

/// How long after a server's first read its first session is considered to last.
pub const FIRST_SESSION_WINDOW_MS: i64 = 12 * 60 * 60 * 1_000;

/// Quiet mode (`/setup` → mute announcements) turns greetings and streak posts off; either one
/// being off means the server asked for fewer posts, so no hint is posted.
#[must_use]
pub fn is_quiet(config: &GuildConfig) -> bool {
    !config.greet_on_join || !config.streak_announce
}

/// A hint ready to post: the reading chat, the text key and the server's stored language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHint {
    pub channel_id: String,
    pub key: &'static str,
    pub locale: String,
}

/// R6: decides and claims the line posted when Vozen leaves the call during a server's first
/// session. It is claimed before sending, so a server never gets it twice.
pub fn claim_session_close_hint(
    store: &SqliteStore,
    guild_id: &str,
    enabled: bool,
    now: i64,
) -> Result<Option<ServerHint>, StoreError> {
    if !enabled {
        return Ok(None);
    }
    let config = store.guild_config(guild_id)?;
    let Some(channel_id) = config.tts_channel_id.clone() else {
        return Ok(None);
    };
    if is_quiet(&config) {
        return Ok(None);
    }
    let in_first_session = store
        .guild_first_value_at(guild_id)?
        .is_some_and(|first| (0..FIRST_SESSION_WINDOW_MS).contains(&now.saturating_sub(first)));
    if !in_first_session || !store.claim_guild_nudge(guild_id, SESSION_CLOSE_HINT, now)? {
        return Ok(None);
    }
    Ok(Some(ServerHint {
        channel_id,
        key: if config.autojoin {
            "retention.sessionCloseAutojoin"
        } else {
            "retention.sessionCloseJoin"
        },
        locale: config.locale,
    }))
}

/// R8: decides and claims the `/voice` suggestion after a member's first read in a server. It is
/// posted as a reply in the chat where they wrote, never by DM.
pub fn claim_voice_invite(
    store: &SqliteStore,
    guild_id: &str,
    user_id: &str,
    channel_id: &str,
    author_is_bot: bool,
    enabled: bool,
    now: i64,
) -> Result<Option<ServerHint>, StoreError> {
    if !enabled || author_is_bot {
        return Ok(None);
    }
    let config = store.guild_config(guild_id)?;
    if is_quiet(&config) || !store.claim_voice_invite(guild_id, user_id, now)? {
        return Ok(None);
    }
    Ok(Some(ServerHint {
        channel_id: channel_id.to_owned(),
        key: "retention.voiceInvite",
        locale: config.locale,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use vozen_discord::VoiceResponseLocalizer;
    use vozen_store::GuildConfigPatch;

    use super::*;

    const HOUR_MS: i64 = 60 * 60 * 1_000;

    fn server(store: &SqliteStore, guild: &str, patch: GuildConfigPatch) {
        store
            .update_guild_config(
                guild,
                GuildConfigPatch {
                    tts_channel_id: Some(Some("55".into())),
                    ..patch
                },
            )
            .unwrap();
        store.record_guild_first_value(guild, 0).unwrap();
    }

    fn render(hint: &ServerHint) -> String {
        VoiceResponseLocalizer::from_generated_contract()
            .unwrap()
            .render_key(hint.key, Some(&hint.locale), None, &BTreeMap::new())
            .unwrap()
    }

    #[test]
    fn the_first_session_close_hint_appears_once_per_server() {
        let store = SqliteStore::open_in_memory().unwrap();
        server(&store, "7", GuildConfigPatch::default());
        let hint = claim_session_close_hint(&store, "7", true, HOUR_MS)
            .unwrap()
            .unwrap();
        assert_eq!(hint.channel_id, "55");
        assert_eq!(hint.key, "retention.sessionCloseJoin");
        assert!(render(&hint).contains("/join"));
        // Leaving again, in the same session or later, posts nothing.
        assert_eq!(
            claim_session_close_hint(&store, "7", true, 2 * HOUR_MS).unwrap(),
            None
        );
    }

    #[test]
    fn the_hint_follows_autojoin_and_the_servers_stored_language() {
        let store = SqliteStore::open_in_memory().unwrap();
        server(
            &store,
            "7",
            GuildConfigPatch {
                autojoin: Some(true),
                locale: Some("pt".into()),
                ..Default::default()
            },
        );
        let hint = claim_session_close_hint(&store, "7", true, HOUR_MS)
            .unwrap()
            .unwrap();
        assert_eq!(hint.key, "retention.sessionCloseAutojoin");
        assert_eq!(hint.locale, "pt");
        let text = render(&hint);
        assert!(text.contains("basta entrares numa chamada"), "{text}");
        assert!(!text.contains("/join"));
        server(
            &store,
            "8",
            GuildConfigPatch {
                locale: Some("es".into()),
                ..Default::default()
            },
        );
        let spanish = claim_session_close_hint(&store, "8", true, HOUR_MS)
            .unwrap()
            .unwrap();
        assert!(render(&spanish).contains("usa /join"));
    }

    #[test]
    fn quiet_servers_the_switch_and_later_sessions_get_no_hint() {
        let store = SqliteStore::open_in_memory().unwrap();
        server(
            &store,
            "quiet",
            GuildConfigPatch {
                greet_on_join: Some(false),
                streak_announce: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(
            claim_session_close_hint(&store, "quiet", true, HOUR_MS).unwrap(),
            None
        );
        server(&store, "off", GuildConfigPatch::default());
        assert_eq!(
            claim_session_close_hint(&store, "off", false, HOUR_MS).unwrap(),
            None
        );
        // Quiet mode and the switch did not use up the hint.
        assert!(
            claim_session_close_hint(&store, "off", true, HOUR_MS)
                .unwrap()
                .is_some()
        );
        server(&store, "later", GuildConfigPatch::default());
        assert_eq!(
            claim_session_close_hint(&store, "later", true, FIRST_SESSION_WINDOW_MS).unwrap(),
            None
        );
        // A server installed before tracking began records its next read as a first value, but
        // that is not its first session.
        store.record_guild_join("old", Some("baseline"), 0).unwrap();
        server(&store, "old", GuildConfigPatch::default());
        assert_eq!(
            claim_session_close_hint(&store, "old", true, HOUR_MS).unwrap(),
            None
        );
        // A server that never heard a read is not in a first session.
        store
            .update_guild_config(
                "silent",
                GuildConfigPatch {
                    tts_channel_id: Some(Some("55".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            claim_session_close_hint(&store, "silent", true, HOUR_MS).unwrap(),
            None
        );
    }

    fn invite(store: &SqliteStore, guild: &str, user: &str) -> Option<ServerHint> {
        claim_voice_invite(store, guild, user, "66", false, true, HOUR_MS).unwrap()
    }

    #[test]
    fn the_voice_invite_appears_once_per_member_in_the_servers_language() {
        let store = SqliteStore::open_in_memory().unwrap();
        server(
            &store,
            "7",
            GuildConfigPatch {
                locale: Some("es".into()),
                ..Default::default()
            },
        );
        server(&store, "8", GuildConfigPatch::default());
        store.bump_talk("7", "u", "2026-12-02").unwrap();
        let hint = invite(&store, "7", "u").unwrap();
        assert_eq!(hint.channel_id, "66");
        assert_eq!(hint.locale, "es");
        assert!(render(&hint).contains("/voice"));
        // The next read, or a first read in another server, shows nothing.
        store.bump_talk("7", "u", "2026-12-03").unwrap();
        assert_eq!(invite(&store, "7", "u"), None);
        store.bump_talk("8", "u", "2026-12-03").unwrap();
        assert_eq!(invite(&store, "8", "u"), None);
    }

    #[test]
    fn members_with_a_voice_quiet_servers_bots_and_the_switch_get_no_invite() {
        let store = SqliteStore::open_in_memory().unwrap();
        server(&store, "7", GuildConfigPatch::default());
        server(
            &store,
            "quiet",
            GuildConfigPatch {
                greet_on_join: Some(false),
                streak_announce: Some(false),
                ..Default::default()
            },
        );
        store
            .set_user_voice(
                "7",
                "chose",
                &vozen_store::UserVoice {
                    model: "en_US-amy-medium".into(),
                    speed: 1.0,
                    engine: vozen_store::UserEngine::Piper,
                },
            )
            .unwrap();
        for (guild, user) in [("7", "chose"), ("quiet", "q"), ("7", "bot"), ("7", "off")] {
            store.bump_talk(guild, user, "2026-12-02").unwrap();
        }
        assert_eq!(invite(&store, "7", "chose"), None);
        assert_eq!(invite(&store, "quiet", "q"), None);
        assert_eq!(
            claim_voice_invite(&store, "7", "bot", "66", true, true, HOUR_MS).unwrap(),
            None
        );
        assert_eq!(
            claim_voice_invite(&store, "7", "off", "66", false, false, HOUR_MS).unwrap(),
            None
        );
        // Being skipped by the switch does not use the suggestion up.
        assert!(invite(&store, "7", "off").is_some());
    }
}
