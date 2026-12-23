//! Durable game-score writes shared by the Rust game runtime.
//!
//! One match is persisted as a single transaction: points are accumulated for every player and one
//! win is awarded to the player with the highest positive score. A tie awards no win.
//! Keeping that rule here prevents a future Rust game from partially writing a finished match.

use rusqlite::{OptionalExtension, params};
use vozen_core::{MatchOutcome, match_outcome};

use crate::{SqliteStore, StoreError, admin_stats::GameScoreRow};

impl SqliteStore {
    /// Adds points to one player's durable score. A zero-point update is a no-op, matching
    /// Node's `addPoints` helper and avoiding creation of an empty leaderboard row.
    pub fn add_game_points(
        &self,
        guild_id: &str,
        user_id: &str,
        points: i64,
    ) -> Result<(), StoreError> {
        if points == 0 {
            return Ok(());
        }
        self.connection().execute(
            "INSERT INTO game_score (guild_id, user_id, points, wins)
             VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(guild_id, user_id)
             DO UPDATE SET points = points + excluded.points",
            params![guild_id, user_id, points],
        )?;
        Ok(())
    }

    /// Increments the durable match-win count for one player. Points remain unchanged when the
    /// row already exists, exactly like Node's `addWin` helper.
    pub fn add_game_win(&self, guild_id: &str, user_id: &str) -> Result<(), StoreError> {
        self.connection().execute(
            "INSERT INTO game_score (guild_id, user_id, points, wins)
             VALUES (?1, ?2, 0, 1)
             ON CONFLICT(guild_id, user_id)
             DO UPDATE SET wins = wins + 1",
            params![guild_id, user_id],
        )?;
        Ok(())
    }

    /// Reads one player's score, returning the same 0/0 sentinel for a player without history as
    /// Node's `getUserScore` helper.
    pub fn game_score(&self, guild_id: &str, user_id: &str) -> Result<GameScoreRow, StoreError> {
        let row = self
            .connection()
            .query_row(
                "SELECT user_id, points, wins FROM game_score
                 WHERE guild_id = ?1 AND user_id = ?2",
                params![guild_id, user_id],
                |row| {
                    Ok(GameScoreRow {
                        user_id: row.get(0)?,
                        points: row.get(1)?,
                        wins: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_else(|| GameScoreRow {
            user_id: user_id.to_owned(),
            points: 0,
            wins: 0,
        }))
    }

    /// Persists one completed match atomically.
    ///
    /// Everybody keeps their points, but only a single highest score earns a win: players who tie
    /// for first place get none. A zero-point match is a no-op and does not create leaderboard rows.
    pub fn persist_game_scores(
        &self,
        guild_id: &str,
        points: &[(String, i64)],
    ) -> Result<(), StoreError> {
        if points.is_empty() {
            return Ok(());
        }
        let transaction = self.connection().unchecked_transaction()?;
        for (user_id, value) in points {
            if *value != 0 {
                transaction.execute(
                    "INSERT INTO game_score (guild_id, user_id, points, wins)
                     VALUES (?1, ?2, ?3, 0)
                     ON CONFLICT(guild_id, user_id)
                     DO UPDATE SET points = points + excluded.points",
                    params![guild_id, user_id, value],
                )?;
            }
        }
        let outcome = match_outcome(
            points
                .iter()
                .map(|(user_id, value)| (user_id.as_str(), *value)),
        );
        if let MatchOutcome::Winner(user_id) = outcome {
            transaction.execute(
                "INSERT INTO game_score (guild_id, user_id, points, wins)
                 VALUES (?1, ?2, 0, 1)
                 ON CONFLICT(guild_id, user_id)
                 DO UPDATE SET wins = wins + 1",
                params![guild_id, user_id],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_points_and_awards_the_single_highest_score() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .persist_game_scores("guild", &[("other".into(), 3), ("winner".into(), 5)])
            .expect("scores");
        let rows = store.game_leaderboard("guild", 10).expect("leaderboard");
        assert_eq!(rows[0].user_id, "winner");
        assert_eq!(rows[0].points, 5);
        assert_eq!(rows[0].wins, 1);
        assert_eq!(rows[1].user_id, "other");
        assert_eq!(rows[1].wins, 0);
    }

    #[test]
    fn a_tie_keeps_everybodys_points_and_awards_no_win() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .persist_game_scores(
                "guild",
                &[("a".into(), 3), ("b".into(), 3), ("c".into(), 1)],
            )
            .expect("scores");
        for (user_id, points) in [("a", 3), ("b", 3), ("c", 1)] {
            let score = store.game_score("guild", user_id).expect("score");
            assert_eq!((score.points, score.wins), (points, 0), "{user_id}");
        }
    }

    #[test]
    fn zero_point_match_is_a_noop() {
        let store = SqliteStore::open_in_memory().expect("store");
        store
            .persist_game_scores("guild", &[("player".into(), 0)])
            .expect("scores");
        assert!(
            store
                .game_leaderboard("guild", 10)
                .expect("leaderboard")
                .is_empty()
        );
    }

    #[test]
    fn direct_score_helpers_match_node_upsert_and_missing_row_sentinel() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert_eq!(
            store.game_score("guild", "missing").expect("missing"),
            GameScoreRow {
                user_id: "missing".into(),
                points: 0,
                wins: 0,
            }
        );
        store.add_game_points("guild", "player", 3).expect("points");
        store.add_game_points("guild", "player", 2).expect("points");
        store
            .add_game_points("guild", "player", 0)
            .expect("zero points");
        store.add_game_win("guild", "player").expect("win");
        assert_eq!(
            store.game_score("guild", "player").expect("score"),
            GameScoreRow {
                user_id: "player".into(),
                points: 5,
                wins: 1,
            }
        );
        assert_eq!(
            store.game_score("other-guild", "player").expect("isolated"),
            GameScoreRow {
                user_id: "player".into(),
                points: 0,
                wins: 0,
            }
        );
    }
}
