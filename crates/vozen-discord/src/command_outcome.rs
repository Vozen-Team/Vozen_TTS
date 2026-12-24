//! Finds out how one command ended from the texts it rendered.
//!
//! The handlers answer a refusal with `Ok(())` and a catalogue text, so the text is the only sign
//! that every feature shares. While a command runs, the localizer reports each key here. Nothing
//! but the outcome is kept: no text, no option value and no user.

use std::cell::Cell;

use vozen_store::{CommandFailure, CommandOutcome, CommandRefusal};

use crate::{CoreVoiceResponse, GatewayEventDispatchError};

/// Every key that tells somebody "no". A key that is in neither table is an answer, also when it
/// says that a list is empty or adds a note to a command that worked.
const REFUSALS: &[(CommandRefusal, &[&str])] = &[
    (
        CommandRefusal::MissingPermission,
        &[
            "error.needManageGuild",
            "grant.denied",
            "premium.needManageGuild",
            "stt.noManage",
            "wizard.roleRequired",
        ],
    ),
    (
        CommandRefusal::BotPermission,
        &[
            "config.channelNoAccess",
            "join.missingPerms",
            "wizard.createdUnreadable",
        ],
    ),
    (
        CommandRefusal::NotInCall,
        &[
            "cast.nobodyInCall",
            "game.start.needVoice",
            "join.needVoiceChannel",
            "queue.joinCall",
            "shutup.notInVoice",
            "skip.notInVoice",
            "stt.notInVoice",
            "tts.notInVoice",
            "voice.notInVoice",
            "wizard.needJoin",
        ],
    ),
    (
        CommandRefusal::OtherCall,
        &["wizard.boundCall", "wizard.otherCall"],
    ),
    (
        CommandRefusal::WrongPlace,
        &[
            "birthday.guildOnly",
            "stt.guildOnly",
            "stt.noChannel",
            "translation.guildOnly",
            "wizard.reopen",
        ],
    ),
    (
        CommandRefusal::Premium,
        &[
            "game.start.premiumLocked",
            "premium.noPass",
            "rizz.locked",
            "stt.consentNotEligible",
            "stt.notPremium",
            "stt.speakerNotEligible",
            "voice.effect.locked",
            "voice.engine.kokoroLocked",
        ],
    ),
    (
        CommandRefusal::Limit,
        &[
            "cast.tooMany",
            "config.blockLimit",
            "premium.noSeats",
            "pron.limitHit",
            "spron.limitHit",
            "stt.dailyLimit",
            "transcribe.tooLarge",
            "transcribe.tooLong",
            "translation.quota",
            "translation.quotaServer",
            "ttsFile.tooLong",
            "voice.favorite.full",
        ],
    ),
    (CommandRefusal::Cooldown, &["tts.tooFast"]),
    (
        CommandRefusal::Busy,
        &[
            "game.start.alreadyActive",
            "stt.alreadyRunning",
            "stt.atCapacity",
            "transcribe.alreadyRunning",
            "transcribe.busy",
            "tts.busy",
        ],
    ),
    (
        CommandRefusal::FeatureOff,
        &["sound.disabled", "wizard.optedOut", "wizard.readingOff"],
    ),
    (
        CommandRefusal::Unavailable,
        &[
            "cast.noVoiceForLanguage",
            "game.fastSpeech.empty",
            "game.guessLanguage.noLanguages",
            "game.spelling.empty",
            "game.wordChain.unavailable",
            "invite.noClientId",
            "stt.unavailable",
            "transcribe.unavailable",
            "translation.disabled",
            "translation.providerMissing",
            "ttsFile.unavailable",
            "vote.noClientId",
        ],
    ),
    (
        CommandRefusal::BadInput,
        &[
            "birthday.invalid",
            "config.channelWrongType",
            "config.language.unsupported",
            "config.maxCharsRange",
            "config.queueRoleEveryone",
            "config.rateLimitRange",
            "config.rolesConflict",
            "config.wordEmpty",
            "joke.unknownLang",
            "pron.empty",
            "rand.needTwo",
            "redeem.used",
            "rizz.unknownLang",
            "setup.channelWrongType",
            "setup.noChannel",
            "speak.emptyMessage",
            "stt.unknownLanguage",
            "transcribe.noAudio",
            "transcribe.unsupported",
            "translation.channelsInvalid",
            "translation.empty",
            "translation.invalidLocale",
            "translation.invalidSpeakLocale",
            "translation.loop",
            "tts.nothingAfterClean",
            "tts.nothingToRead",
            "voice.badSpeed",
            "voice.browse.invalidLocale",
            "voice.nickname.invalid",
            "wizard.channelRequired",
        ],
    ),
    (
        CommandRefusal::NotFound,
        &[
            "config.blockNotFound",
            "game.unknownGame",
            "pron.notFound",
            "queue.itemUnavailable",
            "redeem.notFound",
            "sound.unknown",
            "spron.notFound",
            "translation.mappingMissing",
            "translation.needMapping",
            "voice.favorite.notSaved",
            "voice.unknownModel",
        ],
    ),
    (
        CommandRefusal::NothingToDo,
        &[
            "game.stop.none",
            "premium.alreadyActive",
            "premium.deactivateNone",
            "premium.serverAlreadyPremium",
            "queue.notPaused",
            "queue.nothingToPause",
            "redeem.alreadyPaid",
            "shutup.nothing",
            "skip.nothing",
            "stt.notRunning",
            "stt.revokeNone",
        ],
    ),
    (
        CommandRefusal::Blocked,
        &["cast.blocked", "speak.authorOptedOut", "tts.blocked"],
    ),
    (CommandRefusal::Outdated, &["redeem.expired"]),
];

/// Every key that tells somebody that the bot or a service broke. `stt.startFailed` and
/// `stt.failedStop` are missing on purpose: a transcription renders them before it starts.
const FAILURES: &[(CommandFailure, &[&str])] = &[
    (CommandFailure::Timeout, &["transcribe.timedOut"]),
    (
        CommandFailure::Discord,
        &["translation.checkFailed", "wizard.postFailed"],
    ),
    (CommandFailure::Voice, &["cast.failed", "ttsFile.failed"]),
    (CommandFailure::Storage, &["translation.saveFailed"]),
    (CommandFailure::Provider, &["translation.unavailable"]),
    (
        CommandFailure::Internal,
        &["error.generic", "transcribe.failed"],
    ),
];

tokio::task_local! {
    /// The worst outcome so far of the command that this task runs. Work that a command starts in
    /// another task does not see it, so a later notice never changes the result.
    static TRACE: Cell<CommandOutcome>;
}

fn key_outcome(key: &str) -> CommandOutcome {
    if let Some((reason, _)) = FAILURES.iter().find(|(_, keys)| keys.contains(&key)) {
        return CommandOutcome::Failed(*reason);
    }
    REFUSALS
        .iter()
        .find(|(_, keys)| keys.contains(&key))
        .map_or(CommandOutcome::Ok, |(reason, _)| {
            CommandOutcome::Refused(*reason)
        })
}

const fn severity(outcome: CommandOutcome) -> u8 {
    match outcome {
        CommandOutcome::Ok => 0,
        CommandOutcome::Refused(_) => 1,
        CommandOutcome::Failed(_) => 2,
    }
}

/// Reports how the running command went when no catalogue key says it. A failure wins over a
/// refusal, and the first reason of the same weight stays. Outside of a command it does nothing.
pub fn note_command_outcome(outcome: CommandOutcome) {
    let _ = TRACE.try_with(|trace| {
        if severity(outcome) > severity(trace.get()) {
            trace.set(outcome);
        }
    });
}

pub(crate) fn note_key(key: &str) {
    note_command_outcome(key_outcome(key));
}

/// These answers share one general error text, so only the typed answer knows what broke.
pub(crate) fn note_voice_response(response: CoreVoiceResponse) {
    let failure = match response {
        CoreVoiceResponse::VoiceUnavailable
        | CoreVoiceResponse::JoinFailed
        | CoreVoiceResponse::LeaveFailed
        | CoreVoiceResponse::LaughFailed
        | CoreVoiceResponse::JokeFailed
        | CoreVoiceResponse::RizzFailed
        | CoreVoiceResponse::SoundFailed
        | CoreVoiceResponse::SynthesisFailed
        | CoreVoiceResponse::PlaybackFailed
        | CoreVoiceResponse::PreviewSynthesisFailed
        | CoreVoiceResponse::PreviewPlaybackFailed => CommandFailure::Voice,
        CoreVoiceResponse::StoreUnavailable => CommandFailure::Storage,
        _ => return,
    };
    note_command_outcome(CommandOutcome::Failed(failure));
}

/// Runs one command and returns its own result, unchanged, with the outcome of the run.
pub(crate) async fn trace_command(
    command: impl Future<Output = Result<(), GatewayEventDispatchError>>,
) -> (Result<(), GatewayEventDispatchError>, CommandOutcome) {
    TRACE
        .scope(Cell::new(CommandOutcome::Ok), async {
            let result = command.await;
            if result.is_err() {
                note_command_outcome(CommandOutcome::Failed(CommandFailure::Internal));
            }
            (result, TRACE.with(Cell::get))
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use vozen_contracts::VoiceResponseCatalog;

    use super::*;
    use crate::VoiceResponseLocalizer;

    #[test]
    fn every_classified_key_exists_and_has_one_reason() {
        let catalog = VoiceResponseCatalog::from_json(include_str!(
            "../../../contracts/voice-response-i18n.json"
        ))
        .expect("catalog");
        let classified: Vec<&str> = REFUSALS
            .iter()
            .flat_map(|(_, keys)| *keys)
            .chain(FAILURES.iter().flat_map(|(_, keys)| *keys))
            .copied()
            .collect();
        for key in &classified {
            assert!(catalog.keys.iter().any(|known| known == key), "{key}");
        }
        let unique: BTreeSet<_> = classified.iter().collect();
        assert_eq!(unique.len(), classified.len());
    }

    #[test]
    fn answers_and_texts_of_a_command_that_worked_are_not_refusals() {
        for key in [
            "queue.empty",
            "pron.listEmpty",
            "tts.queued",
            "vote.cooldownStatus",
            // Rendered up front by a command that then works.
            "stt.startFailed",
            "stt.failedStop",
            "voice.browse.expired",
            // One line of `/premium info`.
            "premium.paymentsDisabled",
        ] {
            assert_eq!(key_outcome(key), CommandOutcome::Ok, "{key}");
        }
        assert_eq!(
            key_outcome("join.needVoiceChannel"),
            CommandOutcome::Refused(CommandRefusal::NotInCall)
        );
        assert_eq!(
            key_outcome("translation.unavailable"),
            CommandOutcome::Failed(CommandFailure::Provider)
        );
    }

    #[tokio::test]
    async fn the_general_error_text_keeps_the_reason_of_a_voice_answer() {
        let localizer = VoiceResponseLocalizer::from_generated_contract().expect("catalog");
        for (response, expected) in [
            (CoreVoiceResponse::JoinFailed, CommandFailure::Voice),
            (CoreVoiceResponse::StoreUnavailable, CommandFailure::Storage),
        ] {
            let (result, outcome) = trace_command(async {
                let text = localizer.render(response, None, None, &BTreeMap::new());
                assert!(text.is_some());
                Ok(())
            })
            .await;
            assert!(result.is_ok());
            assert_eq!(outcome, CommandOutcome::Failed(expected));
        }
    }

    #[tokio::test]
    async fn a_task_that_the_command_started_does_not_change_its_outcome() {
        let (_, outcome) = trace_command(async {
            tokio::spawn(async { note_key("error.generic") })
                .await
                .expect("task");
            Ok(())
        })
        .await;
        assert_eq!(outcome, CommandOutcome::Ok);
    }
}
