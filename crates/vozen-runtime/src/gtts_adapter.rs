//! Discord-facing adapter for the opt-in Rust gTTS engine.

use std::{path::PathBuf, sync::Arc, time::Instant};

use async_trait::async_trait;
use vozen_core::{RuntimeMetrics, SynthRequest, SynthesisEngine};
use vozen_discord::{CommandSpeechSynthesizer, CommandSynthesisError};
use vozen_tts::{GttsEngine, GttsOptions, gtts_supports};

#[derive(Clone)]
pub struct GttsCommandSynthesizer {
    engine: Arc<GttsEngine>,
    metrics: Arc<RuntimeMetrics>,
}

pub struct GttsWithPiperFallback {
    primary: Arc<dyn CommandSpeechSynthesizer>,
    fallback: Arc<dyn CommandSpeechSynthesizer>,
    metrics: Arc<RuntimeMetrics>,
}

impl GttsWithPiperFallback {
    #[must_use]
    pub fn new_with_metrics(
        primary: Arc<dyn CommandSpeechSynthesizer>,
        fallback: Arc<dyn CommandSpeechSynthesizer>,
        metrics: Arc<RuntimeMetrics>,
    ) -> Self {
        Self {
            primary,
            fallback,
            metrics,
        }
    }
}

impl GttsCommandSynthesizer {
    pub fn production(
        ffmpeg: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        metrics: Arc<RuntimeMetrics>,
    ) -> Result<Self, CommandSynthesisError> {
        let engine = GttsEngine::new(GttsOptions::production(ffmpeg, cache_dir))
            .map_err(|_| CommandSynthesisError)?;
        Ok(Self {
            engine: Arc::new(engine),
            metrics,
        })
    }
}

#[async_trait]
impl CommandSpeechSynthesizer for GttsCommandSynthesizer {
    fn provider(&self) -> vozen_store::OperationalProvider {
        vozen_store::OperationalProvider::Gtts
    }

    async fn synthesize(&self, request: &SynthRequest) -> Result<PathBuf, CommandSynthesisError> {
        if !matches!(request.engine, SynthesisEngine::Default) {
            return Err(CommandSynthesisError);
        }
        let started = Instant::now();
        let result = self.engine.synth(request).await;
        self.metrics
            .record_synth_latency_ms(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        if let Err(error) = &result {
            self.metrics.record_synth_error();
            // Keep provider diagnostics in the container log while returning the same
            // content-free error contract as the other adapters.
            eprintln!("[tts:gtts] synthesis failed: {error}");
        }
        result.map_err(|_| CommandSynthesisError)
    }
}

#[async_trait]
impl CommandSpeechSynthesizer for GttsWithPiperFallback {
    async fn synthesize(&self, request: &SynthRequest) -> Result<PathBuf, CommandSynthesisError> {
        self.synthesize_measured(request)
            .await
            .map(|(path, _)| path)
            .map_err(|(error, _)| error)
    }

    async fn synthesize_measured(
        &self,
        request: &SynthRequest,
    ) -> Result<
        (PathBuf, vozen_store::OperationalProvider),
        (CommandSynthesisError, vozen_store::OperationalProvider),
    > {
        let mut piper_request = request.clone();
        piper_request.engine = SynthesisEngine::Piper;
        if only_piper_has_the_accent(request) {
            if let Ok(spoken) = self.fallback.synthesize_measured(&piper_request).await {
                return Ok(spoken);
            }
            self.metrics.record_synth_fallback();
            eprintln!("[tts:gtts] Piper failed; using Google with a Brazilian accent");
            return self.primary.synthesize_measured(request).await;
        }
        if google_can_speak(request) {
            if let Ok(spoken) = self.primary.synthesize_measured(request).await {
                return Ok(spoken);
            }
            self.metrics.record_synth_fallback();
            eprintln!("[tts:gtts] using Piper fallback");
        }
        self.fallback.synthesize_measured(&piper_request).await
    }
}

/// Google reads all Portuguese with a Brazilian accent, so a voice from Portugal is only heard
/// through Piper. The `-google-` name has no Piper model behind it.
fn only_piper_has_the_accent(request: &SynthRequest) -> bool {
    let from_portugal =
        |model: &str| model.starts_with("pt_PT-") && !model.ends_with("-google-medium");
    request.asset_path.is_none()
        && (from_portugal(&request.model)
            || request
                .segments
                .iter()
                .flatten()
                .any(|segment| from_portugal(&segment.model)))
}

/// One segment in a language Google does not have fails the whole request, so such a message goes
/// to Piper at once. That is its normal route, not a provider failure. Assets are not synthesized.
fn google_can_speak(request: &SynthRequest) -> bool {
    request.asset_path.is_some()
        || (gtts_supports(&request.model)
            && request
                .segments
                .iter()
                .flatten()
                .all(|segment| gtts_supports(&segment.model)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(engine: SynthesisEngine) -> SynthRequest {
        SynthRequest {
            text: "hello".into(),
            model: "en_US-amy-medium".into(),
            asset_path: None,
            speed: 1.0,
            engine,
            gcloud_budget: None,
            segments: None,
            single_voice: None,
            emphasis_source: None,
            lead_silence_ms: 0,
            effect: None,
        }
    }

    #[test]
    fn provider_adapter_is_only_the_default_route() {
        assert!(matches!(
            request(SynthesisEngine::Default).engine,
            SynthesisEngine::Default
        ));
        assert!(matches!(
            request(SynthesisEngine::Piper).engine,
            SynthesisEngine::Piper
        ));
    }

    /// Returns the provider that spoke `request` and the fallbacks and errors it left behind.
    async fn spoken_by(request: &SynthRequest) -> (vozen_store::OperationalProvider, u64, u64) {
        struct Provider(vozen_store::OperationalProvider);
        #[async_trait]
        impl CommandSpeechSynthesizer for Provider {
            fn provider(&self) -> vozen_store::OperationalProvider {
                self.0
            }
            async fn synthesize(
                &self,
                request: &SynthRequest,
            ) -> Result<PathBuf, CommandSynthesisError> {
                let expected = if self.0 == vozen_store::OperationalProvider::Piper {
                    SynthesisEngine::Piper
                } else {
                    SynthesisEngine::Default
                };
                assert_eq!(request.engine, expected);
                Ok("speech.wav".into())
            }
        }

        let metrics = Arc::new(RuntimeMetrics::default());
        let router = GttsWithPiperFallback::new_with_metrics(
            Arc::new(Provider(vozen_store::OperationalProvider::Gtts)),
            Arc::new(Provider(vozen_store::OperationalProvider::Piper)),
            metrics.clone(),
        );
        let (_, provider) = router.synthesize_measured(request).await.expect("speech");
        let counters = metrics.snapshot();
        (provider, counters.synth_fallbacks, counters.synth_errors)
    }

    #[tokio::test]
    async fn unsupported_google_languages_go_straight_to_piper() {
        use vozen_store::OperationalProvider as Provider;

        for model in [
            "fa_IR-amir-medium",
            "ka_GE-natia-medium",
            "kk_KZ-google-medium",
            "lb_LU-marylux-medium",
            "sl_SI-artur-medium",
        ] {
            let mut unsupported = request(SynthesisEngine::Default);
            unsupported.model = model.into();
            assert_eq!(spoken_by(&unsupported).await, (Provider::Piper, 0, 0));
        }
        assert_eq!(
            spoken_by(&request(SynthesisEngine::Default)).await,
            (Provider::Gtts, 0, 0)
        );
    }

    #[tokio::test]
    async fn one_unsupported_segment_sends_the_whole_message_straight_to_piper() {
        use vozen_store::OperationalProvider as Provider;

        let segment = |model: &str| vozen_core::SpeechSegment {
            text: "part".into(),
            model: model.into(),
        };
        let mut mixed = request(SynthesisEngine::Default);
        mixed.segments = Some(vec![
            segment("en_US-amy-medium"),
            segment("sl_SI-artur-medium"),
        ]);
        assert_eq!(spoken_by(&mixed).await, (Provider::Piper, 0, 0));

        mixed.asset_path = Some("curated-clip.wav".into());
        assert_eq!(spoken_by(&mixed).await, (Provider::Gtts, 0, 0));

        mixed.asset_path = None;
        mixed.segments = Some(vec![
            segment("en_US-amy-medium"),
            segment("pt_PT-google-medium"),
        ]);
        assert_eq!(spoken_by(&mixed).await, (Provider::Gtts, 0, 0));
    }

    #[tokio::test]
    async fn the_voice_from_portugal_is_spoken_by_piper_before_google() {
        use vozen_store::OperationalProvider as Provider;

        let mut portuguese = request(SynthesisEngine::Default);
        for (model, provider) in [
            ("pt_PT-tugao-medium", Provider::Piper),
            ("pt_PT-google-medium", Provider::Gtts),
            ("pt_BR-faber-medium", Provider::Gtts),
        ] {
            portuguese.model = model.into();
            assert_eq!(spoken_by(&portuguese).await, (provider, 0, 0), "{model}");
        }

        let mut mixed = request(SynthesisEngine::Default);
        mixed.segments = Some(vec![
            vozen_core::SpeechSegment {
                text: "by the way".into(),
                model: "en_US-amy-medium".into(),
            },
            vozen_core::SpeechSegment {
                text: "olá".into(),
                model: "pt_PT-tugao-medium".into(),
            },
        ]);
        assert_eq!(spoken_by(&mixed).await, (Provider::Piper, 0, 0));
        mixed.asset_path = Some("curated-clip.wav".into());
        assert_eq!(spoken_by(&mixed).await, (Provider::Gtts, 0, 0));
    }

    #[tokio::test]
    async fn a_failing_voice_from_portugal_is_read_by_google() {
        struct Google;
        #[async_trait]
        impl CommandSpeechSynthesizer for Google {
            async fn synthesize(
                &self,
                request: &SynthRequest,
            ) -> Result<PathBuf, CommandSynthesisError> {
                assert_eq!(request.engine, SynthesisEngine::Default);
                Ok("google.wav".into())
            }
        }

        let metrics = Arc::new(RuntimeMetrics::default());
        let router = GttsWithPiperFallback::new_with_metrics(
            Arc::new(Google),
            Arc::new(Failing),
            metrics.clone(),
        );
        let mut portuguese = request(SynthesisEngine::Default);
        portuguese.model = "pt_PT-tugao-medium".into();
        assert_eq!(
            router.synthesize(&portuguese).await.expect("speech"),
            PathBuf::from("google.wav")
        );
        assert_eq!(metrics.snapshot().synth_fallbacks, 1);
    }

    struct Failing;
    #[async_trait]
    impl CommandSpeechSynthesizer for Failing {
        async fn synthesize(
            &self,
            _request: &SynthRequest,
        ) -> Result<PathBuf, CommandSynthesisError> {
            Err(CommandSynthesisError)
        }
    }

    #[tokio::test]
    async fn failed_default_provider_uses_piper_fallback() {
        struct Successful;
        #[async_trait]
        impl CommandSpeechSynthesizer for Successful {
            fn provider(&self) -> vozen_store::OperationalProvider {
                vozen_store::OperationalProvider::Piper
            }
            async fn synthesize(
                &self,
                request: &SynthRequest,
            ) -> Result<PathBuf, CommandSynthesisError> {
                assert_eq!(request.engine, SynthesisEngine::Piper);
                Ok("piper.wav".into())
            }
        }

        let metrics = Arc::new(RuntimeMetrics::default());
        let fallback = GttsWithPiperFallback::new_with_metrics(
            Arc::new(Failing),
            Arc::new(Successful),
            metrics.clone(),
        );
        let output = fallback
            .synthesize_measured(&request(SynthesisEngine::Default))
            .await
            .expect("fallback synthesis");
        assert_eq!(
            output,
            (
                PathBuf::from("piper.wav"),
                vozen_store::OperationalProvider::Piper
            )
        );
        assert_eq!(metrics.snapshot().synth_fallbacks, 1);
    }
}
