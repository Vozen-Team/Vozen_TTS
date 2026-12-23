//! Consent-gated Songbird receive adapter for live transcription.
//!
//! The router is deliberately independent from Songbird's event loop. It owns only the
//! short-lived PCM buffers needed to segment one speaker at a time; a caller decides what to do
//! with the resulting utterance (for example, convert it to WAV and send it to Whisper). Audio
//! is never retained for a user who has not consented, and revoking consent drops any pending
//! buffer on the next received frame.
//!
//! Who is speaking comes from Discord's SSRC-to-user mapping, never from the audio itself. Never
//! add speaker identification, diarization or voiceprints here: that is biometric processing
//! (GDPR art. 9, Illinois BIPA) and is excluded by policy. See docs/PRIVACY-OPERATIONS.md.

use std::{collections::BTreeMap, sync::Arc};

use crate::{Utterance, UtteranceCollector};

/// An utterance emitted by a consented speaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedUtterance {
    pub user_id: u64,
    pub utterance: Utterance,
}

/// Small, deterministic receive state machine. It maps Songbird SSRCs to Discord users and
/// segments decoded 48 kHz stereo PCM into bounded turns.
pub struct VoiceReceiver {
    frame_samples: usize,
    consented: Arc<dyn Fn(u64) -> bool + Send + Sync>,
    ssrc_users: BTreeMap<u32, u64>,
    collectors: BTreeMap<u64, UtteranceCollector>,
}

impl VoiceReceiver {
    /// `frame_samples` is normally 1,920 (20 ms at 48 kHz stereo).
    pub fn new(frame_samples: usize, consented: Arc<dyn Fn(u64) -> bool + Send + Sync>) -> Self {
        Self {
            frame_samples: frame_samples.max(1),
            consented,
            ssrc_users: BTreeMap::new(),
            collectors: BTreeMap::new(),
        }
    }

    /// Associates an RTP SSRC with a Discord user. Discord may send this update more than once
    /// when a client changes speaking capabilities, so replacing the mapping is intentional.
    pub fn map_ssrc(&mut self, ssrc: u32, user_id: u64) {
        self.ssrc_users.insert(ssrc, user_id);
    }

    /// Adds speakers Discord announced before this receiver existed. A mapping the receiver has
    /// already heard about itself is newer and stays.
    pub fn seed_ssrc_users(&mut self, users: &BTreeMap<u32, u64>) {
        for (ssrc, user_id) in users {
            self.ssrc_users.entry(*ssrc).or_insert(*user_id);
        }
    }

    /// Handles one decoded frame. The frame is dropped immediately when the speaker is unknown
    /// or no longer consented.
    pub fn push_pcm(&mut self, ssrc: u32, pcm: Vec<i16>) -> Option<ReceivedUtterance> {
        let user_id = self.ssrc_users.get(&ssrc).copied()?;
        if !(self.consented)(user_id) {
            self.collectors.remove(&user_id);
            return None;
        }
        let collector = self.collectors.entry(user_id).or_default();
        collector
            .push(pcm)
            .map(|utterance| ReceivedUtterance { user_id, utterance })
    }

    /// Handles a missing/silent 20 ms tick so an utterance can close after the configured gap.
    pub fn push_silence(&mut self, ssrc: u32) -> Option<ReceivedUtterance> {
        self.push_pcm(ssrc, vec![0; self.frame_samples])
    }

    /// Flushes one speaker, for example when Songbird reports a disconnect or when a session is
    /// stopped. Pending short noise is discarded by `UtteranceCollector`.
    pub fn disconnect_user(&mut self, user_id: u64) -> Option<ReceivedUtterance> {
        self.ssrc_users.retain(|_, mapped| *mapped != user_id);
        let mut collector = self.collectors.remove(&user_id)?;
        if !(self.consented)(user_id) {
            return None;
        }
        collector
            .flush()
            .map(|utterance| ReceivedUtterance { user_id, utterance })
    }

    /// Flushes all pending speakers and clears SSRC mappings. Used on an explicit stop or call
    /// teardown; it makes the no-audio-after-stop boundary deterministic.
    pub fn stop(&mut self) -> Vec<ReceivedUtterance> {
        let mut output = Vec::new();
        for (user_id, mut collector) in std::mem::take(&mut self.collectors) {
            if !(self.consented)(user_id) {
                continue;
            }
            if let Some(utterance) = collector.flush() {
                output.push(ReceivedUtterance { user_id, utterance });
            }
        }
        self.ssrc_users.clear();
        output
    }

    #[must_use]
    pub fn mapped_user(&self, ssrc: u32) -> Option<u64> {
        self.ssrc_users.get(&ssrc).copied()
    }

    #[must_use]
    pub fn pending_speakers(&self) -> usize {
        self.collectors.len()
    }
}

#[cfg(feature = "voice-driver")]
mod songbird_adapter {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Mutex, MutexGuard, PoisonError, Weak,
            atomic::{AtomicU64, Ordering},
        },
    };

    use async_trait::async_trait;
    use songbird::events::{CoreEvent, Event, EventContext, EventHandler};
    use tokio::sync::mpsc::{Sender, error::TrySendError};

    use super::{ReceivedUtterance, VoiceReceiver};

    type SpeakerMap = Arc<Mutex<BTreeMap<u32, u64>>>;

    /// Who owns each audio stream of the calls Vozen is in, recorded from the moment it joins.
    /// Discord announces the owner when a person first speaks, which can be long before a
    /// transcription starts. It holds stream numbers and user IDs only, in memory, never audio.
    #[derive(Clone, Default)]
    pub struct CallSpeakers {
        calls: Arc<Mutex<BTreeMap<String, TrackedCall>>>,
    }

    struct TrackedCall {
        /// Songbird keeps event handlers for the life of a call, so they are added once to each.
        call: Weak<tokio::sync::Mutex<songbird::Call>>,
        speakers: SpeakerMap,
    }

    impl CallSpeakers {
        fn lock(&self) -> MutexGuard<'_, BTreeMap<String, TrackedCall>> {
            self.calls.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Starts recording the speakers of `call`, whose locked contents are `handler`. Must run
        /// before the call connects: the first announcements arrive right after that.
        pub(crate) fn track(
            &self,
            guild_id: &str,
            call: &Arc<tokio::sync::Mutex<songbird::Call>>,
            handler: &mut songbird::Call,
        ) {
            let call = Arc::downgrade(call);
            let mut calls = self.lock();
            if calls
                .get(guild_id)
                .is_some_and(|tracked| tracked.call.ptr_eq(&call))
            {
                return;
            }
            calls.retain(|_, tracked| tracked.call.strong_count() > 0);
            let speakers = SpeakerMap::default();
            let recorder = SpeakerRecorder(speakers.clone());
            handler.add_global_event(
                Event::Core(CoreEvent::SpeakingStateUpdate),
                recorder.clone(),
            );
            handler.add_global_event(Event::Core(CoreEvent::ClientDisconnect), recorder.clone());
            handler.add_global_event(Event::Core(CoreEvent::DriverDisconnect), recorder);
            calls.insert(guild_id.to_owned(), TrackedCall { call, speakers });
        }

        /// Forgets the speakers of a call that is about to end or change channel. Never call it
        /// once the next connection is up: its announcements would be lost.
        pub(crate) fn clear(&self, guild_id: &str) {
            if let Some(tracked) = self.lock().get(guild_id) {
                lock_speakers(&tracked.speakers).clear();
            }
        }

        pub(crate) fn snapshot(&self, guild_id: &str) -> BTreeMap<u32, u64> {
            self.lock()
                .get(guild_id)
                .map(|tracked| lock_speakers(&tracked.speakers).clone())
                .unwrap_or_default()
        }
    }

    fn lock_speakers(speakers: &SpeakerMap) -> MutexGuard<'_, BTreeMap<u32, u64>> {
        speakers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[derive(Clone)]
    struct SpeakerRecorder(SpeakerMap);

    #[async_trait]
    impl EventHandler for SpeakerRecorder {
        async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
            let mut speakers = lock_speakers(&self.0);
            match context {
                EventContext::SpeakingStateUpdate(update) => {
                    if let Some(user) = update.user_id {
                        speakers.insert(update.ssrc, user.0);
                    }
                }
                EventContext::ClientDisconnect(disconnect) => {
                    speakers.retain(|_, user_id| *user_id != disconnect.user_id.0);
                }
                EventContext::DriverDisconnect(_) => speakers.clear(),
                _ => {}
            }
            None
        }
    }

    /// Event handler installed on a Songbird call when the live STT canary is enabled.
    #[derive(Clone)]
    pub struct SongbirdVoiceReceiver {
        state: Arc<Mutex<Option<ActiveReceiver>>>,
        frame_samples: usize,
        dropped_turns: Arc<AtomicU64>,
    }

    struct ActiveReceiver {
        receiver: VoiceReceiver,
        output: Sender<ReceivedUtterance>,
    }

    impl SongbirdVoiceReceiver {
        pub fn new(
            receiver: VoiceReceiver,
            output: Sender<ReceivedUtterance>,
            frame_samples: usize,
        ) -> Self {
            Self {
                state: Arc::new(Mutex::new(Some(ActiveReceiver { receiver, output }))),
                frame_samples: frame_samples.max(1),
                dropped_turns: Arc::default(),
            }
        }

        /// Counts the turns lost because the consumer was still busy with earlier ones.
        #[must_use]
        pub fn dropped_turns(&self) -> Arc<AtomicU64> {
            self.dropped_turns.clone()
        }

        /// Registers only the receive events needed by the router. The handler itself performs no
        /// network, filesystem, Whisper, or SQLite work on Songbird's audio thread.
        pub fn install_on_call(&self, call: &mut songbird::Call) {
            let handler = self.clone();
            call.add_global_event(Event::Core(CoreEvent::SpeakingStateUpdate), handler.clone());
            call.add_global_event(Event::Core(CoreEvent::VoiceTick), handler.clone());
            call.add_global_event(Event::Core(CoreEvent::ClientDisconnect), handler);
        }

        /// Hands over the speakers known before the session. Take the snapshot after
        /// `install_on_call`, so an announcement reaches the receiver one way or the other.
        pub fn seed_ssrc_users(&self, users: &BTreeMap<u32, u64>) {
            if let Ok(mut state) = self.state.lock()
                && let Some(active) = state.as_mut()
            {
                active.receiver.seed_ssrc_users(users);
            }
        }

        /// Seals every installed clone and closes the consumer after flushing pre-stop audio.
        pub fn stop(&self) {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(poisoned) => {
                    // Discard uncertain audio and close the sender even after a callback panic.
                    drop(poisoned.into_inner().take());
                    return;
                }
            };
            if let Some(mut active) = state.take() {
                self.emit(&active.output, active.receiver.stop());
            }
        }

        fn emit(
            &self,
            output: &Sender<ReceivedUtterance>,
            utterances: impl IntoIterator<Item = ReceivedUtterance>,
        ) {
            for utterance in utterances {
                // Never block Songbird's audio thread; overload drops this turn immediately.
                if matches!(output.try_send(utterance), Err(TrySendError::Full(_))) {
                    self.dropped_turns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    #[async_trait]
    impl EventHandler for SongbirdVoiceReceiver {
        async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(poisoned) => {
                    drop(poisoned.into_inner().take());
                    return Some(Event::Cancel);
                }
            };
            let Some(active) = state.as_mut() else {
                return Some(Event::Cancel);
            };
            let state = &mut active.receiver;
            let output = match context {
                EventContext::SpeakingStateUpdate(update) => update
                    .user_id
                    .map(|user| {
                        state.map_ssrc(update.ssrc, user.0);
                        Vec::new()
                    })
                    .unwrap_or_default(),
                EventContext::VoiceTick(tick) => {
                    let mut output = Vec::new();
                    for (ssrc, data) in &tick.speaking {
                        let pcm = data
                            .decoded_voice
                            .clone()
                            .unwrap_or_else(|| vec![0; self.frame_samples]);
                        if let Some(utterance) = state.push_pcm(*ssrc, pcm) {
                            output.push(utterance);
                        }
                    }
                    for ssrc in &tick.silent {
                        if let Some(utterance) = state.push_silence(*ssrc) {
                            output.push(utterance);
                        }
                    }
                    output
                }
                EventContext::ClientDisconnect(disconnect) => state
                    .disconnect_user(disconnect.user_id.0)
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            };
            self.emit(&active.output, output);
            None
        }
    }

    pub use SongbirdVoiceReceiver as PublicSongbirdVoiceReceiver;

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::sync::mpsc;

        fn receiver() -> VoiceReceiver {
            let mut receiver = VoiceReceiver::new(1_920, Arc::new(|_| true));
            receiver.map_ssrc(9, 7);
            for _ in 0..15 {
                assert!(receiver.push_pcm(9, vec![500; 1_920]).is_none());
            }
            receiver
        }

        fn speaking(ssrc: u32, user_id: &str) -> EventContext<'static> {
            EventContext::SpeakingStateUpdate(
                serde_json::from_value(
                    serde_json::json!({"speaking": 1, "ssrc": ssrc, "user_id": user_id, "delay": 0}),
                )
                .unwrap(),
            )
        }

        async fn track_new_call(
            speakers: &CallSpeakers,
        ) -> (Arc<tokio::sync::Mutex<songbird::Call>>, SpeakerRecorder) {
            let call = Arc::new(tokio::sync::Mutex::new(songbird::Call::standalone(
                serenity::model::id::GuildId::new(1),
                serenity::model::id::UserId::new(2),
            )));
            speakers.track("1", &call, &mut *call.lock().await);
            let recorder = SpeakerRecorder(speakers.lock()["1"].speakers.clone());
            (call, recorder)
        }

        #[tokio::test]
        async fn a_second_session_keeps_the_speaker_map() {
            let speakers = CallSpeakers::default();
            let (_call, recorder) = track_new_call(&speakers).await;
            assert!(recorder.act(&speaking(9, "7")).await.is_none());

            for _ in 0..2 {
                let (tx, mut rx) = mpsc::channel(4);
                let session = SongbirdVoiceReceiver::new(
                    VoiceReceiver::new(1_920, Arc::new(|_| true)),
                    tx,
                    1_920,
                );
                session.seed_ssrc_users(&speakers.snapshot("1"));
                {
                    let mut state = session.state.lock().unwrap();
                    let receiver = &mut state.as_mut().unwrap().receiver;
                    for _ in 0..15 {
                        assert!(receiver.push_pcm(9, vec![500; 1_920]).is_none());
                    }
                }
                session.stop();
                assert_eq!(rx.recv().await.unwrap().user_id, 7);
            }
        }

        #[tokio::test]
        async fn disconnected_user_is_removed_from_the_shared_map() {
            let speakers = CallSpeakers::default();
            let (_call, recorder) = track_new_call(&speakers).await;
            recorder.act(&speaking(9, "7")).await;
            recorder.act(&speaking(10, "8")).await;
            let disconnect = EventContext::ClientDisconnect(
                serde_json::from_value(serde_json::json!({"user_id": "7"})).unwrap(),
            );
            recorder.act(&disconnect).await;
            assert_eq!(speakers.snapshot("1"), BTreeMap::from([(10, 8)]));
            speakers.clear("1");
            assert!(speakers.snapshot("1").is_empty());
        }

        #[tokio::test]
        async fn moving_vozen_forgets_the_speakers_of_the_old_channel() {
            let state = crate::GatewayState::default();
            state.remember_bot_user("2".into());
            state.update_voice_state("1", "2", Some("5".into()));
            let (_call, recorder) = track_new_call(state.call_speakers()).await;
            recorder.act(&speaking(9, "7")).await;
            state.update_voice_state("1", "2", Some("5".into()));
            state.update_voice_state("1", "7", Some("6".into()));
            assert_eq!(state.known_speakers("1"), BTreeMap::from([(9, 7)]));

            state.update_voice_state("1", "2", Some("6".into()));
            assert!(state.known_speakers("1").is_empty());
        }

        #[tokio::test]
        async fn speakers_belong_to_one_call_and_survive_a_repeated_join() {
            let speakers = CallSpeakers::default();
            let (call, recorder) = track_new_call(&speakers).await;
            recorder.act(&speaking(9, "7")).await;
            speakers.track("1", &call, &mut *call.lock().await);
            assert_eq!(speakers.snapshot("1"), BTreeMap::from([(9, 7)]));

            let (_next_call, _) = track_new_call(&speakers).await;
            recorder.act(&speaking(11, "7")).await;
            assert!(speakers.snapshot("1").is_empty());
        }

        #[tokio::test]
        async fn stopped_clones_cannot_resume_or_keep_the_old_consumer_open() {
            let (tx_a, mut rx_a) = mpsc::channel(4);
            let old = SongbirdVoiceReceiver::new(receiver(), tx_a, 1_920);
            let installed_clone = old.clone();
            old.stop();
            assert_eq!(rx_a.recv().await.unwrap().user_id, 7);
            assert!(rx_a.recv().await.is_none());
            old.stop();
            let speaking = EventContext::SpeakingStateUpdate(
                serde_json::from_value(
                    serde_json::json!({"speaking": 1, "ssrc": 9, "user_id": "7", "delay": 0}),
                )
                .unwrap(),
            );
            assert!(matches!(
                installed_clone.act(&speaking).await,
                Some(Event::Cancel)
            ));
            assert!(installed_clone.state.lock().unwrap().is_none());

            let (tx_b, mut rx_b) = mpsc::channel(4);
            let new = SongbirdVoiceReceiver::new(receiver(), tx_b, 1_920);
            let disconnect = EventContext::ClientDisconnect(
                serde_json::from_value(serde_json::json!({"user_id": "7"})).unwrap(),
            );
            assert!(new.act(&disconnect).await.is_none());
            assert_eq!(rx_b.recv().await.unwrap().user_id, 7);
            assert!(rx_a.recv().await.is_none());
            new.stop();
            assert!(rx_b.recv().await.is_none());
        }

        #[tokio::test]
        async fn poisoned_callbacks_release_the_sender_without_flushing_uncertain_audio() {
            for stop_first in [false, true] {
                let (tx, mut rx) = mpsc::channel(4);
                let receiver =
                    VoiceReceiver::new(1_920, Arc::new(|_| panic!("synthetic consent failure")));
                let adapter = SongbirdVoiceReceiver::new(receiver, tx, 1_920);
                let clone = adapter.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut state = adapter.state.lock().unwrap();
                    let router = &mut state.as_mut().unwrap().receiver;
                    router.map_ssrc(9, 7);
                    router.push_pcm(9, vec![500; 1_920]);
                }));
                assert!(result.is_err());
                if stop_first {
                    adapter.stop();
                } else {
                    assert!(matches!(
                        clone.act(&EventContext::Track(&[])).await,
                        Some(Event::Cancel)
                    ));
                }
                assert!(rx.recv().await.is_none());
            }
        }

        #[test]
        fn overload_drops_turns_without_blocking_the_audio_callback() {
            let (tx, mut rx) = mpsc::channel(1);
            let utterance = receiver().stop().pop().unwrap();
            let adapter = SongbirdVoiceReceiver::new(receiver(), tx.clone(), 1_920);
            let dropped_turns = adapter.clone().dropped_turns();
            adapter.emit(&tx, [utterance.clone()]);
            assert_eq!(dropped_turns.load(Ordering::Relaxed), 0);
            adapter.emit(&tx, [utterance.clone(), utterance.clone()]);
            assert_eq!(dropped_turns.load(Ordering::Relaxed), 2);
            assert_eq!(rx.try_recv().unwrap(), utterance);
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            // A closed queue means that the session ended, not that it fell behind.
            drop(rx);
            adapter.emit(&tx, [utterance]);
            assert_eq!(dropped_turns.load(Ordering::Relaxed), 2);
        }
    }
}

#[cfg(feature = "voice-driver")]
pub(crate) use songbird_adapter::CallSpeakers;
#[cfg(feature = "voice-driver")]
pub use songbird_adapter::PublicSongbirdVoiceReceiver as SongbirdVoiceReceiver;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn frame(value: i16) -> Vec<i16> {
        vec![value; 1_920]
    }

    #[test]
    fn unknown_and_non_consented_audio_is_never_buffered() {
        let consent = Arc::new(AtomicBool::new(false));
        let gate = {
            let consent = consent.clone();
            Arc::new(move |user_id| user_id == 7 && consent.load(Ordering::Relaxed))
        };
        let mut receiver = VoiceReceiver::new(1_920, gate);
        assert!(receiver.push_pcm(10, frame(600)).is_none());
        receiver.map_ssrc(10, 7);
        assert!(receiver.push_pcm(10, frame(600)).is_none());
        assert_eq!(receiver.pending_speakers(), 0);
        consent.store(true, Ordering::Relaxed);
        assert!(receiver.push_pcm(10, frame(600)).is_none());
        assert_eq!(receiver.pending_speakers(), 1);
    }

    #[test]
    fn a_receiver_seeded_with_existing_speakers_transcribes_them() {
        let mut receiver = VoiceReceiver::new(1_920, Arc::new(|_| true));
        receiver.map_ssrc(5, 50);
        receiver.seed_ssrc_users(&BTreeMap::from([(4, 99), (5, 1)]));
        assert_eq!(receiver.mapped_user(5), Some(50));
        for _ in 0..15 {
            assert!(receiver.push_pcm(4, frame(700)).is_none());
        }
        let output = receiver.stop();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].user_id, 99);
    }

    #[test]
    fn unconsented_user_is_still_dropped_when_the_map_is_seeded() {
        let mut receiver = VoiceReceiver::new(1_920, Arc::new(|user_id| user_id == 7));
        receiver.seed_ssrc_users(&BTreeMap::from([(4, 99)]));
        for _ in 0..15 {
            assert!(receiver.push_pcm(4, frame(700)).is_none());
        }
        assert_eq!(receiver.pending_speakers(), 0);
        assert!(receiver.stop().is_empty());
    }

    #[test]
    fn consent_revoke_drops_pending_audio_and_ssrc_survives_reconsent() {
        let consent = Arc::new(AtomicBool::new(true));
        let gate = {
            let consent = consent.clone();
            Arc::new(move |_| consent.load(Ordering::Relaxed))
        };
        let mut receiver = VoiceReceiver::new(1_920, gate);
        receiver.map_ssrc(4, 99);
        for _ in 0..15 {
            receiver.push_pcm(4, frame(700));
        }
        assert_eq!(receiver.pending_speakers(), 1);
        consent.store(false, Ordering::Relaxed);
        assert!(receiver.push_pcm(4, frame(700)).is_none());
        assert_eq!(receiver.pending_speakers(), 0);
        consent.store(true, Ordering::Relaxed);
        assert!(receiver.push_pcm(4, frame(700)).is_none());
        assert_eq!(receiver.pending_speakers(), 1);
    }

    #[test]
    fn revoke_before_disconnect_discards_audio_without_another_frame() {
        let consent = Arc::new(AtomicBool::new(true));
        let gate = {
            let consent = consent.clone();
            Arc::new(move |_| consent.load(Ordering::Relaxed))
        };
        let mut receiver = VoiceReceiver::new(1_920, gate);
        receiver.map_ssrc(2, 42);
        for _ in 0..15 {
            receiver.push_pcm(2, frame(500));
        }
        consent.store(false, Ordering::Relaxed);
        assert!(receiver.disconnect_user(42).is_none());
        assert_eq!(receiver.pending_speakers(), 0);
        assert_eq!(receiver.mapped_user(2), None);
    }

    #[test]
    fn stop_flushes_only_speakers_whose_consent_is_still_active() {
        let consent = Arc::new(AtomicBool::new(true));
        let gate = {
            let consent = consent.clone();
            Arc::new(move |user_id| user_id == 7 || consent.load(Ordering::Relaxed))
        };
        let mut receiver = VoiceReceiver::new(1_920, gate);
        receiver.map_ssrc(2, 42);
        receiver.map_ssrc(3, 7);
        for _ in 0..15 {
            receiver.push_pcm(2, frame(500));
            receiver.push_pcm(3, frame(500));
        }
        consent.store(false, Ordering::Relaxed);
        let output = receiver.stop();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].user_id, 7);
        assert_eq!(receiver.pending_speakers(), 0);
        assert_eq!(receiver.mapped_user(2), None);
        assert_eq!(receiver.mapped_user(3), None);
    }

    #[test]
    fn disconnect_flushes_only_a_complete_turn() {
        let mut receiver = VoiceReceiver::new(1_920, Arc::new(|_| true));
        receiver.map_ssrc(2, 42);
        for _ in 0..15 {
            assert!(receiver.push_pcm(2, frame(500)).is_none());
        }
        let output = receiver.disconnect_user(42).expect("flushes complete turn");
        assert_eq!(output.user_id, 42);
        assert_eq!(output.utterance.voiced_ms, 300);
        assert_eq!(receiver.mapped_user(2), None);
    }
}
