//! Songbird implementation of the narrow voice-session transport.
//!
//! Kept behind `voice-driver`: control-plane tests do not require a local Opus toolchain, while
//! the production image must compile this feature before enabling Rust voice sessions.

use async_trait::async_trait;
use serenity::client::Context;
#[cfg(feature = "voice-driver")]
use serenity::{
    builder::EditVoiceState,
    http::{Http, HttpError},
    model::{
        channel::{Channel, ChannelType},
        id::{ChannelId, GuildId},
        permissions::Permissions,
    },
};
#[cfg(feature = "voice-driver")]
use songbird::events::{
    CoreEvent, Event, EventContext, EventHandler,
    context_data::{DisconnectKind, DisconnectReason},
};
#[cfg(feature = "voice-driver")]
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{GatewayState, VoiceSessionTransport, VoiceSessionTransportError};

#[cfg(feature = "voice-driver")]
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(feature = "voice-driver")]
const CALL_UPDATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Waits before each attempt to replace a dead connection. The first one gives Discord time to
/// name a new voice server, which Songbird follows without help.
#[cfg(feature = "voice-driver")]
const RECOVERY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
];
#[cfg(feature = "voice-driver")]
const LEFT_CHANNEL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct SongbirdVoiceSessionTransport {
    #[cfg_attr(not(feature = "voice-driver"), allow(dead_code))]
    context: Context,
    #[cfg_attr(not(feature = "voice-driver"), allow(dead_code))]
    gateway_state: GatewayState,
}

impl SongbirdVoiceSessionTransport {
    pub fn new(context: Context, gateway_state: GatewayState) -> Self {
        Self {
            context,
            gateway_state,
        }
    }
}

#[cfg(feature = "voice-driver")]
#[async_trait]
impl VoiceSessionTransport for SongbirdVoiceSessionTransport {
    async fn join(
        &self,
        guild_id: &str,
        channel_id: &str,
    ) -> Result<(), VoiceSessionTransportError> {
        self.join_channel(guild_id, channel_id, None).await
    }

    async fn join_if_idle(
        &self,
        guild_id: &str,
        channel_id: &str,
        still_authorized: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), VoiceSessionTransportError> {
        self.join_channel(guild_id, channel_id, Some(still_authorized))
            .await
    }

    async fn leave(&self, guild_id: &str) -> Result<(), VoiceSessionTransportError> {
        self.gateway_state.voice_joins().note_leave(guild_id);
        self.gateway_state.call_speakers().clear(guild_id);
        let guild_id = parse_snowflake(guild_id)?;
        let manager = songbird::get(&self.context)
            .await
            .ok_or(VoiceSessionTransportError::Unavailable)?;
        manager
            .remove(GuildId::new(guild_id))
            .await
            .map_err(|_| VoiceSessionTransportError::Failed)
    }
}

#[cfg(feature = "voice-driver")]
impl SongbirdVoiceSessionTransport {
    async fn join_channel(
        &self,
        guild_id: &str,
        channel_id: &str,
        still_authorized: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<(), VoiceSessionTransportError> {
        if still_authorized.is_some_and(|authorized| !authorized()) {
            return Err(VoiceSessionTransportError::PermissionDenied);
        }
        let guild_id = GuildId::new(parse_snowflake(guild_id)?);
        let channel_id = ChannelId::new(parse_snowflake(channel_id)?);
        let manager = songbird::get(&self.context)
            .await
            .ok_or(VoiceSessionTransportError::Unavailable)?;
        let call = manager.get_or_insert(guild_id);
        self.watch_connection(guild_id, &call).await;
        let joined = connect_call(
            &call,
            &self.gateway_state,
            guild_id,
            channel_id,
            still_authorized,
            JOIN_TIMEOUT,
        )
        .await;
        match joined {
            Err(VoiceSessionTransportError::Failed) if still_authorized.is_none() => {
                return Err(join_failure(&self.context.http, guild_id, channel_id).await);
            }
            result => result?,
        }
        // Discord places bots in Stage channels as audience by default. Match Node's best-effort
        // behaviour: first self-promote, then request to speak if a moderator must approve it.
        // A Stage moderation failure never invalidates an otherwise successful voice join.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            promote_stage_speaker(&self.context, channel_id),
        )
        .await;
        Ok(())
    }

    async fn watch_connection(&self, guild_id: GuildId, call: &Arc<CallLock>) {
        let guild_key = guild_id.get().to_string();
        let _ = tokio::time::timeout(CALL_UPDATE_TIMEOUT, async {
            let mut handler = call.lock().await;
            if !self.gateway_state.watched_calls().claim(&guild_key, call) {
                return;
            }
            let watch = ConnectionWatch {
                transport: self.clone(),
                lost: Arc::new(AtomicBool::new(false)),
            };
            for event in [
                CoreEvent::DriverConnect,
                CoreEvent::DriverReconnect,
                CoreEvent::DriverDisconnect,
            ] {
                handler.add_global_event(Event::Core(event), watch.clone());
            }
        })
        .await;
    }

    /// Replaces a call whose voice connection died while Discord still shows Vozen in the channel.
    /// `lost` turns false when Songbird connects again by itself; callers that have already seen
    /// that nothing plays leave it out.
    pub(crate) async fn recover_call(
        self,
        guild_id: GuildId,
        channel_id: u64,
        lost: Option<Arc<AtomicBool>>,
    ) {
        let (guild_key, channel_key) = (guild_id.get().to_string(), channel_id.to_string());
        let joins = self.gateway_state.voice_joins();
        // Another join in progress already replaces the connection.
        let Some(_recovering) = joins.begin_if_idle(&guild_key) else {
            return;
        };
        let Some(manager) = songbird::get(&self.context).await else {
            return;
        };
        let wanted =
            |hung_up| recovery_is_wanted(&self.gateway_state, &guild_key, &channel_key, hung_up);
        let mut hung_up = false;
        for delay in RECOVERY_DELAYS {
            tokio::time::sleep(delay).await;
            if !wanted(hung_up) {
                return;
            }
            if !hung_up {
                if lost
                    .as_ref()
                    .is_some_and(|lost| !lost.load(Ordering::Acquire))
                {
                    return;
                }
                self.gateway_state.call_speakers().clear(&guild_key);
                hung_up = matches!(
                    manager.remove(guild_id).await,
                    Ok(()) | Err(songbird::error::JoinError::NoCall)
                );
                if !hung_up {
                    continue;
                }
                // Until it is back, a restart has to bring this call back too.
                if !joins.leave_requested(&guild_key) {
                    self.gateway_state.note_lost_call(&guild_key);
                }
                if !self.left_channel(&guild_key).await {
                    break;
                }
            }
            let last_attempt = joins.latest_attempt(&guild_key);
            match self
                .join_channel(&guild_key, &channel_key, Some(&|| wanted(true)))
                .await
            {
                Ok(()) => {
                    if !joins.leave_requested(&guild_key) {
                        self.gateway_state
                            .set_bot_voice_channel(&guild_key, Some(channel_key.clone()));
                    }
                    eprintln!("[voice:connection] joined again after losing the connection");
                    return;
                }
                Err(error) => {
                    eprintln!("[voice:connection] could not join again: {error}");
                    if failed_rejoin_has_to_leave(
                        &self.gateway_state,
                        &guild_key,
                        last_attempt,
                        error,
                    ) {
                        let _ = manager.remove(guild_id).await;
                        if !self.left_channel(&guild_key).await {
                            break;
                        }
                    }
                }
            }
        }
        if joins.leave_requested(&guild_key) || joins.other_in_flight(&guild_key) {
            return;
        }
        if let Some(call) = manager.get(guild_id) {
            // A join that finished meanwhile owns this call.
            if hung_up && call.lock().await.current_channel().is_some() {
                return;
            }
            let _ = manager.remove(guild_id).await;
        }
        // Autojoin and `/join` only work once Vozen counts as out of the channel.
        self.gateway_state.set_bot_voice_channel(&guild_key, None);
        self.gateway_state.note_lost_call(&guild_key);
        eprintln!("[voice:connection] left the channel after losing the connection");
    }

    /// Waits until Discord confirms that Vozen is out of the channel. A live transcription ends on
    /// that same event, so it is over and announced before a new call exists.
    async fn left_channel(&self, guild_id: &str) -> bool {
        tokio::time::timeout(LEFT_CHANNEL_TIMEOUT, async {
            while self.gateway_state.bot_voice_channel_id(guild_id).is_some() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .is_ok()
    }
}

#[cfg(feature = "voice-driver")]
type CallLock = tokio::sync::Mutex<songbird::Call>;

/// The call of each guild that already reports to a `ConnectionWatch`. Songbird keeps event
/// handlers for the life of a call, so they are added once to each.
#[cfg(feature = "voice-driver")]
#[derive(Clone, Default)]
pub(crate) struct WatchedCalls {
    calls: Arc<Mutex<BTreeMap<String, Weak<CallLock>>>>,
}

#[cfg(feature = "voice-driver")]
impl WatchedCalls {
    /// Returns whether `call` still needs its handlers, and counts it as watched from now on.
    fn claim(&self, guild_id: &str, call: &Arc<CallLock>) -> bool {
        let call = Arc::downgrade(call);
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if calls.get(guild_id).is_some_and(|known| known.ptr_eq(&call)) {
            return false;
        }
        calls.retain(|_, known| known.strong_count() > 0);
        calls.insert(guild_id.to_owned(), call);
        true
    }
}

/// Notices when a call loses its voice connection for good. Songbird gives up silently: the call
/// keeps its channel and Discord keeps showing Vozen there, but nothing plays any more.
#[cfg(feature = "voice-driver")]
#[derive(Clone)]
struct ConnectionWatch {
    transport: SongbirdVoiceSessionTransport,
    lost: Arc<AtomicBool>,
}

#[cfg(feature = "voice-driver")]
#[async_trait]
impl EventHandler for ConnectionWatch {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        match context {
            EventContext::DriverConnect(_) => self.lost.store(false, Ordering::Release),
            EventContext::DriverReconnect(_) => {
                self.lost.store(false, Ordering::Release);
                eprintln!("[voice:connection] reconnected");
            }
            EventContext::DriverDisconnect(closed) => {
                if !matches!(closed.reason, None | Some(DisconnectReason::Requested)) {
                    eprintln!(
                        "[voice:connection] closed kind={:?} reason={:?}",
                        closed.kind, closed.reason
                    );
                }
                if should_recover_connection(closed.kind, closed.reason) {
                    self.lost.store(true, Ordering::Release);
                    // Songbird waits for this handler, and replacing the call ends it.
                    tokio::spawn(self.transport.clone().recover_call(
                        GuildId::new(closed.guild_id.0.get()),
                        closed.channel_id.0.get(),
                        Some(self.lost.clone()),
                    ));
                }
            }
            _ => {}
        }
        None
    }
}

/// Whether Vozen has to replace a closed voice connection. Not when it was closed on purpose or
/// never opened (the join that wanted it reports that), nor after the codes for which Discord
/// tells clients to stay out.
#[cfg(feature = "voice-driver")]
fn should_recover_connection(kind: DisconnectKind, reason: Option<DisconnectReason>) -> bool {
    use songbird::model::CloseCode;

    kind != DisconnectKind::Connect
        && !matches!(
            reason,
            None | Some(
                DisconnectReason::Requested
                    | DisconnectReason::AttemptDiscarded
                    | DisconnectReason::WsClosed(Some(
                        CloseCode::Disconnected
                            | CloseCode::RateLimited
                            | CloseCode::CallTerminated
                    ))
            )
        )
}

/// Whether a recovery may still touch the guild's call. `/leave` or another join ends it. Once it
/// has hung up, a channel shown for Vozen comes from somebody else's join. An empty channel does
/// not end it: a 24/7 call has to come back, and Vozen leaves any other as soon as it is back in.
#[cfg(any(feature = "voice-driver", test))]
fn recovery_is_wanted(
    gateway_state: &GatewayState,
    guild_id: &str,
    channel_id: &str,
    hung_up: bool,
) -> bool {
    let joins = gateway_state.voice_joins();
    let current = gateway_state.bot_voice_channel_id(guild_id);
    let undisturbed = if hung_up {
        current.is_none()
    } else {
        current.as_deref() == Some(channel_id)
    };
    undisturbed && !joins.leave_requested(guild_id) && !joins.other_in_flight(guild_id)
}

/// Whether a recovery has to hang up again after its own join failed. Discord may have let Vozen in
/// while the voice server stayed out of reach, and that channel would pass for somebody else's join
/// and end the recovery. A request newer than the one after `last_attempt` owns the call instead.
#[cfg(any(feature = "voice-driver", test))]
fn failed_rejoin_has_to_leave(
    gateway_state: &GatewayState,
    guild_id: &str,
    last_attempt: u64,
    error: VoiceSessionTransportError,
) -> bool {
    let joins = gateway_state.voice_joins();
    error == VoiceSessionTransportError::Failed
        && joins.is_latest(guild_id, last_attempt + 1)
        && !joins.leave_requested(guild_id)
        && !joins.other_in_flight(guild_id)
}

/// Runs one join attempt on the guild's call. Songbird keeps the connection of an unanswered
/// request, and the next autojoin would take it for a live call, so a failed attempt is undone.
#[cfg(feature = "voice-driver")]
async fn connect_call(
    call: &Arc<tokio::sync::Mutex<songbird::Call>>,
    gateway_state: &GatewayState,
    guild_id: GuildId,
    channel_id: ChannelId,
    still_authorized: Option<&(dyn Fn() -> bool + Sync)>,
    join_timeout: Duration,
) -> Result<(), VoiceSessionTransportError> {
    let guild_key = guild_id.get().to_string();
    let joins = gateway_state.voice_joins();
    let mut requested = None;
    // Release the call lock before waiting for Discord's handshake events.
    let joined = tokio::time::timeout(join_timeout, async {
        let join = {
            let mut handler = call.lock().await;
            if let Some(still_authorized) = still_authorized {
                if !still_authorized() {
                    return Err(VoiceSessionTransportError::PermissionDenied);
                }
                if handler.current_channel().is_some() {
                    if joins.other_in_flight(&guild_key) {
                        return Err(VoiceSessionTransportError::PermissionDenied);
                    }
                    // Discord shows Vozen in no channel and nobody else is joining: this is what
                    // an earlier call left behind, and joining over it could reuse a dead session.
                    let _ = handler.leave().await;
                }
            }
            let previous = handler.current_connection().cloned();
            if live_receive_enabled() {
                let speakers = gateway_state.call_speakers();
                speakers.track(&guild_key, call, &mut handler);
                let previous_channel = previous.as_ref().map(|info| info.channel_id.0.get());
                if previous_channel != Some(channel_id.get()) {
                    speakers.clear(&guild_key);
                }
            }
            requested = Some((joins.next_attempt(&guild_key), previous));
            handler
                .join(channel_id)
                .await
                .map_err(|_| VoiceSessionTransportError::Failed)?
        };
        join.await.map_err(|_| VoiceSessionTransportError::Failed)
    })
    .await
    .unwrap_or(Err(VoiceSessionTransportError::Failed));
    match (joined, requested) {
        (Err(VoiceSessionTransportError::Failed), Some((attempt, previous))) => {
            settle_failed_join(
                call,
                gateway_state,
                &guild_key,
                channel_id.get(),
                attempt,
                previous,
            )
            .await;
        }
        (Ok(()), Some((_, previous)))
            if should_deafen_after_join(
                previous.as_ref().map(|info| info.channel_id.0.get()),
                channel_id.get(),
            ) =>
        {
            deafen_call(call).await;
        }
        _ => {}
    }
    joined
}

/// Vozen only listens while a transcription runs, so it is deafened in every call it enters.
/// Joining the channel it is already in changes nothing: a transcription may be running there.
#[cfg(any(feature = "voice-driver", test))]
fn should_deafen_after_join(previous_channel: Option<u64>, target: u64) -> bool {
    previous_channel != Some(target)
}

#[cfg(feature = "voice-driver")]
async fn deafen_call(call: &tokio::sync::Mutex<songbird::Call>) {
    let deafened = tokio::time::timeout(CALL_UPDATE_TIMEOUT, async {
        let mut handler = call.lock().await;
        // Songbird reports the deafen state together with the channel, so without a finished
        // connection this would tell Discord to hang up.
        handler.current_connection().is_none() || handler.deafen(true).await.is_ok()
    })
    .await
    .unwrap_or(false);
    if !deafened {
        eprintln!("[voice:join] could not deafen after joining");
    }
}

/// Undoes a join Discord never answered, unless a newer join has already replaced it. A join that
/// Discord did answer stays: only the voice server is late, and Songbird keeps trying to reach it.
#[cfg(feature = "voice-driver")]
async fn settle_failed_join(
    call: &tokio::sync::Mutex<songbird::Call>,
    gateway_state: &GatewayState,
    guild_key: &str,
    target: u64,
    attempt: u64,
    previous: Option<songbird::ConnectionInfo>,
) {
    let _ = tokio::time::timeout(CALL_UPDATE_TIMEOUT, async {
        let mut handler = call.lock().await;
        let connected_to = handler
            .current_connection()
            .map(|info| info.channel_id.0.get());
        let previous_channel = previous.as_ref().map(|info| info.channel_id.0.get());
        // A newer join of the same channel finds Vozen already there and leaves this to the first.
        if connected_to == Some(target) && should_deafen_after_join(previous_channel, target) {
            if handler.deafen(true).await.is_err() {
                eprintln!("[voice:join] could not deafen after joining");
            }
            return;
        }
        if handler.current_channel().is_none()
            || handler.current_connection().is_some()
            || !gateway_state.voice_joins().is_latest(guild_key, attempt)
        {
            return;
        }
        match previous {
            // Discord ignored a move and Vozen is still in its previous call. Leaving would hang
            // up on it, so give Songbird that call's details back.
            Some(info)
                if gateway_state.bot_voice_channel_id(guild_key)
                    == Some(info.channel_id.to_string()) =>
            {
                handler.update_state(info.session_id, Some(info.channel_id));
                handler.update_server(info.endpoint, info.token);
            }
            _ => {
                let _ = handler.leave().await;
            }
        }
    })
    .await;
}

#[cfg(feature = "voice-driver")]
async fn join_failure(
    http: &Http,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> VoiceSessionTransportError {
    let denied = tokio::time::timeout(Duration::from_secs(3), async {
        let channel = match http.get_channel(channel_id).await {
            Ok(Channel::Guild(channel)) if channel.guild_id == guild_id => channel,
            Err(serenity::Error::Http(HttpError::UnsuccessfulRequest(response)))
                if response.status_code.as_u16() == 403
                    && matches!(response.error.code, 50001 | 50013) =>
            {
                return true;
            }
            _ => return false,
        };
        if !matches!(channel.kind, ChannelType::Voice | ChannelType::Stage) {
            return false;
        }
        let member = async {
            let bot = http.get_current_user().await?;
            guild_id.member(http, bot.id).await
        };
        let (guild, member) = tokio::join!(guild_id.to_partial_guild(http), member);
        match (guild, member) {
            (Ok(guild), Ok(member)) => !guild
                .user_permissions_in(&channel, &member)
                .contains(Permissions::VIEW_CHANNEL | Permissions::CONNECT),
            _ => false,
        }
    })
    .await
    .unwrap_or(false);
    if denied {
        VoiceSessionTransportError::PermissionDenied
    } else {
        VoiceSessionTransportError::Failed
    }
}

/// Songbird fixes the decode mode of a call when it connects and ignores a later change, so
/// decoding has to be on from the start for a transcription to hear anything. Without live
/// transcription nothing is ever decoded.
#[cfg(feature = "voice-driver")]
pub(crate) fn voice_driver_config(live_receive: bool) -> songbird::Config {
    let config = songbird::Config::default();
    if live_receive {
        config.decode_mode(songbird::driver::DecodeMode::Decode(
            songbird::driver::DecodeConfig::default(),
        ))
    } else {
        config
    }
}

#[cfg(feature = "voice-driver")]
pub(crate) fn live_receive_enabled() -> bool {
    std::env::var("RUST_TRANSCRIBE_LIVE_ENABLED")
        .ok()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

#[cfg(feature = "voice-driver")]
async fn promote_stage_speaker(context: &Context, channel_id: ChannelId) {
    let Ok(Channel::Guild(channel)) = channel_id.to_channel(&context.http).await else {
        return;
    };
    if channel.kind != ChannelType::Stage {
        return;
    }
    if channel
        .edit_own_voice_state(&context.http, EditVoiceState::new().suppress(false))
        .await
        .is_err()
    {
        let _ = channel
            .edit_own_voice_state(&context.http, EditVoiceState::new().request_to_speak(true))
            .await;
    }
}

#[cfg(not(feature = "voice-driver"))]
#[async_trait]
impl VoiceSessionTransport for SongbirdVoiceSessionTransport {
    async fn join(
        &self,
        _guild_id: &str,
        _channel_id: &str,
    ) -> Result<(), VoiceSessionTransportError> {
        Err(VoiceSessionTransportError::Unavailable)
    }

    async fn leave(&self, _guild_id: &str) -> Result<(), VoiceSessionTransportError> {
        Err(VoiceSessionTransportError::Unavailable)
    }
}

#[cfg(any(feature = "voice-driver", test))]
fn parse_snowflake(value: &str) -> Result<u64, VoiceSessionTransportError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or(VoiceSessionTransportError::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_discord_ids_fail_before_touching_songbird() {
        assert!(parse_snowflake("123").is_ok());
        assert!(parse_snowflake("0").is_err());
        assert!(parse_snowflake("guild").is_err());
    }

    #[test]
    fn a_join_deafens_unless_vozen_was_already_in_that_channel() {
        assert!(should_deafen_after_join(None, 5));
        assert!(!should_deafen_after_join(Some(5), 5));
        assert!(should_deafen_after_join(Some(4), 5));
    }

    #[cfg(feature = "voice-driver")]
    #[test]
    fn final_close_triggers_rejoin_but_requested_disconnect_does_not() {
        use songbird::model::CloseCode;

        let closed = |code| Some(DisconnectReason::WsClosed(code));
        for (kind, reason) in [
            (
                DisconnectKind::Runtime,
                closed(Some(CloseCode::SessionInvalid)),
            ),
            (DisconnectKind::Runtime, closed(None)),
            (DisconnectKind::Reconnect, Some(DisconnectReason::Io)),
            (DisconnectKind::Reconnect, Some(DisconnectReason::TimedOut)),
        ] {
            assert!(
                should_recover_connection(kind, reason),
                "{kind:?} {reason:?}"
            );
        }
        for (kind, reason) in [
            (DisconnectKind::Runtime, None),
            (DisconnectKind::Runtime, Some(DisconnectReason::Requested)),
            (
                DisconnectKind::Reconnect,
                Some(DisconnectReason::AttemptDiscarded),
            ),
            (DisconnectKind::Connect, Some(DisconnectReason::TimedOut)),
            (
                DisconnectKind::Runtime,
                closed(Some(CloseCode::Disconnected)),
            ),
            (
                DisconnectKind::Runtime,
                closed(Some(CloseCode::RateLimited)),
            ),
            (
                DisconnectKind::Runtime,
                closed(Some(CloseCode::CallTerminated)),
            ),
        ] {
            assert!(
                !should_recover_connection(kind, reason),
                "{kind:?} {reason:?}"
            );
        }
    }

    #[test]
    fn recovery_gives_way_to_leave_and_to_another_join() {
        let state = GatewayState::default();
        state.remember_bot_user("9".into());
        state.set_bot_voice_channel("1", Some("5".into()));
        let wanted = |hung_up| recovery_is_wanted(&state, "1", "5", hung_up);
        let recovering = state.voice_joins().begin_if_idle("1").expect("idle guild");
        assert!(wanted(false));
        assert!(!wanted(true));
        // Discord confirmed the hang-up, and then somebody used `/join`.
        state.set_bot_voice_channel("1", None);
        assert!(wanted(true));
        let manual = state.voice_joins().begin("1");
        assert!(!wanted(true));
        state.set_bot_voice_channel("1", Some("5".into()));
        drop(manual);
        assert!(!wanted(true));

        state.set_bot_voice_channel("1", None);
        assert!(wanted(true));
        state.voice_joins().note_leave("1");
        assert!(!wanted(true));

        // The next recovery starts clean.
        drop(recovering);
        let _recovering = state.voice_joins().begin_if_idle("1").expect("idle guild");
        assert!(wanted(true));
    }

    #[test]
    fn a_failed_rejoin_only_hangs_up_on_itself() {
        use VoiceSessionTransportError::{Failed, PermissionDenied};

        let state = GatewayState::default();
        let joins = state.voice_joins();
        let has_to_leave =
            |last_attempt, error| failed_rejoin_has_to_leave(&state, "1", last_attempt, error);
        let _recovering = joins.begin_if_idle("1").expect("idle guild");
        let last_attempt = joins.latest_attempt("1");
        // It failed before it could ask Discord for anything.
        assert!(!has_to_leave(last_attempt, Failed));

        joins.next_attempt("1");
        assert!(has_to_leave(last_attempt, Failed));
        assert!(!has_to_leave(last_attempt, PermissionDenied));

        // Somebody used `/join` meanwhile, and that join is over before this one gives up.
        let manual = joins.begin("1");
        assert!(!has_to_leave(last_attempt, Failed));
        joins.next_attempt("1");
        drop(manual);
        assert!(!has_to_leave(last_attempt, Failed));

        let last_attempt = joins.latest_attempt("1");
        joins.next_attempt("1");
        assert!(has_to_leave(last_attempt, Failed));
        joins.note_leave("1");
        assert!(!has_to_leave(last_attempt, Failed));
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn a_rejoin_without_a_voice_server_leaves_so_that_the_next_attempt_can_run() {
        let (call, _shard) = unanswered_call();
        let state = GatewayState::default();
        state.remember_bot_user("9".into());
        let _recovering = state.voice_joins().begin_if_idle("1").expect("idle guild");
        let wanted = || recovery_is_wanted(&state, "1", "5", true);
        assert!(wanted());

        let last_attempt = state.voice_joins().latest_attempt("1");
        let error = autojoin_without_a_voice_server(&call, &state, 5)
            .await
            .expect_err("the voice server never answers");
        state.set_bot_voice_channel("1", Some("5".into()));
        assert!(!wanted());
        assert!(failed_rejoin_has_to_leave(&state, "1", last_attempt, error));

        // Discord confirms the hang-up.
        state.set_bot_voice_channel("1", None);
        assert!(wanted());
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn each_call_is_watched_only_once() {
        let watched = WatchedCalls::default();
        let (call, _shard) = unanswered_call();
        assert!(watched.claim("1", &call));
        assert!(!watched.claim("1", &call));
        let (replacement, _shard) = unanswered_call();
        assert!(watched.claim("1", &replacement));
        assert!(!watched.claim("1", &replacement));
    }

    #[cfg(feature = "voice-driver")]
    #[test]
    fn calls_decode_audio_from_the_start_only_with_live_transcription() {
        use songbird::driver::{DecodeConfig, DecodeMode};

        assert_eq!(
            voice_driver_config(true).decode_mode,
            DecodeMode::Decode(DecodeConfig::default())
        );
        assert_eq!(voice_driver_config(false).decode_mode, DecodeMode::Decrypt);
    }

    /// A shard on which Discord never answers a voice request.
    #[cfg(feature = "voice-driver")]
    #[derive(Default)]
    struct SilentShard {
        channels: std::sync::Mutex<Vec<Option<u64>>>,
    }

    #[cfg(feature = "voice-driver")]
    #[async_trait]
    impl songbird::shards::VoiceUpdate for SilentShard {
        async fn update_voice_state(
            &self,
            _guild_id: songbird::id::GuildId,
            channel_id: Option<songbird::id::ChannelId>,
            _self_deaf: bool,
            _self_mute: bool,
        ) -> songbird::error::JoinResult<()> {
            self.channels
                .lock()
                .unwrap()
                .push(channel_id.map(|channel| channel.0.get()));
            Ok(())
        }
    }

    #[cfg(feature = "voice-driver")]
    type SharedCall = Arc<tokio::sync::Mutex<songbird::Call>>;

    #[cfg(feature = "voice-driver")]
    fn unanswered_call() -> (SharedCall, Arc<SilentShard>) {
        let shard = Arc::new(SilentShard::default());
        let call = songbird::Call::new(
            GuildId::new(1),
            songbird::shards::Shard::Generic(shard.clone()),
            serenity::model::id::UserId::new(9),
        );
        (Arc::new(tokio::sync::Mutex::new(call)), shard)
    }

    /// Gives the call a finished gateway handshake without starting the audio driver.
    #[cfg(feature = "voice-driver")]
    async fn finish_handshake(call: &SharedCall, channel: u64) {
        let mut handler = call.lock().await;
        let _pending = handler
            .join_gateway(ChannelId::new(channel))
            .await
            .expect("voice request");
        answer_join(&mut handler, channel);
    }

    /// Discord lets Vozen into the channel and names a voice server that nobody can reach.
    #[cfg(feature = "voice-driver")]
    fn answer_join(handler: &mut songbird::Call, channel: u64) {
        handler.update_state("session".to_owned(), Some(ChannelId::new(channel)));
        handler.update_server("127.0.0.1:1".to_owned(), "synthetic".to_owned());
        assert!(handler.current_connection().is_some());
    }

    #[cfg(feature = "voice-driver")]
    async fn current_channel(call: &SharedCall) -> Option<u64> {
        call.lock()
            .await
            .current_channel()
            .map(|channel| channel.0.get())
    }

    #[cfg(feature = "voice-driver")]
    async fn autojoin(
        call: &SharedCall,
        state: &GatewayState,
        channel: u64,
        join_timeout: Duration,
    ) -> Result<(), VoiceSessionTransportError> {
        connect_call(
            call,
            state,
            GuildId::new(1),
            ChannelId::new(channel),
            Some(&|| true),
            join_timeout,
        )
        .await
    }

    /// Discord answers this join, but the audio driver is still trying when the wait is over.
    #[cfg(feature = "voice-driver")]
    async fn autojoin_without_a_voice_server(
        call: &SharedCall,
        state: &GatewayState,
        channel: u64,
    ) -> Result<(), VoiceSessionTransportError> {
        let joining = tokio::spawn({
            let (call, state) = (call.clone(), state.clone());
            async move { autojoin(&call, &state, channel, Duration::from_millis(500)).await }
        });
        while current_channel(call).await != Some(channel) {
            tokio::task::yield_now().await;
        }
        answer_join(&mut *call.lock().await, channel);
        joining.await.expect("join task")
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn a_join_that_outlasts_the_wait_is_deafened_and_kept() {
        let (call, shard) = unanswered_call();
        let state = GatewayState::default();
        let _joining = state.voice_joins().begin_if_idle("1").expect("idle guild");
        assert_eq!(
            autojoin_without_a_voice_server(&call, &state, 5).await,
            Err(VoiceSessionTransportError::Failed)
        );
        assert!(call.lock().await.is_deaf());
        assert_eq!(current_channel(&call).await, Some(5));
        assert_eq!(*shard.channels.lock().unwrap(), [Some(5), Some(5)]);
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn a_failed_join_of_the_same_channel_never_deafens_a_running_transcription() {
        let (call, shard) = unanswered_call();
        let state = GatewayState::default();
        finish_handshake(&call, 5).await;

        let _joining = state.voice_joins().begin("1");
        assert_eq!(
            connect_call(
                &call,
                &state,
                GuildId::new(1),
                ChannelId::new(5),
                None,
                Duration::from_millis(20),
            )
            .await,
            Err(VoiceSessionTransportError::Failed)
        );
        assert!(!call.lock().await.is_deaf());
        assert_eq!(*shard.channels.lock().unwrap(), [Some(5)]);
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn unanswered_autojoin_does_not_block_the_next_attempt() {
        let (call, shard) = unanswered_call();
        let state = GatewayState::default();
        for _ in 0..2 {
            let _joining = state.voice_joins().begin_if_idle("1").expect("idle guild");
            assert_eq!(
                autojoin(&call, &state, 5, Duration::from_millis(20)).await,
                Err(VoiceSessionTransportError::Failed)
            );
            assert_eq!(current_channel(&call).await, None);
        }
        assert_eq!(
            *shard.channels.lock().unwrap(),
            [Some(5), None, Some(5), None]
        );
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn stale_songbird_channel_is_cleared_when_the_gateway_says_idle() {
        let (call, shard) = unanswered_call();
        let state = GatewayState::default();
        finish_handshake(&call, 5).await;

        let _joining = state.voice_joins().begin_if_idle("1").expect("idle guild");
        let manual = state.voice_joins().begin("1");
        assert_eq!(
            autojoin(&call, &state, 5, Duration::from_millis(20)).await,
            Err(VoiceSessionTransportError::PermissionDenied)
        );
        assert_eq!(current_channel(&call).await, Some(5));

        drop(manual);
        assert_eq!(
            autojoin(&call, &state, 5, Duration::from_millis(20)).await,
            Err(VoiceSessionTransportError::Failed)
        );
        assert_eq!(
            *shard.channels.lock().unwrap(),
            [Some(5), None, Some(5), None]
        );
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn superseded_autojoin_does_not_remove_a_newer_manual_join() {
        let (call, _shard) = unanswered_call();
        let state = GatewayState::default();
        let _autojoining = state.voice_joins().begin_if_idle("1").expect("idle guild");
        let automatic = tokio::spawn({
            let (call, state) = (call.clone(), state.clone());
            async move { autojoin(&call, &state, 5, Duration::from_secs(10)).await }
        });
        while current_channel(&call).await != Some(5) {
            tokio::task::yield_now().await;
        }

        let _joining = state.voice_joins().begin("1");
        let manual = tokio::spawn({
            let (call, state) = (call.clone(), state.clone());
            async move {
                connect_call(
                    &call,
                    &state,
                    GuildId::new(1),
                    ChannelId::new(6),
                    None,
                    Duration::from_secs(10),
                )
                .await
            }
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), automatic)
                .await
                .expect("the replaced join ends at once")
                .unwrap(),
            Err(VoiceSessionTransportError::Failed)
        );
        assert_eq!(current_channel(&call).await, Some(6));
        manual.abort();
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn a_failed_move_keeps_the_call_vozen_is_still_in() {
        let (call, shard) = unanswered_call();
        let state = GatewayState::default();
        state.remember_bot_user("9".into());
        state.set_bot_voice_channel("1", Some("5".into()));
        finish_handshake(&call, 5).await;

        let _joining = state.voice_joins().begin("1");
        assert_eq!(
            connect_call(
                &call,
                &state,
                GuildId::new(1),
                ChannelId::new(6),
                None,
                Duration::from_millis(20),
            )
            .await,
            Err(VoiceSessionTransportError::Failed)
        );
        assert_eq!(current_channel(&call).await, Some(5));
        assert!(call.lock().await.current_connection().is_some());
        assert_eq!(*shard.channels.lock().unwrap(), [Some(5), Some(6)]);
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn deafening_a_joined_call_never_asks_discord_to_hang_up() {
        let (call, shard) = unanswered_call();
        deafen_call(&call).await;
        assert!(shard.channels.lock().unwrap().is_empty());

        finish_handshake(&call, 5).await;
        assert!(!call.lock().await.is_deaf());
        deafen_call(&call).await;
        assert!(call.lock().await.is_deaf());
        assert_eq!(*shard.channels.lock().unwrap(), [Some(5), Some(5)]);
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn failed_join_reports_permission_denial_only_for_discord_channel_access_errors() {
        use serenity::http::HttpBuilder;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        for (status, code, expected) in [
            (
                "403 Forbidden",
                50001,
                VoiceSessionTransportError::PermissionDenied,
            ),
            (
                "403 Forbidden",
                50013,
                VoiceSessionTransportError::PermissionDenied,
            ),
            ("403 Forbidden", 40333, VoiceSessionTransportError::Failed),
            ("404 Not Found", 10003, VoiceSessionTransportError::Failed),
            (
                "503 Service Unavailable",
                0,
                VoiceSessionTransportError::Failed,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http = HttpBuilder::new("synthetic-test-token")
                .proxy(format!("http://{}", listener.local_addr().unwrap()))
                .ratelimiter_disabled(true)
                .build();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("GET /api/v10/channels/456 "));
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = format!(r#"{{"code":{code},"message":"QA fixture"}}"#);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            });
            let actual = join_failure(&http, GuildId::new(123), ChannelId::new(456)).await;
            tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(actual, expected, "{status} / {code}");
        }
    }
}
