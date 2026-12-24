//! What a counter of commands learns about a finished command.

use std::sync::LazyLock;

use serenity::model::application::{CommandData, CommandInteraction, CommandType};
use vozen_contracts::DiscordCommand;
use vozen_store::{CommandKind, CommandOutcome, RegisteredCommand};

use crate::{COMMAND_CATALOG, GatewayEventDispatchError, command_path_from_options};

/// Stands for a name the contract does not have. What was sent is never stored.
const UNKNOWN_COMMAND: &str = "unknown";

static REGISTERED_COMMANDS: LazyLock<Vec<RegisteredCommand>> = LazyLock::new(|| {
    COMMAND_CATALOG
        .root_commands()
        .flat_map(|root| {
            let kind = match root.kind {
                None | Some(1) => CommandKind::Slash,
                Some(_) => CommandKind::Menu,
            };
            let restricted = COMMAND_CATALOG.is_owner_command(&root.name);
            full_names(root, None)
                .into_iter()
                .map(move |name| RegisteredCommand {
                    name,
                    kind,
                    restricted,
                })
        })
        .collect()
});

/// Learns about each command after its reply. It runs off the async threads, and an error or a
/// panic here never reaches the command.
pub trait CommandObserver: Send + Sync {
    fn record(
        &self,
        command: &CommandInteraction,
        outcome: CommandOutcome,
    ) -> Result<(), GatewayEventDispatchError>;
}

/// Every command of the contract that can be run, with its full path as the name.
#[must_use]
pub fn registered_commands() -> &'static [RegisteredCommand] {
    &REGISTERED_COMMANDS
}

/// The kind and the registered name of a command. Upper and lower case matter.
#[must_use]
pub fn registered_command_name(command: &CommandData) -> (CommandKind, &'static str) {
    let kind = if command.kind == CommandType::ChatInput {
        CommandKind::Slash
    } else {
        CommandKind::Menu
    };
    let mut path = vec![command.name.as_str()];
    path.extend(command_path_from_options(&command.options));
    let name = path.join(" ");
    let registered = REGISTERED_COMMANDS
        .iter()
        .find(|registered| registered.kind == kind && registered.name == name);
    (
        kind,
        registered.map_or(UNKNOWN_COMMAND, |registered| registered.name.as_str()),
    )
}

/// The full path of every command below `command` that has no subcommands of its own.
fn full_names(command: &DiscordCommand, parent: Option<&str>) -> Vec<String> {
    let name = parent.map_or_else(
        || command.name.clone(),
        |parent| format!("{parent} {}", command.name),
    );
    // In an option, type 1 is a subcommand and type 2 a group of them.
    let subcommands: Vec<&DiscordCommand> = command
        .options
        .iter()
        .flatten()
        .filter(|option| matches!(option.kind, Some(1 | 2)))
        .collect();
    if subcommands.is_empty() {
        return vec![name];
    }
    subcommands
        .into_iter()
        .flat_map(|subcommand| full_names(subcommand, Some(&name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use vozen_store::{PRIVATE_COMMANDS, REAL_USE_COMMANDS};

    use super::*;

    fn name(data: &str) -> (CommandKind, &'static str) {
        registered_command_name(&serde_json::from_str(data).expect("command data"))
    }

    #[test]
    fn the_registered_list_has_full_paths_once_and_marks_the_owner_commands() {
        let commands = registered_commands();
        let names: Vec<&str> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        for expected in ["join", "config block-word add", "Speak"] {
            assert!(names.contains(&expected), "{expected}");
        }
        // A path that still needs a subcommand cannot be run.
        for partial in ["config", "config block-word", "premium"] {
            assert!(!names.contains(&partial), "{partial}");
        }
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        let menus: Vec<&str> = commands
            .iter()
            .filter(|command| command.kind == CommandKind::Menu)
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(menus, ["Speak", "Translate", "Transcribe voice message"]);
        let restricted: Vec<&str> = commands
            .iter()
            .filter(|command| command.restricted)
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(restricted, ["vozen-grant", "generate-code"]);
    }

    #[test]
    fn the_command_names_that_the_store_treats_apart_are_registered() {
        for expected in PRIVATE_COMMANDS.iter().chain(&REAL_USE_COMMANDS) {
            assert!(
                registered_commands()
                    .iter()
                    .any(|command| command.name == *expected),
                "{expected}"
            );
        }
    }

    #[test]
    fn a_command_is_named_from_the_contract_and_never_from_what_was_sent() {
        assert_eq!(
            name(
                r#"{"id":"1","name":"config","type":1,"options":[{"name":"block-word","type":2,"options":[{"name":"add","type":1,"options":[{"name":"word","type":3,"value":"secret"}]}]}]}"#
            ),
            (CommandKind::Slash, "config block-word add")
        );
        assert_eq!(
            name(r#"{"id":"1","name":"Speak","type":3,"target_id":"2"}"#),
            (CommandKind::Menu, "Speak")
        );
        for unknown in [
            r#"{"id":"1","name":"secret","type":1}"#,
            r#"{"id":"1","name":"speak","type":3,"target_id":"2"}"#,
            r#"{"id":"1","name":"Speak","type":1}"#,
            r#"{"id":"1","name":"config","type":1}"#,
        ] {
            assert_eq!(name(unknown).1, "unknown", "{unknown}");
        }
    }
}
