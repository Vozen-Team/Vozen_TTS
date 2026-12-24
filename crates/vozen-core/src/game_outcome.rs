//! Shared verdict on a finished scored match.

/// Who won a match. Every consumer (scoreboard, voice, channel message and saved win) reads the
/// same verdict, so they cannot name different players.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchOutcome<T> {
    Winner(T),
    /// Everybody who shares the highest score, in the order the scores were given.
    Tie(Vec<T>),
    /// Nobody has a positive score.
    NoResult,
}

#[must_use]
pub fn match_outcome<T>(scores: impl IntoIterator<Item = (T, i64)>) -> MatchOutcome<T> {
    let mut best = 0_i64;
    let mut leaders = Vec::new();
    for (player, points) in scores {
        if points > best {
            best = points;
            leaders.clear();
        }
        if points > 0 && points == best {
            leaders.push(player);
        }
    }
    if leaders.len() > 1 {
        return MatchOutcome::Tie(leaders);
    }
    leaders
        .pop()
        .map_or(MatchOutcome::NoResult, MatchOutcome::Winner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_highest_positive_score_wins() {
        assert_eq!(
            match_outcome([("a", 1), ("b", 5), ("c", 3)]),
            MatchOutcome::Winner("b")
        );
    }

    #[test]
    fn equal_highest_scores_are_a_tie_between_everyone_who_has_them() {
        assert_eq!(
            match_outcome([("a", 3), ("b", 1), ("c", 3), ("d", 3)]),
            MatchOutcome::Tie(vec!["a", "c", "d"])
        );
    }

    #[test]
    fn a_match_without_points_has_no_result() {
        assert_eq!(
            match_outcome([("a", 0), ("b", 0), ("c", -2)]),
            MatchOutcome::NoResult
        );
        assert_eq!(
            match_outcome(Vec::<(&str, i64)>::new()),
            MatchOutcome::NoResult
        );
    }
}
