//! Store-backed preparation shared by future message and command adapters.
//!
//! This is deliberately still free of Serenity events and audio playback.  It is the one place
//! where the durable Node-compatible settings are combined with the pure core pipeline, so a
//! gateway handler cannot accidentally use a different precedence for `/tts` and auto-read.

use std::cell::OnceCell;

use vozen_core::{
    CleanTextOptions, GcloudBudget, GcloudBudgetScope, MediaAnnouncement, SpeechEffect,
    SpeechPreparationInput, SynthRequest, SynthesisEngine, VoicePreference, has_readable_text,
    prepare_speech, redact_blocked, redact_request,
};
use vozen_store::{
    ChannelProfile, GuildConfig, GuildPassOwner, SqliteStore, StoreError, UserVoice, VoiceEffect,
};

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMessageSpeech {
    pub request: SynthRequest,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessagePreparationOutcome {
    Ready(PreparedMessageSpeech),
    Empty,
    FullyBlocked,
}

/// Inputs that are intentionally not persisted: Discord cache name resolution, an optional
/// consented language result, and the media actually attached to this one message.
pub struct MessagePreparationInput<'a> {
    pub guild_id: &'a str,
    pub channel_id: &'a str,
    /// Explicit commands bypass per-channel profiles; passive auto-read uses them.
    pub use_channel_profile: bool,
    /// Private user-app tools must not inherit a server's shared pronunciation dictionary.
    pub include_server_pronunciations: bool,
    pub user_id: &'a str,
    pub raw: &'a str,
    /// Explicit tools such as `/tts-file` can use a product-specific cap. `None` retains the
    /// inherited channel/guild max character setting.
    pub max_chars_override: Option<usize>,
    pub available_models: &'a [String],
    pub runtime_default_voice: &'a str,
    pub runtime_default_speed: f64,
    /// Runtime configuration behind legacy `google` preferences. The Rust canary currently
    /// supports Piper only, but this value remains explicit so it cannot silently drift.
    pub runtime_default_engine: SynthesisEngine,
    /// Must be absent unless the caller has already checked the user's opt-in setting.
    pub detected_language: Option<&'a str>,
    pub announce_speaker: Option<&'a str>,
    pub media: &'a [MediaAnnouncement],
    /// Names for the mentions. A name with nothing readable (an unknown one is empty) is read as a
    /// generic word in the language of the voice.
    pub resolve_user: &'a (dyn Fn(&str) -> String + Send + Sync),
    pub resolve_channel: &'a (dyn Fn(&str) -> String + Send + Sync),
}

/// Private user content after the safe cleaning step.  The gateway is deliberately unable to
/// construct this itself: only this module can turn raw Discord text into a request candidate.
pub struct MessageSpeechDraft {
    cleaned: String,
    guild: GuildConfig,
    profile: Option<ChannelProfile>,
}

/// All durable settings used by the voice hot path.  A caller may keep this value in memory for
/// a bounded period; no Discord identity, message text or role information is cached here.
#[derive(Debug, Clone)]
pub(crate) struct VoicePreparationData {
    pub guild: GuildConfig,
    pub profile: Option<ChannelProfile>,
    pub blocklist: Vec<String>,
    pub user_voice: Option<UserVoice>,
    pub user_pronunciations: Vec<vozen_core::PronunciationEntry>,
    pub server_pronunciations: Vec<vozen_core::PronunciationEntry>,
    pub detection_enabled: bool,
    pub personal_effect: VoiceEffect,
    pub user_premium: bool,
    pub guild_pass_owner: Option<GuildPassOwner>,
    pub guild_premium: bool,
}

impl MessageSpeechDraft {
    pub fn rate_per_min(&self) -> i64 {
        self.guild.rate_per_min
    }

    pub fn antispam(&self) -> bool {
        self.guild.antispam
    }

    pub fn cleaned_text(&self) -> &str {
        &self.cleaned
    }
}

/// Resolves the configuration needed for cleaning and rejects an empty body before a caller
/// spends its rate-limit token.  The remaining persisted transformations happen in
/// [`finish_message_speech`] so the legacy ordering remains exact.
pub fn begin_message_speech(
    store: &SqliteStore,
    input: &MessagePreparationInput<'_>,
) -> Result<Result<MessageSpeechDraft, MessagePreparationOutcome>, StoreError> {
    let guild = store.guild_config(input.guild_id)?;
    let profile = if input.use_channel_profile {
        store.channel_profile(input.guild_id, input.channel_id)?
    } else {
        None
    };
    let max_chars = input.max_chars_override.unwrap_or_else(|| {
        profile
            .as_ref()
            .and_then(|profile| profile.max_chars)
            .unwrap_or(guild.max_chars)
            .max(0) as usize
    });
    let cleaned = clean_body(input, max_chars, || {
        // A failed read here costs only the language of the generic word.
        let user_voice = store
            .get_user_voice(input.guild_id, input.user_id)
            .ok()
            .flatten();
        let auto_detect = store
            .is_detection_on(input.guild_id, input.user_id)
            .unwrap_or(false);
        body_model(
            input,
            &guild,
            profile.as_ref(),
            user_voice.as_ref(),
            auto_detect,
        )
    });
    if !has_readable_text(&cleaned) && input.media.is_empty() {
        return Ok(Err(MessagePreparationOutcome::Empty));
    }
    Ok(Ok(MessageSpeechDraft {
        cleaned,
        guild,
        profile,
    }))
}

/// Cache-friendly equivalent of [`begin_message_speech`].
#[allow(clippy::result_large_err)]
pub(crate) fn begin_message_speech_with_data(
    data: &VoicePreparationData,
    input: &MessagePreparationInput<'_>,
) -> Result<MessageSpeechDraft, MessagePreparationOutcome> {
    let profile = if input.use_channel_profile {
        data.profile.clone()
    } else {
        None
    };
    let max_chars = input.max_chars_override.unwrap_or_else(|| {
        profile
            .as_ref()
            .and_then(|profile| profile.max_chars)
            .unwrap_or(data.guild.max_chars)
            .max(0) as usize
    });
    let cleaned = clean_body(input, max_chars, || {
        body_model(
            input,
            &data.guild,
            profile.as_ref(),
            data.user_voice.as_ref(),
            data.detection_enabled,
        )
    });
    if !has_readable_text(&cleaned) && input.media.is_empty() {
        return Err(MessagePreparationOutcome::Empty);
    }
    Ok(MessageSpeechDraft {
        cleaned,
        guild: data.guild.clone(),
        profile,
    })
}

/// Cleans the text. `find_model` runs only when a mention needs a generic word.
fn clean_body(
    input: &MessagePreparationInput<'_>,
    max_chars: usize,
    find_model: impl Fn() -> String,
) -> String {
    let model = OnceCell::<String>::new();
    let readable_name = |name: String, generic_word: fn(&str) -> &'static str| {
        if has_readable_text(&name) {
            name
        } else {
            generic_word(model.get_or_init(&find_model)).to_owned()
        }
    };
    vozen_core::clean_text(
        input.raw,
        &CleanTextOptions {
            max_chars,
            resolve_user: &|id| {
                readable_name((input.resolve_user)(id), vozen_core::generic_member_word)
            },
            resolve_channel: &|id| {
                readable_name(
                    (input.resolve_channel)(id),
                    vozen_core::generic_channel_word,
                )
            },
        },
    )
}

/// The model that will read the text, with the precedence of [`prepare_message_speech`].
fn body_model(
    input: &MessagePreparationInput<'_>,
    guild: &GuildConfig,
    profile: Option<&ChannelProfile>,
    user_voice: Option<&UserVoice>,
    auto_detect: bool,
) -> String {
    vozen_core::body_model(
        user_voice.map(|voice| voice.model.as_str()),
        configured_voice(guild, profile, input.available_models),
        input.runtime_default_voice,
        input.available_models,
        auto_detect,
        input.detected_language,
    )
}

/// Completes preparation after the caller has accepted the message's rate-limit cost.
pub fn finish_message_speech(
    store: &SqliteStore,
    input: MessagePreparationInput<'_>,
    draft: MessageSpeechDraft,
) -> Result<MessagePreparationOutcome, StoreError> {
    let blocklist = store.get_blocklist(input.guild_id)?;
    // Do this before speaker/media decoration. A message made solely of blocked words must not
    // turn into "Alice said" and look like it was accepted.
    if input.media.is_empty() && !has_readable_text(&redact_blocked(&draft.cleaned, &blocklist)) {
        return Ok(MessagePreparationOutcome::FullyBlocked);
    }

    let user_voice = store.get_user_voice(input.guild_id, input.user_id)?;
    let user_pronunciations = store.get_user_pronunciations(input.user_id)?;
    let server_pronunciations = if input.include_server_pronunciations {
        store.get_server_pronunciations(input.guild_id)?
    } else {
        Vec::new()
    };
    let configured_voice =
        configured_voice(&draft.guild, draft.profile.as_ref(), input.available_models);
    let profile_speed = draft.profile.as_ref().and_then(|profile| profile.speed);
    let voice_preference = user_voice.as_ref().map(|voice| VoicePreference {
        model: voice.model.clone(),
        speed: voice.speed,
        engine: synthesis_engine(voice.engine),
    });
    let pronunciations = user_pronunciations
        .into_iter()
        .chain(server_pronunciations)
        .collect::<Vec<_>>();
    let prepared = prepare_speech(SpeechPreparationInput {
        personal: &draft.cleaned,
        pronunciations: &pronunciations,
        user_voice: voice_preference.as_ref(),
        available_models: input.available_models,
        guild_default_voice: configured_voice,
        channel_engine: draft
            .profile
            .as_ref()
            .and_then(|profile| profile.engine)
            .map(synthesis_engine),
        default_voice: input.runtime_default_voice,
        default_speed: profile_speed.unwrap_or(input.runtime_default_speed),
        default_engine: input.runtime_default_engine,
        auto_detect: store.is_detection_on(input.guild_id, input.user_id)?,
        detected_language: input.detected_language,
        announce_speaker: input.announce_speaker,
        media: input.media,
    });
    let mut request = redact_request(&prepared.request, &blocklist);
    let paid_plan = || has_paid_plan(store, input.guild_id, input.user_id, system_now_ms());
    request.engine = spoken_engine(request.engine, input.runtime_default_engine, paid_plan);
    request.gcloud_budget = gcloud_budget_for(
        store,
        input.guild_id,
        input.user_id,
        request.engine,
        system_now_ms(),
    );
    request.effect = spoken_effect(
        store.voice_effect(input.guild_id, input.user_id)?,
        draft.profile.as_ref(),
        paid_plan,
    );
    if !has_readable_text(&request.text)
        && !request.segments.as_deref().is_some_and(|segments| {
            segments
                .iter()
                .any(|segment| has_readable_text(&segment.text))
        })
    {
        return Ok(MessagePreparationOutcome::FullyBlocked);
    }

    Ok(MessagePreparationOutcome::Ready(PreparedMessageSpeech {
        request,
    }))
}

/// Cache-friendly equivalent of [`finish_message_speech`].  It preserves the existing
/// precedence and redaction ordering while avoiding a database read once the cache is warm.
pub(crate) fn finish_message_speech_with_data(
    data: &VoicePreparationData,
    input: MessagePreparationInput<'_>,
    draft: MessageSpeechDraft,
) -> MessagePreparationOutcome {
    let blocklist = &data.blocklist;
    if input.media.is_empty() && !has_readable_text(&redact_blocked(&draft.cleaned, blocklist)) {
        return MessagePreparationOutcome::FullyBlocked;
    }

    let configured_voice =
        configured_voice(&draft.guild, draft.profile.as_ref(), input.available_models);
    let profile_speed = draft.profile.as_ref().and_then(|profile| profile.speed);
    let voice_preference = data.user_voice.as_ref().map(|voice| VoicePreference {
        model: voice.model.clone(),
        speed: voice.speed,
        engine: synthesis_engine(voice.engine),
    });
    let pronunciations = data
        .user_pronunciations
        .iter()
        .chain(data.server_pronunciations.iter())
        .cloned()
        .collect::<Vec<_>>();
    let prepared = prepare_speech(SpeechPreparationInput {
        personal: &draft.cleaned,
        pronunciations: &pronunciations,
        user_voice: voice_preference.as_ref(),
        available_models: input.available_models,
        guild_default_voice: configured_voice,
        channel_engine: draft
            .profile
            .as_ref()
            .and_then(|profile| profile.engine)
            .map(synthesis_engine),
        default_voice: input.runtime_default_voice,
        default_speed: profile_speed.unwrap_or(input.runtime_default_speed),
        default_engine: input.runtime_default_engine,
        auto_detect: data.detection_enabled,
        detected_language: input.detected_language,
        announce_speaker: input.announce_speaker,
        media: input.media,
    });
    let mut request = redact_request(&prepared.request, blocklist);
    let paid_plan = || data.user_premium || data.guild_premium;
    request.engine = spoken_engine(request.engine, input.runtime_default_engine, paid_plan);
    request.gcloud_budget =
        gcloud_budget_from_data(data, input.guild_id, input.user_id, request.engine);
    request.effect = spoken_effect(data.personal_effect, draft.profile.as_ref(), paid_plan);
    if !has_readable_text(&request.text)
        && !request.segments.as_deref().is_some_and(|segments| {
            segments
                .iter()
                .any(|segment| has_readable_text(&segment.text))
        })
    {
        return MessagePreparationOutcome::FullyBlocked;
    }
    MessagePreparationOutcome::Ready(PreparedMessageSpeech { request })
}

/// Resolves the same paid-pool precedence as the Node engine resolver. Returning `None` is
/// intentional: the Google adapter must reject before network I/O when entitlement lookup fails.
pub fn gcloud_budget_for(
    store: &SqliteStore,
    guild_id: &str,
    user_id: &str,
    engine: SynthesisEngine,
    now_ms: i64,
) -> Option<GcloudBudget> {
    if engine != SynthesisEngine::Gcloud {
        return None;
    }
    if store.is_user_premium(user_id, now_ms).unwrap_or(false) {
        return Some(GcloudBudget {
            scope: GcloudBudgetScope::User,
            key: user_id.to_owned(),
            seats: None,
        });
    }
    if let Some(owner) = store
        .resolve_guild_pass_owner(guild_id, now_ms)
        .ok()
        .flatten()
    {
        return Some(GcloudBudget {
            scope: GcloudBudgetScope::Pass,
            key: owner.owner_id,
            seats: Some(owner.seats),
        });
    }
    if store.is_guild_premium(guild_id, now_ms).unwrap_or(false) {
        return Some(GcloudBudget {
            scope: GcloudBudgetScope::Guild,
            key: guild_id.to_owned(),
            seats: None,
        });
    }
    None
}

fn gcloud_budget_from_data(
    data: &VoicePreparationData,
    guild_id: &str,
    user_id: &str,
    engine: SynthesisEngine,
) -> Option<GcloudBudget> {
    if engine != SynthesisEngine::Gcloud {
        return None;
    }
    if data.user_premium {
        return Some(GcloudBudget {
            scope: GcloudBudgetScope::User,
            key: user_id.to_owned(),
            seats: None,
        });
    }
    if let Some(owner) = &data.guild_pass_owner {
        return Some(GcloudBudget {
            scope: GcloudBudgetScope::Pass,
            key: owner.owner_id.clone(),
            seats: Some(owner.seats),
        });
    }
    data.guild_premium.then(|| GcloudBudget {
        scope: GcloudBudgetScope::Guild,
        key: guild_id.to_owned(),
        seats: None,
    })
}

/// Whether paid voices and effects may be heard now. An unreadable store means no.
fn has_paid_plan(store: &SqliteStore, guild_id: &str, user_id: &str, now_ms: i64) -> bool {
    store.is_user_premium(user_id, now_ms).unwrap_or(false)
        || store.is_guild_premium(guild_id, now_ms).unwrap_or(false)
}

/// Kokoro needs a paid plan each time it would be heard, whoever chose it. The saved choice stays
/// and works again after a renewal.
fn spoken_engine(
    engine: SynthesisEngine,
    default_engine: SynthesisEngine,
    has_paid_plan: impl FnOnce() -> bool,
) -> SynthesisEngine {
    if engine == SynthesisEngine::Kokoro && !has_paid_plan() {
        default_engine
    } else {
        engine
    }
}

/// The member's own effect wins over the channel's. The saved choice outlives a plan, so a paid
/// effect needs one each time it would be heard.
fn spoken_effect(
    personal: VoiceEffect,
    profile: Option<&ChannelProfile>,
    has_paid_plan: impl FnOnce() -> bool,
) -> Option<SpeechEffect> {
    let effect = if personal == VoiceEffect::None {
        VoiceEffect::parse(profile?.effect.as_deref()?)?
    } else {
        personal
    };
    if effect.is_premium() && !has_paid_plan() {
        return None;
    }
    Some(match effect {
        VoiceEffect::None => return None,
        VoiceEffect::Robot => SpeechEffect::Robot,
        VoiceEffect::Echo => SpeechEffect::Echo,
        VoiceEffect::Deep => SpeechEffect::Deep,
        VoiceEffect::Chipmunk => SpeechEffect::Chipmunk,
        VoiceEffect::Radio => SpeechEffect::Radio,
        VoiceEffect::Phone => SpeechEffect::Phone,
        VoiceEffect::Underwater => SpeechEffect::Underwater,
        VoiceEffect::Demon => SpeechEffect::Demon,
    })
}

fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn synthesis_engine(engine: vozen_store::UserEngine) -> SynthesisEngine {
    match engine {
        vozen_store::UserEngine::Google => SynthesisEngine::Default,
        vozen_store::UserEngine::Piper => SynthesisEngine::Piper,
        vozen_store::UserEngine::Kokoro => SynthesisEngine::Kokoro,
        vozen_store::UserEngine::Gcloud => SynthesisEngine::Gcloud,
    }
}

/// Applies the current Node precedence exactly once:
///
/// user voice > channel voice > guild voice > channel locale voice > runtime default,
/// and user speed > channel speed > runtime default.  Pronunciations remain personal first,
/// then server-wide.  A blocklist redacts speech rather than dropping a whole mixed message.
pub fn prepare_message_speech(
    store: &SqliteStore,
    input: MessagePreparationInput<'_>,
) -> Result<MessagePreparationOutcome, StoreError> {
    match begin_message_speech(store, &input)? {
        Ok(draft) => finish_message_speech(store, input, draft),
        Err(outcome) => Ok(outcome),
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// The voice chosen for the channel or the server, used when the member has not saved one.
fn configured_voice<'a>(
    guild: &'a GuildConfig,
    profile: Option<&'a ChannelProfile>,
    available_models: &'a [String],
) -> Option<&'a str> {
    profile
        .and_then(|profile| non_empty(profile.default_voice.as_deref()))
        .or_else(|| non_empty(Some(guild.default_voice.as_str())))
        .or_else(|| locale_voice(profile, available_models))
}

fn locale_voice<'a>(
    profile: Option<&ChannelProfile>,
    available_models: &'a [String],
) -> Option<&'a str> {
    let locale = profile
        .and_then(|profile| profile.locale.as_deref())?
        .to_ascii_lowercase();
    available_models
        .iter()
        .find(|model| {
            let model = model.to_ascii_lowercase();
            model.starts_with(&format!("{locale}_")) || model.starts_with(&format!("{locale}-"))
        })
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::voice_data_cache::VoiceDataCache;
    use vozen_core::MediaAnnouncementKind;
    use vozen_store::{ChannelProfilePatch, GuildConfigPatch, UserEngine, UserVoice};

    fn models() -> Vec<String> {
        vec![
            "en_US-amy-medium".into(),
            "pt_PT-tugao-medium".into(),
            "es_ES-sharvard-medium".into(),
        ]
    }

    fn input<'a>(models: &'a [String]) -> MessagePreparationInput<'a> {
        MessagePreparationInput {
            guild_id: "guild",
            channel_id: "channel",
            use_channel_profile: true,
            include_server_pronunciations: true,
            user_id: "user",
            raw: "hello <@42>",
            max_chars_override: None,
            available_models: models,
            runtime_default_voice: "en_US-amy-medium",
            runtime_default_speed: 1.0,
            runtime_default_engine: SynthesisEngine::Piper,
            detected_language: None,
            announce_speaker: None,
            media: &[],
            resolve_user: &|id| format!("user-{id}"),
            resolve_channel: &|id| format!("channel-{id}"),
        }
    }

    #[test]
    fn persistent_preferences_have_one_tested_precedence() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .update_guild_config(
                "guild",
                GuildConfigPatch {
                    default_voice: Some("en_US-amy-medium".into()),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("guild config");
        store
            .save_channel_profile(
                "guild",
                "channel",
                &ChannelProfilePatch {
                    default_voice: Some("pt_PT-tugao-medium".into()),
                    speed: Some(1.3),
                    ..ChannelProfilePatch::default()
                },
            )
            .expect("profile");
        store
            .set_user_voice(
                "guild",
                "user",
                &UserVoice {
                    model: "es_ES-sharvard-medium".into(),
                    speed: 0.8,
                    engine: UserEngine::Piper,
                },
            )
            .expect("voice");
        store
            .add_user_pronunciation("user", "hello", "hola", 3)
            .expect("user pronunciation");
        store
            .add_server_pronunciation("guild", "user-42", "friend", 3)
            .expect("server pronunciation");

        let available = models();
        let MessagePreparationOutcome::Ready(prepared) =
            prepare_message_speech(&store, input(&available)).expect("prepare")
        else {
            panic!("prepared request expected");
        };
        assert_eq!(prepared.request.model, "es_ES-sharvard-medium");
        assert_eq!(prepared.request.speed, 0.8);
        assert_eq!(prepared.request.text, "hola friend");
    }

    /// Prepares the same message with and without preloaded data. Both must always agree.
    fn prepared_request(store: &Arc<Mutex<SqliteStore>>) -> SynthRequest {
        let available = models();
        let direct = prepare_message_speech(&store.lock().expect("store"), input(&available))
            .expect("prepare");
        let data = VoiceDataCache::default()
            .snapshot(store, "guild", "channel", "user", system_now_ms())
            .expect("snapshot")
            .preparation;
        let draft = begin_message_speech_with_data(&data, &input(&available)).expect("draft");
        assert_eq!(
            finish_message_speech_with_data(&data, input(&available), draft),
            direct
        );
        let MessagePreparationOutcome::Ready(prepared) = direct else {
            panic!("prepared request expected");
        };
        prepared.request
    }

    fn store_with_channel_effect(effect: &str) -> Arc<Mutex<SqliteStore>> {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .save_channel_profile(
                "guild",
                "channel",
                &ChannelProfilePatch {
                    effect: Some(effect.into()),
                    ..ChannelProfilePatch::default()
                },
            )
            .expect("profile");
        Arc::new(Mutex::new(store))
    }

    #[test]
    fn personal_effect_reaches_the_synthesis_request() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        assert_eq!(prepared_request(&store).effect, None);
        store
            .lock()
            .expect("store")
            .set_voice_effect("guild", "user", VoiceEffect::Robot)
            .expect("effect");
        assert_eq!(prepared_request(&store).effect, Some(SpeechEffect::Robot));
    }

    #[test]
    fn channel_effect_applies_only_without_a_personal_one() {
        let store = store_with_channel_effect("echo");
        assert_eq!(prepared_request(&store).effect, Some(SpeechEffect::Echo));
        store
            .lock()
            .expect("store")
            .set_voice_effect("guild", "user", VoiceEffect::Robot)
            .expect("effect");
        assert_eq!(prepared_request(&store).effect, Some(SpeechEffect::Robot));
    }

    #[test]
    fn paid_effect_is_dropped_when_the_plan_expired() {
        let now = system_now_ms();
        let store = store_with_channel_effect("demon");
        store
            .lock()
            .expect("store")
            .grant_guild_premium("guild", 1, "test", now - 2 * 86_400_000)
            .expect("expired server plan");
        assert_eq!(prepared_request(&store).effect, None);
        store
            .lock()
            .expect("store")
            .set_voice_effect("guild", "user", VoiceEffect::Deep)
            .expect("effect");
        assert_eq!(prepared_request(&store).effect, None);

        store
            .lock()
            .expect("store")
            .grant_user_premium("user", 1, "test", now)
            .expect("personal plan");
        assert_eq!(prepared_request(&store).effect, Some(SpeechEffect::Deep));
    }

    #[test]
    fn server_plan_unlocks_a_paid_channel_effect() {
        let store = store_with_channel_effect("demon");
        store
            .lock()
            .expect("store")
            .grant_guild_premium("guild", 1, "test", system_now_ms())
            .expect("server plan");
        assert_eq!(prepared_request(&store).effect, Some(SpeechEffect::Demon));
    }

    fn store_with_kokoro_user() -> Arc<Mutex<SqliteStore>> {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .set_user_voice(
                "guild",
                "user",
                &UserVoice {
                    model: "en_US-amy-medium".into(),
                    speed: 1.0,
                    engine: UserEngine::Kokoro,
                },
            )
            .expect("voice");
        Arc::new(Mutex::new(store))
    }

    #[test]
    fn expired_premium_kokoro_voice_reads_with_the_default_engine() {
        let store = store_with_kokoro_user();
        let expired = system_now_ms() - 2 * 86_400_000;
        {
            let store = store.lock().expect("store");
            store
                .grant_user_premium("user", 1, "test", expired)
                .expect("expired personal plan");
            store
                .grant_guild_premium("guild", 1, "test", expired)
                .expect("expired server plan");
        }
        assert_eq!(prepared_request(&store).engine, SynthesisEngine::Piper);
        let saved = store
            .lock()
            .expect("store")
            .get_user_voice("guild", "user")
            .expect("voice")
            .expect("saved voice");
        assert_eq!(saved.engine, UserEngine::Kokoro);
    }

    #[test]
    fn active_plus_or_guild_premium_keeps_kokoro() {
        let plus = store_with_kokoro_user();
        plus.lock()
            .expect("store")
            .grant_user_premium("user", 1, "test", system_now_ms())
            .expect("personal plan");
        assert_eq!(prepared_request(&plus).engine, SynthesisEngine::Kokoro);

        let premium = store_with_kokoro_user();
        premium
            .lock()
            .expect("store")
            .grant_guild_premium("guild", 1, "test", system_now_ms())
            .expect("server plan");
        assert_eq!(prepared_request(&premium).engine, SynthesisEngine::Kokoro);
    }

    #[test]
    fn free_channel_profile_cannot_select_kokoro() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .save_channel_profile(
                "guild",
                "channel",
                &ChannelProfilePatch {
                    engine: Some(UserEngine::Kokoro),
                    ..ChannelProfilePatch::default()
                },
            )
            .expect("profile");
        let store = Arc::new(Mutex::new(store));
        assert_eq!(prepared_request(&store).engine, SynthesisEngine::Piper);
        store
            .lock()
            .expect("store")
            .grant_guild_premium("guild", 1, "test", system_now_ms())
            .expect("server plan");
        assert_eq!(prepared_request(&store).engine, SynthesisEngine::Kokoro);
    }

    #[test]
    fn unknown_mentions_use_the_language_of_the_voice() {
        let store = std::sync::Arc::new(std::sync::Mutex::new(
            SqliteStore::open_in_memory().expect("store"),
        ));
        let available = models();
        let prepare = |detected_language| {
            let unknown = || MessagePreparationInput {
                raw: "<@1> <#2>",
                detected_language,
                resolve_user: &|_| String::new(),
                resolve_channel: &|_| "\u{2728}".into(),
                ..input(&available)
            };
            let direct =
                prepare_message_speech(&store.lock().expect("store"), unknown()).expect("prepare");
            let data = crate::VoiceDataCache::default()
                .snapshot(&store, "guild", "channel", "user", system_now_ms())
                .expect("snapshot")
                .preparation;
            let draft = begin_message_speech_with_data(&data, &unknown()).expect("draft");
            assert_eq!(
                finish_message_speech_with_data(&data, unknown(), draft),
                direct
            );
            let MessagePreparationOutcome::Ready(prepared) = direct else {
                panic!("prepared request expected");
            };
            (prepared.request.model, prepared.request.text)
        };

        assert_eq!(
            prepare(None),
            (
                "en_US-amy-medium".to_owned(),
                "someone a channel".to_owned()
            )
        );
        store
            .lock()
            .expect("store")
            .set_user_voice(
                "guild",
                "user",
                &UserVoice {
                    model: "pt_PT-tugao-medium".into(),
                    speed: 1.0,
                    engine: UserEngine::Piper,
                },
            )
            .expect("voice");
        assert_eq!(
            prepare(None),
            (
                "pt_PT-tugao-medium".to_owned(),
                "alguém um canal".to_owned()
            )
        );
        store
            .lock()
            .expect("store")
            .set_detection_on("guild", "user", true)
            .expect("detection");
        assert_eq!(
            prepare(Some("spa")),
            (
                "es_ES-sharvard-medium".to_owned(),
                "alguien un canal".to_owned()
            )
        );
    }

    #[test]
    fn channel_locale_is_only_a_fallback_after_explicit_defaults() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .save_channel_profile(
                "guild",
                "channel",
                &ChannelProfilePatch {
                    locale: Some("pt".into()),
                    ..ChannelProfilePatch::default()
                },
            )
            .expect("profile");
        let available = models();
        let mut request = input(&available);
        request.raw = "olá";
        request.runtime_default_voice = "";
        let MessagePreparationOutcome::Ready(prepared) =
            prepare_message_speech(&store, request).expect("prepare")
        else {
            panic!("prepared request expected");
        };
        assert_eq!(prepared.request.model, "pt_PT-tugao-medium");
    }

    #[test]
    fn blocklist_redacts_mixed_text_and_drops_a_fully_blocked_body() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.add_blockword("guild", "secret").expect("block");
        let available = models();
        let mut mixed = input(&available);
        mixed.raw = "secret hello";
        let MessagePreparationOutcome::Ready(prepared) =
            prepare_message_speech(&store, mixed).expect("mixed")
        else {
            panic!("mixed speech should remain");
        };
        assert_eq!(prepared.request.text, "hello");

        let mut blocked = input(&available);
        blocked.raw = "secret";
        assert_eq!(
            prepare_message_speech(&store, blocked).expect("blocked"),
            MessagePreparationOutcome::FullyBlocked
        );
    }

    #[test]
    fn media_is_speakable_without_a_text_body() {
        let store = SqliteStore::open_in_memory().expect("store");
        let available = models();
        let media = [MediaAnnouncement {
            kind: MediaAnnouncementKind::Gif,
            text: None,
        }];
        let mut request = input(&available);
        request.raw = "";
        request.media = &media;
        let MessagePreparationOutcome::Ready(prepared) =
            prepare_message_speech(&store, request).expect("media")
        else {
            panic!("media should be announced");
        };
        assert!(prepared.request.text.contains("gif"));
    }
}
