//! Counts every command in the local database once its reply is out.

use std::sync::{Arc, Mutex};

use serenity::model::application::CommandInteraction;
use vozen_discord::{CommandObserver, GatewayEventDispatchError, registered_command_name};
use vozen_store::{CommandOutcome, CommandRun, SqliteStore};

use crate::{file_export_sink::installed_guild_id, system_now_ms};

pub struct CommandUsageRecorder {
    store: Arc<Mutex<SqliteStore>>,
}

impl CommandUsageRecorder {
    pub fn new(store: Arc<Mutex<SqliteStore>>) -> Self {
        Self { store }
    }
}

impl CommandObserver for CommandUsageRecorder {
    fn record(
        &self,
        command: &CommandInteraction,
        outcome: CommandOutcome,
    ) -> Result<(), GatewayEventDispatchError> {
        let (kind, name) = registered_command_name(&command.data);
        // Someone who installed Vozen only for themselves says nothing about the server.
        let guild_id = installed_guild_id(command);
        let run = CommandRun {
            guild_id: guild_id.as_deref(),
            kind,
            command: name,
            outcome,
        };
        self.store
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .record_command_run(run, system_now_ms())
            .map_err(|_| GatewayEventDispatchError)
    }
}

#[cfg(test)]
mod tests {
    use vozen_discord::registered_commands;
    use vozen_store::{CommandUsage, utc_day_key_from_unix_millis};

    use super::*;

    const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
    const IN_A_SERVER: &str = r#""guild_id":"2","authorizing_integration_owners":{"0":"2"}"#;

    fn command(data: &str, place: &str) -> CommandInteraction {
        serde_json::from_str(
            &r#"{"id":"1","application_id":"1","data":DATA,PLACE,"channel_id":"3","member":null,"user":{"id":"4","username":"user","discriminator":"0"},"token":"token","version":1,"app_permissions":null,"locale":"en-US","guild_locale":null,"entitlements":[],"context":null,"attachment_size_limit":0}"#
                .replace("DATA", data)
                .replace("PLACE", place),
        )
        .expect("command")
    }

    /// The report around now, so that a test that runs over midnight still finds its runs.
    fn usage(store: &Mutex<SqliteStore>) -> CommandUsage {
        let now = system_now_ms();
        store
            .lock()
            .expect("store")
            .command_usage(
                registered_commands(),
                &utc_day_key_from_unix_millis(now - DAY_MS),
                &utc_day_key_from_unix_millis(now + DAY_MS),
                now,
            )
            .expect("usage")
    }

    #[test]
    fn a_command_counts_for_a_server_only_when_the_bot_is_installed_there() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let recorder = CommandUsageRecorder::new(store.clone());
        let join = r#"{"id":"1","name":"join","type":1,"options":[]}"#;
        for (place, servers) in [
            (r#""authorizing_integration_owners":{"1":"4"}"#, 0),
            (
                r#""guild_id":"2","authorizing_integration_owners":{"1":"4"}"#,
                0,
            ),
            (IN_A_SERVER, 1),
        ] {
            recorder
                .record(&command(join, place), CommandOutcome::Ok)
                .expect("count");
            assert_eq!(usage(&store).totals.servers, Some(servers), "{place}");
        }
        assert_eq!(usage(&store).totals.runs, 3);
    }

    #[test]
    fn the_full_path_is_counted_and_the_text_is_not_kept() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let recorder = CommandUsageRecorder::new(store.clone());
        for data in [
            r#"{"id":"1","name":"config","type":1,"options":[{"name":"block-word","type":2,"options":[{"name":"add","type":1,"options":[{"name":"word","type":3,"value":"secret"}]}]}]}"#,
            r#"{"id":"1","name":"secret","type":1,"options":[]}"#,
        ] {
            recorder
                .record(&command(data, IN_A_SERVER), CommandOutcome::Ok)
                .expect("count");
        }
        let usage = usage(&store);
        let used: Vec<&str> = usage
            .commands
            .iter()
            .filter(|row| row.runs > 0)
            .map(|row| row.name.as_str())
            .collect();
        assert_eq!(used, ["config block-word add", "unknown"]);
        assert!(!format!("{usage:?}").contains("secret"));
    }

    #[test]
    fn a_store_that_cannot_be_used_is_an_error_and_not_a_panic() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let recorder = CommandUsageRecorder::new(store.clone());
        let broken = store.clone();
        let _ = std::thread::spawn(move || {
            let _guard = broken.lock().expect("store");
            panic!("synthetic");
        })
        .join();
        let join = r#"{"id":"1","name":"join","type":1,"options":[]}"#;
        assert!(
            recorder
                .record(&command(join, IN_A_SERVER), CommandOutcome::Ok)
                .is_err()
        );
    }
}
