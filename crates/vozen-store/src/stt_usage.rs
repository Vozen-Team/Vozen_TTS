//! Server-authoritative daily speech-to-text usage.
//!
//! The public reservation method deliberately does not accept a day or timestamp. It derives the
//! UTC day from the machine running Vozen, so changing a user's Discord/PC clock cannot create a
//! second reset. The private day-aware helper exists only for deterministic store tests.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::params;

use crate::{
    SqliteStore, StoreError, translation::rolling_window_start, utc_day_key_from_unix_millis,
};

pub const PLUS_STT_DAILY_LIMIT_MS: i64 = 60 * 60 * 1_000;
pub const PREMIUM_STT_DAILY_LIMIT_MS: i64 = 30 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SttUsageReservation {
    pub allowed: bool,
    /// The UTC day that was charged. A refund needs it, because the day may have changed since.
    pub day: String,
    pub used_ms: i64,
    pub remaining_ms: i64,
}

impl SqliteStore {
    /// Resolves the per-user transcription entitlement at the server's current decision time.
    /// Direct Plus always wins over a guild Premium entitlement because the quota is per person.
    pub fn stt_daily_limit_ms(
        &self,
        user_id: &str,
        guild_id: &str,
        now_ms: i64,
    ) -> Result<Option<i64>, StoreError> {
        if user_id.trim().is_empty() || guild_id.trim().is_empty() {
            return Err(StoreError::InvalidSttUsageInput);
        }
        if self.is_user_premium(user_id, now_ms)? {
            return Ok(Some(PLUS_STT_DAILY_LIMIT_MS));
        }
        if self.is_guild_premium(guild_id, now_ms)? {
            return Ok(Some(PREMIUM_STT_DAILY_LIMIT_MS));
        }
        Ok(None)
    }

    /// Atomically reserves actual audio milliseconds for the server's current UTC day.
    ///
    /// The caller must invoke this immediately before sending audio to Whisper. The operation is
    /// all-or-nothing and safe when multiple runtime tasks reserve the same user concurrently.
    pub fn reserve_stt_audio_ms(
        &self,
        user_id: &str,
        requested_ms: i64,
        limit_ms: i64,
    ) -> Result<SttUsageReservation, StoreError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().try_into().unwrap_or(i64::MAX))
            .unwrap_or_default();
        let day = utc_day_key_from_unix_millis(now_ms);
        self.reserve_stt_audio_ms_on_day(&day, user_id, requested_ms, limit_ms)
    }

    fn reserve_stt_audio_ms_on_day(
        &self,
        day: &str,
        user_id: &str,
        requested_ms: i64,
        limit_ms: i64,
    ) -> Result<SttUsageReservation, StoreError> {
        if !is_valid_day(day) || user_id.trim().is_empty() || requested_ms <= 0 || limit_ms <= 0 {
            return Err(StoreError::InvalidSttUsageInput);
        }

        // SQLite evaluates the conflict update atomically. A failed WHERE clause changes nothing,
        // which prevents two concurrent utterances from crossing the cap.
        let changed = self.connection().execute(
            "INSERT INTO stt_daily_usage (day, user_id, audio_ms)
             SELECT ?1, ?2, ?3
             WHERE ?3 <= ?4
             ON CONFLICT(day, user_id) DO UPDATE SET audio_ms = audio_ms + excluded.audio_ms
             WHERE stt_daily_usage.audio_ms + excluded.audio_ms <= ?4",
            params![day, user_id, requested_ms, limit_ms],
        )?;
        let used_ms: i64 = self
            .connection()
            .query_row(
                "SELECT audio_ms FROM stt_daily_usage WHERE day = ?1 AND user_id = ?2",
                params![day, user_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        Ok(SttUsageReservation {
            allowed: changed != 0,
            day: day.to_owned(),
            used_ms,
            remaining_ms: (limit_ms - used_ms).max(0),
        })
    }

    /// Gives back time that was reserved on `day` for audio nobody got a transcript of.
    pub fn refund_stt_audio_ms(&self, user_id: &str, day: &str, ms: i64) -> Result<(), StoreError> {
        if !is_valid_day(day) || user_id.trim().is_empty() || ms <= 0 {
            return Err(StoreError::InvalidSttUsageInput);
        }
        self.connection().execute(
            "UPDATE stt_daily_usage SET audio_ms = MAX(0, audio_ms - ?3)
             WHERE day = ?1 AND user_id = ?2",
            params![day, user_id, ms],
        )?;
        Ok(())
    }
}

fn is_valid_day(day: &str) -> bool {
    day.len() == 10
        && day.as_bytes()[4] == b'-'
        && day.as_bytes()[7] == b'-'
        && day
            .bytes()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

impl SqliteStore {
    /// Deletes the daily counters that no limit reads any more: transcription rows older than
    /// yesterday, kept one extra day for work that crosses midnight, and translation rows from
    /// before the rolling quota window. `today` is a UTC day key. Returns the rows removed.
    pub fn purge_old_usage_counters(&self, today: &str) -> Result<usize, StoreError> {
        if !is_valid_day(today) {
            return Err(StoreError::InvalidSttUsageInput);
        }
        let window_start = rolling_window_start(today)?;
        let transaction = self.connection().unchecked_transaction()?;
        let mut removed = transaction.execute(
            "DELETE FROM stt_daily_usage WHERE day < date(?1, '-1 day')",
            [today],
        )?;
        for table in ["translation_daily_usage", "translation_user_daily_usage"] {
            removed += transaction.execute(
                &format!("DELETE FROM {table} WHERE day < ?1"),
                [&window_start],
            )?;
        }
        transaction.commit()?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;

    fn reserve(
        store: &SqliteStore,
        day: &str,
        user: &str,
        ms: i64,
        limit: i64,
    ) -> SttUsageReservation {
        store
            .reserve_stt_audio_ms_on_day(day, user, ms, limit)
            .expect("reservation")
    }

    #[test]
    fn reserves_actual_audio_and_rejects_the_overflow_atomically() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert_eq!(
            reserve(&store, "2026-07-30", "user", 1_000, 3_000),
            SttUsageReservation {
                allowed: true,
                day: "2026-07-30".into(),
                used_ms: 1_000,
                remaining_ms: 2_000
            }
        );
        assert_eq!(
            reserve(&store, "2026-07-30", "user", 2_001, 3_000),
            SttUsageReservation {
                allowed: false,
                day: "2026-07-30".into(),
                used_ms: 1_000,
                remaining_ms: 2_000
            }
        );
        assert_eq!(
            reserve(&store, "2026-07-30", "user", 2_000, 3_000),
            SttUsageReservation {
                allowed: true,
                day: "2026-07-30".into(),
                used_ms: 3_000,
                remaining_ms: 0
            }
        );
    }

    #[test]
    fn usage_is_global_per_user_across_guilds_and_resets_only_on_a_new_server_day() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert!(reserve(&store, "2026-07-30", "user", 2_000, 3_000).allowed);
        assert!(!reserve(&store, "2026-07-30", "user", 2_000, 3_000).allowed);
        assert!(reserve(&store, "2026-07-31", "user", 2_000, 3_000).allowed);
        assert!(reserve(&store, "2026-07-30", "other", 2_000, 3_000).allowed);
    }

    #[test]
    fn old_usage_counters_are_purged_but_the_rolling_window_is_kept() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .connection()
            .execute_batch(
                "INSERT INTO stt_daily_usage (day, user_id, audio_ms) VALUES
                   ('2026-12-20', 'user', 1), ('2026-12-21', 'user', 1), ('2026-12-22', 'user', 1);
                 INSERT INTO translation_daily_usage (day, guild_id, chars) VALUES
                   ('2026-11-22', 'guild', 1), ('2026-11-23', 'guild', 1),
                   ('2026-12-22', 'guild', 1);
                 INSERT INTO translation_user_daily_usage (day, guild_id, user_id, chars) VALUES
                   ('2026-11-22', 'guild', 'user', 1), ('2026-11-23', 'guild', 'user', 1),
                   ('2026-12-22', 'guild', 'user', 1);",
            )
            .expect("counters");
        let days = |table: &str| -> Vec<String> {
            store
                .connection()
                .prepare(&format!("SELECT day FROM {table} ORDER BY day"))
                .expect("query")
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("days")
        };

        for invalid in ["", "today", "2026-13-40"] {
            assert!(store.purge_old_usage_counters(invalid).is_err());
        }
        assert_eq!(days("stt_daily_usage").len(), 3);

        assert_eq!(
            store.purge_old_usage_counters("2026-12-22").expect("purge"),
            3
        );
        assert_eq!(days("stt_daily_usage"), ["2026-12-21", "2026-12-22"]);
        for table in ["translation_daily_usage", "translation_user_daily_usage"] {
            assert_eq!(days(table), ["2026-11-23", "2026-12-22"], "{table}");
        }
        assert_eq!(
            store.purge_old_usage_counters("2026-12-22").expect("again"),
            0
        );
    }

    #[test]
    fn concurrent_reservations_never_cross_the_limit() {
        let path =
            std::env::temp_dir().join(format!("vozen-stt-usage-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Arc::new(Mutex::new(SqliteStore::open(&path).expect("store")));
        let threads = (0..8)
            .map(|_| {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    store
                        .lock()
                        .expect("lock")
                        .reserve_stt_audio_ms_on_day("2026-07-30", "user", 1_000, 3_000)
                        .expect("reserve")
                })
            })
            .collect::<Vec<_>>();
        let allowed = threads
            .into_iter()
            .filter_map(|thread| thread.join().ok())
            .filter(|reservation| reservation.allowed)
            .count();
        assert_eq!(allowed, 3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn refund_restores_time_and_never_goes_negative() {
        let store = SqliteStore::open_in_memory().expect("store");
        let yesterday = reserve(&store, "2026-07-30", "user", 3_000, 3_000);
        assert!(reserve(&store, "2026-07-31", "user", 1_000, 3_000).allowed);
        assert!(!reserve(&store, "2026-07-30", "user", 1_000, 3_000).allowed);

        // After midnight the time goes back to the day it was taken from.
        store
            .refund_stt_audio_ms("user", &yesterday.day, 1_000)
            .expect("refund");
        let restored = reserve(&store, "2026-07-30", "user", 1_000, 3_000);
        assert!(restored.allowed);
        assert_eq!(restored.used_ms, 3_000);

        store
            .refund_stt_audio_ms("user", "2026-07-30", 9_000)
            .expect("refund");
        assert_eq!(reserve(&store, "2026-07-30", "user", 1, 3_000).used_ms, 1);
        assert_eq!(
            reserve(&store, "2026-07-31", "user", 1, 3_000).used_ms,
            1_001
        );
        assert!(store.refund_stt_audio_ms("user", "2026-07-30", -1).is_err());
        assert!(store.refund_stt_audio_ms("user", "yesterday", 1).is_err());
    }

    #[test]
    fn public_api_uses_server_utc_day_without_a_client_timestamp_argument() {
        let store = SqliteStore::open_in_memory().expect("store");
        let result = store
            .reserve_stt_audio_ms("user", 1_000, 2_000)
            .expect("reserve");
        assert!(result.allowed);
        assert_eq!(result.used_ms, 1_000);
    }

    #[test]
    fn plus_has_sixty_minutes_and_premium_server_has_thirty_minutes_per_person() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .connection()
            .execute(
                "INSERT INTO premium_user (user_id, expires_at) VALUES ('plus', 10_000)",
                [],
            )
            .expect("plus");
        store
            .connection()
            .execute(
                "INSERT INTO premium_guild (guild_id, expires_at) VALUES ('premium-guild', 10_000)",
                [],
            )
            .expect("guild premium");
        assert_eq!(
            store
                .stt_daily_limit_ms("plus", "free-guild", 1)
                .expect("plus limit"),
            Some(PLUS_STT_DAILY_LIMIT_MS)
        );
        assert_eq!(
            store
                .stt_daily_limit_ms("member", "premium-guild", 1)
                .expect("premium limit"),
            Some(PREMIUM_STT_DAILY_LIMIT_MS)
        );
        assert_eq!(
            store
                .stt_daily_limit_ms("member", "free-guild", 1)
                .expect("no limit"),
            None
        );
    }
}
