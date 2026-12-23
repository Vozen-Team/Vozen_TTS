use rusqlite::params;
use vozen_core::blocked_word_key;

use crate::{SqliteStore, StoreError};

/// Bounds per-message moderation work and unbounded guild database growth.
pub const MAX_BLOCKWORDS: i64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddBlockwordResult {
    Ok,
    Limit,
}

impl SqliteStore {
    pub fn get_blocklist(&self, guild_id: &str) -> Result<Vec<String>, StoreError> {
        let mut statement = self
            .connection()
            .prepare("SELECT word FROM blocklist WHERE guild_id = ?1 ORDER BY word ASC")?;
        let rows = statement.query_map([guild_id], |row| row.get(0))?;
        rows.collect::<Result<_, _>>().map_err(StoreError::from)
    }

    pub fn add_blockword(
        &self,
        guild_id: &str,
        word: &str,
    ) -> Result<AddBlockwordResult, StoreError> {
        let words = self.get_blocklist(guild_id)?;
        let key = blocked_word_key(word);
        if words.iter().any(|stored| blocked_word_key(stored) == key) {
            return Ok(AddBlockwordResult::Ok);
        }
        if words.len() as i64 >= MAX_BLOCKWORDS {
            return Ok(AddBlockwordResult::Limit);
        }
        self.connection().execute(
            "INSERT INTO blocklist (guild_id, word) VALUES (?1, ?2)
             ON CONFLICT(guild_id, word) DO NOTHING",
            params![guild_id, word],
        )?;
        Ok(AddBlockwordResult::Ok)
    }

    /// Removes every stored spelling of the word and reports whether there was one.
    pub fn remove_blockword(&self, guild_id: &str, word: &str) -> Result<bool, StoreError> {
        let key = blocked_word_key(word);
        let mut removed = false;
        for stored in self.get_blocklist(guild_id)? {
            if blocked_word_key(&stored) == key {
                self.connection().execute(
                    "DELETE FROM blocklist WHERE guild_id = ?1 AND word = ?2",
                    params![guild_id, stored],
                )?;
                removed = true;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocklist_is_sorted_scoped_and_duplicate_safe() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert_eq!(
            store.add_blockword("a", "zeta").expect("add"),
            AddBlockwordResult::Ok
        );
        assert_eq!(
            store.add_blockword("a", "alpha").expect("add"),
            AddBlockwordResult::Ok
        );
        assert_eq!(
            store.add_blockword("a", "alpha").expect("duplicate"),
            AddBlockwordResult::Ok
        );
        assert_eq!(
            store.get_blocklist("a").expect("list"),
            vec!["alpha", "zeta"]
        );
        assert!(store.get_blocklist("b").expect("other").is_empty());
        assert!(store.remove_blockword("a", "alpha").expect("remove"));
        assert_eq!(store.get_blocklist("a").expect("list"), vec!["zeta"]);
    }

    #[test]
    fn remove_matches_another_case_and_reports_missing_words() {
        let store = SqliteStore::open_in_memory().expect("store");
        // Servers can already hold two spellings of the same word.
        for word in ["Ação", "AÇÃO", "ｓｐａｍ", "other"] {
            store
                .connection()
                .execute(
                    "INSERT INTO blocklist (guild_id, word) VALUES ('a', ?1)",
                    [word],
                )
                .expect("stored word");
        }
        assert!(!store.remove_blockword("a", "acao").expect("missing"));
        assert!(!store.remove_blockword("b", "Ação").expect("other server"));
        assert_eq!(store.get_blocklist("a").expect("list").len(), 4);
        assert!(store.remove_blockword("a", " ação ").expect("both cases"));
        assert!(store.remove_blockword("a", "Spam").expect("full width"));
        assert_eq!(store.get_blocklist("a").expect("list"), vec!["other"]);
    }

    #[test]
    fn a_case_variant_counts_as_already_blocked_even_when_the_list_is_full() {
        let store = SqliteStore::open_in_memory().expect("store");
        for index in 0..MAX_BLOCKWORDS {
            store
                .connection()
                .execute(
                    "INSERT INTO blocklist (guild_id, word) VALUES ('a', ?1)",
                    [format!("word{index}")],
                )
                .expect("stored word");
        }
        assert_eq!(
            store.add_blockword("a", "WORD0").expect("variant"),
            AddBlockwordResult::Ok
        );
        assert_eq!(
            store.add_blockword("a", "new").expect("full"),
            AddBlockwordResult::Limit
        );
        assert_eq!(
            store.get_blocklist("a").expect("list").len() as i64,
            MAX_BLOCKWORDS
        );
    }
}
