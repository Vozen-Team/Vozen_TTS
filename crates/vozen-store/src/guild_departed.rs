//! Grace-period retention for guild-scoped data after a real Discord departure.
//!
//! The marker is intentionally separate from the purge job: a reconnect or re-invite can clear
//! it before the 30-day window expires, while a failed maintenance pass leaves it retryable.

use std::collections::HashSet;

use rusqlite::params;

use crate::{SqliteStore, StoreError};

pub const DEPARTURE_GRACE_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

impl SqliteStore {
    pub fn mark_guild_departed(&self, guild_id: &str, left_at: i64) -> Result<(), StoreError> {
        validate_guild_id(guild_id)?;
        self.connection().execute(
            "INSERT INTO guild_departed (guild_id, left_at) VALUES (?1, ?2)
             ON CONFLICT(guild_id) DO UPDATE SET left_at = excluded.left_at",
            params![guild_id, left_at],
        )?;
        Ok(())
    }

    pub fn unmark_guild_departed(&self, guild_id: &str) -> Result<(), StoreError> {
        validate_guild_id(guild_id)?;
        self.connection()
            .execute("DELETE FROM guild_departed WHERE guild_id = ?1", [guild_id])?;
        Ok(())
    }

    /// Servers of one shard that this database knows, that are not marked as departed and that are
    /// absent from the shard's READY list: Discord does not replay a removal that happened while
    /// the bot was offline. An empty list proves nothing, so it returns no server. A server that
    /// joined at or after `ready_at` cannot be in that list and is left out too.
    pub fn guilds_missing_from_ready(
        &self,
        shard_id: u32,
        shard_total: u32,
        ready_guild_ids: &[String],
        ready_at: i64,
    ) -> Result<Vec<String>, StoreError> {
        if ready_guild_ids.is_empty() || shard_total == 0 {
            return Ok(Vec::new());
        }
        let ready: HashSet<&str> = ready_guild_ids.iter().map(String::as_str).collect();
        let mut statement = self.connection().prepare(
            "SELECT guild_id FROM guild_growth_lifecycle WHERE last_joined_at < ?1
             UNION
             SELECT guild_id FROM guild_config
             WHERE NOT EXISTS (SELECT 1 FROM guild_growth_lifecycle lifecycle
                               WHERE lifecycle.guild_id = guild_config.guild_id)
             EXCEPT
             SELECT guild_id FROM guild_departed",
        )?;
        let known = statement
            .query_map([ready_at], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(known
            .into_iter()
            .filter(|guild_id| {
                !ready.contains(guild_id.as_str())
                    && guild_id
                        .parse::<u64>()
                        .is_ok_and(|id| (id >> 22) % u64::from(shard_total) == u64::from(shard_id))
            })
            .collect())
    }

    /// Erases every server whose grace period is over. A server that fails keeps its marker for
    /// the next pass and never blocks the others; the first failure is returned at the end.
    pub fn purge_departed_guilds(
        &self,
        now: i64,
        grace_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        if grace_ms < 0 {
            return Err(StoreError::InvalidDepartureGrace);
        }
        let cutoff = now.saturating_sub(grace_ms);
        let mut statement = self
            .connection()
            .prepare("SELECT guild_id FROM guild_departed WHERE left_at <= ?1")?;
        let guild_ids = statement
            .query_map([cutoff], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);

        let mut purged = Vec::with_capacity(guild_ids.len());
        let mut first_error = None;
        for guild_id in guild_ids {
            // `guild_departed` is part of the purge table set; keep this explicit as a safety net
            // if the set is ever narrowed for a compatibility reason.
            match self
                .purge_guild_data(&guild_id)
                .and_then(|()| self.unmark_guild_departed(&guild_id))
            {
                Ok(()) => purged.push(guild_id),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(purged), Err)
    }
}

fn validate_guild_id(guild_id: &str) -> Result<(), StoreError> {
    if guild_id.trim().is_empty() {
        return Err(StoreError::InvalidGuildId);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejoining_clears_the_marker_before_the_grace_window() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.mark_guild_departed("guild", 100).expect("mark");
        store.unmark_guild_departed("guild").expect("unmark");
        assert_eq!(
            store
                .purge_departed_guilds(100 + DEPARTURE_GRACE_MS + 1, DEPARTURE_GRACE_MS)
                .expect("purge"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn ready_ignores_other_shards_and_empty_lists() {
        let store = SqliteStore::open_in_memory().expect("store");
        let on_shard = |shard: u64, sequence: u64| (((sequence * 2 + shard) << 22) | 7).to_string();
        let (present, missing, configured, other_shard, just_joined) = (
            on_shard(0, 1),
            on_shard(0, 2),
            on_shard(0, 3),
            on_shard(1, 4),
            on_shard(0, 5),
        );
        for guild_id in [&present, &missing, &other_shard] {
            store.record_guild_join(guild_id, None, 1).expect("join");
        }
        store
            .record_guild_join(&just_joined, None, 1_000)
            .expect("join after ready");
        store
            .update_guild_config(&configured, crate::GuildConfigPatch::default())
            .expect("config without lifecycle");
        let ready = [present];

        let mut found = store
            .guilds_missing_from_ready(0, 2, &ready, 1_000)
            .expect("missing");
        found.sort();
        let mut expected = vec![missing.clone(), configured];
        expected.sort();
        assert_eq!(found, expected);
        assert_eq!(
            store
                .guilds_missing_from_ready(1, 2, &ready, 1_000)
                .expect("other shard"),
            vec![other_shard]
        );
        assert!(
            store
                .guilds_missing_from_ready(0, 2, &[], 1_000)
                .expect("empty ready")
                .is_empty()
        );

        store.mark_guild_departed(&missing, 5).expect("mark");
        assert!(
            !store
                .guilds_missing_from_ready(0, 2, &ready, 1_000)
                .expect("already marked")
                .contains(&missing)
        );
    }

    #[test]
    fn one_failed_purge_does_not_block_the_others() {
        let store = SqliteStore::open_in_memory().expect("store");
        for guild_id in ["1", "2", "3"] {
            store
                .set_nickname(guild_id, "user", "Rexy")
                .expect("nickname");
            store.mark_guild_departed(guild_id, 100).expect("mark");
        }
        store
            .connection()
            .execute_batch(
                "CREATE TRIGGER purge_fails BEFORE DELETE ON user_nickname
                 WHEN OLD.guild_id = '2' BEGIN SELECT RAISE(ABORT, 'locked'); END;",
            )
            .expect("trigger");

        assert!(
            store
                .purge_departed_guilds(100 + DEPARTURE_GRACE_MS, DEPARTURE_GRACE_MS)
                .is_err()
        );
        assert_eq!(store.nickname("1", "user").expect("nickname"), None);
        assert_eq!(store.nickname("3", "user").expect("nickname"), None);
        assert_eq!(
            store.nickname("2", "user").expect("nickname").as_deref(),
            Some("Rexy")
        );

        store
            .connection()
            .execute_batch("DROP TRIGGER purge_fails")
            .expect("drop trigger");
        assert_eq!(
            store
                .purge_departed_guilds(100 + DEPARTURE_GRACE_MS, DEPARTURE_GRACE_MS)
                .expect("retry"),
            vec!["2".to_owned()]
        );
    }

    #[test]
    fn expired_departure_purges_guild_data_but_keeps_paid_rights() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .set_nickname("guild", "user", "Rexy")
            .expect("nickname");
        store
            .connection()
            .execute(
                "INSERT INTO premium_guild (guild_id, expires_at) VALUES ('guild', 999)",
                [],
            )
            .expect("paid entitlement");
        store.mark_guild_departed("guild", 100).expect("mark");

        assert_eq!(
            store
                .purge_departed_guilds(100 + DEPARTURE_GRACE_MS, DEPARTURE_GRACE_MS)
                .expect("purge"),
            vec!["guild".to_owned()]
        );
        assert_eq!(store.nickname("guild", "user").expect("nickname"), None);
        let paid: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM premium_guild WHERE guild_id = 'guild'",
                [],
                |row| row.get(0),
            )
            .expect("paid count");
        assert_eq!(paid, 1);
    }
}
