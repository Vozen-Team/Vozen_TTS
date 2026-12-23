//! Voice effects: one short ffmpeg pass over finished speech.
//!
//! The result is stored beside the clean WAV, so the eviction and the retention of that cache
//! directory cover it too.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use tokio::{process::Command, sync::Semaphore, time::timeout};
use uuid::Uuid;
use vozen_core::SpeechEffect;

use super::{
    DEFAULT_MAX_CACHE_FILES, TtsError, evict_cache_files, non_empty_file, parse_wav, touch_cached,
};

/// Includes the wait for a free slot: the caller plays the clean voice when this runs out.
const EFFECT_TIMEOUT: Duration = Duration::from_secs(5);
const EFFECT_CONCURRENCY: usize = 3;

#[derive(Clone)]
pub struct VoiceEffects {
    ffmpeg: PathBuf,
    permits: Arc<Semaphore>,
}

impl VoiceEffects {
    #[must_use]
    pub fn new(ffmpeg: impl Into<PathBuf>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            permits: Arc::new(Semaphore::new(EFFECT_CONCURRENCY)),
        }
    }

    /// Returns a WAV with the effect applied to `clean`, which itself stays as it is.
    pub async fn apply(&self, clean: &Path, effect: SpeechEffect) -> Result<PathBuf, TtsError> {
        let (Some(directory), Some(name)) = (
            clean.parent(),
            clean.file_stem().and_then(|name| name.to_str()),
        ) else {
            return Err(TtsError::Effect);
        };
        let destination = directory.join(format!("{name}_{effect:?}.wav"));
        if non_empty_file(&destination).await? {
            touch_cached(&destination).await;
            return Ok(destination);
        }
        let temporary = directory.join(format!(".{}.wav", Uuid::new_v4()));
        let mut result = timeout(EFFECT_TIMEOUT, self.render(clean, &temporary, effect))
            .await
            .unwrap_or(Err(TtsError::EffectTimeout));
        if result.is_ok() {
            result = tokio::fs::rename(&temporary, &destination)
                .await
                .map_err(TtsError::Io);
        }
        // The temporary is a dot-file that eviction skips, so every failure must remove it here.
        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error);
        }
        let _ = evict_cache_files(directory, &destination, DEFAULT_MAX_CACHE_FILES).await;
        Ok(destination)
    }

    async fn render(
        &self,
        clean: &Path,
        output: &Path,
        effect: SpeechEffect,
    ) -> Result<(), TtsError> {
        let _permit = self.permits.acquire().await.map_err(|_| TtsError::Effect)?;
        let wav = tokio::fs::read(clean).await?;
        let sample_rate = parse_wav(&wav)?.format.sample_rate;
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(clean)
            .args(["-af", &effect_filter(effect, sample_rate)])
            .args(["-ar", &sample_rate.to_string()])
            .args(["-ac", "1", "-c:a", "pcm_s16le", "-f", "wav"])
            .arg(output)
            .arg("-y")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let status = command.status().await.map_err(TtsError::Io)?;
        if !status.success() || !non_empty_file(output).await? {
            return Err(TtsError::Effect);
        }
        Ok(())
    }
}

/// The pitch filters replay the samples at another rate and resample them back, so they need the
/// rate of this WAV: Piper produces 22050 Hz, Kokoro and OpenAI 24000 Hz.
fn effect_filter(effect: SpeechEffect, sample_rate: u32) -> String {
    let pitch = |factor: &str, tempo: &str| {
        format!("asetrate={sample_rate}*{factor},aresample={sample_rate},atempo={tempo}")
    };
    match effect {
        SpeechEffect::Robot => "tremolo=f=30:d=0.7,aecho=0.8:0.88:6:0.5".to_owned(),
        SpeechEffect::Echo => "aecho=0.8:0.9:500:0.4".to_owned(),
        SpeechEffect::Deep => pitch("0.82", "1.22"),
        SpeechEffect::Chipmunk => pitch("1.5", "0.667"),
        SpeechEffect::Radio => "highpass=f=400,lowpass=f=3000,volume=1.4".to_owned(),
        SpeechEffect::Phone => "highpass=f=500,lowpass=f=3400".to_owned(),
        SpeechEffect::Underwater => "lowpass=f=500,aecho=0.8:0.9:120:0.4".to_owned(),
        SpeechEffect::Demon => pitch("0.75", "1.1") + ",aecho=0.8:0.9:70:0.4",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::silence_wav;

    async fn cache_with_clean_speech() -> (PathBuf, PathBuf) {
        let directory = std::env::temp_dir().join(format!("vozen-effects-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.expect("cache");
        let clean = directory.join("speech.wav");
        tokio::fs::write(&clean, silence_wav(10))
            .await
            .expect("clean speech");
        (directory, clean)
    }

    #[test]
    fn pitch_filters_use_the_wav_sample_rate() {
        assert_eq!(
            effect_filter(SpeechEffect::Deep, 24_000),
            "asetrate=24000*0.82,aresample=24000,atempo=1.22"
        );
        assert_eq!(
            effect_filter(SpeechEffect::Demon, 22_050),
            "asetrate=22050*0.75,aresample=22050,atempo=1.1,aecho=0.8:0.9:70:0.4"
        );
    }

    #[tokio::test]
    async fn a_failed_effect_leaves_only_the_clean_speech_behind() {
        let (directory, clean) = cache_with_clean_speech().await;
        let effects = VoiceEffects::new(directory.join("no-ffmpeg"));

        assert!(effects.apply(&clean, SpeechEffect::Echo).await.is_err());
        let files = std::fs::read_dir(&directory)
            .expect("cache")
            .map(|entry| entry.expect("entry").path())
            .collect::<Vec<_>>();
        assert_eq!(files, [clean]);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn an_effect_is_rendered_once_beside_the_clean_speech() {
        use std::os::unix::fs::PermissionsExt;

        let (directory, clean) = cache_with_clean_speech().await;
        let ffmpeg = directory.join("ffmpeg");
        // The output is the argument before the final `-y`.
        let script = "#!/bin/sh\nwhile [ $# -gt 2 ]; do shift; done\nprintf effect > \"$1\"\n";
        std::fs::write(&ffmpeg, script).expect("test executable");
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
            .expect("executable permission");
        let effects = VoiceEffects::new(&ffmpeg);

        let robot = effects
            .apply(&clean, SpeechEffect::Robot)
            .await
            .expect("robot speech");
        assert_eq!(robot, directory.join("speech_Robot.wav"));
        assert_eq!(std::fs::read(&robot).expect("robot speech"), b"effect");
        assert_eq!(
            std::fs::read(&clean).expect("clean speech"),
            silence_wav(10)
        );

        std::fs::remove_file(&ffmpeg).expect("remove executable");
        assert_eq!(
            effects
                .apply(&clean, SpeechEffect::Robot)
                .await
                .expect("cached speech"),
            robot
        );
        assert!(effects.apply(&clean, SpeechEffect::Echo).await.is_err());
        let _ = std::fs::remove_dir_all(directory);
    }
}
