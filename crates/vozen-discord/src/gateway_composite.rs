//! Composition for independently promoted gateway slices.
//!
//! Each slice still validates and claims only its own Discord events. Dispatching all sinks is
//! safe because a handler must leave unpromoted events untouched; this allows private exports to
//! be promoted without coupling them to in-call Songbird playback.
//!
//! Every sink receives every event, in order, even when an earlier sink fails: one feature's
//! transient error (for example a failed game-thread post) must not stop another feature from
//! seeing the same event (for example live transcription releasing its slot when the bot leaves).
//! The composite still reports a failure to its caller when any sink failed.
//!
//! It is also the one place that sees a whole command, so an optional observer counts it here.

use std::sync::Arc;

use async_trait::async_trait;
use serenity::{
    client::Context,
    model::{application::Interaction, gateway::ShardInfo},
};

use crate::{
    GatewayEventDispatchError, GatewayEventSink, command_observer::CommandObserver,
    command_outcome::trace_command,
};

pub struct CompositeGatewayEventSink {
    sinks: Vec<Arc<dyn GatewayEventSink>>,
    observer: Option<Arc<dyn CommandObserver>>,
}

impl CompositeGatewayEventSink {
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn GatewayEventSink>>) -> Self {
        Self {
            sinks,
            observer: None,
        }
    }

    #[must_use]
    pub fn with_command_observer(mut self, observer: Arc<dyn CommandObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Runs one dispatch. Only a command is observed: not its autocomplete, a button or a form.
    async fn observed(
        &self,
        interaction: &Interaction,
        dispatch: impl Future<Output = Result<(), GatewayEventDispatchError>> + Send,
    ) -> Result<(), GatewayEventDispatchError> {
        let (Some(observer), Interaction::Command(command)) = (&self.observer, interaction) else {
            return dispatch.await;
        };
        let (result, outcome) = trace_command(dispatch).await;
        let (observer, command) = (observer.clone(), command.clone());
        // The reply is already out and nobody waits for this, so it cannot delay or change it.
        tokio::task::spawn_blocking(move || {
            if observer.record(&command, outcome).is_err() {
                eprintln!("[command-usage] a command was not counted");
            }
        });
        result
    }
}

fn failure_line(hook: &str, sink: &str) -> String {
    format!("[gateway] sink {sink} failed in {hook}")
}

/// Records one sink's result without stopping the dispatch. Errors are content-free, so only the
/// hook name and the sink name are logged.
fn note(
    hook: &'static str,
    sink: &dyn GatewayEventSink,
    result: Result<(), GatewayEventDispatchError>,
    failed: &mut bool,
) {
    if result.is_err() {
        eprintln!("{}", failure_line(hook, sink.name()));
        *failed = true;
    }
}

fn settle(failed: bool) -> Result<(), GatewayEventDispatchError> {
    if failed {
        Err(GatewayEventDispatchError)
    } else {
        Ok(())
    }
}

#[async_trait]
impl GatewayEventSink for CompositeGatewayEventSink {
    async fn on_ready(&self, context: Context) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_ready(context.clone()).await;
            note("on_ready", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_ready_guilds(
        &self,
        shard: ShardInfo,
        guild_ids: &[String],
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_ready_guilds(shard, guild_ids).await;
            note("on_ready_guilds", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_entitlement_change(
        &self,
        context: Context,
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_entitlement_change(context.clone()).await;
            note("on_entitlement_change", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_guild_create(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_guild_create(guild_id).await;
            note("on_guild_create", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_guild_create_details(
        &self,
        context: Context,
        guild: serenity::model::guild::Guild,
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink
                .on_guild_create_details(context.clone(), guild.clone())
                .await;
            note(
                "on_guild_create_details",
                sink.as_ref(),
                result,
                &mut failed,
            );
        }
        settle(failed)
    }

    async fn on_message(
        &self,
        context: Context,
        message: serenity::model::channel::Message,
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_message(context.clone(), message.clone()).await;
            note("on_message", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_interaction(
        &self,
        context: Context,
        interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        self.observed(&interaction, async {
            let mut failed = false;
            for sink in &self.sinks {
                let result = sink
                    .on_interaction(context.clone(), interaction.clone())
                    .await;
                note("on_interaction", sink.as_ref(), result, &mut failed);
            }
            settle(failed)
        })
        .await
    }

    async fn on_voice_state_update(
        &self,
        context: Context,
        old: Option<serenity::model::voice::VoiceState>,
        new: serenity::model::voice::VoiceState,
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink
                .on_voice_state_update(context.clone(), old.clone(), new.clone())
                .await;
            note("on_voice_state_update", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_guild_role_delete(
        &self,
        guild_id: &str,
        role_id: &str,
    ) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_guild_role_delete(guild_id, role_id).await;
            note("on_guild_role_delete", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }

    async fn on_guild_delete(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        let mut failed = false;
        for sink in &self.sinks {
            let result = sink.on_guild_delete(guild_id).await;
            note("on_guild_delete", sink.as_ref(), result, &mut failed);
        }
        settle(failed)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use serenity::model::application::CommandInteraction;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use vozen_store::{CommandFailure, CommandOutcome, CommandRefusal};

    use super::*;
    use crate::{VoiceResponseLocalizer, note_command_outcome};

    struct Recorder {
        fails: bool,
        calls: AtomicUsize,
    }

    impl Recorder {
        fn new(fails: bool) -> Arc<Self> {
            Arc::new(Self {
                fails,
                calls: AtomicUsize::new(0),
            })
        }

        fn result(&self) -> Result<(), GatewayEventDispatchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fails {
                Err(GatewayEventDispatchError)
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl GatewayEventSink for Recorder {
        async fn on_guild_create(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
            self.result()
        }

        async fn on_message(
            &self,
            _context: Context,
            _message: serenity::model::channel::Message,
        ) -> Result<(), GatewayEventDispatchError> {
            Ok(())
        }

        async fn on_interaction(
            &self,
            _context: Context,
            _interaction: Interaction,
        ) -> Result<(), GatewayEventDispatchError> {
            Ok(())
        }

        async fn on_guild_delete(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
            self.result()
        }
    }

    #[tokio::test]
    async fn a_failing_sink_does_not_hide_the_event_from_later_sinks() {
        let failing = Recorder::new(true);
        let later = Recorder::new(false);
        let composite = CompositeGatewayEventSink::new(vec![
            failing.clone() as Arc<dyn GatewayEventSink>,
            later.clone(),
        ]);
        assert!(composite.on_guild_delete("1").await.is_err());
        assert!(composite.on_guild_create("1").await.is_err());
        assert_eq!(failing.calls.load(Ordering::SeqCst), 2);
        assert_eq!(later.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_sink_is_reported_by_name() {
        let sink: Arc<dyn GatewayEventSink> = Recorder::new(true);
        let line = failure_line("on_interaction", sink.name());
        assert!(line.contains("gateway_composite"), "{line}");
        assert!(
            line.ends_with("Recorder failed in on_interaction"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn the_composite_succeeds_when_every_sink_succeeds() {
        let first = Recorder::new(false);
        let second = Recorder::new(false);
        let composite = CompositeGatewayEventSink::new(vec![
            first.clone() as Arc<dyn GatewayEventSink>,
            second.clone(),
        ]);
        assert!(composite.on_guild_delete("1").await.is_ok());
        assert_eq!(second.calls.load(Ordering::SeqCst), 1);
    }

    type Counted = (String, CommandOutcome);

    struct Counter {
        answer: fn() -> Result<(), GatewayEventDispatchError>,
        counted: UnboundedSender<Counted>,
    }

    impl CommandObserver for Counter {
        fn record(
            &self,
            command: &CommandInteraction,
            outcome: CommandOutcome,
        ) -> Result<(), GatewayEventDispatchError> {
            self.counted
                .send((command.data.name.clone(), outcome))
                .expect("receiver");
            (self.answer)()
        }
    }

    fn counting_composite(
        answer: fn() -> Result<(), GatewayEventDispatchError>,
    ) -> (CompositeGatewayEventSink, UnboundedReceiver<Counted>) {
        let (counted, receiver) = unbounded_channel();
        let composite = CompositeGatewayEventSink::new(Vec::new())
            .with_command_observer(Arc::new(Counter { answer, counted }));
        (composite, receiver)
    }

    fn command(name: &str) -> CommandInteraction {
        serde_json::from_value(serde_json::json!({
            "id": "1", "application_id": "1", "channel_id": "3", "guild_id": "2",
            "data": {"id": "1", "name": name, "type": 1, "options": []},
            "user": {"id": "4", "username": "user", "discriminator": "0"},
            "token": "token", "version": 1, "locale": "en-US", "entitlements": [],
            "attachment_size_limit": 0
        }))
        .expect("command")
    }

    fn button() -> Interaction {
        let button = r#"{
            "id": "1", "application_id": "1", "channel_id": "3", "guild_id": "2",
            "data": {"custom_id": "button", "component_type": 2},
            "user": {"id": "4", "username": "user", "discriminator": "0"},
            "token": "token", "version": 1, "locale": "en-US", "entitlements": [],
            "attachment_size_limit": 0,
            "message": {
                "id": "5", "channel_id": "3", "content": "", "type": 0,
                "author": {"id": "4", "username": "user", "discriminator": "0"},
                "timestamp": "2026-01-01T00:00:00Z", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false
            }
        }"#;
        Interaction::Component(serde_json::from_str(button).expect("button"))
    }

    /// Renders a text the way a handler does.
    fn answer_with(key: &str) {
        let text = VoiceResponseLocalizer::from_generated_contract()
            .expect("catalog")
            .render_key(key, None, None, &BTreeMap::new());
        assert!(text.is_some(), "{key}");
    }

    #[tokio::test]
    async fn a_command_is_counted_with_the_worst_outcome_of_its_answers() {
        let refused = CommandOutcome::Refused(CommandRefusal::Cooldown);
        let internal = CommandOutcome::Failed(CommandFailure::Internal);
        let voice = CommandOutcome::Failed(CommandFailure::Voice);
        let runs: [(&[&str], bool, CommandOutcome); 8] = [
            (&["tts.queued"], false, CommandOutcome::Ok),
            (&["tts.tooFast"], false, refused),
            (&["tts.tooFast", "tts.queued", "tts.busy"], false, refused),
            (&["tts.tooFast", "cast.failed"], false, voice),
            (&["cast.failed", "tts.tooFast"], false, voice),
            (&[], true, internal),
            (&["tts.tooFast"], true, internal),
            (&["cast.failed"], true, voice),
        ];
        for (keys, fails, expected) in runs {
            let (composite, mut counted) = counting_composite(|| Ok(()));
            let result = composite
                .observed(&Interaction::Command(command("tts")), async {
                    for key in keys {
                        answer_with(key);
                    }
                    settle(fails)
                })
                .await;
            assert_eq!(result.is_err(), fails);
            assert_eq!(
                counted.recv().await,
                Some(("tts".to_owned(), expected)),
                "{keys:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_handler_can_report_an_outcome_that_no_catalogue_text_shows() {
        let (composite, mut counted) = counting_composite(|| Ok(()));
        let timeout = CommandOutcome::Failed(CommandFailure::Timeout);
        composite
            .observed(&Interaction::Command(command("setup")), async {
                note_command_outcome(timeout);
                Ok(())
            })
            .await
            .expect("reply");
        assert_eq!(counted.recv().await, Some(("setup".to_owned(), timeout)));
    }

    #[tokio::test]
    async fn buttons_and_autocomplete_are_not_counted() {
        let (composite, mut counted) = counting_composite(|| Ok(()));
        for interaction in [
            button(),
            Interaction::Autocomplete(command("sound")),
            Interaction::Command(command("join")),
        ] {
            composite
                .observed(&interaction, async {
                    answer_with("tts.tooFast");
                    Ok(())
                })
                .await
                .expect("answer");
        }
        // The channel closes when the last count is done, so nothing can still be on its way.
        drop(composite);
        let mut names = Vec::new();
        while let Some((name, _)) = counted.recv().await {
            names.push(name);
        }
        assert_eq!(names, ["join"]);
    }

    #[tokio::test]
    async fn a_broken_observer_never_changes_the_answer_of_a_command() {
        let broken: [fn() -> Result<(), GatewayEventDispatchError>; 2] =
            [|| Err(GatewayEventDispatchError), || panic!("synthetic")];
        for answer in broken {
            let (composite, mut counted) = counting_composite(answer);
            let interaction = Interaction::Command(command("join"));
            for fails in [false, true] {
                let result = composite
                    .observed(&interaction, async { settle(fails) })
                    .await;
                assert_eq!(result.is_err(), fails);
                assert!(counted.recv().await.is_some());
            }
        }
    }
}
