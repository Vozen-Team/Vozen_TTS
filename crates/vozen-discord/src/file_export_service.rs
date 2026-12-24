//! Private `/tts-file` preparation and synthesis, independent of a voice call.
//!
//! This service deliberately has no Discord response/upload code. The gateway adapter owns the
//! ephemeral attachment lifecycle, while this layer proves that export never joins a call, obeys
//! the existing per-scope rate limit, and only synthesizes a fully validated request.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use vozen_core::{
    GuildRateLimiters, SynthRequest, detect_language, has_readable_text, pick_voice,
    pick_voice_for_language,
};
use vozen_store::{SqliteStore, UserEngine};

use crate::{
    CommandSpeechSynthesizer, CoreVoiceSettings, MessagePreparationInput,
    MessagePreparationOutcome, prepare_message_speech,
};

pub const MAX_TTS_FILE_CHARS: usize = 500;

/// The preference scope is the guild id in a server or the stable `@user-app` scope in a DM/user
/// install. It is not a Discord call and must never be used to infer voice membership.
pub struct TtsFileExportInvocation<'a> {
    /// `Some` only for a guild invocation. It controls shared server pronunciations and never
    /// represents voice membership.
    pub guild_id: Option<&'a str>,
    pub preference_scope: &'a str,
    pub user_id: &'a str,
    pub raw: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsFileExportOutcome {
    TooLong,
    Empty,
    RateLimited,
    FullyBlocked,
    VoiceUnavailable,
    SynthesisFailed,
    Ready(PathBuf),
    StoreUnavailable,
}

/// An accepted export. Files are always made with an installed Piper voice.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedTtsFile {
    pub request: SynthRequest,
    /// The member saved an engine or model that files cannot use, so `request.model` is another
    /// voice and the reply has to say so.
    pub saved_voice_replaced: bool,
}

pub struct TtsFileExportService<S> {
    store: Arc<Mutex<SqliteStore>>,
    rate_limiters: Mutex<GuildRateLimiters>,
    synthesizer: S,
    settings: CoreVoiceSettings,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl<S> TtsFileExportService<S> {
    pub fn new(
        store: Arc<Mutex<SqliteStore>>,
        synthesizer: S,
        settings: CoreVoiceSettings,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            store,
            rate_limiters: Mutex::new(GuildRateLimiters::default()),
            synthesizer,
            settings,
            now_ms,
        }
    }
}

impl<S> TtsFileExportService<S>
where
    S: CommandSpeechSynthesizer,
{
    pub async fn execute(&self, invocation: TtsFileExportInvocation<'_>) -> TtsFileExportOutcome {
        self.execute_with_synthesizer(invocation, &self.synthesizer)
            .await
    }

    /// Reuses the same preparation policy and rate limit while the caller owns an isolated
    /// synthesis workspace. Private exports must not share a persistent voice cache.
    pub async fn execute_with_synthesizer(
        &self,
        invocation: TtsFileExportInvocation<'_>,
        synthesizer: &impl CommandSpeechSynthesizer,
    ) -> TtsFileExportOutcome {
        match self.prepare(invocation) {
            Ok(prepared) => synthesize_prepared(&prepared.request, synthesizer).await,
            Err(outcome) => outcome,
        }
    }
}

/// Synthesizes a request already accepted by [`TtsFileExportService::prepare`].
pub async fn synthesize_prepared(
    request: &vozen_core::SynthRequest,
    synthesizer: &impl CommandSpeechSynthesizer,
) -> TtsFileExportOutcome {
    synthesizer
        .synthesize(request)
        .await
        .map(TtsFileExportOutcome::Ready)
        .unwrap_or(TtsFileExportOutcome::SynthesisFailed)
}

impl<S> TtsFileExportService<S> {
    /// Validates, rate-limits and prepares an export without synthesizing it. Callers that bound
    /// synthesis capacity run this first, so a rate-limited user never takes or waits for a slot.
    pub fn prepare(
        &self,
        invocation: TtsFileExportInvocation<'_>,
    ) -> Result<PreparedTtsFile, TtsFileExportOutcome> {
        let raw = invocation.raw.trim();
        // Mirror the command handler: reject non-readable input before spending a token.
        if !has_readable_text(raw) {
            return Err(TtsFileExportOutcome::Empty);
        }
        // Discord validates `max_length`, but the application must retain the bound for old/stale
        // commands and forged payloads. JavaScript's existing contract counts UTF-16 code units.
        if raw.encode_utf16().count() > MAX_TTS_FILE_CHARS {
            return Err(TtsFileExportOutcome::TooLong);
        }
        let now_ms = (self.now_ms)();
        let text_language = detect_language(raw);
        // Outside a server nobody can save a voice or turn detection on, so the text decides. With
        // no detected language, or no installed voice for it, the default voice stays.
        let private_voice = invocation
            .guild_id
            .is_none()
            .then_some(text_language)
            .flatten()
            .map(|language| {
                pick_voice_for_language(
                    language,
                    &self.settings.available_models,
                    &self.settings.default_voice,
                )
            });
        let (prepared, chosen_voice, saved_voice_replaced) = {
            let store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return Err(TtsFileExportOutcome::StoreUnavailable),
            };
            let mut limiters = match self.rate_limiters.lock() {
                Ok(limiters) => limiters,
                Err(_) => return Err(TtsFileExportOutcome::StoreUnavailable),
            };
            let config = match store.guild_config(invocation.preference_scope) {
                Ok(config) => config,
                Err(_) => return Err(TtsFileExportOutcome::StoreUnavailable),
            };
            if !limiters.allow(
                invocation.preference_scope,
                invocation.user_id,
                config.rate_per_min,
                now_ms,
            ) {
                return Err(TtsFileExportOutcome::RateLimited);
            }
            let saved_voice =
                match store.get_user_voice(invocation.preference_scope, invocation.user_id) {
                    Ok(voice) => voice,
                    Err(_) => return Err(TtsFileExportOutcome::StoreUnavailable),
                };
            let saved_voice_replaced = saved_voice.as_ref().is_some_and(|voice| {
                matches!(voice.engine, UserEngine::Kokoro | UserEngine::Gcloud)
                    || !self.settings.available_models.contains(&voice.model)
            });
            let chosen_voice = saved_voice.map_or(config.default_voice, |voice| voice.model);
            let detected_language = store
                .is_detection_on(invocation.preference_scope, invocation.user_id)
                .ok()
                .filter(|enabled| *enabled)
                .and(text_language);
            let prepared = prepare_message_speech(
                &store,
                MessagePreparationInput {
                    guild_id: invocation.preference_scope,
                    channel_id: "@tts-file",
                    use_channel_profile: false,
                    include_server_pronunciations: invocation.guild_id.is_some(),
                    user_id: invocation.user_id,
                    raw,
                    max_chars_override: Some(MAX_TTS_FILE_CHARS),
                    available_models: &self.settings.available_models,
                    runtime_default_voice: private_voice
                        .as_deref()
                        .unwrap_or(&self.settings.default_voice),
                    runtime_default_speed: self.settings.default_speed,
                    runtime_default_engine: self.settings.default_engine,
                    detected_language,
                    announce_speaker: None,
                    media: &[],
                    resolve_user: &|_| String::new(),
                    resolve_channel: &|_| String::new(),
                },
            );
            (prepared, chosen_voice, saved_voice_replaced)
        };

        let request = match prepared {
            Ok(MessagePreparationOutcome::Ready(speech)) => speech.request,
            Ok(MessagePreparationOutcome::Empty) => return Err(TtsFileExportOutcome::Empty),
            Ok(MessagePreparationOutcome::FullyBlocked) => {
                return Err(TtsFileExportOutcome::FullyBlocked);
            }
            Err(_) => return Err(TtsFileExportOutcome::StoreUnavailable),
        };
        if !request_models_available(&request, &self.settings.available_models)
            || chosen_language_is_lost(&chosen_voice, &request.model, text_language)
        {
            return Err(TtsFileExportOutcome::VoiceUnavailable);
        }
        Ok(PreparedTtsFile {
            request,
            saved_voice_replaced,
        })
    }

    pub fn forget_scope(&self, scope: &str) {
        if let Ok(mut limiters) = self.rate_limiters.lock() {
            limiters.forget_guild(scope);
        }
    }
}

fn request_models_available(request: &vozen_core::SynthRequest, available: &[String]) -> bool {
    available.iter().any(|model| model == &request.model)
        && request.segments.as_deref().is_none_or(|segments| {
            segments
                .iter()
                .all(|segment| available.iter().any(|model| model == &segment.model))
        })
}

/// Whether the export would speak another language than the chosen voice. Exports only use installed
/// models, so a chosen Google voice gives way to the next default. That is fine in the same language
/// or in the one detected in the text; otherwise an English voice would read, say, Chinese.
fn chosen_language_is_lost(chosen: &str, spoken: &str, text_language: Option<&str>) -> bool {
    let language = |model: &str| model.split('_').next().map(str::to_owned);
    chosen.contains("-google-")
        && language(chosen) != language(spoken)
        && text_language.is_none_or(|text| pick_voice(text, &[spoken.to_owned()], "").is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use vozen_store::{GuildConfigPatch, SqliteStore, UserVoice};

    use super::*;
    use crate::CommandSynthesisError;

    #[derive(Default)]
    struct FakeSynthesizer {
        calls: AtomicUsize,
        last_request: Mutex<Option<vozen_core::SynthRequest>>,
    }

    #[async_trait]
    impl CommandSpeechSynthesizer for FakeSynthesizer {
        async fn synthesize(
            &self,
            _request: &vozen_core::SynthRequest,
        ) -> Result<PathBuf, CommandSynthesisError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            *self.last_request.lock().expect("request") = Some(_request.clone());
            Ok(PathBuf::from("export.wav"))
        }
    }

    fn settings() -> CoreVoiceSettings {
        CoreVoiceSettings {
            available_models: vec!["en_US-amy-medium".into()],
            default_voice: "en_US-amy-medium".into(),
            default_speed: 1.0,
            default_engine: vozen_core::SynthesisEngine::Piper,
        }
    }

    #[tokio::test]
    async fn private_export_request_synthesizers_share_rate_limit_and_never_use_default_cache() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .update_guild_config(
                "guild",
                GuildConfigPatch {
                    rate_per_min: Some(1),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        let first = FakeSynthesizer::default();
        let second = FakeSynthesizer::default();
        let invocation = || TtsFileExportInvocation {
            guild_id: Some("guild"),
            preference_scope: "guild",
            user_id: "user",
            raw: "private text",
        };
        assert!(matches!(
            service.execute_with_synthesizer(invocation(), &first).await,
            TtsFileExportOutcome::Ready(_)
        ));
        assert_eq!(
            service
                .execute_with_synthesizer(invocation(), &second)
                .await,
            TtsFileExportOutcome::RateLimited
        );
        assert_eq!(service.synthesizer.calls.load(Ordering::Relaxed), 0);
        assert_eq!(first.calls.load(Ordering::Relaxed), 1);
        assert_eq!(second.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn export_never_needs_voice_state_and_enforces_the_private_cap() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let synthesizer = FakeSynthesizer::default();
        let service = TtsFileExportService::new(store, synthesizer, settings(), Arc::new(|| 0));
        let oversized = "a".repeat(MAX_TTS_FILE_CHARS + 1);
        assert_eq!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: None,
                    preference_scope: "@user-app",
                    user_id: "user",
                    raw: "hello",
                })
                .await,
            TtsFileExportOutcome::Ready(PathBuf::from("export.wav"))
        );
        assert_eq!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: None,
                    preference_scope: "@user-app",
                    user_id: "user",
                    raw: &oversized,
                })
                .await,
            TtsFileExportOutcome::TooLong
        );
        assert_eq!(service.synthesizer.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn export_uses_the_existing_scope_rate_limit_before_synthesis() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .update_guild_config(
                "guild",
                GuildConfigPatch {
                    rate_per_min: Some(1),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        let invocation = || TtsFileExportInvocation {
            guild_id: Some("guild"),
            preference_scope: "guild",
            user_id: "user",
            raw: "hello",
        };
        assert!(matches!(
            service.execute(invocation()).await,
            TtsFileExportOutcome::Ready(_)
        ));
        assert_eq!(
            service.execute(invocation()).await,
            TtsFileExportOutcome::RateLimited
        );
    }

    #[test]
    fn a_chosen_google_voice_is_never_replaced_by_a_voice_of_another_language() {
        const CHINESE: &str = "zh_CN-google-medium";
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let prepare = |available: &[&str], raw: &str| {
            TtsFileExportService::new(
                store.clone(),
                FakeSynthesizer::default(),
                CoreVoiceSettings {
                    available_models: available.iter().map(|model| (*model).to_owned()).collect(),
                    ..settings()
                },
                Arc::new(|| 0),
            )
            .prepare(TtsFileExportInvocation {
                guild_id: Some("guild"),
                preference_scope: "guild",
                user_id: "user",
                raw,
            })
            .map(|prepared| prepared.request.model)
        };
        let english = ["en_US-amy-medium"];
        let set_user_voice = |model: &str| {
            store
                .lock()
                .expect("store")
                .set_user_voice(
                    "guild",
                    "user",
                    &UserVoice {
                        model: model.into(),
                        speed: 1.0,
                        engine: UserEngine::Google,
                    },
                )
                .expect("voice");
        };

        store
            .lock()
            .expect("store")
            .update_guild_config(
                "guild",
                GuildConfigPatch {
                    default_voice: Some(CHINESE.into()),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        assert_eq!(
            prepare(&english, "你好"),
            Err(TtsFileExportOutcome::VoiceUnavailable)
        );
        set_user_voice("en_US-google-medium");
        assert_eq!(prepare(&english, "hello"), Ok(english[0].to_owned()));
        set_user_voice(CHINESE);
        assert_eq!(
            prepare(&english, "你好"),
            Err(TtsFileExportOutcome::VoiceUnavailable)
        );

        store
            .lock()
            .expect("store")
            .set_detection_on("guild", "user", true)
            .expect("detection");
        assert_eq!(
            prepare(&english, "你好"),
            Err(TtsFileExportOutcome::VoiceUnavailable)
        );
        assert_eq!(prepare(&english, "hello"), Ok(english[0].to_owned()));
        assert_eq!(
            prepare(&["en_US-amy-medium", "zh_CN-huayan-medium"], "你好"),
            Ok("zh_CN-huayan-medium".to_owned())
        );
    }

    #[tokio::test]
    async fn prepare_rate_limits_without_synthesizing() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .update_guild_config(
                "guild",
                GuildConfigPatch {
                    rate_per_min: Some(1),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        let invocation = || TtsFileExportInvocation {
            guild_id: Some("guild"),
            preference_scope: "guild",
            user_id: "user",
            raw: "hello",
        };
        let prepared = service
            .prepare(invocation())
            .expect("first request accepted");
        assert_eq!(
            service.prepare(invocation()).unwrap_err(),
            TtsFileExportOutcome::RateLimited
        );
        let synthesizer = FakeSynthesizer::default();
        assert!(matches!(
            synthesize_prepared(&prepared.request, &synthesizer).await,
            TtsFileExportOutcome::Ready(_)
        ));
        assert_eq!(synthesizer.calls.load(Ordering::Relaxed), 1);
        assert_eq!(service.synthesizer.calls.load(Ordering::Relaxed), 0);
    }

    fn private_request(raw: &str) -> vozen_core::SynthRequest {
        TtsFileExportService::new(
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            FakeSynthesizer::default(),
            CoreVoiceSettings {
                available_models: vec!["en_US-amy-medium".into(), "es_ES-davefx-medium".into()],
                ..settings()
            },
            Arc::new(|| 0),
        )
        .prepare(TtsFileExportInvocation {
            guild_id: None,
            preference_scope: "@user-app",
            user_id: "user",
            raw,
        })
        .expect("prepared export")
        .request
    }

    fn private_model(raw: &str) -> String {
        private_request(raw).model
    }

    #[test]
    fn mentions_in_a_file_are_generic_words_in_the_language_of_the_voice() {
        assert_eq!(private_request("<@1> <#2>").text, "someone a channel");
        assert_eq!(
            private_request(
                "Este mensaje está escrito en español para comprobar la voz del archivo de <@1> en <#2>"
            )
            .text,
            "Este mensaje está escrito en español para comprobar la voz del archivo de alguien en un canal"
        );
    }

    #[test]
    fn a_direct_message_is_read_with_an_installed_voice_of_its_language() {
        assert_eq!(
            private_model(
                "Este mensaje está escrito en español para comprobar la voz del archivo."
            ),
            "es_ES-davefx-medium"
        );
    }

    #[test]
    fn a_direct_message_without_a_detected_or_installed_language_keeps_the_default_voice() {
        assert_eq!(private_model("ok"), "en_US-amy-medium");
        assert_eq!(private_model("bonjour"), "en_US-amy-medium");
    }

    #[test]
    fn only_a_saved_voice_that_files_cannot_use_is_reported_as_replaced() {
        for (model, engine, replaced) in [
            ("en_US-amy-medium", UserEngine::Google, false),
            ("en_US-amy-medium", UserEngine::Piper, false),
            ("en_US-amy-medium", UserEngine::Kokoro, true),
            ("pt_PT-google-medium", UserEngine::Google, true),
        ] {
            let store = SqliteStore::open_in_memory().expect("store");
            store
                .set_user_voice(
                    "guild",
                    "user",
                    &UserVoice {
                        model: model.into(),
                        speed: 1.0,
                        engine,
                    },
                )
                .expect("saved voice");
            let service = TtsFileExportService::new(
                Arc::new(Mutex::new(store)),
                FakeSynthesizer::default(),
                settings(),
                Arc::new(|| 0),
            );
            let invocation = |user_id| TtsFileExportInvocation {
                guild_id: Some("guild"),
                preference_scope: "guild",
                user_id,
                raw: "hello",
            };
            let prepared = service.prepare(invocation("user")).expect("saved voice");
            assert_eq!(prepared.request.model, "en_US-amy-medium");
            assert_eq!(
                prepared.saved_voice_replaced, replaced,
                "{model} {engine:?}"
            );
            assert!(
                !service
                    .prepare(invocation("someone else"))
                    .expect("no saved voice")
                    .saved_voice_replaced
            );
        }
    }

    #[tokio::test]
    async fn export_respects_existing_blocklists_without_storing_text() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .add_blockword("guild", "secret")
            .expect("block");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        assert_eq!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: Some("guild"),
                    preference_scope: "guild",
                    user_id: "user",
                    raw: "secret",
                })
                .await,
            TtsFileExportOutcome::FullyBlocked
        );
    }

    #[tokio::test]
    async fn private_export_rejects_empty_input_before_the_rate_limit() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .update_guild_config(
                "@user-app",
                GuildConfigPatch {
                    rate_per_min: Some(1),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        assert_eq!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: None,
                    preference_scope: "@user-app",
                    user_id: "user",
                    raw: "  \u{1f600}  ",
                })
                .await,
            TtsFileExportOutcome::Empty
        );
        assert!(matches!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: None,
                    preference_scope: "@user-app",
                    user_id: "user",
                    raw: "hello",
                })
                .await,
            TtsFileExportOutcome::Ready(_)
        ));
    }

    #[tokio::test]
    async fn private_export_never_inherits_server_pronunciations() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .add_server_pronunciation("@user-app", "hello", "bonjour", 3)
            .expect("server pronunciation");
        let service = TtsFileExportService::new(
            store,
            FakeSynthesizer::default(),
            settings(),
            Arc::new(|| 0),
        );
        assert!(matches!(
            service
                .execute(TtsFileExportInvocation {
                    guild_id: None,
                    preference_scope: "@user-app",
                    user_id: "user",
                    raw: "hello",
                })
                .await,
            TtsFileExportOutcome::Ready(_)
        ));
        assert_eq!(
            service
                .synthesizer
                .last_request
                .lock()
                .expect("request")
                .as_ref()
                .expect("synthesized")
                .text,
            "hello"
        );
    }
}
