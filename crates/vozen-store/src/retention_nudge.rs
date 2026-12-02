//! One-time hints. A row only records that a hint was shown, so it is never shown twice; it is
//! deleted with the server's (or the member's) other data.

use rusqlite::params;

use crate::{SqliteStore, StoreError};

/// R6: one line on how to bring Vozen back, when it leaves a server's first session.
pub const SESSION_CLOSE_HINT: &str = "session_close_hint";
/// R8: one `/voice` suggestion after a member's first read in a server.
pub const VOICE_INVITE: &str = "voice_invite";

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

    /// Claims the `/voice` suggestion for a member whose first read in this server was just
    /// queued. A member gets it at most once, and never after choosing a voice in any server.
    pub fn claim_voice_invite(
        &self,
        guild_id: &str,
        user_id: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        let transaction = self.connection().unchecked_transaction()?;
        let first_read: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM talk_stats
               WHERE guild_id = ?1 AND user_id = ?2 AND spoken_count = 1)",
            params![guild_id, user_id],
            |row| row.get(0),
        )?;
        let chose_voice: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM user_voice WHERE user_id = ?1)",
            [user_id],
            |row| row.get(0),
        )?;
        let inserted = if first_read && !chose_voice {
            transaction.execute(
                "INSERT OR IGNORE INTO user_retention_nudge (user_id, nudge, shown_at)
                 VALUES (?1, ?2, ?3)",
                params![user_id, VOICE_INVITE, now],
            )?
        } else {
            0
        };
        transaction.commit()?;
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

    #[test]
    fn the_voice_invite_is_claimed_once_per_member_after_a_first_read() {
        let store = SqliteStore::open_in_memory().unwrap();
        // No read yet.
        assert!(!store.claim_voice_invite("7", "u", 1).unwrap());
        store.bump_talk("7", "u", "2026-12-02").unwrap();
        assert!(store.claim_voice_invite("7", "u", 1).unwrap());
        assert!(!store.claim_voice_invite("7", "u", 2).unwrap());
        // A first read in another server does not repeat it.
        store.bump_talk("8", "u", "2026-12-02").unwrap();
        assert!(!store.claim_voice_invite("8", "u", 3).unwrap());
        // Only the first read in a server qualifies.
        store.bump_talk("7", "v", "2026-12-01").unwrap();
        store.bump_talk("7", "v", "2026-12-02").unwrap();
        assert!(!store.claim_voice_invite("7", "v", 3).unwrap());
        // A member who already chose a voice, in any server, never sees it.
        store
            .set_user_voice(
                "9",
                "w",
                &crate::UserVoice {
                    model: "pt_PT-tugão-medium".into(),
                    speed: 1.0,
                    engine: crate::UserEngine::Piper,
                },
            )
            .unwrap();
        store.bump_talk("7", "w", "2026-12-02").unwrap();
        assert!(!store.claim_voice_invite("7", "w", 3).unwrap());
        // Erasing the member's data forgets that the suggestion was shown.
        store.erase_user_data("u").unwrap();
        store.bump_talk("7", "u", "2026-12-03").unwrap();
        assert!(store.claim_voice_invite("7", "u", 4).unwrap());
    }
}
