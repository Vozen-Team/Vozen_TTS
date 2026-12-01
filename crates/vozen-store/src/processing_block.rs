//! Operator-only "do not process" list for accounts reported as under 13.
//!
//! When the operator learns that a Discord user is under 13 (or under the age of digital consent
//! where they live), the user's data is erased and the account is blocked from further processing
//! (COPPA; GDPR art. 8). The list keeps only a domain-separated SHA-256 of the Discord ID, never
//! the raw ID. This is pseudonymisation, not anonymisation: the hash is unkeyed, so anyone who
//! holds the database and a candidate ID can test it. It is deliberately *not* part of
//! `/privacy erase`, so erasing can never lift a block.
//! Like the runtime outbox it is a runtime table: local to SQLite and not mirrored to Postgres.

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{SqliteStore, StoreError};

pub(crate) fn install_processing_block_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS privacy_processing_block (
           user_hash TEXT PRIMARY KEY,
           reason TEXT NOT NULL,
           created_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

/// Why an account is blocked. Stored as text so the reason survives future variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessingBlockReason {
    /// Reported as under 13 or under the age of digital consent in their country.
    UnderAge,
}

impl ProcessingBlockReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnderAge => "under_age",
        }
    }
}

/// The stored key for a Discord user ID. Exposed so a caller can match a snapshot of
/// [`SqliteStore::processing_block_keys`] without touching SQLite on every event.
#[must_use]
pub fn processing_block_key(user_id: &str) -> String {
    block_hash(user_id)
}

fn block_hash(user_id: &str) -> String {
    Sha256::digest(format!("vozen-processing-block-v1:{user_id}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_user_id(user_id: &str) -> bool {
    (17..=20).contains(&user_id.len()) && user_id.bytes().all(|byte| byte.is_ascii_digit())
}

/// Block check usable inside another store transaction (votes, giveaway entries).
pub(crate) fn is_blocked_on(connection: &Connection, user_id: &str) -> Result<bool, StoreError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM privacy_processing_block WHERE user_hash = ?1)",
        [block_hash(user_id)],
        |row| row.get(0),
    )?)
}

impl SqliteStore {
    /// Erases every record `/privacy erase` would erase for `user_id` and blocks the account from
    /// further processing, in one transaction. Paid entitlements and financial records are kept,
    /// exactly as in `/privacy erase`. Returns `false` for an invalid Discord ID.
    pub fn erase_and_block_user(
        &self,
        user_id: &str,
        reason: ProcessingBlockReason,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        if !valid_user_id(user_id) {
            return Ok(false);
        }
        let transaction = self.connection().unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO privacy_processing_block (user_hash, reason, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_hash) DO UPDATE SET reason = excluded.reason",
            params![block_hash(user_id), reason.as_str(), now_ms],
        )?;
        self.erase_user_rows(&transaction, user_id)?;
        transaction.commit()?;
        self.pending_user_data.invalidate(user_id);
        Ok(true)
    }

    /// Whether the operator blocked this Discord account from processing.
    pub fn is_processing_blocked(&self, user_id: &str) -> Result<bool, StoreError> {
        is_blocked_on(self.connection(), user_id)
    }

    /// Every stored block key, for an in-memory snapshot on hot paths.
    pub fn processing_block_keys(&self) -> Result<std::collections::HashSet<String>, StoreError> {
        let mut statement = self
            .connection()
            .prepare("SELECT user_hash FROM privacy_processing_block")?;
        let keys = statement.query_map([], |row| row.get(0))?;
        keys.collect::<Result<_, _>>().map_err(StoreError::from)
    }

    /// Lifts a block (for example after a mistaken report). Returns whether one existed.
    pub fn unblock_processing(&self, user_id: &str) -> Result<bool, StoreError> {
        Ok(self.connection().execute(
            "DELETE FROM privacy_processing_block WHERE user_hash = ?1",
            [block_hash(user_id)],
        )? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "123456789012345678";
    const OTHER: &str = "223456789012345678";

    #[test]
    fn erase_and_block_removes_personal_rows_and_survives_privacy_erase() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.set_opt_out("guild", CHILD).expect("child row");
        store.set_opt_out("guild", OTHER).expect("other row");
        store.set_nickname("guild", CHILD, "kid").expect("nickname");

        assert!(
            store
                .erase_and_block_user(CHILD, ProcessingBlockReason::UnderAge, 10)
                .expect("block")
        );
        assert!(!store.is_opted_out("guild", CHILD).expect("erased"));
        assert_eq!(store.nickname("guild", CHILD).expect("nickname"), None);
        assert!(store.is_opted_out("guild", OTHER).expect("untouched"));
        assert!(store.is_processing_blocked(CHILD).expect("blocked"));
        assert!(!store.is_processing_blocked(OTHER).expect("not blocked"));

        store.erase_user_data(CHILD).expect("privacy erase");
        assert!(store.is_processing_blocked(CHILD).expect("still blocked"));
    }

    #[test]
    fn the_block_list_never_stores_the_raw_discord_id() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .erase_and_block_user(CHILD, ProcessingBlockReason::UnderAge, 10)
            .expect("block");
        let stored: String = store
            .connection()
            .query_row(
                "SELECT user_hash FROM privacy_processing_block",
                [],
                |row| row.get(0),
            )
            .expect("row");
        assert!(!stored.contains(CHILD));
        assert_eq!(stored.len(), 64);
        let keys = store.processing_block_keys().expect("keys");
        assert!(keys.contains(&processing_block_key(CHILD)));
        assert!(!keys.contains(&processing_block_key(OTHER)));
    }

    #[test]
    fn blocked_accounts_get_no_vote_reward_and_no_giveaway_entry() {
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .erase_and_block_user(CHILD, ProcessingBlockReason::UnderAge, 1)
            .expect("block");
        assert_eq!(
            store
                .claim_topgg_vote_reward_at(Some("evt-child"), CHILD, 1_000_000, SECRET, None)
                .expect("vote"),
            crate::TopggVoteRewardResult::Blocked
        );
        assert_eq!(
            store
                .claim_topgg_vote_reward_at(Some("evt-child"), CHILD, 1_000_001, SECRET, None)
                .expect("replay"),
            crate::TopggVoteRewardResult::DuplicateEvent
        );
        let rewards: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM vote_reward", [], |row| row.get(0))
            .expect("count");
        assert_eq!(rewards, 0);
        assert!(matches!(
            store
                .claim_topgg_vote_reward_at(Some("evt-other"), OTHER, 1_000_000, SECRET, None)
                .expect("other vote"),
            crate::TopggVoteRewardResult::Granted { .. }
        ));
    }

    #[test]
    fn block_is_idempotent_reversible_and_rejects_invalid_ids() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert!(
            !store
                .erase_and_block_user("not-an-id", ProcessingBlockReason::UnderAge, 1)
                .expect("invalid")
        );
        store
            .erase_and_block_user(CHILD, ProcessingBlockReason::UnderAge, 1)
            .expect("block");
        store
            .erase_and_block_user(CHILD, ProcessingBlockReason::UnderAge, 2)
            .expect("block twice");
        assert!(store.unblock_processing(CHILD).expect("unblock"));
        assert!(!store.unblock_processing(CHILD).expect("already unblocked"));
        assert!(!store.is_processing_blocked(CHILD).expect("lifted"));
    }
}
