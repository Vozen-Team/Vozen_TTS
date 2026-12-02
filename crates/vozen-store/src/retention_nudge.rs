//! One-time hints. A row only records that a hint was shown, so it is never shown twice; it is
//! deleted with the server's (or the member's) other data.

use rusqlite::params;

use crate::{SqliteStore, StoreError};

/// R6: one line on how to bring Vozen back, when it leaves a server's first session.
pub const SESSION_CLOSE_HINT: &str = "session_close_hint";

impl SqliteStore {
    /// Claims a once-per-server hint. Returns `false` when the server already had it.
    pub fn claim_guild_nudge(
        &self,
        guild_id: &str,
        nudge: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        if guild_id.trim().is_empty() {
            return Err(StoreError::InvalidGuildId);
        }
        let inserted = self.connection().execute(
            "INSERT OR IGNORE INTO guild_retention_nudge (guild_id, nudge, shown_at)
             VALUES (?1, ?2, ?3)",
            params![guild_id, nudge, now],
        )?;
        Ok(inserted != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_nudge_is_claimed_once_and_purged_with_the_server() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store.claim_guild_nudge("7", SESSION_CLOSE_HINT, 1).unwrap());
        assert!(!store.claim_guild_nudge("7", SESSION_CLOSE_HINT, 2).unwrap());
        assert!(store.claim_guild_nudge("8", SESSION_CLOSE_HINT, 2).unwrap());
        store.purge_guild_data("7").unwrap();
        assert!(store.claim_guild_nudge("7", SESSION_CLOSE_HINT, 3).unwrap());
        assert!(!store.claim_guild_nudge("8", SESSION_CLOSE_HINT, 3).unwrap());
    }
}
