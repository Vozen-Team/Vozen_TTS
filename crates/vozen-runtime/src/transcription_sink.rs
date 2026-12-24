//! Opt-in message context-menu transcription gateway sink.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::{Value, json};
use serenity::{client::Context, model::application::Interaction};
use vozen_discord::{
    AttachmentTranscriptionLimits, DiscordAudioAttachment, GatewayEventDispatchError,
    GatewayEventSink, VoiceResponseLocalizer, parse_transcribe_message_command,
};
use vozen_store::SqliteStore;

use crate::{
    system_now_ms,
    transcription_adapter::{AttachmentTranscriber, TranscriptionError},
};

const FREE_BYTES: u64 = 8 * 1024 * 1024;
const PREMIUM_BYTES: u64 = 20 * 1024 * 1024;
const FREE_SECONDS: u64 = 60;
const PREMIUM_SECONDS: u64 = 120;

pub struct TranscriptionGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    pub(crate) transcriber: Arc<AttachmentTranscriber>,
    /// Members with a request waiting or running. Everybody shares one Whisper worker.
    requesters: Mutex<BTreeSet<u64>>,
    localizer: Option<VoiceResponseLocalizer>,
}

/// A member's only request; dropping it lets the member make another one.
struct MemberRequest<'a> {
    requesters: &'a Mutex<BTreeSet<u64>>,
    user_id: u64,
}

impl Drop for MemberRequest<'_> {
    fn drop(&mut self) {
        self.requesters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.user_id);
    }
}

impl TranscriptionGatewaySink {
    fn card_edit_payload(content: &str) -> Value {
        json!({
            "flags": 32768,
            "components": [{
                "type": 17,
                "accent_color": 0x5865F2u32,
                "components": [{"type": 10, "content": content}]
            }],
            "allowed_mentions": {"parse": []}
        })
    }

    pub fn new(store: Arc<Mutex<SqliteStore>>, transcriber: Arc<AttachmentTranscriber>) -> Self {
        Self {
            store,
            transcriber,
            requesters: Mutex::default(),
            localizer: VoiceResponseLocalizer::from_generated_contract().ok(),
        }
    }

    fn begin_request(&self, user_id: u64) -> Result<MemberRequest<'_>, TranscriptionError> {
        let requesters = &self.requesters;
        let is_new = requesters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(user_id);
        if is_new {
            Ok(MemberRequest {
                requesters,
                user_id,
            })
        } else {
            Err(TranscriptionError::AlreadyRunning)
        }
    }

    fn message(&self, key: &str, locale: &str) -> Result<String, GatewayEventDispatchError> {
        self.localizer
            .as_ref()
            .and_then(|localizer| {
                localizer.render_key(key, Some(locale), None, &std::collections::BTreeMap::new())
            })
            .ok_or(GatewayEventDispatchError)
    }

    fn limits(
        &self,
        user_id: &str,
        guild_id: Option<&str>,
    ) -> Result<AttachmentTranscriptionLimits, GatewayEventDispatchError> {
        let now = system_now_ms();
        let store = self.store.lock().map_err(|_| GatewayEventDispatchError)?;
        let user_premium = store
            .is_user_premium(user_id, now)
            .map_err(|_| GatewayEventDispatchError)?;
        let guild_premium = guild_id
            .map(|id| store.is_guild_premium(id, now))
            .transpose()
            .map_err(|_| GatewayEventDispatchError)?
            .unwrap_or(false);
        Ok(if user_premium || guild_premium {
            AttachmentTranscriptionLimits {
                max_bytes: PREMIUM_BYTES,
                max_seconds: PREMIUM_SECONDS,
            }
        } else {
            AttachmentTranscriptionLimits {
                max_bytes: FREE_BYTES,
                max_seconds: FREE_SECONDS,
            }
        })
    }

    fn content(
        &self,
        result: Result<crate::transcription_adapter::AttachmentTranscript, TranscriptionError>,
        locale: &str,
    ) -> Result<(String, bool), GatewayEventDispatchError> {
        let key = match result {
            Ok(transcript) if transcript.text.is_empty() => "transcribe.noSpeech",
            Ok(transcript) => {
                let language = if transcript.language.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", transcript.language)
                };
                let title = self.message("transcribe.title", locale)?;
                return Ok((format!("**{title}{language}**\n{}", transcript.text), true));
            }
            Err(TranscriptionError::Busy) => "transcribe.busy",
            Err(TranscriptionError::AlreadyRunning) => "transcribe.alreadyRunning",
            Err(TranscriptionError::Rejected(reason)) if reason == "duration" => {
                "transcribe.tooLong"
            }
            Err(TranscriptionError::Rejected(reason)) if reason == "size" => "transcribe.tooLarge",
            Err(TranscriptionError::Rejected(_)) => "transcribe.unsupported",
            Err(TranscriptionError::Unavailable) => "transcribe.unavailable",
            Err(TranscriptionError::TimedOut) => "transcribe.timedOut",
            Err(TranscriptionError::Processing) => "transcribe.failed",
        };
        Ok((self.message(key, locale)?, false))
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for TranscriptionGatewaySink {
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
        let Some(parsed) = parse_transcribe_message_command(&command.data)
            .map_err(|_| GatewayEventDispatchError)?
        else {
            return Ok(());
        };
        command
            .defer_ephemeral(&context)
            .await
            .map_err(|_| GatewayEventDispatchError)?;
        let attachment = parsed.message.attachments.iter().find(|attachment| {
            attachment
                .content_type
                .as_deref()
                .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("audio/"))
        });
        let Some(attachment) = attachment else {
            let content = self.message("transcribe.noAudio", &command.locale)?;
            context
                .http
                .edit_original_interaction_response(
                    &command.token,
                    &Self::card_edit_payload(&content),
                    Vec::new(),
                )
                .await
                .map_err(|_| GatewayEventDispatchError)?;
            return Ok(());
        };
        let limits = self.limits(
            &command.user.id.get().to_string(),
            command.guild_id.map(|id| id.get().to_string()).as_deref(),
        )?;
        let result = match self.begin_request(command.user.id.get()) {
            Ok(_request) => {
                self.transcriber
                    .transcribe(
                        DiscordAudioAttachment {
                            url: &attachment.url,
                            content_type: attachment.content_type.as_deref(),
                            size: u64::from(attachment.size),
                        },
                        limits,
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        let (content, _success) = self.content(result, &command.locale)?;
        context
            .http
            .edit_original_interaction_response(
                &command.token,
                &Self::card_edit_payload(&content),
                Vec::new(),
            )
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
    use crate::transcription_adapter::{AttachmentTranscript, TranscriptionRuntimeOptions};

    #[test]
    fn transcription_replies_follow_the_interaction_locale() {
        let sink = sink(SqliteStore::open_in_memory().expect("store"));
        let text = |result, locale| sink.content(result, locale).expect("text").0;
        let transcript = || {
            Ok(AttachmentTranscript {
                language_is_sure: true,
                text: "Bom dia".into(),
                language: "pt".into(),
                duration_ms: 1_000,
            })
        };
        assert_eq!(text(transcript(), "en-US"), "**Transcript · pt**\nBom dia");
        assert_eq!(text(transcript(), "pt-BR"), "**Transcrição · pt**\nBom dia");
        assert_eq!(
            text(
                Err(TranscriptionError::Rejected("duration".into())),
                "en-US"
            ),
            "This audio is longer than the allowed limit."
        );
        assert_eq!(
            text(
                Err(TranscriptionError::Rejected("duration".into())),
                "pt-BR"
            ),
            "Este áudio é mais longo do que o limite permitido."
        );
        assert_eq!(
            sink.message("transcribe.noAudio", "pt-BR").expect("text"),
            "Esta mensagem não tem nenhum áudio compatível."
        );
    }

    fn sink(store: SqliteStore) -> TranscriptionGatewaySink {
        let transcriber = AttachmentTranscriber::new(TranscriptionRuntimeOptions {
            python: "unused-python".into(),
            script: "unused-whisper.py".into(),
            model: None,
            ffmpeg: "unused-ffmpeg".into(),
            max_concurrency: 1,
        })
        .expect("credential-free adapter; no process or network operation");
        TranscriptionGatewaySink::new(Arc::new(Mutex::new(store)), Arc::new(transcriber))
    }

    #[test]
    fn the_same_user_cannot_run_two_requests() {
        let sink = sink(SqliteStore::open_in_memory().expect("store"));
        let first = sink.begin_request(7).expect("first request");
        for _ in 0..2 {
            let refused = sink.begin_request(7).err().expect("second request");
            assert!(matches!(refused, TranscriptionError::AlreadyRunning));
            assert_ne!(
                sink.content(Err(refused), "en-US").expect("text"),
                sink.content(Err(TranscriptionError::Busy), "en-US")
                    .expect("text")
            );
        }
        assert!(sink.begin_request(8).is_ok());
        drop(first);
        assert!(sink.begin_request(7).is_ok());
    }

    #[test]
    fn a_timeout_has_its_own_message() {
        let sink = sink(SqliteStore::open_in_memory().expect("store"));
        let text = |error| sink.content(Err(error), "en-US").expect("text").0;
        let timed_out = text(TranscriptionError::TimedOut);
        assert!(timed_out.contains("too long"), "{timed_out}");
        assert_ne!(timed_out, text(TranscriptionError::Unavailable));
        assert_ne!(timed_out, text(TranscriptionError::Processing));
    }

    #[test]
    fn expired_user_and_guild_grants_receive_free_attachment_limits() {
        let now = system_now_ms();
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .grant_user_premium("expired-user", 1, "manual", now - 86_400_000 - 1_000)
            .expect("expired user");
        store
            .grant_guild_premium("expired-guild", 1, "manual", now - 86_400_000 - 1_000)
            .expect("expired guild");
        store
            .grant_user_premium("active-user", 1, "manual", now)
            .expect("active user");
        store
            .grant_guild_premium("active-guild", 1, "manual", now)
            .expect("active guild");
        let sink = sink(store);
        for (user, guild, bytes, seconds) in [
            ("expired-user", None, FREE_BYTES, FREE_SECONDS),
            ("free-user", Some("expired-guild"), FREE_BYTES, FREE_SECONDS),
            ("active-user", None, PREMIUM_BYTES, PREMIUM_SECONDS),
            (
                "free-user",
                Some("active-guild"),
                PREMIUM_BYTES,
                PREMIUM_SECONDS,
            ),
        ] {
            let limits = sink.limits(user, guild).expect("limits");
            assert_eq!((limits.max_bytes, limits.max_seconds), (bytes, seconds));
        }
    }
}
