//! Bounded Discord attachment -> ffmpeg -> Whisper adapter for the Rust migration.
//!
//! The adapter is inert until `RUST_TRANSCRIBE_MESSAGE_ENABLED=true`. It keeps the sidecar behind
//! a single mutex, applies timeouts to every external boundary, and removes its temporary files
//! on success and failure.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

#[cfg(test)]
use std::time::SystemTime;

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;
use vozen_discord::{
    AttachmentAdmission, AttachmentTranscriptionLimits, DiscordAudioAttachment,
    admit_discord_audio_attachment, bound_transcript_text, within_attachment_duration,
};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_WHISPER_TIMEOUT: Duration = Duration::from_secs(30);
// Longer voice messages use a beam of 1, slightly less accurate, so they can finish in time.
const FULL_BEAM_MAX_AUDIO: Duration = Duration::from_secs(45);
const WHISPER_READY_TIMEOUT: Duration = Duration::from_secs(120);
// The model stays in memory this long after the last request.
const WHISPER_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MESSAGE_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WAITING_MESSAGES: usize = 5;
// Longer than the longest voice-message job, so a running one never makes live speech fail.
#[cfg(feature = "voice-driver")]
const LIVE_WAIT_TIMEOUT: Duration = Duration::from_secs(6 * 60);
const MAX_TRANSCRIPT_UTF16: usize = 1_800;
const STT_ORPHAN_MIN_AGE_MS: i64 = 5 * 60 * 1_000;
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);
// The last lines of a Python error, which name its kind.
const STDERR_TAIL_BYTES: usize = 4 * 1_024;
const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(feature = "voice-driver")]
const LIVE_PCM_SAMPLE_RATE: usize = 48_000;
#[cfg(feature = "voice-driver")]
const LIVE_PCM_CHANNELS: usize = 2;
#[cfg(feature = "voice-driver")]
const LIVE_MAX_SECONDS: usize = 20;

#[derive(Debug, Clone)]
pub struct TranscriptionRuntimeOptions {
    pub python: PathBuf,
    pub script: PathBuf,
    pub model: Option<String>,
    pub ffmpeg: PathBuf,
    pub max_concurrency: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentTranscript {
    pub text: String,
    pub language: String,
    /// Whether Whisper guessed the language itself, without doubts.
    #[cfg_attr(not(feature = "voice-driver"), allow(dead_code))]
    pub language_is_sure: bool,
    pub duration_ms: u64,
}

/// What is known about the language of a recording. Without anything, Whisper guesses it.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpokenLanguage<'a> {
    /// The language that was chosen: Whisper does not guess.
    pub chosen: Option<&'a str>,
    /// What the same person spoke before. It counts only when Whisper is in doubt, as with "ok".
    pub usual: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum TranscriptionError {
    #[error("attachment rejected: {0}")]
    Rejected(String),
    #[error("transcription is busy")]
    Busy,
    #[error("the member already has a transcription running")]
    AlreadyRunning,
    #[error("attachment processing failed")]
    Processing,
    #[error("whisper sidecar unavailable")]
    Unavailable,
    #[error("whisper took too long")]
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfmpegHealth {
    Available { version: String },
    Unavailable { reason: String },
}

/// How long Whisper may take for this much audio.
fn whisper_timeout(audio: Duration) -> Duration {
    (Duration::from_secs(20) + audio * 3 / 2).max(MIN_WHISPER_TIMEOUT)
}

fn message_beam(audio: Duration) -> Option<u32> {
    (audio > FULL_BEAM_MAX_AUDIO).then_some(1)
}

/// One request line for the sidecar. Without `beam` it uses its configured beam size.
fn sidecar_request(wav_path: &Path, language: SpokenLanguage, beam: Option<u32>) -> String {
    let mut request = serde_json::json!({ "path": wav_path.display().to_string() });
    for (field, language) in [("lang", language.chosen), ("usual", language.usual)] {
        if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
            request[field] = language.into();
        }
    }
    if let Some(beam) = beam {
        request["beam"] = beam.into();
    }
    format!("{request}\n")
}

/// Logs why a transcription failed, at most once a minute. `kind` is one of the fixed words of
/// this file, never text that comes from the audio or from a process.
fn log_failure(kind: &'static str) {
    static LAST_LOGGED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last_logged) = LAST_LOGGED.lock() else {
        return;
    };
    if failure_log_is_due(&mut last_logged, Instant::now()) {
        eprintln!("[transcribe] transcription failed: kind={kind}");
    }
}

fn failure_log_is_due(last_logged: &mut Option<Instant>, now: Instant) -> bool {
    let due = last_logged.is_none_or(|at| now.duration_since(at) >= FAILURE_LOG_INTERVAL);
    if due {
        *last_logged = Some(now);
    }
    due
}

fn processing_failed(kind: &'static str) -> TranscriptionError {
    log_failure(kind);
    TranscriptionError::Processing
}

/// Names the kind of a Whisper failure from the error text, which can contain file names and is
/// never logged itself.
fn whisper_failure_kind(error: &str) -> &'static str {
    let error = error.to_ascii_lowercase();
    let mentions = |words: &[&str]| words.iter().any(|word| error.contains(word));
    if mentions(&[
        "memoryerror",
        "out of memory",
        "cannot allocate",
        "bad_alloc",
    ]) {
        "out_of_memory"
    } else if mentions(&["no space left"]) {
        "disk_full"
    } else if mentions(&["modulenotfounderror", "importerror", "can't open file"]) {
        "whisper_not_installed"
    } else if mentions(&[
        "huggingface",
        "localentrynotfound",
        "model.bin",
        "invalid model size",
    ]) {
        "model_unavailable"
    } else {
        "whisper_error"
    }
}

/// Keeps reading what the process writes to stderr, because a full pipe would block it, and
/// returns the end of it once the process is gone.
fn read_stderr_tail(mut stderr: ChildStderr) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut chunk = [0; 1_024];
        while let Ok(count) = stderr.read(&mut chunk).await {
            if count == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..count]);
            tail.drain(..tail.len().saturating_sub(STDERR_TAIL_BYTES));
        }
        tail
    })
}

fn media_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.kill_on_drop(true);
    command
}

/// Performs the same early, non-fatal FFmpeg probe as the Node runtime. The caller logs the
/// result, but a missing binary never prevents the control-plane gateway from starting.
pub async fn check_ffmpeg(path: &Path) -> FfmpegHealth {
    let result = timeout(
        Duration::from_secs(5),
        media_command(path).arg("-version").output(),
    )
    .await;
    match result {
        Ok(Ok(output)) if output.status.success() => FfmpegHealth::Available {
            version: output
                .stdout
                .split(|byte| *byte == b'\n' || *byte == b'\r')
                .next()
                .filter(|line| !line.is_empty())
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .unwrap_or_else(|| "unknown".to_owned()),
        },
        Ok(Ok(output)) => FfmpegHealth::Unavailable {
            reason: format!("process exited with {}", output.status),
        },
        Ok(Err(error)) => FfmpegHealth::Unavailable {
            reason: error.to_string(),
        },
        Err(_) => FfmpegHealth::Unavailable {
            reason: "probe timed out after 5 seconds".to_owned(),
        },
    }
}

/// Removes temporary STT workspaces left by a process that was killed between conversion and
/// cleanup. Only entries created by this runtime (`vozen-stt-*`) and older than five minutes are
/// eligible. Recent entries and symlinks are deliberately skipped so a live session or an
/// unexpected filesystem link can never be removed by startup hygiene.
pub fn sweep_orphan_stt_temps(dir: &Path, now_ms: i64) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("vozen-stt-") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let modified_ms = modified
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok());
        let Some(modified_ms) = modified_ms else {
            continue;
        };
        if now_ms.saturating_sub(modified_ms) < STT_ORPHAN_MIN_AGE_MS {
            continue;
        }
        let result = if file_type.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if result.is_ok() {
            removed += 1;
        }
    }
    removed
}

struct SidecarState {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_tail: JoinHandle<Vec<u8>>,
    last_used: Instant,
}

impl SidecarState {
    /// Ends a process that stopped answering and names the kind of its failure.
    async fn failure_kind(mut self) -> &'static str {
        match timeout(PROCESS_EXIT_TIMEOUT, self.child.wait()).await {
            // Without an exit code a signal ended it: usually the system ran out of memory.
            Ok(Ok(status)) if status.code().is_none() => return "whisper_killed",
            Ok(_) => {}
            Err(_) => {
                let _ = self.child.kill().await;
            }
        }
        match timeout(PROCESS_EXIT_TIMEOUT, self.stderr_tail).await {
            Ok(Ok(tail)) => whisper_failure_kind(&String::from_utf8_lossy(&tail)),
            _ => "whisper_error",
        }
    }
}

/// A persistent line-oriented Whisper sidecar matching `tools/whisper_sidecar.py`.
pub struct WhisperSidecar {
    options: TranscriptionRuntimeOptions,
    state: Arc<Mutex<Option<SidecarState>>>,
    idle_timeout: Duration,
}

/// Hands out the permits for Whisper work. Live speech goes before voice messages, which keep
/// their arrival order.
struct WorkQueue {
    permits: Arc<Semaphore>,
    /// Every waiting live request holds a clone, so the reference count shows whether one waits.
    live_waiting: Arc<()>,
    message_turn: Mutex<()>,
    message_places: Semaphore,
}

impl WorkQueue {
    fn new(permits: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(permits.max(1))),
            live_waiting: Arc::new(()),
            message_turn: Mutex::new(()),
            message_places: Semaphore::new(MAX_WAITING_MESSAGES),
        }
    }

    #[cfg(feature = "voice-driver")]
    async fn live(&self, wait: Duration) -> Result<OwnedSemaphorePermit, TranscriptionError> {
        let _waiting = self.live_waiting.clone();
        timeout(wait, self.permits.clone().acquire_owned())
            .await
            .map_err(|_| TranscriptionError::Busy)?
            .map_err(|_| TranscriptionError::Busy)
    }

    async fn message(&self, wait: Duration) -> Result<OwnedSemaphorePermit, TranscriptionError> {
        let _place = self
            .message_places
            .try_acquire()
            .map_err(|_| TranscriptionError::Busy)?;
        timeout(wait, self.message_permit())
            .await
            .map_err(|_| TranscriptionError::Busy)?
    }

    async fn message_permit(&self) -> Result<OwnedSemaphorePermit, TranscriptionError> {
        let _turn = self.message_turn.lock().await;
        loop {
            let permit = self
                .permits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| TranscriptionError::Busy)?;
            if Arc::strong_count(&self.live_waiting) == 1 {
                return Ok(permit);
            }
            // Released to the live request that is waiting; this one queues again behind it.
            drop(permit);
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelled_media_process_is_terminated() {
        let child = media_command(Path::new("/bin/sleep"))
            .arg("30")
            .spawn()
            .expect("synthetic media process");
        let process = PathBuf::from(format!("/proc/{}", child.id().expect("child pid")));
        assert!(process.exists());
        drop(child);
        for _ in 0..100 {
            if !process.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("cancelled media process is still alive");
    }

    fn test_directory() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("vozen-stt-sweep-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn sweep_removes_prefixed_workspaces_and_preserves_unrelated_data() {
        let root = test_directory();
        fs::create_dir_all(&root).expect("test root");
        let old = root.join("vozen-stt-old");
        let another = root.join("vozen-stt-another");
        let unrelated = root.join("other-process-data");
        fs::create_dir_all(&old).expect("old workspace");
        fs::create_dir_all(&another).expect("another workspace");
        fs::write(&unrelated, b"keep").expect("unrelated file");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis() as i64;

        assert_eq!(
            sweep_orphan_stt_temps(&root, now_ms + STT_ORPHAN_MIN_AGE_MS + 1),
            2
        );
        assert!(!old.exists());
        assert!(!another.exists());
        assert!(unrelated.exists());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn sweep_keeps_recent_workspace() {
        let root = test_directory();
        fs::create_dir_all(root.join("vozen-stt-live")).expect("workspace");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis() as i64;

        assert_eq!(sweep_orphan_stt_temps(&root, now_ms), 0);
        assert!(root.join("vozen-stt-live").exists());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn ffmpeg_health_keeps_a_missing_binary_non_fatal() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let result = runtime.block_on(check_ffmpeg(Path::new("definitely-not-a-vozen-ffmpeg")));
        assert!(matches!(result, FfmpegHealth::Unavailable { .. }));
    }

    #[cfg(feature = "voice-driver")]
    #[tokio::test]
    async fn a_live_request_waits_for_a_running_message_request() {
        let still_waiting = Duration::from_millis(50);
        let work = WorkQueue::new(1);
        let running = work.message(MESSAGE_WAIT_TIMEOUT).await.expect("free");
        assert!(matches!(
            work.live(Duration::from_millis(1)).await,
            Err(TranscriptionError::Busy)
        ));
        let mut message = Box::pin(work.message(MESSAGE_WAIT_TIMEOUT));
        assert!(timeout(still_waiting, &mut message).await.is_err());
        let mut live = Box::pin(work.live(LIVE_WAIT_TIMEOUT));
        assert!(timeout(still_waiting, &mut live).await.is_err());

        drop(running);
        let speaking = tokio::select! {
            biased;
            _ = &mut message => panic!("the message that came first took the turn"),
            permit = &mut live => permit.expect("live turn"),
        };
        assert!(timeout(still_waiting, &mut message).await.is_err());
        drop(speaking);
        assert!(message.await.is_ok());
        assert_eq!(work.permits.available_permits(), 1);
    }

    #[test]
    fn whisper_gets_more_time_for_longer_audio() {
        let timeout_for = |seconds| whisper_timeout(Duration::from_secs(seconds));
        assert_eq!(timeout_for(5), Duration::from_secs(30));
        assert_eq!(timeout_for(60), Duration::from_secs(110));
        assert!(timeout_for(120) >= Duration::from_secs(150));
        #[cfg(feature = "voice-driver")]
        assert!(
            LIVE_WAIT_TIMEOUT
                > DOWNLOAD_TIMEOUT + FFMPEG_TIMEOUT + WHISPER_READY_TIMEOUT + timeout_for(120)
        );
    }

    #[test]
    fn long_audio_asks_the_sidecar_for_a_smaller_beam() {
        let request = |seconds, chosen, usual| {
            let beam = message_beam(Duration::from_secs(seconds));
            let language = SpokenLanguage { chosen, usual };
            let line = sidecar_request(Path::new("a b.wav"), language, beam);
            assert!(line.ends_with('\n'));
            serde_json::from_str::<serde_json::Value>(&line).expect("one JSON line")
        };
        assert_eq!(
            request(45, None, None),
            serde_json::json!({"path": "a b.wav"})
        );
        assert_eq!(
            request(46, Some(" pt "), None),
            serde_json::json!({"path": "a b.wav", "lang": "pt", "beam": 1})
        );
        assert_eq!(
            request(5, None, Some("pt")),
            serde_json::json!({"path": "a b.wav", "usual": "pt"})
        );
    }

    #[tokio::test]
    async fn a_second_request_waits_and_then_succeeds() {
        let still_waiting = Duration::from_millis(50);
        let work = WorkQueue::new(1);
        let running = work.message(MESSAGE_WAIT_TIMEOUT).await.expect("free");
        let mut second = Box::pin(work.message(MESSAGE_WAIT_TIMEOUT));
        let mut third = Box::pin(work.message(MESSAGE_WAIT_TIMEOUT));
        assert!(timeout(still_waiting, &mut second).await.is_err());
        assert!(timeout(still_waiting, &mut third).await.is_err());

        drop(running);
        assert!(timeout(still_waiting, &mut third).await.is_err());
        let running = second.await.expect("second request");
        assert!(timeout(still_waiting, &mut third).await.is_err());
        drop(running);
        assert!(third.await.is_ok());
    }

    #[tokio::test]
    async fn one_more_than_the_queue_gets_busy() {
        let work = WorkQueue::new(1);
        let running = work.message(MESSAGE_WAIT_TIMEOUT).await.expect("free");
        assert!(matches!(
            work.message(Duration::from_millis(1)).await,
            Err(TranscriptionError::Busy)
        ));
        let mut waiting = Vec::new();
        for _ in 0..MAX_WAITING_MESSAGES {
            let mut request = Box::pin(work.message(MESSAGE_WAIT_TIMEOUT));
            assert!(
                timeout(Duration::from_millis(10), &mut request)
                    .await
                    .is_err()
            );
            waiting.push(request);
        }
        let refused = timeout(Duration::from_secs(5), work.message(MESSAGE_WAIT_TIMEOUT))
            .await
            .expect("answered at once");
        assert!(matches!(refused, Err(TranscriptionError::Busy)));

        drop(running);
        for request in waiting {
            assert!(request.await.is_ok());
        }
        assert_eq!(
            work.message_places.available_permits(),
            MAX_WAITING_MESSAGES
        );
    }

    /// Runs a shell script in place of Whisper. It prints a ready line, then runs `answer` for
    /// each request line.
    #[cfg(target_os = "linux")]
    fn fake_sidecar(name: &str, answer: &str, idle_timeout: Duration) -> (PathBuf, WhisperSidecar) {
        let script = std::env::temp_dir().join(format!("vozen-{name}-{}.sh", std::process::id()));
        fs::write(
            &script,
            format!("echo start >> \"$0.starts\"\necho ready\nwhile read -r request; do\n{answer}\ndone\n"),
        )
        .expect("script");
        let sidecar = WhisperSidecar {
            idle_timeout,
            ..WhisperSidecar::new(TranscriptionRuntimeOptions {
                python: "/bin/sh".into(),
                script: script.clone(),
                model: None,
                ffmpeg: "unused-ffmpeg".into(),
                max_concurrency: 1,
            })
        };
        (script, sidecar)
    }

    #[cfg(target_os = "linux")]
    fn remove_fake_sidecar(script: &Path) -> usize {
        let starts = PathBuf::from(format!("{}.starts", script.display()));
        let count = fs::read_to_string(&starts).expect("starts").lines().count();
        fs::remove_file(script).expect("cleanup");
        fs::remove_file(starts).expect("cleanup");
        count
    }

    #[test]
    fn a_failure_is_logged_once_a_minute() {
        let start = Instant::now();
        let mut last_logged = None;
        assert!(failure_log_is_due(&mut last_logged, start));
        assert!(!failure_log_is_due(
            &mut last_logged,
            start + Duration::from_secs(59)
        ));
        assert!(failure_log_is_due(
            &mut last_logged,
            start + Duration::from_secs(60)
        ));
    }

    #[test]
    fn whisper_failures_are_named_without_repeating_their_text() {
        for (error, kind) in [
            ("RuntimeError: std::bad_alloc", "out_of_memory"),
            (
                "ModuleNotFoundError: No module named 'x'",
                "whisper_not_installed",
            ),
            (
                "Unable to open file 'model.bin' in model '/m'",
                "model_unavailable",
            ),
            ("[Errno 28] No space left on device", "disk_full"),
            ("the words that somebody said", "whisper_error"),
            ("", "whisper_error"),
        ] {
            assert_eq!(whisper_failure_kind(error), kind, "{error}");
        }
    }

    /// The first request fills the stderr pipe several times over; later ones end the process.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stderr_never_blocks_the_sidecar_and_names_why_it_ended() {
        for (ending, kind) in [
            ("echo MemoryError >&2; exit 1", "out_of_memory"),
            ("kill -9 $$", "whisper_killed"),
        ] {
            let (script, sidecar) = fake_sidecar(
                &format!("stt-stderr-{kind}"),
                &format!(
                    "case \"$request\" in *noisy*) head -c 300000 /dev/zero >&2;; *) {ending};; esac\necho '{{\"text\":\"hello\"}}'"
                ),
                WHISPER_IDLE_TIMEOUT,
            );
            let first = sidecar
                .transcribe(Path::new("noisy.wav"), Duration::from_secs(1))
                .await;
            assert_eq!(first.expect("not blocked").text, "hello");

            let mut state = sidecar.state.lock().await.take().expect("running");
            state.stdin.write_all(b"end\n").await.expect("request");
            let read = state.stdout.read_line(&mut String::new()).await;
            assert_eq!(read.expect("closed"), 0);
            assert_eq!(state.failure_kind().await, kind);
            assert_eq!(remove_fake_sidecar(&script), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_idle_sidecar_is_dropped_and_restarted() {
        let (script, sidecar) = fake_sidecar(
            "stt-idle",
            "echo '{\"text\":\"hello\"}'",
            Duration::from_secs(1),
        );
        let wav = Path::new("unused.wav");
        let audio = Duration::from_secs(1);
        let first = sidecar.transcribe(wav, audio).await;
        assert_eq!(first.expect("first").text, "hello");
        let process = {
            let state = sidecar.state.lock().await;
            let child = &state.as_ref().expect("still loaded").child;
            PathBuf::from(format!("/proc/{}", child.id().expect("child pid")))
        };
        for _ in 0..200 {
            if sidecar.state.lock().await.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(sidecar.state.lock().await.is_none());
        assert!(!process.exists());

        let second = sidecar.transcribe(wav, audio).await;
        assert_eq!(second.expect("second").text, "hello");
        assert_eq!(remove_fake_sidecar(&script), 2);
    }

    #[cfg(all(target_os = "linux", feature = "voice-driver"))]
    #[tokio::test]
    async fn live_speech_uses_the_prewarmed_process_and_the_smallest_beam() {
        let (script, sidecar) = fake_sidecar(
            "stt-live-beam",
            "case \"$request\" in *'\"beam\":1'*) text=fast;; *) text=full;; esac\necho \"{\\\"text\\\":\\\"$text\\\"}\"",
            WHISPER_IDLE_TIMEOUT,
        );
        let transcriber = AttachmentTranscriber {
            client: reqwest::Client::new(),
            ffmpeg: "/bin/true".into(),
            sidecar: Arc::new(sidecar),
            work: WorkQueue::new(1),
        };
        transcriber.prewarm();
        for _ in 0..200 {
            if transcriber.sidecar.state.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(transcriber.sidecar.state.lock().await.is_some());

        let turn = transcriber.live_turn().await.expect("free worker");
        let live = transcriber
            .transcribe_pcm(turn, &[700; 1_920], 20, SpokenLanguage::default())
            .await;
        assert_eq!(live.expect("live").text, "fast");
        let message = transcriber
            .sidecar
            .transcribe(Path::new("message.wav"), Duration::from_secs(5))
            .await;
        assert_eq!(message.expect("message").text, "full");
        assert_eq!(remove_fake_sidecar(&script), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancelled_request_never_answers_the_next_one() {
        let (script, sidecar) = fake_sidecar(
            "stt-cancel",
            "case \"$request\" in *first*) sleep 2; text=first;; *) text=second;; esac\necho \"{\\\"text\\\":\\\"$text\\\"}\"",
            WHISPER_IDLE_TIMEOUT,
        );
        let audio = Duration::from_secs(1);
        let first = sidecar.transcribe(Path::new("first.wav"), audio);
        assert!(timeout(Duration::from_secs(1), first).await.is_err());
        let second = sidecar.transcribe(Path::new("second.wav"), audio).await;
        assert_eq!(second.expect("second").text, "second");
        assert_eq!(remove_fake_sidecar(&script), 2);
    }
}

impl WhisperSidecar {
    pub fn new(options: TranscriptionRuntimeOptions) -> Self {
        Self {
            options,
            state: Arc::new(Mutex::new(None)),
            idle_timeout: WHISPER_IDLE_TIMEOUT,
        }
    }

    async fn spawn_locked(&self) -> Result<SidecarState, TranscriptionError> {
        let mut command = media_command(&self.options.python);
        command.arg(&self.options.script);
        if let Some(model) = &self.options.model {
            // Passar também como argumento torna a seleção determinística mesmo
            // com versões antigas do sidecar que não liam WHISPER_MODEL.
            command
                .arg("--model")
                .arg(model)
                .env("WHISPER_MODEL", model);
        }
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|_| {
                log_failure("whisper_not_installed");
                TranscriptionError::Unavailable
            })?;
        let stdin = child.stdin.take().ok_or(TranscriptionError::Unavailable)?;
        let stdout = child.stdout.take().ok_or(TranscriptionError::Unavailable)?;
        let stderr = child.stderr.take().ok_or(TranscriptionError::Unavailable)?;
        let mut state = SidecarState {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stderr_tail: read_stderr_tail(stderr),
            last_used: Instant::now(),
        };
        let ready = timeout(
            WHISPER_READY_TIMEOUT,
            state.stdout.read_line(&mut String::new()),
        )
        .await;
        if !matches!(ready, Ok(Ok(count)) if count > 0) {
            log_failure(match ready {
                Err(_) => "whisper_start_timeout",
                Ok(_) => state.failure_kind().await,
            });
            return Err(TranscriptionError::Unavailable);
        }
        state.last_used = Instant::now();
        self.stop_when_idle(state.child.id());
        Ok(state)
    }

    /// Ends this process after `idle_timeout` without requests, which frees the model's memory.
    /// The next request starts a new one.
    fn stop_when_idle(&self, process: Option<u32>) {
        let state = Arc::downgrade(&self.state);
        let idle_timeout = self.idle_timeout;
        tokio::spawn(async move {
            let mut wait = idle_timeout;
            loop {
                tokio::time::sleep(wait).await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                let mut guard = state.lock().await;
                let Some(current) = guard
                    .as_mut()
                    .filter(|current| current.child.id() == process)
                else {
                    return;
                };
                wait = idle_timeout.saturating_sub(current.last_used.elapsed());
                if wait.is_zero() {
                    let _ = current.child.kill().await;
                    *guard = None;
                    return;
                }
            }
        });
    }

    /// Loads the model before the first request, which reports the failure if this one fails.
    #[cfg(feature = "voice-driver")]
    async fn prewarm(&self) {
        let mut guard = self.state.lock().await;
        if let Some(state) = guard.as_mut() {
            state.last_used = Instant::now();
        } else {
            *guard = self.spawn_locked().await.ok();
        }
    }

    pub async fn transcribe(
        &self,
        wav_path: &Path,
        audio: Duration,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        self.transcribe_with_language(
            wav_path,
            SpokenLanguage::default(),
            audio,
            message_beam(audio),
        )
        .await
    }

    pub async fn transcribe_with_language(
        &self,
        wav_path: &Path,
        language: SpokenLanguage<'_>,
        audio: Duration,
        beam: Option<u32>,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        let mut guard = self.state.lock().await;
        // The process answers one line per request, for live speech and private messages alike.
        // It is put back only after its answer was read, so a request that fails or is cancelled
        // half-way ends it instead of leaving that answer for the next person.
        let mut state = match guard.take() {
            Some(state) => state,
            None => self.spawn_locked().await?,
        };
        let request = sidecar_request(wav_path, language, beam);
        if state.stdin.write_all(request.as_bytes()).await.is_err()
            || state.stdin.flush().await.is_err()
        {
            log_failure(state.failure_kind().await);
            return Err(TranscriptionError::Unavailable);
        }
        let mut line = String::new();
        let read = timeout(whisper_timeout(audio), state.stdout.read_line(&mut line)).await;
        if read.is_err() {
            let _ = state.child.kill().await;
            log_failure("whisper_timeout");
            return Err(TranscriptionError::TimedOut);
        }
        if !matches!(read, Ok(Ok(count)) if count > 0) {
            log_failure(state.failure_kind().await);
            return Err(TranscriptionError::Unavailable);
        }
        let response: SidecarResponse =
            serde_json::from_str(line.trim()).map_err(|_| processing_failed("whisper_answer"))?;
        state.last_used = Instant::now();
        *guard = Some(state);
        if let Some(error) = response.error {
            return Err(processing_failed(whisper_failure_kind(&error)));
        }
        Ok(AttachmentTranscript {
            text: bound_transcript_text(
                response.text.as_deref().unwrap_or_default(),
                MAX_TRANSCRIPT_UTF16,
            ),
            language: response.lang.unwrap_or_default(),
            language_is_sure: response.sure.unwrap_or_default(),
            duration_ms: 0,
        })
    }
}

#[derive(Debug, Deserialize)]
struct SidecarResponse {
    text: Option<String>,
    lang: Option<String>,
    sure: Option<bool>,
    error: Option<String>,
}

pub struct AttachmentTranscriber {
    client: reqwest::Client,
    ffmpeg: PathBuf,
    sidecar: Arc<WhisperSidecar>,
    work: WorkQueue,
}

impl AttachmentTranscriber {
    pub fn new(options: TranscriptionRuntimeOptions) -> Result<Self, TranscriptionError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DOWNLOAD_TIMEOUT)
            .build()
            .map_err(|_| TranscriptionError::Unavailable)?;
        Ok(Self {
            client,
            ffmpeg: options.ffmpeg.clone(),
            sidecar: Arc::new(WhisperSidecar::new(options.clone())),
            work: WorkQueue::new(options.max_concurrency),
        })
    }

    pub async fn transcribe(
        &self,
        attachment: DiscordAudioAttachment<'_>,
        limits: AttachmentTranscriptionLimits,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        let admission = admit_discord_audio_attachment(attachment, limits.max_bytes);
        let url = match admission {
            AttachmentAdmission::Accepted(url) => url,
            AttachmentAdmission::Rejected(reason) => {
                return Err(TranscriptionError::Rejected(reason.to_string()));
            }
        };
        let permit = self.work.message(MESSAGE_WAIT_TIMEOUT).await?;
        let workspace = std::env::temp_dir().join(format!("vozen-stt-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&workspace)
            .await
            .map_err(|_| TranscriptionError::Processing)?;
        let input = workspace.join("input.audio");
        let wav = workspace.join("output.wav");
        let result = self.run_pipeline(&url, &input, &wav, limits).await;
        let _ = tokio::fs::remove_dir_all(&workspace).await;
        drop(permit);
        result
    }

    /// Starts loading the model without waiting for it.
    #[cfg(feature = "voice-driver")]
    pub fn prewarm(&self) {
        let sidecar = self.sidecar.clone();
        tokio::spawn(async move { sidecar.prewarm().await });
    }

    /// Waits for the turn of a live sentence, which goes before every waiting voice message. The
    /// wait can take minutes, so check consent again before using the turn.
    #[cfg(feature = "voice-driver")]
    pub async fn live_turn(&self) -> Result<OwnedSemaphorePermit, TranscriptionError> {
        self.work.live(LIVE_WAIT_TIMEOUT).await
    }

    /// Transcribes one bounded, consented live utterance captured by Songbird. The input format
    /// matches Node's receiver exactly: signed little-endian 16-bit PCM, 48 kHz, stereo. The raw
    /// buffer is converted to the same 24 kHz mono WAV used by attachment transcription and is
    /// removed together with the WAV before this method returns.
    #[cfg(feature = "voice-driver")]
    pub async fn transcribe_pcm(
        &self,
        turn: OwnedSemaphorePermit,
        pcm: &[i16],
        duration_ms: u64,
        language: SpokenLanguage<'_>,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        let max_samples = LIVE_PCM_SAMPLE_RATE
            .saturating_mul(LIVE_PCM_CHANNELS)
            .saturating_mul(LIVE_MAX_SECONDS);
        if pcm.is_empty() || pcm.len() > max_samples {
            return Err(TranscriptionError::Rejected("duration".into()));
        }
        let workspace = std::env::temp_dir().join(format!("vozen-stt-live-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&workspace)
            .await
            .map_err(|_| processing_failed("temp_files"))?;
        let raw = workspace.join("input.raw");
        let wav = workspace.join("output.wav");
        let result = self
            .run_pcm_pipeline(pcm, duration_ms, language, &raw, &wav)
            .await;
        let _ = tokio::fs::remove_dir_all(&workspace).await;
        drop(turn);
        result
    }

    #[cfg(feature = "voice-driver")]
    async fn run_pcm_pipeline(
        &self,
        pcm: &[i16],
        duration_ms: u64,
        language: SpokenLanguage<'_>,
        raw: &Path,
        wav: &Path,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        let mut bytes = Vec::with_capacity(pcm.len().saturating_mul(2));
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let mut file = tokio::fs::File::create(raw)
            .await
            .map_err(|_| processing_failed("temp_files"))?;
        file.write_all(&bytes)
            .await
            .map_err(|_| processing_failed("temp_files"))?;
        file.flush()
            .await
            .map_err(|_| processing_failed("temp_files"))?;
        let status = timeout(
            FFMPEG_TIMEOUT,
            media_command(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "s16le",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-i",
                ])
                .arg(raw)
                .args(["-ar", "24000", "-ac", "1", "-c:a", "pcm_s16le", "-f", "wav"])
                .arg(wav)
                .arg("-y")
                .output(),
        )
        .await
        .map_err(|_| processing_failed("ffmpeg"))?
        .map_err(|_| processing_failed("ffmpeg"))?;
        if !status.status.success() {
            return Err(processing_failed("ffmpeg"));
        }
        let duration_ms = duration_ms.min((LIVE_MAX_SECONDS as u64) * 1_000);
        let audio = Duration::from_millis(duration_ms);
        // The smallest beam: live speech has to keep up with the people talking.
        let mut transcript = self
            .sidecar
            .transcribe_with_language(wav, language, audio, Some(1))
            .await?;
        transcript.duration_ms = duration_ms;
        Ok(transcript)
    }

    async fn run_pipeline(
        &self,
        url: &reqwest::Url,
        input: &Path,
        wav: &Path,
        limits: AttachmentTranscriptionLimits,
    ) -> Result<AttachmentTranscript, TranscriptionError> {
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| TranscriptionError::Processing)?;
        if !response.status().is_success() {
            return Err(TranscriptionError::Processing);
        }
        if response
            .content_length()
            .is_some_and(|size| size > limits.max_bytes)
        {
            return Err(TranscriptionError::Rejected("size".into()));
        }
        let mut file = tokio::fs::File::create(input)
            .await
            .map_err(|_| TranscriptionError::Processing)?;
        let mut received = 0u64;
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| TranscriptionError::Processing)?
        {
            received = received.saturating_add(chunk.len() as u64);
            if received > limits.max_bytes {
                return Err(TranscriptionError::Rejected("size".into()));
            }
            file.write_all(&chunk)
                .await
                .map_err(|_| TranscriptionError::Processing)?;
        }
        if received == 0 {
            return Err(TranscriptionError::Rejected("size".into()));
        }
        file.flush()
            .await
            .map_err(|_| TranscriptionError::Processing)?;
        let status = timeout(
            FFMPEG_TIMEOUT,
            media_command(&self.ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(input)
                .args([
                    "-t",
                    &(limits.max_seconds + 1).to_string(),
                    "-ar",
                    "24000",
                    "-ac",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                    "-f",
                    "wav",
                ])
                .arg(wav)
                .arg("-y")
                .output(),
        )
        .await
        .map_err(|_| TranscriptionError::Processing)?
        .map_err(|_| TranscriptionError::Processing)?;
        if !status.status.success() {
            return Err(TranscriptionError::Processing);
        }
        let size = tokio::fs::metadata(wav)
            .await
            .map_err(|_| TranscriptionError::Processing)?
            .len();
        let duration = size.saturating_sub(44) as f64 / 48_000.0;
        if !within_attachment_duration(duration, limits.max_seconds) {
            return Err(TranscriptionError::Rejected("duration".into()));
        }
        let audio = Duration::from_secs_f64(duration);
        let mut transcript = self.sidecar.transcribe(wav, audio).await?;
        transcript.duration_ms = (duration * 1_000.0).round() as u64;
        Ok(transcript)
    }
}
