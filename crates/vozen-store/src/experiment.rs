//! Per-server experiments with identity-free results.
//!
//! A server is assigned to a variant by a stable hash of the experiment name and its ID. Only a
//! server that has neither completed setup nor heard a first read when it is first exposed is
//! enrolled, so its first activation always falls after the experiment started. The per-server
//! enrollment row lives only as long as the server's other data (it is in the guild purge); the
//! results are daily totals per variant without any identifier, so they survive that purge.

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{SqliteStore, StoreError, utc_day_key_from_unix_millis};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// Guardrail windows, measured from enrollment or from the first confirmed setup.
const AUTOJOIN_OFF_WINDOW_MS: i64 = 7 * DAY_MS;
const GUARDRAIL_WINDOW_MS: i64 = 14 * DAY_MS;

/// R5: autojoin shown on the main setup screen and preselected for new servers.
pub const SETUP_AUTOJOIN_EXPERIMENT: &str = "setup_autojoin";
/// R9: quiet mode preselected in the setup of new servers.
pub const QUIET_DEFAULT_EXPERIMENT: &str = "quiet_default";
pub const EXPERIMENTS: [&str; 2] = [SETUP_AUTOJOIN_EXPERIMENT, QUIET_DEFAULT_EXPERIMENT];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExperimentVariant {
    Control,
    Test,
}

impl ExperimentVariant {
    #[must_use]
    pub const fn as_database(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Test => "test",
        }
    }

    fn from_database(value: &str) -> Result<Self, StoreError> {
        match value {
            "control" => Ok(Self::Control),
            "test" => Ok(Self::Test),
            _ => Err(StoreError::InvalidOperationalTelemetry(value.to_owned())),
        }
    }
}

/// How the runtime runs one experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentMode {
    /// No new enrollments; behaviour is the control.
    Off,
    /// Eligible new servers are assigned by [`experiment_variant`].
    Assign,
    /// QA only: every server never set up gets this variant, including baseline inventory.
    Force(ExperimentVariant),
}

/// Stable 50/50 assignment. The experiment name is part of the hash, so two experiments split
/// the same servers independently.
#[must_use]
pub fn experiment_variant(experiment: &str, guild_id: &str) -> ExperimentVariant {
    let digest = Sha256::digest(format!("{experiment}:{guild_id}").as_bytes());
    if digest[0] & 1 == 0 {
        ExperimentVariant::Control
    } else {
        ExperimentVariant::Test
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExperimentEvent {
    Enrolled,
    FirstValue,
    SetupAutojoinOn,
    SetupAutojoinOff,
    AutojoinOffWithin7d,
    LeftWithin14d,
    OptOutWithin14d,
}

impl ExperimentEvent {
    const fn as_database(self) -> &'static str {
        match self {
            Self::Enrolled => "enrolled",
            Self::FirstValue => "first_value",
            Self::SetupAutojoinOn => "setup_autojoin_on",
            Self::SetupAutojoinOff => "setup_autojoin_off",
            Self::AutojoinOffWithin7d => "autojoin_off_7d",
            Self::LeftWithin14d => "left_14d",
            Self::OptOutWithin14d => "opt_out_14d",
        }
    }
}

/// Totals for one variant. Return windows only count cohorts whose window is complete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentVariantSummary {
    pub enrolled: i64,
    pub first_value: i64,
    pub eligible_days7_13: i64,
    pub retained_days7_13: i64,
    pub eligible_days28_34: i64,
    pub retained_days28_34: i64,
    pub setup_autojoin_on: i64,
    pub setup_autojoin_off: i64,
    pub autojoin_off_7d: i64,
    pub left_14d: i64,
    pub opt_out_14d: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentSummary {
    pub experiment: String,
    pub started_on: Option<String>,
    pub control: ExperimentVariantSummary,
    pub test: ExperimentVariantSummary,
}

impl SqliteStore {
    /// Returns the server's variant, enrolling it on first exposure when it is eligible. An
    /// already enrolled server keeps its variant even if the mode later changes.
    pub fn enroll_guild_experiment(
        &self,
        guild_id: &str,
        experiment: &str,
        mode: ExperimentMode,
        now: i64,
    ) -> Result<Option<ExperimentVariant>, StoreError> {
        validate_experiment(experiment)?;
        if guild_id.trim().is_empty() {
            return Err(StoreError::InvalidGuildId);
        }
        let transaction = self.connection().unchecked_transaction()?;
        if let Some(variant) = enrolled_variant(&transaction, guild_id, experiment)? {
            transaction.commit()?;
            return Ok(Some(variant));
        }
        let variant = match mode {
            ExperimentMode::Off => None,
            ExperimentMode::Assign | ExperimentMode::Force(_) => {
                let lifecycle: Option<(Option<i64>, Option<i64>, String)> = transaction
                    .query_row(
                        "SELECT setup_completed_at, first_value_at, install_source
                         FROM guild_growth_lifecycle WHERE guild_id = ?1",
                        [guild_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let activated = lifecycle
                    .as_ref()
                    .is_some_and(|(setup, first, _)| setup.is_some() || first.is_some());
                let baseline = lifecycle
                    .as_ref()
                    .is_some_and(|(_, _, source)| source == "baseline");
                match mode {
                    _ if activated => None,
                    ExperimentMode::Force(variant) => Some(variant),
                    _ if baseline => None,
                    _ => Some(experiment_variant(experiment, guild_id)),
                }
            }
        };
        if let Some(variant) = variant {
            transaction.execute(
                "INSERT INTO guild_experiment (guild_id, experiment, variant, enrolled_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![guild_id, experiment, variant.as_database(), now],
            )?;
            // The first enrollment marks the start of the experiment's prospective series.
            transaction.execute(
                "INSERT INTO experiment_daily_metric (day, experiment, variant, event, value)
                 SELECT ?1, ?2, 'all', 'started', 1
                 WHERE NOT EXISTS (SELECT 1 FROM experiment_daily_metric
                   WHERE experiment = ?2 AND event = 'started')",
                params![utc_day_key_from_unix_millis(now), experiment],
            )?;
            add_experiment_daily(
                &transaction,
                now,
                experiment,
                variant,
                ExperimentEvent::Enrolled,
            )?;
        }
        transaction.commit()?;
        Ok(variant)
    }

    /// The server's variant without enrolling it.
    pub fn guild_experiment_variant(
        &self,
        guild_id: &str,
        experiment: &str,
    ) -> Result<Option<ExperimentVariant>, StoreError> {
        enrolled_variant(self.connection(), guild_id, experiment)
    }

    /// Records the first confirmed setup of each enrolled experiment, with its autojoin choice.
    /// Later reconfigurations do not change these totals.
    pub fn record_experiment_setup(
        &self,
        guild_id: &str,
        autojoin: bool,
        now: i64,
    ) -> Result<(), StoreError> {
        let transaction = self.connection().unchecked_transaction()?;
        for (experiment, variant) in enrollments(&transaction, guild_id)? {
            let changed = transaction.execute(
                "UPDATE guild_experiment SET setup_at = ?3, setup_autojoin = ?4
                 WHERE guild_id = ?1 AND experiment = ?2 AND setup_at IS NULL",
                params![guild_id, experiment, now, autojoin],
            )?;
            if changed != 0 {
                add_experiment_daily(
                    &transaction,
                    now,
                    &experiment,
                    variant,
                    if autojoin {
                        ExperimentEvent::SetupAutojoinOn
                    } else {
                        ExperimentEvent::SetupAutojoinOff
                    },
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Identity-free per-variant totals.
    pub fn experiment_summary(
        &self,
        experiment: &str,
        now: i64,
    ) -> Result<ExperimentSummary, StoreError> {
        validate_experiment(experiment)?;
        let connection = self.connection();
        let started_on: Option<String> = connection.query_row(
            "SELECT MIN(day) FROM experiment_daily_metric WHERE experiment = ?1 AND event = 'started'",
            [experiment],
            |row| row.get(0),
        )?;
        let today = utc_day_key_from_unix_millis(now);
        let variant = |variant: ExperimentVariant| -> Result<ExperimentVariantSummary, StoreError> {
            let total = |event: &str| -> Result<i64, StoreError> {
                connection
                    .query_row(
                        "SELECT COALESCE(SUM(value), 0) FROM experiment_daily_metric
                         WHERE experiment = ?1 AND variant = ?2 AND event = ?3",
                        params![experiment, variant.as_database(), event],
                        |row| row.get(0),
                    )
                    .map_err(StoreError::from)
            };
            // Cohorts are keyed by the UTC day of the first read, as in the growth series.
            let window = |event: &str, end: i64| -> Result<(i64, i64), StoreError> {
                connection
                    .query_row(
                        "SELECT
                           COALESCE(SUM(CASE WHEN event = 'first_value' THEN value END), 0),
                           COALESCE(SUM(CASE WHEN event = ?3 THEN value END), 0)
                         FROM experiment_daily_metric
                         WHERE experiment = ?1 AND variant = ?2
                           AND date(day, '+' || ?4 || ' days') <= ?5",
                        params![experiment, variant.as_database(), event, end, today],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(StoreError::from)
            };
            let (eligible_days7_13, retained_days7_13) = window("retained_days7_13", 14)?;
            let (eligible_days28_34, retained_days28_34) = window("retained_days28_34", 35)?;
            Ok(ExperimentVariantSummary {
                enrolled: total(ExperimentEvent::Enrolled.as_database())?,
                first_value: total(ExperimentEvent::FirstValue.as_database())?,
                eligible_days7_13,
                retained_days7_13,
                eligible_days28_34,
                retained_days28_34,
                setup_autojoin_on: total(ExperimentEvent::SetupAutojoinOn.as_database())?,
                setup_autojoin_off: total(ExperimentEvent::SetupAutojoinOff.as_database())?,
                autojoin_off_7d: total(ExperimentEvent::AutojoinOffWithin7d.as_database())?,
                left_14d: total(ExperimentEvent::LeftWithin14d.as_database())?,
                opt_out_14d: total(ExperimentEvent::OptOutWithin14d.as_database())?,
            })
        };
        Ok(ExperimentSummary {
            experiment: experiment.to_owned(),
            started_on,
            control: variant(ExperimentVariant::Control)?,
            test: variant(ExperimentVariant::Test)?,
        })
    }
}

/// Called once, inside the transaction that records a server's first read.
pub(crate) fn record_experiment_first_value(
    transaction: &rusqlite::Transaction<'_>,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    for (experiment, variant) in enrollments(transaction, guild_id)? {
        add_experiment_daily(
            transaction,
            now,
            &experiment,
            variant,
            ExperimentEvent::FirstValue,
        )?;
    }
    Ok(())
}

/// Mirrors a fixed-window return already counted in the growth series, on the same cohort day.
pub(crate) fn record_experiment_return(
    transaction: &rusqlite::Transaction<'_>,
    guild_id: &str,
    cohort_day: &str,
    window_event: &str,
) -> Result<(), StoreError> {
    for (experiment, variant) in enrollments(transaction, guild_id)? {
        add_experiment_daily_on(transaction, cohort_day, &experiment, variant, window_event)?;
    }
    Ok(())
}

/// Counts a departure within 14 days of enrollment.
pub(crate) fn record_experiment_departure(
    transaction: &rusqlite::Transaction<'_>,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    for (experiment, variant, enrolled_at) in enrollments_with_time(transaction, guild_id)? {
        if (0..GUARDRAIL_WINDOW_MS).contains(&now.saturating_sub(enrolled_at)) {
            add_experiment_daily(
                transaction,
                now,
                &experiment,
                variant,
                ExperimentEvent::LeftWithin14d,
            )?;
        }
    }
    Ok(())
}

/// Counts a member's passive opt-out within 14 days of the server's enrollment.
pub(crate) fn record_experiment_opt_out(
    connection: &rusqlite::Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    for (experiment, variant, enrolled_at) in enrollments_with_time(connection, guild_id)? {
        if (0..GUARDRAIL_WINDOW_MS).contains(&now.saturating_sub(enrolled_at)) {
            add_experiment_daily(
                connection,
                now,
                &experiment,
                variant,
                ExperimentEvent::OptOutWithin14d,
            )?;
        }
    }
    Ok(())
}

/// Counts autojoin being turned off within 7 days of a first setup that ended with it on. Each
/// enrolled server counts at most once per experiment.
pub(crate) fn record_experiment_autojoin_off(
    connection: &rusqlite::Connection,
    guild_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    for (experiment, variant) in enrollments(connection, guild_id)? {
        let changed = connection.execute(
            "UPDATE guild_experiment SET autojoin_off_at = ?3
             WHERE guild_id = ?1 AND experiment = ?2 AND setup_autojoin = 1
               AND autojoin_off_at IS NULL AND setup_at IS NOT NULL
               AND ?3 >= setup_at AND ?3 - setup_at < ?4",
            params![guild_id, experiment, now, AUTOJOIN_OFF_WINDOW_MS],
        )?;
        if changed != 0 {
            add_experiment_daily(
                connection,
                now,
                &experiment,
                variant,
                ExperimentEvent::AutojoinOffWithin7d,
            )?;
        }
    }
    Ok(())
}

fn enrolled_variant(
    connection: &rusqlite::Connection,
    guild_id: &str,
    experiment: &str,
) -> Result<Option<ExperimentVariant>, StoreError> {
    connection
        .query_row(
            "SELECT variant FROM guild_experiment WHERE guild_id = ?1 AND experiment = ?2",
            params![guild_id, experiment],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|value| ExperimentVariant::from_database(&value))
        .transpose()
}

fn enrollments(
    connection: &rusqlite::Connection,
    guild_id: &str,
) -> Result<Vec<(String, ExperimentVariant)>, StoreError> {
    Ok(enrollments_with_time(connection, guild_id)?
        .into_iter()
        .map(|(experiment, variant, _)| (experiment, variant))
        .collect())
}

fn enrollments_with_time(
    connection: &rusqlite::Connection,
    guild_id: &str,
) -> Result<Vec<(String, ExperimentVariant, i64)>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT experiment, variant, enrolled_at FROM guild_experiment
         WHERE guild_id = ?1 ORDER BY experiment",
    )?;
    let rows = statement
        .query_map([guild_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(experiment, variant, enrolled_at)| {
            Ok((
                experiment,
                ExperimentVariant::from_database(&variant)?,
                enrolled_at,
            ))
        })
        .collect()
}

fn add_experiment_daily(
    connection: &rusqlite::Connection,
    now: i64,
    experiment: &str,
    variant: ExperimentVariant,
    event: ExperimentEvent,
) -> Result<(), StoreError> {
    add_experiment_daily_on(
        connection,
        &utc_day_key_from_unix_millis(now),
        experiment,
        variant,
        event.as_database(),
    )
}

fn add_experiment_daily_on(
    connection: &rusqlite::Connection,
    day: &str,
    experiment: &str,
    variant: ExperimentVariant,
    event: &str,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO experiment_daily_metric (day, experiment, variant, event, value)
         VALUES (?1, ?2, ?3, ?4, 1)
         ON CONFLICT(day, experiment, variant, event) DO UPDATE SET value = value + 1",
        params![day, experiment, variant.as_database(), event],
    )?;
    Ok(())
}

fn validate_experiment(experiment: &str) -> Result<(), StoreError> {
    if EXPERIMENTS.contains(&experiment) {
        Ok(())
    } else {
        Err(StoreError::InvalidOperationalTelemetry(
            experiment.to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 60 * 60 * 1_000;

    fn assign(store: &SqliteStore, guild: &str, now: i64) -> Option<ExperimentVariant> {
        store
            .enroll_guild_experiment(
                guild,
                SETUP_AUTOJOIN_EXPERIMENT,
                ExperimentMode::Assign,
                now,
            )
            .unwrap()
    }

    fn guild_with(variant: ExperimentVariant) -> String {
        (0..)
            .map(|n| format!("1{n:017}"))
            .find(|id| experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, id) == variant)
            .unwrap()
    }

    #[test]
    fn assignment_is_stable_and_balanced() {
        let ids = (0..10_000)
            .map(|n| format!("{}", 1_500_000_000_000_000_000_u64 + n * 7_919))
            .collect::<Vec<_>>();
        let tests = ids
            .iter()
            .filter(|id| {
                experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, id) == ExperimentVariant::Test
            })
            .count();
        assert!((4_800..=5_200).contains(&tests), "test share {tests}/10000");
        // Pure function of (experiment, server): same answer every call and in every process.
        for id in ids.iter().take(200) {
            assert_eq!(
                experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, id),
                experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, id)
            );
        }
        // The two experiments split servers independently, not identically.
        let same = ids
            .iter()
            .filter(|id| {
                experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, id)
                    == experiment_variant(QUIET_DEFAULT_EXPERIMENT, id)
            })
            .count();
        assert!((4_800..=5_200).contains(&same), "agreement {same}/10000");

        // A stored enrollment keeps its variant across reopenings and mode changes.
        let store = SqliteStore::open_in_memory().unwrap();
        let first = assign(&store, &ids[0], 0).unwrap();
        assert_eq!(
            first,
            experiment_variant(SETUP_AUTOJOIN_EXPERIMENT, &ids[0])
        );
        assert_eq!(assign(&store, &ids[0], HOUR_MS), Some(first));
        assert_eq!(
            store
                .enroll_guild_experiment(&ids[0], SETUP_AUTOJOIN_EXPERIMENT, ExperimentMode::Off, 0)
                .unwrap(),
            Some(first)
        );
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, 0)
            .unwrap();
        assert_eq!(summary.control.enrolled + summary.test.enrolled, 1);
        assert_eq!(summary.started_on.as_deref(), Some("1970-01-01"));
    }

    #[test]
    fn servers_already_set_up_or_activated_and_baseline_inventory_stay_out() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.record_guild_join("activated", None, 0).unwrap();
        store
            .record_guild_first_value("activated", HOUR_MS)
            .unwrap();
        store.record_guild_join("configured", None, 0).unwrap();
        store
            .record_guild_setup_completed("configured", HOUR_MS)
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO guild_growth_lifecycle
                   (guild_id, first_joined_at, last_joined_at, install_source)
                 VALUES ('inventory', 0, 0, 'baseline')",
                [],
            )
            .unwrap();
        for guild in ["activated", "configured", "inventory"] {
            assert_eq!(assign(&store, guild, 2 * HOUR_MS), None, "{guild}");
        }
        // Off never enrolls a new server.
        store.record_guild_join("new", None, 0).unwrap();
        assert_eq!(
            store
                .enroll_guild_experiment("new", SETUP_AUTOJOIN_EXPERIMENT, ExperimentMode::Off, 0)
                .unwrap(),
            None
        );
        // QA force reaches baseline inventory, but never a server that was already set up.
        let force = ExperimentMode::Force(ExperimentVariant::Test);
        assert_eq!(
            store
                .enroll_guild_experiment("inventory", SETUP_AUTOJOIN_EXPERIMENT, force, 0)
                .unwrap(),
            Some(ExperimentVariant::Test)
        );
        assert_eq!(
            store
                .enroll_guild_experiment("configured", SETUP_AUTOJOIN_EXPERIMENT, force, 0)
                .unwrap(),
            None
        );
        // A server unknown to the lifecycle table is new and eligible.
        assert!(assign(&store, "never-seen", 0).is_some());
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, 0)
            .unwrap();
        assert_eq!(summary.control.enrolled + summary.test.enrolled, 2);
    }

    #[test]
    fn first_activation_and_returns_are_counted_per_variant_and_survive_a_purge() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Retention tracking is already running, as in production.
        store.record_guild_first_value("seed", 0).unwrap();
        let test = guild_with(ExperimentVariant::Test);
        let control = guild_with(ExperimentVariant::Control);
        let first = 3 * DAY_MS;
        for guild in [&test, &control] {
            store
                .record_guild_join(guild, None, first - HOUR_MS)
                .unwrap();
            assert!(assign(&store, guild, first - HOUR_MS).is_some());
            store.record_guild_first_value(guild, first).unwrap();
        }
        // Only the test server comes back in days 7-13.
        store
            .record_guild_activity(&test, first + 8 * DAY_MS)
            .unwrap();
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, first + 14 * DAY_MS)
            .unwrap();
        assert_eq!(summary.test.first_value, 1);
        assert_eq!(summary.control.first_value, 1);
        assert_eq!(
            (
                summary.test.eligible_days7_13,
                summary.test.retained_days7_13
            ),
            (1, 1)
        );
        assert_eq!(
            (
                summary.control.eligible_days7_13,
                summary.control.retained_days7_13
            ),
            (1, 0)
        );
        // The 28-34 window is not complete yet, so it has no eligible cohort.
        assert_eq!(summary.test.eligible_days28_34, 0);

        // Both servers leave and their rows are purged; the totals stay.
        for guild in [&test, &control] {
            store
                .record_guild_departure(guild, first + 20 * DAY_MS)
                .unwrap();
            store.purge_guild_data(guild).unwrap();
            assert_eq!(
                store
                    .guild_experiment_variant(guild, SETUP_AUTOJOIN_EXPERIMENT)
                    .unwrap(),
                None
            );
        }
        let after = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, first + 14 * DAY_MS)
            .unwrap();
        assert_eq!(after, summary);
    }

    #[test]
    fn a_first_read_before_enrollment_is_never_attributed() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.record_guild_first_value("old", 0).unwrap();
        assert_eq!(assign(&store, "old", HOUR_MS), None);
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, HOUR_MS)
            .unwrap();
        assert_eq!(summary.control.first_value + summary.test.first_value, 0);
    }

    #[test]
    fn guardrails_count_quick_departures_opt_outs_and_autojoin_switched_off() {
        let store = SqliteStore::open_in_memory().unwrap();
        let force = ExperimentMode::Force(ExperimentVariant::Test);
        for guild in ["kept", "left", "late"] {
            store.record_guild_join(guild, None, 0).unwrap();
            store
                .enroll_guild_experiment(guild, SETUP_AUTOJOIN_EXPERIMENT, force, 0)
                .unwrap();
        }
        store
            .record_experiment_setup("kept", true, HOUR_MS)
            .unwrap();
        // A second confirm does not count as a second setup.
        store
            .record_experiment_setup("kept", false, 2 * HOUR_MS)
            .unwrap();
        store
            .record_experiment_setup("left", false, HOUR_MS)
            .unwrap();
        store.set_opt_out_at("kept", "member", 2 * DAY_MS).unwrap();
        // The same member opting out again is not a second opt-out.
        store.set_opt_out_at("kept", "member", 2 * DAY_MS).unwrap();
        store.set_opt_out_at("left", "member", 15 * DAY_MS).unwrap();
        store.record_guild_departure("left", 3 * DAY_MS).unwrap();
        store.record_guild_departure("late", 15 * DAY_MS).unwrap();
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, 0)
            .unwrap();
        assert_eq!(summary.test.setup_autojoin_on, 1);
        assert_eq!(summary.test.setup_autojoin_off, 1);
        assert_eq!(summary.test.left_14d, 1);
        assert_eq!(summary.test.opt_out_14d, 1);
        assert_eq!(summary.control, ExperimentVariantSummary::default());
    }

    #[test]
    fn autojoin_switched_off_counts_once_within_seven_days_of_a_setup_with_it_on() {
        let store = SqliteStore::open_in_memory().unwrap();
        let now = crate::guild_config::now_ms();
        let force = ExperimentMode::Force(ExperimentVariant::Test);
        let on = || crate::GuildConfigPatch {
            autojoin: Some(true),
            ..Default::default()
        };
        let off = || crate::GuildConfigPatch {
            autojoin: Some(false),
            ..Default::default()
        };
        for (guild, setup_at, autojoin) in [
            ("recent", now - HOUR_MS, true),
            ("old-setup", now - 8 * DAY_MS, true),
            ("chose-off", now - HOUR_MS, false),
            ("reset", now - HOUR_MS, true),
        ] {
            store
                .enroll_guild_experiment(guild, SETUP_AUTOJOIN_EXPERIMENT, force, setup_at)
                .unwrap();
            store
                .record_experiment_setup(guild, autojoin, setup_at)
                .unwrap();
            store.update_guild_config(guild, on()).unwrap();
        }
        // Turning it off, on and off again counts once.
        store.update_guild_config("recent", off()).unwrap();
        store.update_guild_config("recent", on()).unwrap();
        store.update_guild_config("recent", off()).unwrap();
        store.update_guild_config("old-setup", off()).unwrap();
        store.update_guild_config("chose-off", off()).unwrap();
        store.reset_guild_config("reset").unwrap();
        // A server outside the experiment changes nothing.
        store.update_guild_config("outside", on()).unwrap();
        store.update_guild_config("outside", off()).unwrap();
        let summary = store
            .experiment_summary(SETUP_AUTOJOIN_EXPERIMENT, now)
            .unwrap();
        assert_eq!(summary.test.autojoin_off_7d, 2);
        assert_eq!(summary.test.setup_autojoin_on, 3);
        assert_eq!(summary.test.setup_autojoin_off, 1);
    }
}
