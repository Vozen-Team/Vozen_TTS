//! Opt-in Rust owner for `/transcribe start|stop`.
//!
//! The sink keeps all sensitive work off Songbird's audio callback: that callback only applies
//! the in-memory consent gate and forwards bounded PCM utterances to a Tokio channel. This sink
//! owns the Whisper/ffmpeg pipeline, Discord messages, consent button and teardown.
//!
//! Everyone in the call is told, by text and by voice, when transcription starts and whenever
//! someone joins while it runs. While a session runs the announcement message says it is ON and,
//! where Discord allows it, the voice channel status shows a red "Live transcription ON" marker.
//!
//! Speaker attribution comes only from Discord: each member's audio arrives on its own stream,
//! already tagged with their user ID. Vozen never analyses a voice to work out who is speaking.
//! Do NOT add speaker identification, diarization, voiceprints or any other voice biometrics to
//! this pipeline: that would be biometric processing (GDPR art. 9, Illinois BIPA) and is excluded
//! by policy, not just unimplemented.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serenity::{
    builder::{
        CreateActionRow, CreateAllowedMentions, CreateButton, CreateInteractionResponse,
        CreateInteractionResponseMessage, CreateMessage, EditInteractionResponse, EditMessage,
    },
    client::Context,
    model::{
        Permissions,
        application::Interaction,
        channel::Message,
        id::{ChannelId, GuildId, MessageId},
        voice::VoiceState,
    },
};
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use vozen_discord::{
    GatewayEventDispatchError, GatewayEventSink, ReceivedUtterance, SongbirdVoiceReceiver,
    TranscriptionSessionCommand, VoiceReceiver, VoiceResponseLocalizer, note_command_outcome,
    parse_transcription_session_command,
};
use vozen_store::{CommandFailure, CommandOutcome, SqliteStore};

use crate::{
    system_now_ms,
    transcription_adapter::{AttachmentTranscriber, SpokenLanguage},
    transcription_control_sink::SttConsentRegistry,
};

const FRAME_SAMPLES: usize = 1_920;
const MAX_SESSION_SECONDS: u64 = 20;
// Four 20-second PCM turns cap queued audio at roughly 15 MiB per active session.
const MAX_QUEUED_UTTERANCES: usize = 4;
// A member who drops and rejoins within this window is not announced again.
const JOIN_NOTICE_COOLDOWN_MS: i64 = 60_000;
/// Servers that can have a session open at the same time. They all share one Whisper worker.
pub const DEFAULT_MAX_SESSIONS: usize = 5;
// A session with nothing to transcribe gives its place to another server after this long.
const SESSION_IDLE_MINUTES: u64 = 10;
// Whisper is broken rather than unlucky after this many errors without a success in between.
const MAX_FAILURES_IN_A_ROW: u32 = 3;
// Whisper has to work on noise like on speech, so only this much of it is free per person and day.
const MAX_NOISE_REFUND_MS: i64 = 5 * 60 * 1_000;

/// The languages every Whisper model can be told to expect.
const WHISPER_LANGUAGES: &[&str] = &[
    "af", "am", "ar", "as", "az", "ba", "be", "bg", "bn", "bo", "br", "bs", "ca", "cs", "cy", "da",
    "de", "el", "en", "es", "et", "eu", "fa", "fi", "fo", "fr", "gl", "gu", "ha", "haw", "he",
    "hi", "hr", "ht", "hu", "hy", "id", "is", "it", "ja", "jw", "ka", "kk", "km", "kn", "ko", "la",
    "lb", "ln", "lo", "lt", "lv", "mg", "mi", "mk", "ml", "mn", "mr", "ms", "mt", "my", "ne", "nl",
    "nn", "no", "oc", "pa", "pl", "ps", "pt", "ro", "ru", "sa", "sd", "si", "sk", "sl", "sn", "so",
    "sq", "sr", "su", "sv", "sw", "ta", "te", "tg", "th", "tk", "tl", "tr", "tt", "uk", "ur", "uz",
    "vi", "yi", "yo", "zh",
];

/// Time already given back for noise, by UTC day and user.
type NoiseRefunds = BTreeMap<(String, String), i64>;

fn session_should_stop(bot_left: bool, humans_empty: bool, no_consent: bool) -> bool {
    bot_left || humans_empty || no_consent
}

/// Members who entered the call since the last voice update and were not announced within the
/// cooldown. Mute/deafen updates keep the member set unchanged, so they never count as a join.
fn call_arrivals(
    present: &BTreeSet<String>,
    current: &BTreeSet<String>,
    noticed_at: &BTreeMap<String, i64>,
    now_ms: i64,
) -> Vec<String> {
    current
        .difference(present)
        .filter(|user| {
            noticed_at
                .get(*user)
                .is_none_or(|at| now_ms.saturating_sub(*at) >= JOIN_NOTICE_COOLDOWN_MS)
        })
        .cloned()
        .collect()
}

/// Whisper's code for a language or locale: `pt` for `pt-BR`.
fn whisper_language(locale: &str) -> Option<&'static str> {
    let locale = locale.trim().to_ascii_lowercase();
    let code = locale.split(['-', '_']).next()?;
    WHISPER_LANGUAGES
        .iter()
        .copied()
        .find(|language| *language == code)
}

/// The language Whisper is told to expect in a session: the chosen one, else the server's. `None`
/// makes it guess the language of every sentence. An error means that the choice is unknown.
fn session_language(chosen: Option<&str>, guild_locale: &str) -> Result<Option<&'static str>, ()> {
    match chosen.map(str::trim).filter(|chosen| !chosen.is_empty()) {
        Some(chosen) if chosen.eq_ignore_ascii_case("auto") => Ok(None),
        Some(chosen) => whisper_language(chosen).map(Some).ok_or(()),
        // English is also what a server has before anybody sets a language.
        None => Ok(whisper_language(guild_locale).filter(|language| *language != "en")),
    }
}

/// How much of a sentence in which Whisper found no words is given back to the speaker.
fn noise_refund_ms(refunds: &mut NoiseRefunds, day: &str, user_id: &str, ms: i64) -> i64 {
    refunds.retain(|(refund_day, _), _| refund_day.as_str() >= day);
    let given_back = refunds
        .entry((day.to_owned(), user_id.to_owned()))
        .or_default();
    let refund = ms.min(MAX_NOISE_REFUND_MS - *given_back);
    *given_back += refund;
    refund
}

fn message_link(guild_id: &str, channel_id: ChannelId, message_id: MessageId) -> String {
    format!("https://discord.com/channels/{guild_id}/{channel_id}/{message_id}")
}

struct LiveSession {
    receiver: SongbirdVoiceReceiver,
    voice_channel_id: String,
    announcement_channel_id: ChannelId,
    announcement_id: MessageId,
    announcement_stop: String,
    ever_consented: Arc<AtomicBool>,
    /// When the session started, somebody consented or a sentence was last transcribed.
    last_active_ms: Arc<AtomicI64>,
    /// Humans in the call at the last voice update; arrivals are announced once.
    present: BTreeSet<String>,
    /// When each member was last announced, for `JOIN_NOTICE_COOLDOWN_MS`.
    noticed_at: BTreeMap<String, i64>,
    /// Whether this session set the voice channel status and must clear it.
    voice_status_set: bool,
}

#[derive(Clone)]
pub struct LiveTranscriptionGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    gateway_state: vozen_discord::GatewayState,
    transcriber: Arc<AttachmentTranscriber>,
    sessions: Arc<Mutex<BTreeMap<String, LiveSession>>>,
    starting: Arc<Mutex<BTreeSet<String>>>,
    slots: Arc<Semaphore>,
    consent_registry: SttConsentRegistry,
    noise_refunds: Arc<Mutex<NoiseRefunds>>,
    localizer: Arc<VoiceResponseLocalizer>,
    voice: Option<Arc<crate::core_voice_sink::CoreVoiceGatewaySink>>,
}

impl LiveTranscriptionGatewaySink {
    /// Lets the sink speak its start and join notices through the core voice playback queue.
    #[must_use]
    pub fn with_voice_sink(
        mut self,
        voice: Option<Arc<crate::core_voice_sink::CoreVoiceGatewaySink>>,
    ) -> Self {
        self.voice = voice;
        self
    }

    pub fn new(
        store: Arc<Mutex<SqliteStore>>,
        gateway_state: vozen_discord::GatewayState,
        transcriber: Arc<AttachmentTranscriber>,
        max_sessions: usize,
        consent_registry: SttConsentRegistry,
    ) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            store,
            gateway_state,
            transcriber,
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            starting: Arc::new(Mutex::new(BTreeSet::new())),
            slots: Arc::new(Semaphore::new(max_sessions.max(1))),
            consent_registry,
            noise_refunds: Arc::default(),
            localizer: Arc::new(
                VoiceResponseLocalizer::from_generated_contract()
                    .map_err(|_| GatewayEventDispatchError)?,
            ),
            voice: None,
        })
    }

    /// The server's configured language, used for notices everyone in the call hears or reads.
    fn guild_locale(&self, guild_key: &str) -> String {
        self.store
            .lock()
            .ok()
            .and_then(|store| store.guild_config(guild_key).ok())
            .map(|config| config.locale)
            .unwrap_or_else(|| "en".to_owned())
    }

    /// Speaks the transcription notice in the call without blocking the gateway handler.
    fn speak_notice(&self, context: &Context, guild_key: &str) {
        let Some(voice) = self.voice.clone() else {
            return;
        };
        let locale = self.guild_locale(guild_key);
        let Ok(text) = self.message("stt.voiceNotice", None, Some(&locale)) else {
            return;
        };
        let context = context.clone();
        let guild_key = guild_key.to_owned();
        tokio::spawn(async move {
            if !voice
                .speak_system_notice(&context, &guild_key, &locale, &text)
                .await
            {
                eprintln!("[transcribe] spoken notice was not queued");
            }
        });
    }

    /// Posts the join notice in the voice channel's chat, falling back to the announcement
    /// channel, and speaks it in the call.
    #[allow(clippy::too_many_arguments)]
    fn announce_arrivals(
        &self,
        context: &Context,
        guild_key: &str,
        voice_channel_id: &str,
        announcement_channel_id: ChannelId,
        announcement_id: MessageId,
        arrivals: &[String],
    ) {
        let locale = self.guild_locale(guild_key);
        let mut parameters = BTreeMap::new();
        parameters.insert(
            "user",
            arrivals
                .iter()
                .map(|user| format!("<@{user}>"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        parameters.insert(
            "link",
            message_link(guild_key, announcement_channel_id, announcement_id),
        );
        let Some(content) =
            self.localizer
                .render_key("stt.joinNotice", None, Some(&locale), &parameters)
        else {
            return;
        };
        let mentioned = arrivals
            .iter()
            .filter_map(|user| user.parse::<u64>().ok())
            .map(serenity::model::id::UserId::new)
            .collect::<Vec<_>>();
        let voice_chat = voice_channel_id.parse::<u64>().ok().map(ChannelId::new);
        let http = context.http.clone();
        tokio::spawn(async move {
            let message = || {
                CreateMessage::new()
                    .content(content.clone())
                    .allowed_mentions(
                        CreateAllowedMentions::new()
                            .users(mentioned.clone())
                            .all_roles(false)
                            .everyone(false),
                    )
            };
            let posted = match voice_chat {
                Some(channel) => channel.send_message(&http, message()).await.is_ok(),
                None => false,
            };
            if !posted {
                let _ = announcement_channel_id.send_message(&http, message()).await;
            }
        });
        self.speak_notice(context, guild_key);
    }

    /// Best-effort red marker under the voice channel name while transcription runs. Discord
    /// requires the Set Voice Channel Status permission; the announcement message stays the
    /// guaranteed indicator.
    async fn set_voice_status(
        &self,
        http: &serenity::http::Http,
        voice_channel_id: &str,
        status: &str,
    ) -> bool {
        let Ok(channel) = voice_channel_id.parse::<u64>() else {
            return false;
        };
        http.edit_voice_status(
            ChannelId::new(channel),
            &serde_json::json!({ "status": status }),
            None,
        )
        .await
        .is_ok()
    }

    fn message(
        &self,
        key: &str,
        interaction_locale: Option<&str>,
        guild_locale: Option<&str>,
    ) -> Result<String, GatewayEventDispatchError> {
        self.localizer
            .render_key(key, interaction_locale, guild_locale, &BTreeMap::new())
            .ok_or(GatewayEventDispatchError)
    }

    /// A text for everybody in the call, in the server's language.
    fn server_message(
        &self,
        key: &str,
        guild_key: &str,
        params: &BTreeMap<&str, String>,
    ) -> Option<String> {
        self.localizer
            .render_key(key, None, Some(&self.guild_locale(guild_key)), params)
    }

    fn can_manage(command: &serenity::model::application::CommandInteraction) -> bool {
        command
            .member
            .as_ref()
            .and_then(|member| member.permissions)
            .is_some_and(|permissions| permissions.contains(Permissions::MANAGE_GUILD))
    }

    async fn send_ephemeral(
        &self,
        context: &Context,
        command: &serenity::model::application::CommandInteraction,
        content: String,
    ) -> Result<(), GatewayEventDispatchError> {
        command
            .create_response(
                context,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(content)
                        .ephemeral(true),
                ),
            )
            .await
            .map(|_| ())
            .map_err(|_| GatewayEventDispatchError)
    }

    async fn edit_response(
        &self,
        context: &Context,
        command: &serenity::model::application::CommandInteraction,
        content: String,
    ) -> Result<(), GatewayEventDispatchError> {
        command
            .edit_response(context, EditInteractionResponse::new().content(content))
            .await
            .map(|_| ())
            .map_err(|_| GatewayEventDispatchError)
    }

    async fn start(
        &self,
        context: &Context,
        command: &serenity::model::application::CommandInteraction,
        language: Option<String>,
    ) -> Result<(), GatewayEventDispatchError> {
        let Some(guild_id) = command.guild_id else {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.guildOnly",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        };
        let guild_key = guild_id.get().to_string();
        if !Self::can_manage(command) {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.noManage",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        }
        let entitled = {
            let store = self.store.lock().map_err(|_| GatewayEventDispatchError)?;
            store
                .stt_daily_limit_ms(
                    &command.user.id.get().to_string(),
                    &guild_key,
                    system_now_ms(),
                )
                .map(|limit| limit.is_some())
                .map_err(|_| GatewayEventDispatchError)?
        };
        if !entitled {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.notPremium",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        }
        let Ok(language) = session_language(language.as_deref(), &self.guild_locale(&guild_key))
        else {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.unknownLanguage",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        };
        let already_running = self
            .sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .contains_key(&guild_key);
        let starting = self
            .starting
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .contains(&guild_key);
        if already_running || starting {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.alreadyRunning",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        }
        let Some(voice_channel_id) = self.gateway_state.bot_voice_channel_id(&guild_key) else {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.notInVoice",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        };
        let Some(slot) = self.slots.clone().try_acquire_owned().ok() else {
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.atCapacity",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        };
        if !self
            .starting
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .insert(guild_key.clone())
        {
            drop(slot);
            return self
                .send_ephemeral(
                    context,
                    command,
                    self.message(
                        "stt.alreadyRunning",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await;
        }
        // Reserve the interaction before touching Songbird, Whisper or the announcement. The
        // Discord deadline is three seconds; all responses in start_inner therefore edit this
        // deferred ephemeral response instead of attempting a second initial response.
        if command.defer_ephemeral(context).await.is_err() {
            // The reservation must not survive a failed initial response: otherwise a transient
            // Discord error would leave this guild permanently "starting" and leak one STT slot.
            if let Ok(mut starting) = self.starting.lock() {
                starting.remove(&guild_key);
            }
            drop(slot);
            return Err(GatewayEventDispatchError);
        }
        let result = self
            .start_inner(
                context,
                command,
                guild_id,
                guild_key.clone(),
                voice_channel_id,
                language.map(str::to_owned),
                slot,
            )
            .await;
        self.starting
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .remove(&guild_key);
        if result.is_err() {
            // The normal failure paths below already edit the deferred response. This is a
            // final safety net for Songbird/SQLite/lock failures before the session is inserted;
            // Discord ignores it if the interaction was already edited successfully.
            let _ = self
                .edit_response(
                    context,
                    command,
                    self.message(
                        "stt.startFailed",
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )
                    .unwrap_or_else(|_| "Unable to start transcription.".to_owned()),
                )
                .await;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        &self,
        context: &Context,
        command: &serenity::model::application::CommandInteraction,
        guild_id: GuildId,
        guild_key: String,
        voice_channel_id: String,
        language: Option<String>,
        slot: OwnedSemaphorePermit,
    ) -> Result<(), GatewayEventDispatchError> {
        // Resolve every localized string before mutating Songbird. A malformed/missing generated
        // contract must fail before the bot is undeafened, never leave a half-started receiver.
        let announcement_content = self.message(
            "stt.announceStart",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let consent_label = self.message(
            "stt.consentBtn",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let announcement_stop = self.message(
            "stt.announceStop",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let idle_notice = self
            .localizer
            .render_key(
                "stt.idleStop",
                Some(&command.locale),
                command.guild_locale.as_deref(),
                &BTreeMap::from([("minutes", SESSION_IDLE_MINUTES.to_string())]),
            )
            .ok_or(GatewayEventDispatchError)?;
        let overload_notice = self.message(
            "stt.overloaded",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let failure_notice = self.message(
            "stt.failedStop",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let voice_status = self.message(
            "stt.voiceStatus",
            None,
            Some(&self.guild_locale(&guild_key)),
        )?;
        let started_content = self.message(
            "stt.started",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let failed_content = self.message(
            "stt.startFailed",
            Some(&command.locale),
            command.guild_locale.as_deref(),
        )?;
        let manager = songbird::get(context)
            .await
            .ok_or(GatewayEventDispatchError)?;
        let call = manager.get(guild_id).ok_or(GatewayEventDispatchError)?;

        // Load durable consent before installing the receiver. The callback itself only reads
        // the process-local registry, so SQLite is never queried on Songbird's audio thread.
        for user_id in self
            .gateway_state
            .voice_member_ids(&guild_key, &voice_channel_id)
        {
            if self
                .store
                .lock()
                .ok()
                .and_then(|store| store.has_stt_consent(&user_id, &guild_key).ok())
                .unwrap_or(false)
                && let Ok(user_id) = user_id.parse::<u64>()
            {
                self.consent_registry.grant(&guild_key, user_id);
            }
        }
        let registry = self.consent_registry.clone();
        let guild_for_gate = guild_key.clone();
        let receiver = VoiceReceiver::new(
            FRAME_SAMPLES,
            Arc::new(move |user_id| registry.is_consented(&guild_for_gate, user_id)),
        );
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let songbird_receiver = SongbirdVoiceReceiver::new(receiver, tx, FRAME_SAMPLES);
        {
            let mut handler = call.lock().await;
            if handler.deafen(false).await.is_err() {
                let _ = handler.deafen(true).await;
                return Err(GatewayEventDispatchError);
            }
            songbird_receiver.install_on_call(&mut handler);
        }
        let announcement = match command
            .channel_id
            .send_message(
                &context.http,
                CreateMessage::new()
                    .content(announcement_content)
                    .components(vec![CreateActionRow::Buttons(vec![
                        CreateButton::new("sttconsent")
                            .label(consent_label)
                            .style(serenity::all::ButtonStyle::Success),
                    ])]),
            )
            .await
        {
            Ok(message) => message,
            Err(_) => {
                // The failure text is rendered before every start, so its key says nothing.
                note_command_outcome(CommandOutcome::Failed(CommandFailure::Discord));
                songbird_receiver.stop();
                if let Some(call) = manager.get(guild_id) {
                    let mut handler = call.lock().await;
                    let _ = handler.deafen(true).await;
                }
                return self
                    .edit_response(context, command, failed_content.clone())
                    .await;
            }
        };
        // Discord announces who owns an audio stream when that person first speaks, so people who
        // spoke before this session are only known from the call's own record.
        songbird_receiver.seed_ssrc_users(&self.gateway_state.known_speakers(&guild_key));
        let ever_consented = Arc::new(AtomicBool::new(false));
        let last_active_ms = Arc::new(AtomicI64::new(now_ms()));
        let quota_notified = Arc::new(Mutex::new(BTreeSet::new()));
        let has_existing_consent = self
            .gateway_state
            .voice_member_ids(&guild_key, &voice_channel_id)
            .into_iter()
            .filter_map(|user_id| user_id.parse::<u64>().ok())
            .any(|user_id| self.consent_registry.is_consented(&guild_key, user_id));
        ever_consented.store(has_existing_consent, Ordering::Release);
        let present = self
            .gateway_state
            .voice_member_ids(&guild_key, &voice_channel_id)
            .into_iter()
            .filter(|user_id| self.gateway_state.bot_user_id().as_deref() != Some(user_id))
            .collect::<BTreeSet<_>>();
        let voice_status_set = self
            .set_voice_status(&context.http, &voice_channel_id, &voice_status)
            .await;
        let guild_key_for_notice = guild_key.clone();
        let dropped_turns = songbird_receiver.dropped_turns();
        self.sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .insert(
                guild_key.clone(),
                LiveSession {
                    receiver: songbird_receiver,
                    voice_channel_id,
                    announcement_channel_id: command.channel_id,
                    announcement_id: announcement.id,
                    announcement_stop,
                    ever_consented,
                    last_active_ms: last_active_ms.clone(),
                    present,
                    noticed_at: BTreeMap::new(),
                    voice_status_set,
                },
            );
        // Only a listed session can be stopped, and the consumer keeps its slot until then.
        self.spawn_consumer(
            command.channel_id,
            announcement.id,
            context.http.clone(),
            Some(manager),
            rx,
            language,
            guild_key,
            quota_notified,
            last_active_ms,
            dropped_turns,
            overload_notice,
            failure_notice,
            slot,
        );
        // Loading the model can take a minute, and sentences are lost while it blocks the queue.
        self.transcriber.prewarm();
        self.stop_when_idle(
            context,
            &guild_key_for_notice,
            command.channel_id,
            announcement.id,
            idle_notice,
        );
        self.speak_notice(context, &guild_key_for_notice);
        self.edit_response(context, command, started_content).await
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_consumer(
        &self,
        channel_id: ChannelId,
        announcement_id: MessageId,
        http: Arc<serenity::http::Http>,
        calls: Option<Arc<songbird::Songbird>>,
        mut rx: Receiver<ReceivedUtterance>,
        language: Option<String>,
        guild_key: String,
        quota_notified: Arc<Mutex<BTreeSet<String>>>,
        last_active_ms: Arc<AtomicI64>,
        dropped_turns: Arc<AtomicU64>,
        overload_notice: String,
        failure_notice: String,
        slot: OwnedSemaphorePermit,
    ) {
        let sink = self.clone();
        let transcriber = self.transcriber.clone();
        let store = self.store.clone();
        let consent_registry = self.consent_registry.clone();
        tokio::spawn(async move {
            // Held until the queue is empty: what was said before a stop is still transcribed,
            // and the next session must not compete with it.
            let _slot = slot;
            let mut overload_notice = Some(overload_notice);
            let mut failures_in_a_row = 0;
            // What each person was heard speaking in this session, for sentences as short as "ok".
            let mut usual_languages = BTreeMap::<u64, String>::new();
            while let Some(received) = rx.recv().await {
                if dropped_turns.load(Ordering::Relaxed) > 0
                    && let Some(notice) = overload_notice.take()
                {
                    let _ = channel_id
                        .send_message(&http, CreateMessage::new().content(notice))
                        .await;
                }
                let requested_ms = received
                    .utterance
                    .duration_ms
                    .min(MAX_SESSION_SECONDS * 1_000);
                if requested_ms == 0 {
                    continue;
                }
                // The speaker may have withdrawn consent while this was waiting in the queue.
                if !consent_registry.is_consented(&guild_key, received.user_id) {
                    continue;
                }
                let Ok(turn) = transcriber.live_turn().await else {
                    continue;
                };
                // That wait can last as long as somebody else's voice message.
                if !consent_registry.is_consented(&guild_key, received.user_id) {
                    continue;
                }
                let user_id = received.user_id.to_string();
                let limit_ms = {
                    let Ok(store) = store.lock() else {
                        continue;
                    };
                    // An account blocked after an under-13 report is never transcribed, even if
                    // its consent is still cached for this session. Fail closed.
                    if store.is_processing_blocked(&user_id).unwrap_or(true) {
                        continue;
                    }
                    let now = system_now_ms();
                    store
                        .stt_daily_limit_ms(&user_id, &guild_key, now)
                        .ok()
                        .flatten()
                };
                let Some(limit_ms) = limit_ms else {
                    drop(turn);
                    Self::notify_quota_once(
                        &channel_id,
                        &http,
                        &quota_notified,
                        &user_id,
                        sink.server_message("stt.speakerNotEligible", &guild_key, &BTreeMap::new()),
                    )
                    .await;
                    continue;
                };
                let reservation = store
                    .lock()
                    .ok()
                    .and_then(|store| {
                        store
                            .reserve_stt_audio_ms(&user_id, requested_ms as i64, limit_ms)
                            .ok()
                    })
                    .filter(|reservation| reservation.allowed);
                let Some(reservation) = reservation else {
                    drop(turn);
                    let minutes = (limit_ms / 60_000).to_string();
                    Self::notify_quota_once(
                        &channel_id,
                        &http,
                        &quota_notified,
                        &user_id,
                        sink.server_message(
                            "stt.dailyLimit",
                            &guild_key,
                            &BTreeMap::from([("minutes", minutes)]),
                        ),
                    )
                    .await;
                    continue;
                };
                last_active_ms.store(now_ms(), Ordering::Release);
                let result = transcriber
                    .transcribe_pcm(
                        turn,
                        &received.utterance.pcm,
                        requested_ms,
                        SpokenLanguage {
                            chosen: language.as_deref(),
                            usual: usual_languages.get(&received.user_id).map(String::as_str),
                        },
                    )
                    .await;
                let Ok(transcript) = result else {
                    sink.refund(&user_id, &reservation.day, requested_ms as i64);
                    failures_in_a_row += 1;
                    if failures_in_a_row < MAX_FAILURES_IN_A_ROW {
                        continue;
                    }
                    if sink.is_current_session(&guild_key, announcement_id)
                        && matches!(
                            sink.stop_session(&http, calls.as_deref(), &guild_key, true)
                                .await,
                            Ok(true)
                        )
                    {
                        let _ = channel_id
                            .send_message(&http, CreateMessage::new().content(failure_notice))
                            .await;
                    }
                    break;
                };
                failures_in_a_row = 0;
                if transcript.language_is_sure {
                    usual_languages.insert(received.user_id, transcript.language);
                }
                let text = clean_transcript(&transcript.text);
                if text.is_empty() {
                    let refund = sink.noise_refunds.lock().map_or(0, |mut refunds| {
                        noise_refund_ms(
                            &mut refunds,
                            &reservation.day,
                            &user_id,
                            requested_ms as i64,
                        )
                    });
                    sink.refund(&user_id, &reservation.day, refund);
                    continue;
                }
                // Transcribing takes seconds, enough for the speaker to withdraw consent.
                if !consent_registry.is_consented(&guild_key, received.user_id) {
                    continue;
                }
                let speaker = format!("<@{}>", received.user_id);
                let content = format!("**{speaker}:** {}", defuse_mentions(&text));
                let _ = channel_id
                    .send_message(
                        &http,
                        CreateMessage::new().content(content).allowed_mentions(
                            CreateAllowedMentions::new()
                                .all_users(false)
                                .all_roles(false)
                                .everyone(false),
                        ),
                    )
                    .await;
            }
            let dropped = dropped_turns.load(Ordering::Relaxed);
            if dropped > 0 {
                eprintln!("[transcribe] session ended; {dropped} turns skipped by overload");
            }
        });
    }

    fn refund(&self, user_id: &str, day: &str, ms: i64) {
        if ms <= 0 {
            return;
        }
        let refunded = self
            .store
            .lock()
            .is_ok_and(|store| store.refund_stt_audio_ms(user_id, day, ms).is_ok());
        if !refunded {
            eprintln!("[transcribe] unused transcription time was not given back");
        }
    }

    async fn notify_quota_once(
        channel_id: &ChannelId,
        http: &Arc<serenity::http::Http>,
        notified: &Arc<Mutex<BTreeSet<String>>>,
        user_id: &str,
        message: Option<String>,
    ) {
        let Some(message) = message else {
            return;
        };
        let should_send = notified
            .lock()
            .map(|mut users| users.insert(user_id.to_owned()))
            .unwrap_or(false);
        if !should_send {
            return;
        }
        let content = format!("<@{user_id}> {message}");
        let _ = channel_id
            .send_message(
                http,
                CreateMessage::new().content(content).allowed_mentions(
                    CreateAllowedMentions::new()
                        .all_users(false)
                        .all_roles(false)
                        .everyone(false),
                ),
            )
            .await;
    }

    /// Ends the session, and says why, once it has had nothing to transcribe for a while.
    fn stop_when_idle(
        &self,
        context: &Context,
        guild_key: &str,
        channel_id: ChannelId,
        announcement_id: MessageId,
        notice: String,
    ) {
        let sink = self.clone();
        let context = context.clone();
        let guild_key = guild_key.to_owned();
        tokio::spawn(async move {
            let idle = Duration::from_secs(SESSION_IDLE_MINUTES * 60);
            if sink.became_idle(&guild_key, announcement_id, idle).await
                && matches!(
                    sink.stop_session(
                        &context.http,
                        songbird::get(&context).await.as_deref(),
                        &guild_key,
                        true
                    )
                    .await,
                    Ok(true)
                )
            {
                let _ = channel_id
                    .send_message(&context.http, CreateMessage::new().content(notice))
                    .await;
            }
        });
    }

    /// Waits until the session has been idle for `idle`. False when it ended before that, even
    /// if the server has started another one since.
    async fn became_idle(
        &self,
        guild_key: &str,
        announcement_id: MessageId,
        idle: Duration,
    ) -> bool {
        let mut wait = idle;
        while !wait.is_zero() {
            tokio::time::sleep(wait).await;
            let last_active_ms = self.sessions.lock().ok().and_then(|sessions| {
                sessions
                    .get(guild_key)
                    .filter(|session| session.announcement_id == announcement_id)
                    .map(|session| session.last_active_ms.load(Ordering::Acquire))
            });
            let Some(last_active_ms) = last_active_ms else {
                return false;
            };
            let idle_ms = now_ms().saturating_sub(last_active_ms);
            wait = idle.saturating_sub(Duration::from_millis(idle_ms.max(0).unsigned_abs()));
        }
        true
    }

    /// False when this session has ended, even if the server has started another one since.
    fn is_current_session(&self, guild_key: &str, announcement_id: MessageId) -> bool {
        self.sessions.lock().is_ok_and(|sessions| {
            sessions
                .get(guild_key)
                .is_some_and(|session| session.announcement_id == announcement_id)
        })
    }

    /// Unlists the session and closes its queue. Its slot is free once the queue is empty.
    fn close_session(
        &self,
        guild_id: &str,
    ) -> Result<Option<LiveSession>, GatewayEventDispatchError> {
        let session = self
            .sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .remove(guild_id);
        if let Some(session) = &session {
            session.receiver.stop();
        }
        Ok(session)
    }

    async fn stop_session(
        &self,
        http: &Arc<serenity::http::Http>,
        calls: Option<&songbird::Songbird>,
        guild_id: &str,
        announce: bool,
    ) -> Result<bool, GatewayEventDispatchError> {
        let Some(session) = self.close_session(guild_id)? else {
            return Ok(false);
        };
        if session.voice_status_set {
            let _ = self
                .set_voice_status(http, &session.voice_channel_id, "")
                .await;
        }
        if let Ok(parsed) = guild_id.parse::<u64>()
            && let Some(call) = calls.and_then(|calls| calls.get(GuildId::new(parsed)))
        {
            let mut handler = call.lock().await;
            // Songbird reports the deafen state together with the channel, so on a call that is
            // still connecting this would tell Discord to hang up. Every join deafens by itself.
            if handler.current_connection().is_some() {
                let _ = handler.deafen(true).await;
            }
        }
        if announce {
            let _ = session
                .announcement_channel_id
                .edit_message(
                    http,
                    session.announcement_id,
                    EditMessage::new()
                        .content(session.announcement_stop)
                        .components(Vec::new()),
                )
                .await;
        }
        Ok(true)
    }

    /// Stores the consent of somebody who pressed the button and returns the key of the answer.
    /// Somebody without a plan could never be transcribed, so their consent is not kept.
    fn record_consent(
        &self,
        guild_key: &str,
        user_id: u64,
    ) -> Result<&'static str, GatewayEventDispatchError> {
        let user_key = user_id.to_string();
        let store = self.store.lock().map_err(|_| GatewayEventDispatchError)?;
        let limit_ms = store
            .stt_daily_limit_ms(&user_key, guild_key, now_ms())
            .map_err(|_| GatewayEventDispatchError)?;
        if limit_ms.is_none() {
            return Ok("stt.consentNotEligible");
        }
        store
            .grant_stt_consent(&user_key, guild_key, now_ms())
            .map_err(|_| GatewayEventDispatchError)?;
        self.consent_registry.grant(guild_key, user_id);
        Ok("stt.consentThanks")
    }

    /// Ends every session before the process exits, so that no announcement goes on saying that
    /// transcription is on.
    pub async fn stop_all(&self, http: &Arc<serenity::http::Http>) {
        let guild_ids = self
            .sessions
            .lock()
            .map(|sessions| sessions.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut stopping = tokio::task::JoinSet::new();
        for guild_id in guild_ids {
            let sink = self.clone();
            let http = http.clone();
            stopping.spawn(async move {
                let _ = sink.stop_session(&http, None, &guild_id, true).await;
            });
        }
        while stopping.join_next().await.is_some() {}
    }

    async fn handle_component(
        &self,
        context: &Context,
        component: &serenity::model::application::ComponentInteraction,
    ) -> Result<(), GatewayEventDispatchError> {
        if component.data.custom_id != "sttconsent" {
            return Ok(());
        }
        let Some(guild_id) = component.guild_id else {
            return Ok(());
        };
        let response = self.consent_response(
            &guild_id.get().to_string(),
            component.user.id.get(),
            &component.locale,
            component.guild_locale.as_deref(),
        )?;
        component
            .create_response(context, response)
            .await
            .map_err(|_| GatewayEventDispatchError)
    }

    fn consent_response(
        &self,
        guild_key: &str,
        user_id: u64,
        locale: &str,
        guild_locale: Option<&str>,
    ) -> Result<CreateInteractionResponse, GatewayEventDispatchError> {
        // Read before the sessions: the announcement is up a moment before its session is listed,
        // and the session is listed before it stops being "starting".
        let starting = self
            .starting
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .contains(guild_key);
        let session = self
            .sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .get(guild_key)
            .map(|session| {
                (
                    session.ever_consented.clone(),
                    session.last_active_ms.clone(),
                )
            });
        if session.is_none() && !starting {
            // The session was lost with a restart, so its announcement still says it is on.
            let stopped = self
                .server_message("stt.announceStop", guild_key, &BTreeMap::new())
                .ok_or(GatewayEventDispatchError)?;
            return Ok(CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content(stopped)
                    .components(Vec::new()),
            ));
        }
        let answer = self.record_consent(guild_key, user_id)?;
        if answer == "stt.consentThanks"
            && let Some((ever_consented, last_active_ms)) = session
        {
            ever_consented.store(true, Ordering::Release);
            last_active_ms.store(now_ms(), Ordering::Release);
        }
        Ok(CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content(self.message(answer, Some(locale), guild_locale)?)
                .ephemeral(true),
        ))
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for LiveTranscriptionGatewaySink {
    async fn on_message(
        &self,
        _context: Context,
        _message: Message,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_interaction(
        &self,
        context: Context,
        interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        if let Interaction::Component(component) = &interaction {
            return self.handle_component(&context, component).await;
        }
        let Interaction::Command(command) = interaction else {
            return Ok(());
        };
        let Some(parsed) = parse_transcription_session_command(&command.data)
            .map_err(|_| GatewayEventDispatchError)?
        else {
            return Ok(());
        };
        match parsed {
            TranscriptionSessionCommand::Start { language } => {
                self.start(&context, &command, language).await
            }
            TranscriptionSessionCommand::Stop => {
                let Some(guild_id) = command.guild_id else {
                    return self
                        .send_ephemeral(
                            &context,
                            &command,
                            self.message(
                                "stt.guildOnly",
                                Some(&command.locale),
                                command.guild_locale.as_deref(),
                            )?,
                        )
                        .await;
                };
                if !Self::can_manage(&command) {
                    return self
                        .send_ephemeral(
                            &context,
                            &command,
                            self.message(
                                "stt.noManage",
                                Some(&command.locale),
                                command.guild_locale.as_deref(),
                            )?,
                        )
                        .await;
                }
                let stopped = self
                    .stop_session(
                        &context.http,
                        songbird::get(&context).await.as_deref(),
                        &guild_id.get().to_string(),
                        true,
                    )
                    .await?;
                self.send_ephemeral(
                    &context,
                    &command,
                    self.message(
                        if stopped {
                            "stt.stopped"
                        } else {
                            "stt.notRunning"
                        },
                        Some(&command.locale),
                        command.guild_locale.as_deref(),
                    )?,
                )
                .await
            }
        }
    }

    async fn on_voice_state_update(
        &self,
        context: Context,
        _old: Option<VoiceState>,
        new: VoiceState,
    ) -> Result<(), GatewayEventDispatchError> {
        let Some(guild_id) = new.guild_id else {
            return Ok(());
        };
        let guild_key = guild_id.get().to_string();
        let Some((voice_channel_id, ever_consented)) = self
            .sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .get(&guild_key)
            .map(|session| {
                (
                    session.voice_channel_id.clone(),
                    session.ever_consented.load(Ordering::Acquire),
                )
            })
        else {
            return Ok(());
        };
        if new
            .channel_id
            .is_some_and(|channel_id| channel_id.get().to_string() == voice_channel_id)
        {
            let user_key = new.user_id.get().to_string();
            if self
                .store
                .lock()
                .ok()
                .and_then(|store| store.has_stt_consent(&user_key, &guild_key).ok())
                .unwrap_or(false)
            {
                self.consent_registry.grant(&guild_key, new.user_id.get());
            }
        }
        let humans = self
            .gateway_state
            .voice_member_ids(&guild_key, &voice_channel_id)
            .into_iter()
            .filter(|user_id| self.gateway_state.bot_user_id().as_deref() != Some(user_id))
            .collect::<Vec<_>>();
        let no_consent = ever_consented
            && humans.iter().all(|user_id| {
                user_id
                    .parse::<u64>()
                    .ok()
                    .is_none_or(|id| !self.consent_registry.is_consented(&guild_key, id))
            });
        let bot_user_id = self.gateway_state.bot_user_id();
        let new_user_id = new.user_id.get().to_string();
        let bot_left = bot_user_id.as_deref() == Some(new_user_id.as_str())
            && new.channel_id.map(|id| id.get().to_string()) != Some(voice_channel_id);
        if session_should_stop(bot_left, humans.is_empty(), no_consent) {
            let _ = self
                .stop_session(
                    &context.http,
                    songbird::get(&context).await.as_deref(),
                    &guild_key,
                    true,
                )
                .await?;
            return Ok(());
        }
        let current = humans.into_iter().collect::<BTreeSet<_>>();
        let now = now_ms();
        let announce = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| GatewayEventDispatchError)?;
            let Some(session) = sessions.get_mut(&guild_key) else {
                return Ok(());
            };
            let arrivals = call_arrivals(&session.present, &current, &session.noticed_at, now);
            session.present = current;
            session
                .noticed_at
                .retain(|_, at| now.saturating_sub(*at) < JOIN_NOTICE_COOLDOWN_MS);
            for user in &arrivals {
                session.noticed_at.insert(user.clone(), now);
            }
            (!arrivals.is_empty()).then(|| {
                (
                    session.voice_channel_id.clone(),
                    session.announcement_channel_id,
                    session.announcement_id,
                    arrivals,
                )
            })
        };
        if let Some((voice_channel_id, channel_id, message_id, arrivals)) = announce {
            self.announce_arrivals(
                &context,
                &guild_key,
                &voice_channel_id,
                channel_id,
                message_id,
                &arrivals,
            );
        }
        Ok(())
    }

    async fn on_guild_delete(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        if let Some(session) = self
            .sessions
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .remove(guild_id)
        {
            session.receiver.stop();
        }
        self.consent_registry.clear_guild(guild_id);
        Ok(())
    }
}

fn clean_transcript(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn defuse_mentions(text: &str) -> String {
    text.replace("@everyone", "@\u{200b}everyone")
        .replace("@here", "@\u{200b}here")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription_adapter::TranscriptionRuntimeOptions;
    use std::path::PathBuf;

    fn transcriber(whisper: PathBuf) -> Arc<AttachmentTranscriber> {
        Arc::new(
            AttachmentTranscriber::new(TranscriptionRuntimeOptions {
                python: "/bin/sh".into(),
                script: whisper,
                model: None,
                ffmpeg: "/bin/true".into(),
                max_concurrency: 1,
            })
            .expect("transcriber"),
        )
    }

    /// A sink with one slot in which user 7 has Plus and has consented in guild 1.
    fn sink_with_consent(whisper: PathBuf) -> LiveTranscriptionGatewaySink {
        sink_with_sessions(whisper, 1)
    }

    fn sink_with_sessions(whisper: PathBuf, max_sessions: usize) -> LiveTranscriptionGatewaySink {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .grant_user_premium("7", 30, "test", system_now_ms())
            .expect("plus");
        let consent_registry = SttConsentRegistry::default();
        consent_registry.grant("1", 7);
        LiveTranscriptionGatewaySink::new(
            Arc::new(Mutex::new(store)),
            vozen_discord::GatewayState::default(),
            transcriber(whisper),
            max_sessions,
            consent_registry,
        )
        .expect("sink")
    }

    #[test]
    fn both_sinks_share_one_transcriber() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let transcriber = transcriber("unused".into());
        let live = LiveTranscriptionGatewaySink::new(
            store.clone(),
            vozen_discord::GatewayState::default(),
            transcriber.clone(),
            1,
            SttConsentRegistry::default(),
        )
        .expect("live sink");
        let message = crate::transcription_sink::TranscriptionGatewaySink::new(store, transcriber);
        assert!(Arc::ptr_eq(&live.transcriber, &message.transcriber));
    }

    const ANNOUNCEMENT: MessageId = MessageId::new(3);

    /// Lists a session of guild 1 whose announcement is `ANNOUNCEMENT`.
    fn list_session(
        sink: &LiveTranscriptionGatewaySink,
        tx: mpsc::Sender<ReceivedUtterance>,
        last_active_ms: Arc<AtomicI64>,
    ) {
        let receiver = VoiceReceiver::new(FRAME_SAMPLES, Arc::new(|_| false));
        sink.sessions.lock().expect("sessions").insert(
            "1".to_owned(),
            LiveSession {
                receiver: SongbirdVoiceReceiver::new(receiver, tx, FRAME_SAMPLES),
                voice_channel_id: "4".to_owned(),
                announcement_channel_id: ChannelId::new(2),
                announcement_id: ANNOUNCEMENT,
                announcement_stop: String::new(),
                ever_consented: Arc::new(AtomicBool::new(false)),
                last_active_ms,
                present: BTreeSet::new(),
                noticed_at: BTreeMap::new(),
                voice_status_set: false,
            },
        );
    }

    /// How much of today's time user 7 has used.
    fn time_used_ms(sink: &LiveTranscriptionGatewaySink) -> i64 {
        let usage = sink
            .store
            .lock()
            .expect("store")
            .reserve_stt_audio_ms("7", 1, i64::MAX)
            .expect("usage");
        usage.used_ms - 1
    }

    /// A receiver that has heard user 7 but has not queued the utterance yet.
    fn receiver_with_speech() -> VoiceReceiver {
        let mut receiver = VoiceReceiver::new(FRAME_SAMPLES, Arc::new(|_| true));
        receiver.map_ssrc(4, 7);
        for _ in 0..15 {
            assert!(receiver.push_pcm(4, vec![700; FRAME_SAMPLES]).is_none());
        }
        receiver
    }

    /// Starts the consumer against a local stand-in for Discord and returns what it posts.
    async fn consume(
        sink: &LiveTranscriptionGatewaySink,
        rx: Receiver<ReceivedUtterance>,
    ) -> Arc<Mutex<Vec<String>>> {
        consume_in(sink, "1", rx, Arc::default(), Arc::default()).await
    }

    /// A stand-in for Discord that records what is sent to it.
    async fn fake_discord() -> (Arc<serenity::http::Http>, Arc<Mutex<Vec<String>>>) {
        let posts = Arc::new(Mutex::new(Vec::new()));
        let recorded = posts.clone();
        let server = axum::Router::new().fallback(move |body: String| {
            let recorded = recorded.clone();
            async move {
                recorded.lock().expect("posts").push(body);
                axum::Json(serde_json::json!({}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, server).await });
        let http = serenity::http::HttpBuilder::new("synthetic-token")
            .proxy(format!("http://{address}"))
            .ratelimiter_disabled(true)
            .build();
        (Arc::new(http), posts)
    }

    async fn consume_in(
        sink: &LiveTranscriptionGatewaySink,
        guild: &str,
        rx: Receiver<ReceivedUtterance>,
        last_active_ms: Arc<AtomicI64>,
        dropped_turns: Arc<AtomicU64>,
    ) -> Arc<Mutex<Vec<String>>> {
        let (http, posts) = fake_discord().await;
        sink.spawn_consumer(
            ChannelId::new(2),
            ANNOUNCEMENT,
            http,
            None,
            rx,
            None,
            guild.to_owned(),
            Arc::new(Mutex::new(BTreeSet::new())),
            last_active_ms,
            dropped_turns,
            "some sentences are missing".to_owned(),
            "it keeps failing".to_owned(),
            sink.slots.clone().try_acquire_owned().expect("free slot"),
        );
        posts
    }

    /// The slot becomes free again only when the consumer has finished.
    async fn consumer_finished(sink: &LiveTranscriptionGatewaySink) {
        let _slot = tokio::time::timeout(Duration::from_secs(20), sink.slots.acquire())
            .await
            .expect("the consumer ends with its session")
            .expect("open semaphore");
    }

    #[tokio::test]
    async fn a_revoked_speaker_with_queued_utterances_posts_nothing_and_uses_no_quota() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let utterance = receiver_with_speech().stop().remove(0);
        tx.try_send(utterance.clone()).expect("queue");
        tx.try_send(utterance).expect("queue");
        sink.consent_registry.revoke("1", 7);
        drop(tx);

        let posts = consume(&sink, rx).await;
        consumer_finished(&sink).await;
        assert!(posts.lock().expect("posts").is_empty());
        assert_eq!(time_used_ms(&sink), 0);
    }

    #[tokio::test]
    async fn a_failing_transcriber_leaves_no_time_used() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let utterance = receiver_with_speech().stop().remove(0);
        assert!(utterance.utterance.duration_ms > 0);
        tx.try_send(utterance.clone()).expect("queue");
        tx.try_send(utterance).expect("queue");
        drop(tx);

        let posts = consume(&sink, rx).await;
        consumer_finished(&sink).await;
        assert!(posts.lock().expect("posts").is_empty());
        assert_eq!(time_used_ms(&sink), 0);
    }

    #[tokio::test]
    async fn three_failures_end_the_session() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let utterance = receiver_with_speech().stop().remove(0);
        for _ in 0..3 {
            tx.try_send(utterance.clone()).expect("queue");
        }
        list_session(&sink, tx, Arc::default());

        let posts = consume(&sink, rx).await;
        consumer_finished(&sink).await;
        assert!(sink.sessions.lock().expect("sessions").is_empty());
        let posts = posts.lock().expect("posts").clone();
        // The announcement is switched off, then the channel is told why.
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts[1].contains("it keeps failing"), "{posts:?}");
        assert_eq!(time_used_ms(&sink), 0);
    }

    #[tokio::test]
    async fn failures_of_an_ended_session_do_not_stop_the_next_one() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let utterance = receiver_with_speech().stop().remove(0);
        for _ in 0..3 {
            tx.try_send(utterance.clone()).expect("queue");
        }
        drop(tx);
        let (next_tx, _next_rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        list_session(&sink, next_tx, Arc::default());
        sink.sessions
            .lock()
            .expect("sessions")
            .get_mut("1")
            .expect("next session")
            .announcement_id = MessageId::new(9);

        let posts = consume(&sink, rx).await;
        consumer_finished(&sink).await;
        assert!(sink.is_current_session("1", MessageId::new(9)));
        assert!(posts.lock().expect("posts").is_empty());
    }

    #[test]
    fn consent_from_an_ineligible_member_is_refused_and_not_stored() {
        let sink = sink_with_consent("unused".into());
        let answer = sink.record_consent("1", 8).expect("answer");
        assert_eq!(answer, "stt.consentNotEligible");
        assert!(!sink.consent_registry.is_consented("1", 8));
        let store = sink.store.lock().expect("store");
        assert!(!store.has_stt_consent("8", "1").expect("consent"));
    }

    #[test]
    fn consent_from_an_eligible_member_is_stored() {
        let sink = sink_with_consent("unused".into());
        let answer = sink.record_consent("2", 7).expect("answer");
        assert_eq!(answer, "stt.consentThanks");
        assert!(sink.consent_registry.is_consented("2", 7));
        let store = sink.store.lock().expect("store");
        assert!(store.has_stt_consent("7", "2").expect("consent"));
    }

    #[test]
    fn consent_without_a_session_replaces_the_stale_announcement() {
        let sink = sink_with_consent("unused".into());
        let press = || {
            let response = sink.consent_response("1", 7, "de", None);
            serde_json::to_value(response.expect("response")).expect("json")
        };
        let has_consent = || {
            let store = sink.store.lock().expect("store");
            store.has_stt_consent("7", "1").expect("consent")
        };

        let stale = press();
        assert_eq!(stale["type"], 7);
        assert_eq!(stale["data"]["components"], serde_json::json!([]));
        let stopped = sink.message("stt.announceStop", None, Some("en"));
        assert_eq!(stale["data"]["content"], stopped.expect("text"));
        assert!(!has_consent());

        // The announcement of a session that is still starting must stay up.
        sink.starting
            .lock()
            .expect("starting")
            .insert("1".to_owned());
        assert_eq!(press()["type"], 4);
        assert!(has_consent());
    }

    #[tokio::test]
    async fn stopping_everything_switches_off_the_announcements() {
        let sink = sink_with_consent("unused".into());
        let (tx, _rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        list_session(&sink, tx, Arc::default());
        let (http, posts) = fake_discord().await;
        sink.stop_all(&http).await;
        assert!(sink.sessions.lock().expect("sessions").is_empty());
        let posts = posts.lock().expect("posts").clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].contains("\"components\":[]"), "{posts:?}");
    }

    #[tokio::test]
    async fn no_english_literal_is_sent_for_plan_or_quota_refusals() {
        let sink = sink_with_consent("unused".into());
        {
            let store = sink.store.lock().expect("store");
            let patch = vozen_store::GuildConfigPatch {
                locale: Some("pt".to_owned()),
                ..Default::default()
            };
            store.update_guild_config("1", patch).expect("locale");
            assert!(store.revoke_user_premium("7").expect("revoked"));
        }
        let speak = || {
            let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
            tx.try_send(receiver_with_speech().stop().remove(0))
                .expect("queue");
            rx
        };
        let without_plan = consume(&sink, speak()).await;
        consumer_finished(&sink).await;
        let hour_ms = 60 * 60 * 1_000;
        {
            let store = sink.store.lock().expect("store");
            store
                .grant_user_premium("7", 30, "test", system_now_ms())
                .expect("plus");
            let used = store.reserve_stt_audio_ms("7", hour_ms, hour_ms);
            assert!(used.expect("usage").allowed);
        }
        let without_time = consume(&sink, speak()).await;
        consumer_finished(&sink).await;

        for (posts, notice) in [
            (without_plan, "Não te posso transcrever. Precisas do"),
            (without_time, "de hoje (60 min) acabou."),
        ] {
            let posts = posts.lock().expect("posts").clone();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert!(posts[0].contains("<@7>"), "{posts:?}");
            assert!(posts[0].contains(notice), "{posts:?}");
        }
    }

    #[test]
    fn noise_is_given_back_only_up_to_the_daily_cap() {
        let mut refunds = NoiseRefunds::new();
        let mut give = |day: &str, user: &str, ms| noise_refund_ms(&mut refunds, day, user, ms);
        assert_eq!(give("2026-12-21", "7", 20_000), 20_000);
        assert_eq!(give("2026-12-21", "7", MAX_NOISE_REFUND_MS), 280_000);
        assert_eq!(give("2026-12-21", "7", 20_000), 0);
        assert_eq!(give("2026-12-21", "8", 20_000), 20_000);
        assert_eq!(give("2026-12-22", "7", 20_000), 20_000);
        assert_eq!(refunds.len(), 1);
    }

    #[tokio::test]
    async fn the_overload_notice_is_sent_once_per_session() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let utterance = receiver_with_speech().stop().remove(0);
        for _ in 0..3 {
            tx.try_send(utterance.clone()).expect("queue");
        }
        drop(tx);

        let dropped_turns = Arc::new(AtomicU64::new(2));
        let posts = consume_in(&sink, "1", rx, Arc::default(), dropped_turns).await;
        consumer_finished(&sink).await;
        let posts = posts.lock().expect("posts").clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].contains("some sentences are missing"), "{posts:?}");
    }

    /// Writes a stand-in for the Whisper process, which prints a ready line and then answers
    /// one line per request.
    #[cfg(target_os = "linux")]
    fn fake_whisper(name: &str, answer: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("vozen-{name}-{}.sh", std::process::id()));
        std::fs::write(
            &path,
            format!("echo ready\nwhile read -r request; do\n{answer}\necho '{{\"text\":\"hello\"}}'\ndone\n"),
        )
        .expect("script");
        path
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stopping_a_session_still_posts_the_last_utterance() {
        let whisper = fake_whisper("stt-stop", "");
        let sink = sink_with_consent(whisper.clone());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let receiver = SongbirdVoiceReceiver::new(receiver_with_speech(), tx, FRAME_SAMPLES);
        let posts = consume(&sink, rx).await;
        receiver.stop();

        consumer_finished(&sink).await;
        let posts = posts.lock().expect("posts").clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].contains("**<@7>:** hello"), "{posts:?}");
        std::fs::remove_file(whisper).expect("cleanup");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sentence_without_words_is_given_back() {
        let whisper = fake_whisper("stt-noise", "echo '{\"text\":\"\"}'; continue");
        let sink = sink_with_consent(whisper.clone());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        tx.try_send(receiver_with_speech().stop().remove(0))
            .expect("queue");
        drop(tx);
        let posts = consume(&sink, rx).await;
        consumer_finished(&sink).await;
        assert!(posts.lock().expect("posts").is_empty());
        assert_eq!(time_used_ms(&sink), 0);
        assert_eq!(sink.noise_refunds.lock().expect("refunds").len(), 1);
        std::fs::remove_file(whisper).expect("cleanup");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn revoking_while_whisper_works_posts_nothing_and_the_slot_waits_for_it() {
        let whisper = fake_whisper(
            "stt-revoke",
            ": > \"$0.busy\"; while [ ! -e \"$0.go\" ]; do sleep 0.05; done",
        );
        let marker = |suffix: &str| PathBuf::from(format!("{}.{suffix}", whisper.display()));
        let sink = sink_with_consent(whisper.clone());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let receiver = SongbirdVoiceReceiver::new(receiver_with_speech(), tx, FRAME_SAMPLES);
        let posts = consume(&sink, rx).await;
        receiver.stop();
        for _ in 0..200 {
            if marker("busy").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(marker("busy").exists());
        assert_eq!(sink.slots.available_permits(), 0);

        sink.consent_registry.revoke("1", 7);
        std::fs::write(marker("go"), b"").expect("release");
        consumer_finished(&sink).await;
        assert!(posts.lock().expect("posts").is_empty());
        for path in [marker("busy"), marker("go"), whisper] {
            std::fs::remove_file(path).expect("cleanup");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn two_guilds_can_hold_sessions_at_the_same_time() {
        let whisper = fake_whisper("stt-guilds", "sleep 0.3");
        let sink = sink_with_sessions(whisper.clone(), 2);
        sink.consent_registry.grant("2", 7);
        let mut running = Vec::new();
        for guild in ["1", "2"] {
            let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
            let receiver = SongbirdVoiceReceiver::new(receiver_with_speech(), tx, FRAME_SAMPLES);
            let last_active_ms = Arc::new(AtomicI64::new(0));
            let posts = consume_in(&sink, guild, rx, last_active_ms.clone(), Arc::default()).await;
            running.push((receiver, posts, last_active_ms));
        }
        assert_eq!(sink.slots.available_permits(), 0);
        for (receiver, ..) in &running {
            receiver.stop();
        }

        let _all = tokio::time::timeout(Duration::from_secs(20), sink.slots.acquire_many(2))
            .await
            .expect("both consumers end")
            .expect("open semaphore");
        for (_, posts, last_active_ms) in running {
            let posts = posts.lock().expect("posts").clone();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert!(posts[0].contains("hello"), "{posts:?}");
            assert!(last_active_ms.load(Ordering::Acquire) > 0);
        }
        std::fs::remove_file(whisper).expect("cleanup");
    }

    #[test]
    fn the_sixth_session_is_refused() {
        let sink = sink_with_sessions("unused".into(), DEFAULT_MAX_SESSIONS);
        let slot = || sink.slots.clone().try_acquire_owned();
        let open: Vec<_> = (0..5).map(|_| slot().expect("free place")).collect();
        assert!(slot().is_err());
        drop(open);
        assert!(slot().is_ok());
    }

    #[tokio::test]
    async fn a_session_without_consent_ends_after_the_idle_time() {
        let sink = sink_with_consent("unused".into());
        let (tx, rx) = mpsc::channel(MAX_QUEUED_UTTERANCES);
        let last_active_ms = Arc::new(AtomicI64::new(now_ms()));
        let posts = consume_in(&sink, "1", rx, last_active_ms.clone(), Arc::default()).await;
        list_session(&sink, tx, last_active_ms.clone());

        let idle = Duration::from_secs(1);
        let mut watch = Box::pin(sink.became_idle("1", ANNOUNCEMENT, idle));
        assert!(tokio::time::timeout(idle / 2, &mut watch).await.is_err());
        // Somebody consents: the time starts again.
        last_active_ms.store(now_ms(), Ordering::Release);
        assert!(
            tokio::time::timeout(idle * 3 / 4, &mut watch)
                .await
                .is_err()
        );
        assert!(watch.await);
        let moment = Duration::from_millis(1);
        assert!(!sink.became_idle("1", MessageId::new(9), moment).await);

        assert_eq!(sink.slots.available_permits(), 0);
        assert!(sink.close_session("1").expect("sessions").is_some());
        consumer_finished(&sink).await;
        assert!(posts.lock().expect("posts").is_empty());
        assert!(!sink.became_idle("1", ANNOUNCEMENT, moment).await);
    }

    #[test]
    fn the_idle_notice_names_the_time_and_the_command() {
        let sink = sink_with_consent("unused".into());
        let minutes = BTreeMap::from([("minutes", SESSION_IDLE_MINUTES.to_string())]);
        for locale in ["en", "pt", "ar", "ja"] {
            let notice = sink
                .localizer
                .render_key("stt.idleStop", Some(locale), None, &minutes)
                .expect("notice");
            assert!(notice.contains("10"), "{locale}: {notice}");
            assert!(notice.contains("/transcribe start"), "{locale}: {notice}");
        }
    }

    fn command(payload: &str) -> serenity::model::application::CommandData {
        serde_json::from_str(payload).expect("valid command data")
    }

    #[test]
    fn session_boundary_accepts_start_stop_and_ignores_revoke() {
        let start = command(
            r#"{"id":"1","name":"transcribe","type":1,"options":[{"type":1,"name":"start","options":[]}]}"#,
        );
        assert_eq!(
            parse_transcription_session_command(&start).expect("start"),
            Some(TranscriptionSessionCommand::Start { language: None })
        );
        let revoke = command(
            r#"{"id":"1","name":"transcribe","type":1,"options":[{"type":1,"name":"revoke","options":[]}] }"#,
        );
        assert_eq!(
            parse_transcription_session_command(&revoke).expect("revoke"),
            None
        );
    }

    #[test]
    fn the_server_language_is_used_unless_another_is_chosen() {
        assert_eq!(session_language(None, "pt"), Ok(Some("pt")));
        assert_eq!(session_language(None, "zh-CN"), Ok(Some("zh")));
        assert_eq!(session_language(None, "en"), Ok(None));
        assert_eq!(session_language(Some(" "), "pt"), Ok(Some("pt")));
        assert_eq!(session_language(Some("en"), "pt"), Ok(Some("en")));
        assert_eq!(session_language(Some("pt-BR"), "en"), Ok(Some("pt")));
        assert_eq!(session_language(Some("auto"), "pt"), Ok(None));
        assert_eq!(session_language(Some("Auto "), "pt"), Ok(None));
        assert_eq!(session_language(Some("klingon"), "pt"), Err(()));
        // Every language offered while typing the command is accepted.
        for language in vozen_discord::JOKE_LANGUAGES {
            assert_eq!(
                session_language(Some(language.key), "en"),
                Ok(Some(language.key))
            );
        }
    }

    #[test]
    fn transcript_output_is_bounded_and_mentions_are_suppressed() {
        assert_eq!(clean_transcript("  hello\n world\t"), "hello world");
        assert_eq!(
            defuse_mentions("@everyone @here hello"),
            "@\u{200b}everyone @\u{200b}here hello"
        );
    }

    #[test]
    fn arrivals_are_new_members_outside_the_cooldown() {
        let set = |users: &[&str]| users.iter().map(|user| (*user).to_owned()).collect();
        let present: BTreeSet<String> = set(&["a", "b"]);
        let mut noticed = BTreeMap::new();
        // A mute/deafen update keeps the same members: nobody is announced.
        assert!(call_arrivals(&present, &set(&["a", "b"]), &noticed, 1_000).is_empty());
        // Someone new joins; someone leaving is not an arrival.
        assert_eq!(
            call_arrivals(&present, &set(&["a", "c"]), &noticed, 1_000),
            vec!["c".to_owned()]
        );
        // A member who rejoins within the cooldown is not announced again.
        noticed.insert("c".to_owned(), 1_000);
        assert!(call_arrivals(&present, &set(&["a", "b", "c"]), &noticed, 30_000).is_empty());
        assert_eq!(
            call_arrivals(
                &present,
                &set(&["a", "b", "c"]),
                &noticed,
                1_000 + JOIN_NOTICE_COOLDOWN_MS
            ),
            vec!["c".to_owned()]
        );
    }

    #[test]
    fn join_notice_links_to_the_consent_announcement() {
        assert_eq!(
            message_link("1", ChannelId::new(2), MessageId::new(3)),
            "https://discord.com/channels/1/2/3"
        );
    }

    #[test]
    fn teardown_stops_when_bot_leaves_or_consent_disappears() {
        assert!(session_should_stop(true, false, false));
        assert!(session_should_stop(false, true, false));
        assert!(session_should_stop(false, false, true));
        assert!(!session_should_stop(false, false, false));
    }
}
