//! Counts how each Discord command is used and what a new server does first.
//!
//! The daily totals carry no server. Two small tables keep UTC days per server: the last use of
//! each command, and the first steps after the bot was added. Nothing here knows a user, an
//! option value, a channel or an error text, and the owner's report never shows a server ID.

use std::{cmp::Reverse, collections::BTreeMap};

use rusqlite::{Connection, Params, params, types::FromSql};
use serde::Serialize;

use crate::{SqliteStore, StoreError, utc_day_key_from_unix_millis};

/// Commands about a person's own privacy. Only the daily totals count them, never a server.
pub const PRIVATE_COMMANDS: [&str; 5] = [
    "privacy erase",
    "transcribe revoke",
    "translate opt-out",
    "voice opt-in",
    "voice opt-out",
];

/// A successful run of one of these is real use, like a chat message that was read aloud.
pub const REAL_USE_COMMANDS: [&str; 10] = [
    "Speak",
    "cast",
    "game play",
    "joke",
    "laugh",
    "randomizer",
    "rizz",
    "sound",
    "tts",
    "tts-file",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Slash,
    Menu,
}

impl CommandKind {
    const fn as_database(self) -> &'static str {
        match self {
            Self::Slash => "slash",
            Self::Menu => "menu",
        }
    }
}

/// Why the bot answered but did not do what was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRefusal {
    MissingPermission,
    BotPermission,
    NotInCall,
    OtherCall,
    WrongPlace,
    Premium,
    Limit,
    Cooldown,
    Busy,
    FeatureOff,
    Unavailable,
    BadInput,
    NotFound,
    NothingToDo,
    Blocked,
    Outdated,
}

impl CommandRefusal {
    const fn as_database(self) -> &'static str {
        match self {
            Self::MissingPermission => "missing_permission",
            Self::BotPermission => "bot_permission",
            Self::NotInCall => "not_in_call",
            Self::OtherCall => "other_call",
            Self::WrongPlace => "wrong_place",
            Self::Premium => "premium",
            Self::Limit => "limit",
            Self::Cooldown => "cooldown",
            Self::Busy => "busy",
            Self::FeatureOff => "feature_off",
            Self::Unavailable => "unavailable",
            Self::BadInput => "bad_input",
            Self::NotFound => "not_found",
            Self::NothingToDo => "nothing_to_do",
            Self::Blocked => "blocked",
            Self::Outdated => "outdated",
        }
    }
}

/// What broke in the bot or in a service it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandFailure {
    Timeout,
    Discord,
    Voice,
    Storage,
    Provider,
    Internal,
}

impl CommandFailure {
    const fn as_database(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Discord => "discord",
            Self::Voice => "voice",
            Self::Storage => "storage",
            Self::Provider => "provider",
            Self::Internal => "internal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    Ok,
    Refused(CommandRefusal),
    Failed(CommandFailure),
}

impl CommandOutcome {
    /// The stored outcome and reason. A successful run has an empty reason.
    const fn as_database(self) -> (&'static str, &'static str) {
        match self {
            Self::Ok => ("ok", ""),
            Self::Refused(reason) => ("refused", reason.as_database()),
            Self::Failed(reason) => ("failed", reason.as_database()),
        }
    }
}

/// One finished command. `guild_id` is set only when the bot is installed in that server.
#[derive(Debug, Clone, Copy)]
pub struct CommandRun<'a> {
    pub guild_id: Option<&'a str>,
    pub kind: CommandKind,
    pub command: &'a str,
    pub outcome: CommandOutcome,
}

/// One command that Discord knows, with its full path as the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredCommand {
    pub name: String,
    pub kind: CommandKind,
    /// Only the owner of the bot can use it.
    pub restricted: bool,
}

/// The owner's report over a range of UTC days. It holds counts only, never a server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandUsage {
    pub view: &'static str,
    pub product: &'static str,
    pub from: String,
    pub to: String,
    pub updated_at: i64,
    pub started_on: String,
    pub servers_from: String,
    pub totals: CommandUsageTotals,
    pub commands: Vec<CommandUsageRow>,
    pub funnel: Option<CommandFunnel>,
    pub first_commands: Vec<FirstCommand>,
    pub last_commands: Vec<LastCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandUsageTotals {
    pub runs: i64,
    pub previous_runs: Option<i64>,
    pub ok: i64,
    pub refused: i64,
    pub failed: i64,
    pub servers: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandUsageRow {
    pub name: String,
    pub kind: String,
    pub registered: bool,
    pub restricted: bool,
    pub runs: i64,
    pub previous_runs: Option<i64>,
    pub servers: Option<i64>,
    pub ok: i64,
    pub refused: i64,
    pub failed: i64,
    pub reasons: Vec<CommandReasonCount>,
    pub last_used_on: Option<String>,
    pub daily: Vec<CommandDay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandReasonCount {
    pub outcome: String,
    pub reason: String,
    pub runs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandDay {
    pub day: String,
    pub runs: i64,
}

/// How many of the servers that added the bot since `from` reached each step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandFunnel {
    pub from: String,
    pub added: i64,
    pub first_command: i64,
    pub setup: i64,
    pub first_use: i64,
    pub week_later: i64,
    pub week_later_eligible: i64,
    pub left: i64,
    pub left_same_day: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirstCommand {
    pub name: String,
    pub kind: String,
    pub servers: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastCommand {
    pub name: String,
    pub kind: String,
    pub outcome: String,
    pub servers: i64,
}

/// The name and the kind of a command.
type CommandKey = (String, String);

pub(crate) fn install_command_usage_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS command_daily (
           day TEXT NOT NULL,
           kind TEXT NOT NULL,
           command TEXT NOT NULL,
           outcome TEXT NOT NULL,
           reason TEXT NOT NULL,
           runs INTEGER NOT NULL,
           PRIMARY KEY (day, kind, command, outcome, reason)
         );
         CREATE TABLE IF NOT EXISTS command_server_last (
           guild_id TEXT NOT NULL,
           kind TEXT NOT NULL,
           command TEXT NOT NULL,
           last_on TEXT NOT NULL,
           PRIMARY KEY (guild_id, kind, command)
         );
         CREATE TABLE IF NOT EXISTS command_journey (
           guild_id TEXT PRIMARY KEY NOT NULL,
           joined_on TEXT,
           first_command_on TEXT,
           first_command TEXT,
           setup_on TEXT,
           first_use_on TEXT,
           week_later_on TEXT,
           last_command TEXT,
           last_command_outcome TEXT,
           last_command_on TEXT,
           left_on TEXT
         );
         CREATE TABLE IF NOT EXISTS command_tracker (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           started_on TEXT NOT NULL
         );
         INSERT OR IGNORE INTO command_tracker (id, started_on) VALUES (1, date('now'));",
    )?;
    Ok(())
}

/// A new installation starts the journey of a server. A return after a removal starts it again.
pub(crate) fn start_journey(
    connection: &Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT OR REPLACE INTO command_journey (guild_id, joined_on) VALUES (?1, ?2)",
        params![guild_id, utc_day_key_from_unix_millis(now)],
    )?;
    Ok(())
}

pub(crate) fn mark_journey_setup(
    connection: &Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE command_journey SET setup_on = ?2 WHERE guild_id = ?1 AND setup_on IS NULL",
        params![guild_id, utc_day_key_from_unix_millis(now)],
    )?;
    Ok(())
}

/// Runs for every message that is read aloud, so it writes only when a date is still missing.
/// A server without `joined_on` never gets a second-week date.
pub(crate) fn mark_journey_use(
    connection: &Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE command_journey
         SET first_use_on = COALESCE(first_use_on, ?2),
             week_later_on = CASE WHEN ?2 >= date(joined_on, '+7 days')
                                  THEN COALESCE(week_later_on, ?2)
                                  ELSE week_later_on END
         WHERE guild_id = ?1
           AND (first_use_on IS NULL
                OR (week_later_on IS NULL AND ?2 >= date(joined_on, '+7 days')))",
        params![guild_id, utc_day_key_from_unix_millis(now)],
    )?;
    Ok(())
}

pub(crate) fn mark_journey_left(
    connection: &Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE command_journey SET left_on = ?2 WHERE guild_id = ?1",
        params![guild_id, utc_day_key_from_unix_millis(now)],
    )?;
    Ok(())
}

pub(crate) fn delete_guild_rows(connection: &Connection, guild_id: &str) -> Result<(), StoreError> {
    connection.execute(
        "DELETE FROM command_server_last WHERE guild_id = ?1",
        [guild_id],
    )?;
    connection.execute(
        "DELETE FROM command_journey WHERE guild_id = ?1",
        [guild_id],
    )?;
    Ok(())
}

impl SqliteStore {
    /// Counts one finished command. The total and the rows of the server are written together.
    pub fn record_command_run(&self, run: CommandRun<'_>, now: i64) -> Result<(), StoreError> {
        let day = utc_day_key_from_unix_millis(now);
        let kind = run.kind.as_database();
        let (outcome, reason) = run.outcome.as_database();
        let transaction = self.connection().unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO command_daily (day, kind, command, outcome, reason, runs)
             VALUES (?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(day, kind, command, outcome, reason) DO UPDATE SET runs = runs + 1",
            params![day, kind, run.command, outcome, reason],
        )?;
        if let Some(guild_id) = run.guild_id
            && !PRIVATE_COMMANDS.contains(&run.command)
        {
            transaction.execute(
                "INSERT INTO command_server_last (guild_id, kind, command, last_on)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(guild_id, kind, command)
                 DO UPDATE SET last_on = MAX(last_on, excluded.last_on)",
                params![guild_id, kind, run.command, day],
            )?;
            // A server that already had the bot gets its row here, without a join date.
            transaction.execute(
                "INSERT INTO command_journey
                   (guild_id, first_command_on, first_command,
                    last_command, last_command_outcome, last_command_on)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?2)
                 ON CONFLICT(guild_id) DO UPDATE SET
                   first_command_on = COALESCE(first_command_on, excluded.first_command_on),
                   first_command = COALESCE(first_command, excluded.first_command),
                   last_command = excluded.last_command,
                   last_command_outcome = excluded.last_command_outcome,
                   last_command_on = excluded.last_command_on",
                params![guild_id, day, run.command, outcome],
            )?;
            if run.outcome == CommandOutcome::Ok && REAL_USE_COMMANDS.contains(&run.command) {
                mark_journey_use(&transaction, guild_id, now)?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Deletes daily totals after 400 days and the last use of a command after 30 days. The
    /// journey of a server is deleted with the rest of its data. Returns the rows removed.
    pub fn purge_old_command_usage(&self, now: i64) -> Result<usize, StoreError> {
        let today = utc_day_key_from_unix_millis(now);
        let transaction = self.connection().unchecked_transaction()?;
        let totals = transaction.execute(
            "DELETE FROM command_daily WHERE day < date(?1, '-400 days')",
            [&today],
        )?;
        let servers = transaction.execute(
            "DELETE FROM command_server_last WHERE last_on < date(?1, '-30 days')",
            [&today],
        )?;
        // After a rollback the older version deletes the data of a server but not its journey.
        let journeys = transaction.execute(
            "DELETE FROM command_journey
             WHERE guild_id NOT IN (SELECT guild_id FROM guild_growth_lifecycle)",
            [],
        )?;
        transaction.commit()?;
        Ok(totals + servers + journeys)
    }

    /// Builds the owner's report for the UTC days `from` to `to`, both included.
    ///
    /// Server rows live 30 days, so everything about servers looks back 29 days at most and is
    /// left out for a range that ended before today.
    pub fn command_usage(
        &self,
        registered: &[RegisteredCommand],
        from: &str,
        to: &str,
        now: i64,
    ) -> Result<CommandUsage, StoreError> {
        let connection = self.connection();
        let today = utc_day_key_from_unix_millis(now);
        let (started_on, previous_from, window_from): (String, String, String) = connection
            .query_row(
                "SELECT started_on,
                        date(2 * julianday(?1) - julianday(?2) - 1),
                        date(?3, '-29 days')
                 FROM command_tracker",
                params![from, to, today],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
        let servers_from = from.max(window_from.as_str()).to_owned();
        let servers_known = to >= today.as_str();
        // An earlier period that was only partly measured would look like growth.
        let previous_known = previous_from >= started_on;

        let empty_row = |name: &str, kind: &str| CommandUsageRow {
            name: name.to_owned(),
            kind: kind.to_owned(),
            registered: false,
            restricted: false,
            runs: 0,
            previous_runs: previous_known.then_some(0),
            servers: (servers_known && !PRIVATE_COMMANDS.contains(&name)).then_some(0),
            ok: 0,
            refused: 0,
            failed: 0,
            reasons: Vec::new(),
            last_used_on: None,
            daily: Vec::new(),
        };
        let mut commands: BTreeMap<CommandKey, CommandUsageRow> = BTreeMap::new();
        for command in registered {
            let kind = command.kind.as_database();
            commands.insert(
                (command.name.clone(), kind.to_owned()),
                CommandUsageRow {
                    registered: true,
                    restricted: command.restricted,
                    ..empty_row(&command.name, kind)
                },
            );
        }

        let mut statement = connection.prepare(
            "SELECT command, kind, day, SUM(runs) FROM command_daily
             WHERE day >= ?1 AND day <= ?2
             GROUP BY command, kind, day ORDER BY day",
        )?;
        let mut rows = statement.query([from, to])?;
        while let Some(row) = rows.next()? {
            let key: CommandKey = (row.get(0)?, row.get(1)?);
            let day = CommandDay {
                day: row.get(2)?,
                runs: row.get(3)?,
            };
            let command = commands
                .entry(key)
                .or_insert_with_key(|(name, kind)| empty_row(name, kind));
            command.runs += day.runs;
            command.daily.push(day);
        }

        let mut statement = connection.prepare(
            "SELECT command, kind, outcome, reason, SUM(runs) FROM command_daily
             WHERE day >= ?1 AND day <= ?2
             GROUP BY command, kind, outcome, reason
             ORDER BY SUM(runs) DESC, outcome, reason",
        )?;
        let mut rows = statement.query([from, to])?;
        while let Some(row) = rows.next()? {
            let key: CommandKey = (row.get(0)?, row.get(1)?);
            let Some(command) = commands.get_mut(&key) else {
                continue;
            };
            let count = CommandReasonCount {
                outcome: row.get(2)?,
                reason: row.get(3)?,
                runs: row.get(4)?,
            };
            match count.outcome.as_str() {
                "ok" => {
                    command.ok += count.runs;
                    continue;
                }
                "refused" => command.refused += count.runs,
                _ => command.failed += count.runs,
            }
            command.reasons.push(count);
        }

        for (key, day) in per_command::<String>(
            connection,
            "SELECT command, kind, MAX(day) FROM command_daily GROUP BY command, kind",
            [],
        )? {
            if let Some(command) = commands.get_mut(&key) {
                command.last_used_on = Some(day);
            }
        }

        let mut previous_runs = None;
        if previous_known {
            let previous = per_command::<i64>(
                connection,
                "SELECT command, kind, SUM(runs) FROM command_daily
                 WHERE day >= ?1 AND day < ?2 GROUP BY command, kind",
                [previous_from.as_str(), from],
            )?;
            previous_runs = Some(previous.iter().map(|(_, runs)| runs).sum::<i64>());
            for (key, runs) in previous {
                if let Some(command) = commands.get_mut(&key) {
                    command.previous_runs = Some(runs);
                }
            }
        }

        let mut servers = None;
        if servers_known {
            servers = Some(connection.query_row(
                "SELECT COUNT(DISTINCT guild_id) FROM command_server_last WHERE last_on >= ?1",
                [&servers_from],
                |row| row.get::<_, i64>(0),
            )?);
            for (key, count) in per_command::<i64>(
                connection,
                "SELECT command, kind, COUNT(*) FROM command_server_last
                 WHERE last_on >= ?1 GROUP BY command, kind",
                [&servers_from],
            )? {
                if let Some(command) = commands.get_mut(&key) {
                    command.servers = Some(count);
                }
            }
        }

        let mut funnel = None;
        let mut first_commands = Vec::new();
        let mut last_commands = Vec::new();
        if servers_known {
            let funnel_from = servers_from.as_str().max(started_on.as_str());
            // A journey keeps only the name, and no two registered commands share one.
            let kind_of = |name: &str| {
                commands
                    .keys()
                    .find(|(known, _)| known == name)
                    .map_or_else(|| "slash".to_owned(), |(_, kind)| kind.clone())
            };
            funnel = Some(read_funnel(connection, funnel_from, to, &today)?);
            first_commands = read_first_commands(connection, funnel_from, to, kind_of)?;
            last_commands = read_last_commands(connection, funnel_from, to, kind_of)?;
        }

        // The map is already in the order of name and kind, and the sort keeps it for equal runs.
        let mut commands: Vec<CommandUsageRow> = commands.into_values().collect();
        commands.sort_by_key(|command| Reverse(command.runs));
        Ok(CommandUsage {
            view: "commands",
            product: "tts",
            from: from.to_owned(),
            to: to.to_owned(),
            updated_at: now,
            started_on,
            servers_from,
            totals: CommandUsageTotals {
                runs: commands.iter().map(|command| command.runs).sum(),
                previous_runs,
                ok: commands.iter().map(|command| command.ok).sum(),
                refused: commands.iter().map(|command| command.refused).sum(),
                failed: commands.iter().map(|command| command.failed).sum(),
                servers,
            },
            commands,
            funnel,
            first_commands,
            last_commands,
        })
    }
}

/// Reads rows of the form command, kind, value.
fn per_command<T: FromSql>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<(CommandKey, T)>, StoreError> {
    let mut statement = connection.prepare(sql)?;
    statement
        .query_map(params, |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

/// Follows the servers that joined from `from` to `to`. A server can be asked about its second
/// week only when it joined 14 days ago or earlier, because before that the week is not over.
fn read_funnel(
    connection: &Connection,
    from: &str,
    to: &str,
    today: &str,
) -> Result<CommandFunnel, StoreError> {
    connection
        .query_row(
            "SELECT COUNT(*), COUNT(first_command_on), COUNT(setup_on), COUNT(first_use_on),
                    COUNT(CASE WHEN joined_on <= date(?3, '-14 days')
                                AND week_later_on <= date(joined_on, '+13 days') THEN 1 END),
                    COUNT(CASE WHEN joined_on <= date(?3, '-14 days') THEN 1 END),
                    COUNT(left_on),
                    COUNT(CASE WHEN left_on = joined_on THEN 1 END)
             FROM command_journey WHERE joined_on >= ?1 AND joined_on <= ?2",
            params![from, to, today],
            |row| {
                Ok(CommandFunnel {
                    from: from.to_owned(),
                    added: row.get(0)?,
                    first_command: row.get(1)?,
                    setup: row.get(2)?,
                    first_use: row.get(3)?,
                    week_later: row.get(4)?,
                    week_later_eligible: row.get(5)?,
                    left: row.get(6)?,
                    left_same_day: row.get(7)?,
                })
            },
        )
        .map_err(StoreError::from)
}

fn read_first_commands(
    connection: &Connection,
    from: &str,
    to: &str,
    kind_of: impl Fn(&str) -> String,
) -> Result<Vec<FirstCommand>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT first_command, COUNT(*) FROM command_journey
         WHERE joined_on >= ?1 AND joined_on <= ?2 AND first_command IS NOT NULL
         GROUP BY first_command ORDER BY COUNT(*) DESC, first_command LIMIT 8",
    )?;
    statement
        .query_map([from, to], |row| {
            let name: String = row.get(0)?;
            Ok(FirstCommand {
                kind: kind_of(&name),
                name,
                servers: row.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

/// The last command before a server removed the bot, also for servers that had it before.
fn read_last_commands(
    connection: &Connection,
    from: &str,
    to: &str,
    kind_of: impl Fn(&str) -> String,
) -> Result<Vec<LastCommand>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT last_command, last_command_outcome, COUNT(*) FROM command_journey
         WHERE left_on >= ?1 AND left_on <= ?2 AND last_command IS NOT NULL
         GROUP BY last_command, last_command_outcome
         ORDER BY COUNT(*) DESC, last_command, last_command_outcome LIMIT 8",
    )?;
    statement
        .query_map([from, to], |row| {
            let name: String = row.get(0)?;
            Ok(LastCommand {
                kind: kind_of(&name),
                name,
                outcome: row.get(1)?,
                servers: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;
    /// The day on which every test reads its report.
    const TODAY: i64 = 500;

    fn key(day: i64) -> String {
        utc_day_key_from_unix_millis(day * DAY)
    }

    /// The tables start counting on the real day, so a test that uses other days sets it.
    fn store_started_on(day: i64) -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .connection()
            .execute("UPDATE command_tracker SET started_on = ?1", [key(day)])
            .expect("start day");
        store
    }

    fn command(name: &str) -> RegisteredCommand {
        RegisteredCommand {
            name: name.to_owned(),
            kind: CommandKind::Slash,
            restricted: false,
        }
    }

    fn run(
        store: &SqliteStore,
        guild_id: Option<&str>,
        command: &str,
        outcome: CommandOutcome,
        day: i64,
    ) {
        let run = CommandRun {
            guild_id,
            kind: CommandKind::Slash,
            command,
            outcome,
        };
        store.record_command_run(run, day * DAY).expect("run");
    }

    fn usage(
        store: &SqliteStore,
        registered: &[RegisteredCommand],
        from: i64,
        to: i64,
    ) -> CommandUsage {
        store
            .command_usage(registered, &key(from), &key(to), TODAY * DAY)
            .expect("usage")
    }

    fn row<'a>(usage: &'a CommandUsage, name: &str) -> &'a CommandUsageRow {
        usage
            .commands
            .iter()
            .find(|command| command.name == name)
            .expect("command row")
    }

    fn count(store: &SqliteStore, table: &str) -> i64 {
        store
            .connection()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count")
    }

    /// One column of a journey. `None` stands for a missing row as well as for an empty value.
    fn journey(store: &SqliteStore, guild_id: &str, column: &str) -> Option<String> {
        store
            .connection()
            .query_row(
                &format!("SELECT MAX({column}) FROM command_journey WHERE guild_id = ?1"),
                [guild_id],
                |row| row.get(0),
            )
            .expect("journey")
    }

    #[test]
    fn the_tables_have_no_column_about_a_person_or_a_message() {
        let store = SqliteStore::open_in_memory().expect("store");
        for (table, expected) in [
            ("command_daily", "day kind command outcome reason runs"),
            ("command_server_last", "guild_id kind command last_on"),
            (
                "command_journey",
                "guild_id joined_on first_command_on first_command setup_on first_use_on \
                 week_later_on last_command last_command_outcome last_command_on left_on",
            ),
            ("command_tracker", "id started_on"),
        ] {
            let mut statement = store
                .connection()
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .expect("columns");
            let columns = statement
                .query_map([], |row| row.get::<_, String>(0))
                .expect("columns")
                .collect::<Result<Vec<_>, _>>()
                .expect("columns");
            assert_eq!(columns.join(" "), expected, "{table}");
        }
    }

    #[test]
    fn the_start_day_is_written_once() {
        let store = store_started_on(400);
        install_command_usage_schema(store.connection()).expect("second start");
        assert_eq!(usage(&store, &[], TODAY, TODAY).started_on, key(400));
        assert_eq!(count(&store, "command_tracker"), 1);
    }

    #[test]
    fn runs_add_up_and_a_server_counts_once_per_command() {
        let store = store_started_on(400);
        let refused = CommandOutcome::Refused(CommandRefusal::NotInCall);
        run(&store, Some("1"), "join", CommandOutcome::Ok, TODAY - 1);
        run(&store, Some("1"), "join", CommandOutcome::Ok, TODAY);
        run(&store, Some("1"), "join", refused, TODAY);
        run(&store, Some("2"), "join", refused, TODAY);
        run(
            &store,
            Some("2"),
            "join",
            CommandOutcome::Failed(CommandFailure::Voice),
            TODAY,
        );
        run(&store, Some("2"), "skip", CommandOutcome::Ok, TODAY);

        let usage = usage(&store, &[command("join")], TODAY - 6, TODAY);
        let join = row(&usage, "join");
        assert_eq!((join.runs, join.servers), (5, Some(2)));
        assert_eq!((join.ok, join.refused, join.failed), (2, 2, 1));
        assert_eq!(
            join.reasons,
            [
                CommandReasonCount {
                    outcome: "refused".into(),
                    reason: "not_in_call".into(),
                    runs: 2
                },
                CommandReasonCount {
                    outcome: "failed".into(),
                    reason: "voice".into(),
                    runs: 1
                },
            ]
        );
        assert_eq!(
            join.daily,
            [
                CommandDay {
                    day: key(TODAY - 1),
                    runs: 1
                },
                CommandDay {
                    day: key(TODAY),
                    runs: 4
                },
            ]
        );
        assert_eq!((usage.totals.runs, usage.totals.servers), (6, Some(2)));
        assert_eq!(
            (usage.totals.ok, usage.totals.refused, usage.totals.failed),
            (3, 2, 1)
        );
        // One row per server and command, whatever the number of runs.
        assert_eq!(count(&store, "command_server_last"), 3);
    }

    #[test]
    fn the_last_day_of_a_server_only_moves_forward() {
        let store = store_started_on(400);
        run(&store, Some("1"), "join", CommandOutcome::Ok, TODAY);
        run(&store, Some("1"), "join", CommandOutcome::Ok, TODAY - 3);
        let last: String = store
            .connection()
            .query_row("SELECT last_on FROM command_server_last", [], |row| {
                row.get(0)
            })
            .expect("last day");
        assert_eq!(last, key(TODAY));
    }

    #[test]
    fn private_commands_and_direct_messages_leave_no_trace_of_a_server() {
        let store = store_started_on(400);
        for command in PRIVATE_COMMANDS {
            run(&store, Some("1"), command, CommandOutcome::Ok, TODAY);
        }
        run(&store, None, "tts-file", CommandOutcome::Ok, TODAY);
        assert_eq!(count(&store, "command_daily"), 6);
        assert_eq!(count(&store, "command_server_last"), 0);
        assert_eq!(count(&store, "command_journey"), 0);

        let usage = usage(
            &store,
            &[command("privacy erase"), command("tts-file")],
            TODAY,
            TODAY,
        );
        assert_eq!(row(&usage, "privacy erase").runs, 1);
        assert_eq!(row(&usage, "privacy erase").servers, None);
        assert_eq!(row(&usage, "tts-file").servers, Some(0));
        assert_eq!(usage.totals.servers, Some(0));
    }

    #[test]
    fn a_failed_write_leaves_no_partial_count() {
        let store = store_started_on(400);
        store
            .connection()
            .execute("DROP TABLE command_journey", [])
            .expect("broken table");
        let run = CommandRun {
            guild_id: Some("1"),
            kind: CommandKind::Slash,
            command: "join",
            outcome: CommandOutcome::Ok,
        };
        assert!(store.record_command_run(run, TODAY * DAY).is_err());
        assert_eq!(count(&store, "command_daily"), 0);
        assert_eq!(count(&store, "command_server_last"), 0);
    }

    #[test]
    fn the_previous_period_is_unknown_until_it_was_fully_measured() {
        // The range has seven days, so the period before it starts on day TODAY - 13.
        let registered = [command("join")];
        for (started_on, expected) in [(TODAY - 12, None), (TODAY - 13, Some(3))] {
            let store = store_started_on(started_on);
            for day in [TODAY - 14, TODAY - 13, TODAY - 7, TODAY - 7, TODAY - 6] {
                run(&store, None, "join", CommandOutcome::Ok, day);
            }
            let usage = usage(&store, &registered, TODAY - 6, TODAY);
            assert_eq!(row(&usage, "join").previous_runs, expected);
            assert_eq!(usage.totals.previous_runs, expected);
            assert_eq!(usage.totals.runs, 1);
        }
        let store = store_started_on(400);
        let usage = usage(&store, &registered, TODAY - 6, TODAY);
        assert_eq!(row(&usage, "join").previous_runs, Some(0));
    }

    #[test]
    fn totals_live_400_days_and_server_rows_30_days() {
        let store = store_started_on(1);
        for day in [TODAY - 401, TODAY - 400] {
            run(&store, None, "join", CommandOutcome::Ok, day);
        }
        for (guild_id, day) in [("old", TODAY - 31), ("new", TODAY - 30)] {
            store
                .record_guild_join(guild_id, None, day * DAY)
                .expect("join");
            run(&store, Some(guild_id), "join", CommandOutcome::Ok, day);
        }
        assert_eq!(
            store.purge_old_command_usage(TODAY * DAY).expect("purge"),
            2
        );
        assert_eq!(count(&store, "command_daily"), 3);
        let left: String = store
            .connection()
            .query_row("SELECT guild_id FROM command_server_last", [], |row| {
                row.get(0)
            })
            .expect("server row");
        assert_eq!(left, "new");
        // The journey does not expire by itself: it goes with the data of the server.
        assert_eq!(count(&store, "command_journey"), 2);
    }

    #[test]
    fn purging_a_server_deletes_its_rows_and_keeps_the_totals() {
        let store = store_started_on(400);
        for guild_id in ["1", "2"] {
            run(&store, Some(guild_id), "join", CommandOutcome::Ok, TODAY);
        }
        store.purge_guild_data("1").expect("purge");
        assert_eq!(count(&store, "command_server_last"), 1);
        assert_eq!(count(&store, "command_journey"), 1);
        assert_eq!(journey(&store, "1", "last_command"), None);
        assert_eq!(journey(&store, "2", "last_command"), Some("join".into()));
        assert_eq!(usage(&store, &[], TODAY, TODAY).totals.runs, 2);
    }

    #[test]
    fn a_journey_goes_when_an_older_version_deleted_its_server() {
        let store = store_started_on(400);
        for guild_id in ["1", "2"] {
            store
                .record_guild_join(guild_id, None, 470 * DAY)
                .expect("join");
        }
        // After a rollback the older version deletes only the tables that it knows.
        store
            .connection()
            .execute(
                "DELETE FROM guild_growth_lifecycle WHERE guild_id = '1'",
                [],
            )
            .expect("older purge");
        assert_eq!(
            store.purge_old_command_usage(TODAY * DAY).expect("purge"),
            1
        );
        assert_eq!(journey(&store, "1", "joined_on"), None);
        assert_eq!(journey(&store, "2", "joined_on"), Some(key(470)));
    }

    #[test]
    fn a_new_server_keeps_the_day_of_each_first_step() {
        let store = store_started_on(400);
        store.record_guild_join("1", None, 470 * DAY).expect("join");
        // Discord repeats Guild Create after every reconnect.
        store
            .record_guild_join("1", None, 471 * DAY)
            .expect("again");
        run(
            &store,
            Some("1"),
            "tts",
            CommandOutcome::Refused(CommandRefusal::NotInCall),
            471,
        );
        assert_eq!(journey(&store, "1", "first_use_on"), None);
        store
            .record_guild_setup_completed("1", 472 * DAY)
            .expect("setup");
        store
            .record_guild_setup_completed("1", 473 * DAY)
            .expect("setup again");
        run(&store, Some("1"), "tts", CommandOutcome::Ok, 473);
        run(&store, Some("1"), "skip", CommandOutcome::Ok, 477);
        assert_eq!(journey(&store, "1", "week_later_on"), None);
        // A message that was read aloud is real use as well.
        store
            .record_guild_first_value("1", 478 * DAY)
            .expect("read aloud");
        store
            .record_guild_first_value("1", 479 * DAY)
            .expect("read aloud again");
        run(
            &store,
            Some("1"),
            "join",
            CommandOutcome::Failed(CommandFailure::Voice),
            480,
        );
        store.record_guild_departure("1", 481 * DAY).expect("left");

        for (column, expected) in [
            ("joined_on", key(470)),
            ("first_command_on", key(471)),
            ("first_command", "tts".into()),
            ("setup_on", key(472)),
            ("first_use_on", key(473)),
            ("week_later_on", key(478)),
            ("last_command", "join".into()),
            ("last_command_outcome", "failed".into()),
            ("last_command_on", key(480)),
            ("left_on", key(481)),
        ] {
            assert_eq!(journey(&store, "1", column), Some(expected), "{column}");
        }
    }

    #[test]
    fn a_return_starts_a_new_journey() {
        let store = store_started_on(400);
        store.record_guild_join("1", None, 470 * DAY).expect("join");
        store
            .record_guild_first_value("1", 470 * DAY)
            .expect("first use");
        run(&store, Some("1"), "skip", CommandOutcome::Ok, 470);
        store.record_guild_departure("1", 471 * DAY).expect("left");
        store
            .record_guild_join("1", None, 480 * DAY)
            .expect("return");

        assert_eq!(journey(&store, "1", "joined_on"), Some(key(480)));
        for column in [
            "first_command_on",
            "first_command",
            "setup_on",
            "first_use_on",
            "week_later_on",
            "last_command",
            "left_on",
        ] {
            assert_eq!(journey(&store, "1", column), None, "{column}");
        }
        // The growth row still has its first dates, but the new journey gets its own.
        store
            .record_guild_first_value("1", 481 * DAY)
            .expect("use after the return");
        assert_eq!(journey(&store, "1", "setup_on"), Some(key(481)));
        assert_eq!(journey(&store, "1", "first_use_on"), Some(key(481)));
    }

    #[test]
    fn a_server_that_already_had_the_bot_never_gets_a_join_day() {
        let store = store_started_on(400);
        store
            .record_guild_join("imported", Some("baseline"), 401 * DAY)
            .expect("inventory");
        store
            .record_guild_join("before", None, 300 * DAY)
            .expect("join before counting");
        // The state right after the update: a known server without a journey.
        store
            .connection()
            .execute("DELETE FROM command_journey", [])
            .expect("no journeys");
        for guild_id in ["imported", "before"] {
            store
                .record_guild_join(guild_id, None, 480 * DAY)
                .expect("reconnect");
            store
                .record_guild_first_value(guild_id, 480 * DAY)
                .expect("read aloud");
            assert_eq!(count(&store, "command_journey"), 0);
        }
        store
            .record_guild_join("inventory", Some("baseline"), 480 * DAY)
            .expect("inventory");
        assert_eq!(count(&store, "command_journey"), 0);

        run(&store, Some("before"), "tts", CommandOutcome::Ok, 490);
        assert_eq!(journey(&store, "before", "joined_on"), None);
        assert_eq!(journey(&store, "before", "week_later_on"), None);
        assert_eq!(journey(&store, "before", "first_use_on"), Some(key(490)));
        store
            .record_guild_departure("before", 491 * DAY)
            .expect("left");
        let usage = usage(&store, &[command("tts")], TODAY - 29, TODAY);
        assert_eq!(usage.funnel.expect("funnel").added, 0);
        assert!(usage.first_commands.is_empty());
        assert_eq!(
            usage.last_commands,
            [LastCommand {
                name: "tts".into(),
                kind: "slash".into(),
                outcome: "ok".into(),
                servers: 1
            }]
        );
    }

    #[test]
    fn the_funnel_waits_for_the_second_week_and_counts_only_that_week() {
        let store = store_started_on(400);
        // Joined, first real use in the second week or later, left.
        for (guild_id, joined, used, left) in [
            ("too-old", TODAY - 30, None, None),
            ("last-day-of-week-two", TODAY - 29, Some(TODAY - 16), None),
            ("one-day-late", TODAY - 28, Some(TODAY - 14), None),
            ("first-day-of-week-two", TODAY - 14, Some(TODAY - 7), None),
            ("week-not-over", TODAY - 13, Some(TODAY - 6), None),
            ("same-day", TODAY, None, Some(TODAY)),
            ("left-later", TODAY - 3, None, Some(TODAY - 1)),
        ] {
            store
                .record_guild_join(guild_id, None, joined * DAY)
                .expect("join");
            if let Some(day) = used {
                run(&store, Some(guild_id), "tts", CommandOutcome::Ok, day);
            }
            if let Some(day) = left {
                store
                    .record_guild_departure(guild_id, day * DAY)
                    .expect("left");
            }
        }
        let usage = usage(&store, &[command("tts")], TODAY - 89, TODAY);
        assert_eq!(usage.servers_from, key(TODAY - 29));
        assert_eq!(
            usage.funnel,
            Some(CommandFunnel {
                from: key(TODAY - 29),
                added: 6,
                first_command: 4,
                setup: 0,
                first_use: 4,
                week_later: 2,
                week_later_eligible: 3,
                left: 2,
                left_same_day: 1,
            })
        );
        assert_eq!(
            usage.first_commands,
            [FirstCommand {
                name: "tts".into(),
                kind: "slash".into(),
                servers: 4
            }]
        );
        assert!(usage.last_commands.is_empty());
    }

    #[test]
    fn the_funnel_never_looks_before_the_start_of_the_counting() {
        let store = store_started_on(TODAY - 5);
        store
            .record_guild_join("before", None, (TODAY - 6) * DAY)
            .expect("join");
        store
            .record_guild_join("after", None, (TODAY - 5) * DAY)
            .expect("join");
        let funnel = usage(&store, &[], TODAY - 20, TODAY)
            .funnel
            .expect("funnel");
        assert_eq!((funnel.from, funnel.added), (key(TODAY - 5), 1));
    }

    #[test]
    fn a_range_that_ended_before_today_shows_nothing_about_servers() {
        let store = store_started_on(400);
        store
            .record_guild_join("1", None, (TODAY - 2) * DAY)
            .expect("join");
        run(&store, Some("1"), "join", CommandOutcome::Ok, TODAY - 2);
        store
            .record_guild_departure("1", (TODAY - 1) * DAY)
            .expect("left");
        let usage = usage(&store, &[command("join")], TODAY - 6, TODAY - 1);
        assert_eq!(usage.totals.runs, 1);
        assert_eq!(usage.totals.servers, None);
        assert_eq!(row(&usage, "join").servers, None);
        assert_eq!(usage.funnel, None);
        assert!(usage.first_commands.is_empty());
        assert!(usage.last_commands.is_empty());
    }

    #[test]
    fn commands_are_ordered_by_use_with_the_unused_and_the_removed_ones() {
        let store = store_started_on(400);
        for (command, day) in [
            ("tts", TODAY),
            ("tts", TODAY),
            ("removed", TODAY),
            ("join", TODAY),
            ("old", TODAY - 20),
            ("forgotten", TODAY - 20),
        ] {
            run(&store, None, command, CommandOutcome::Ok, day);
        }
        let mut registered = Vec::from(["old", "never", "join", "tts"].map(command));
        registered.push(RegisteredCommand {
            name: "Speak".into(),
            kind: CommandKind::Menu,
            restricted: true,
        });
        let usage = usage(&store, &registered, TODAY - 6, TODAY);
        let order: Vec<_> = usage
            .commands
            .iter()
            .map(|command| (command.name.as_str(), command.runs, command.registered))
            .collect();
        // "forgotten" is not registered and has no run in the range.
        assert_eq!(
            order,
            [
                ("tts", 2, true),
                ("join", 1, true),
                ("removed", 1, false),
                ("Speak", 0, true),
                ("never", 0, true),
                ("old", 0, true),
            ]
        );
        assert_eq!(row(&usage, "never").last_used_on, None);
        assert_eq!(row(&usage, "old").last_used_on, Some(key(TODAY - 20)));
        assert_eq!(row(&usage, "Speak").kind, "menu");
        assert!(row(&usage, "Speak").restricted);
        assert!(!row(&usage, "tts").restricted);
    }
}
