use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{
    SqliteStore, StoreError,
    premium::{grant_guild_pass_on, grant_user_premium_on, stripe_access_until},
};

const HOUR: i64 = 3_600_000;
const FIELDS: &str =
    "id,guild_id,channel_id,message_id,title,description,plan,days,seats,winner_count,
    starts_at,ends_at,claim_hours,status,publish_attempt_at,revision,synced,error,cancel_reason";

/// A paid subscription still covers the winner, so the prize waits. A renewal that is being
/// charged counts as paid.
fn paid() -> String {
    format!(
        "SELECT 1 FROM stripe_paid_entitlement p WHERE p.user_id=a.user_id AND {}>?1
    AND (p.plan=g.plan OR (g.plan='premium' AND p.plan='max'))",
        stripe_access_until()
    )
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GiveawayAction {
    Save {
        id: Option<i64>,
        request_id: String,
        #[serde(flatten)]
        draft: GiveawayDraft,
    },
    Schedule {
        id: i64,
    },
    Cancel {
        id: i64,
        reason: String,
    },
    Replace {
        id: i64,
        award_id: i64,
    },
    /// Puts a campaign that could not be published back in draft, so it can be corrected.
    Retry {
        id: i64,
        /// The owner checked that an unconfirmed announcement is not in the channel.
        #[serde(default)]
        confirmed: bool,
    },
}

#[derive(Debug, Deserialize)]
pub struct GiveawayDraft {
    channel_id: String,
    title: String,
    description: String,
    plan: String,
    days: i64,
    seats: i64,
    winner_count: i64,
    starts_at: i64,
    ends_at: i64,
    claim_hours: i64,
}

impl GiveawayDraft {
    fn valid(&self, now: i64) -> bool {
        self.channel_id.parse::<u64>().is_ok_and(|id| id > 0)
            && self.channel_id.len() <= 20
            && self.channel_id.bytes().all(|c| c.is_ascii_digit())
            && self.title.encode_utf16().count() <= 100
            && self.description.encode_utf16().count() <= 500
            && matches!(
                (self.plan.as_str(), self.seats),
                ("plus", 0) | ("premium", 2 | 5)
            )
            && matches!(self.days, 30 | 365)
            && (1..=10).contains(&self.winner_count)
            && self.starts_at >= 0
            && self.ends_at > self.starts_at.max(now)
            && self.ends_at <= now + 90 * 24 * HOUR
            && (1..=168).contains(&self.claim_hours)
    }
}

#[derive(Debug, Serialize)]
pub struct Giveaway {
    pub id: i64,
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: Option<String>,
    pub title: String,
    pub description: String,
    pub plan: String,
    pub days: i64,
    pub seats: i64,
    pub winner_count: i64,
    pub starts_at: i64,
    pub ends_at: i64,
    pub claim_hours: i64,
    pub status: String,
    pub publish_attempt_at: Option<i64>,
    pub revision: i64,
    pub synced: i64,
    pub error: Option<String>,
    pub cancel_reason: Option<String>,
    pub entries: i64,
    pub awards: Vec<GiveawayAward>,
}

#[derive(Debug, Serialize)]
pub struct GiveawayAward {
    pub id: i64,
    pub user_id: String,
    pub deadline: i64,
    pub accepted_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub replaced: bool,
    pub replace_requested: bool,
    pub delivery_error: bool,
    pub entries: i64,
    pub dm_channel: Option<String>,
    pub dm_message: Option<String>,
    pub dm_attempt: Option<i64>,
    pub dm_blocked: bool,
}

/// How long giveaway participant data is kept after the giveaway ends (90 days).
pub const GIVEAWAY_PARTICIPANT_RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1_000;

#[derive(Debug, PartialEq, Eq)]
pub enum GiveawayClick {
    /// The free entry was recorded: one entry, the same weight as a TTS vote.
    Joined,
    /// This user already has a free entry in this giveaway.
    AlreadyJoined,
    Left,
    Closed,
    NotWinner,
    Expired,
    Waiting,
    Delivered(i64),
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<Giveaway> {
    Ok(Giveaway {
        id: row.get(0)?,
        guild_id: row.get(1)?,
        channel_id: row.get(2)?,
        message_id: row.get(3)?,
        title: row.get(4)?,
        description: row.get(5)?,
        plan: row.get(6)?,
        days: row.get(7)?,
        seats: row.get(8)?,
        winner_count: row.get(9)?,
        starts_at: row.get(10)?,
        ends_at: row.get(11)?,
        claim_hours: row.get(12)?,
        status: row.get(13)?,
        publish_attempt_at: row.get(14)?,
        revision: row.get(15)?,
        synced: row.get(16)?,
        error: row.get(17)?,
        cancel_reason: row.get(18)?,
        entries: 0,
        awards: Vec::new(),
    })
}

/// One ticket per (user, source). A free entry counts as the TTS source, so a free entry and a
/// TTS vote by the same person are one ticket, never two. A Music vote is its own source.
/// `?1` is the TTS bot id.
const TICKETS: &str = "SELECT giveaway_id,user_id,?1 AS source FROM giveaway_entry
    UNION SELECT giveaway_id,user_id,bot_id AS source FROM giveaway_vote";

fn details(db: &Connection, g: &mut Giveaway) -> Result<(), StoreError> {
    let tts = vozen_core::GIVEAWAY_VOTE_BOTS[0].1;
    g.entries = db.query_row(
        &format!("SELECT COUNT(*) FROM ({TICKETS}) WHERE giveaway_id=?2"),
        params![tts, g.id],
        |r| r.get(0),
    )?;
    let mut stmt = db.prepare(&format!("SELECT a.id,a.user_id,a.deadline,a.accepted_at,a.expires_at,a.replaced,a.replace_requested,a.delivery_error,
        (SELECT COUNT(*) FROM ({TICKETS}) t WHERE t.giveaway_id=a.giveaway_id AND t.user_id=a.user_id),
        d.channel_id,d.message_id,d.last_attempt,COALESCE(d.blocked,0)
        FROM giveaway_award a LEFT JOIN giveaway_dm d ON d.award_id=a.id WHERE a.giveaway_id=?2 ORDER BY a.id"))?;
    g.awards = stmt
        .query_map(params![tts, g.id], |r| {
            Ok(GiveawayAward {
                id: r.get(0)?,
                user_id: r.get(1)?,
                deadline: r.get(2)?,
                accepted_at: r.get(3)?,
                expires_at: r.get(4)?,
                replaced: r.get(5)?,
                replace_requested: r.get(6)?,
                delivery_error: r.get(7)?,
                entries: r.get(8)?,
                dm_channel: r.get(9)?,
                dm_message: r.get(10)?,
                dm_attempt: r.get(11)?,
                dm_blocked: r.get(12)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(())
}

impl SqliteStore {
    pub fn giveaways(&self, guild: &str) -> Result<Vec<Giveaway>, StoreError> {
        let db = self.connection();
        let mut stmt = db.prepare(&format!(
            "SELECT {FIELDS} FROM giveaway WHERE guild_id=?1
            ORDER BY status IN ('draft','scheduled','open') DESC,id DESC LIMIT 100"
        ))?;
        let mut rows = stmt
            .query_map([guild], from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        for giveaway in &mut rows {
            details(db, giveaway)?;
        }
        Ok(rows)
    }

    pub fn giveaway_admin(
        &self,
        guild: &str,
        action: GiveawayAction,
        now: i64,
    ) -> Result<Option<i64>, StoreError> {
        let db = self.connection();
        let id = match action {
            GiveawayAction::Save {
                id,
                request_id,
                draft: d,
            } if d.valid(now) && uuid::Uuid::parse_str(&request_id).is_ok() => {
                if let Some(id) = id {
                    let changed = db.execute(
                        "UPDATE giveaway SET channel_id=?1,title=?2,description=?3,plan=?4,days=?5,
                        seats=?6,winner_count=?7,starts_at=?8,ends_at=?9,claim_hours=?10
                        WHERE id=?11 AND guild_id=?12 AND status='draft'",
                        params![
                            d.channel_id,
                            d.title.trim(),
                            d.description.trim(),
                            d.plan,
                            d.days,
                            d.seats,
                            d.winner_count,
                            d.starts_at,
                            d.ends_at,
                            d.claim_hours,
                            id,
                            guild
                        ],
                    )?;
                    return Ok((changed == 1).then_some(id));
                }
                db.execute("INSERT INTO giveaway (request_id,guild_id,channel_id,title,description,plan,days,seats,
                    winner_count,starts_at,ends_at,claim_hours) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                    ON CONFLICT(request_id) DO NOTHING",
                    params![request_id,guild,d.channel_id,d.title.trim(),d.description.trim(),d.plan,d.days,
                        d.seats,d.winner_count,d.starts_at,d.ends_at,d.claim_hours])?;
                return Ok(db
                    .query_row(
                        "SELECT id FROM giveaway WHERE request_id=?1 AND guild_id=?2",
                        params![request_id, guild],
                        |r| r.get(0),
                    )
                    .optional()?);
            }
            GiveawayAction::Schedule { id } => {
                let changed = db.execute(
                    "UPDATE giveaway SET status='scheduled',starts_at=MAX(starts_at,?3)
                    WHERE id=?1 AND guild_id=?2 AND status='draft' AND ends_at>MAX(starts_at,?3)",
                    params![id, guild, now],
                )?;
                (changed == 1).then_some(id)
            }
            GiveawayAction::Cancel { id, reason }
                if !reason.trim().is_empty() && reason.encode_utf16().count() <= 180 =>
            {
                let changed = db.execute("UPDATE giveaway SET status='cancelled',cancel_reason=?3,revision=revision+1,error=NULL
                    WHERE id=?1 AND guild_id=?2 AND status IN ('draft','scheduled','open')", params![id,guild,reason.trim()])?;
                (changed == 1).then_some(id)
            }
            GiveawayAction::Replace { id, award_id } => {
                let tx = db.unchecked_transaction()?;
                let changed = tx.execute("UPDATE giveaway_award SET replace_requested=1
                    WHERE id=?1 AND giveaway_id IN (SELECT id FROM giveaway WHERE id=?2 AND guild_id=?3 AND status='closed')
                    AND deadline<=?4 AND accepted_at IS NULL AND replaced=0", params![award_id,id,guild,now])?;
                if changed == 1 {
                    tx.execute("UPDATE giveaway SET error=NULL WHERE id=?1", [id])?;
                }
                tx.commit()?;
                (changed == 1).then_some(id)
            }
            // The attempt time is only left behind when the announcement may have been posted.
            GiveawayAction::Retry { id, confirmed } => {
                let changed = db.execute(
                    "UPDATE giveaway SET status='draft',error=NULL,publish_attempt_at=NULL
                    WHERE id=?1 AND guild_id=?2 AND status='scheduled' AND error IS NOT NULL
                    AND message_id IS NULL AND (publish_attempt_at IS NULL OR ?3)",
                    params![id, guild, confirmed],
                )?;
                (changed == 1).then_some(id)
            }
            _ => None,
        };
        Ok(id)
    }

    /// Re-render open cards after a restart so a vote-button activation reaches existing giveaways.
    pub fn giveaway_refresh_open(&self, guild: &str) -> Result<usize, StoreError> {
        Ok(self.connection().execute(
            "UPDATE giveaway SET revision=revision+1 WHERE guild_id=?1 AND status='open' AND message_id IS NOT NULL",
            [guild],
        )?)
    }

    pub fn giveaway_jobs(&self, guild: &str, now: i64) -> Result<Vec<Giveaway>, StoreError> {
        let db = self.connection();
        let paid = paid();
        let mut stmt = db.prepare(&format!("SELECT {FIELDS} FROM giveaway g WHERE guild_id=?2 AND (
            (status='scheduled' AND starts_at<=?1 AND error IS NULL) OR (status='open' AND ends_at<=?1)
            OR (message_id IS NOT NULL AND synced<revision)
            OR EXISTS (SELECT 1 FROM giveaway_award a LEFT JOIN giveaway_dm d ON d.award_id=a.id
                WHERE a.giveaway_id=g.id AND a.replaced=0 AND a.accepted_at IS NULL AND a.deadline>?1
                AND d.message_id IS NULL AND COALESCE(d.blocked,0)=0 AND COALESCE(d.last_attempt,0)<=?1-60000)
            OR EXISTS(SELECT 1 FROM giveaway_award a WHERE a.giveaway_id=g.id AND (a.replace_requested=1
              OR (a.accepted_at IS NOT NULL AND a.expires_at IS NULL AND NOT EXISTS ({paid}))))
            )
            ORDER BY id LIMIT 100"))?;
        let mut jobs = stmt
            .query_map(params![now, guild], from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        for giveaway in &mut jobs {
            details(db, giveaway)?;
        }
        Ok(jobs)
    }

    pub fn giveaway_publish_attempt(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        Ok(self.connection().execute(
            "UPDATE giveaway SET publish_attempt_at=COALESCE(publish_attempt_at,?2)
            WHERE id=?1 AND status='scheduled' AND ends_at>?2
            AND (publish_attempt_at IS NULL OR publish_attempt_at>?2-60000)",
            params![id, now],
        )? == 1)
    }

    pub fn giveaway_published(&self, id: i64, message: &str) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE giveaway SET message_id=?2,error=NULL,
            status=CASE WHEN status='scheduled' THEN 'open' ELSE status END
            WHERE id=?1 AND message_id IS NULL",
            params![id, message],
        )?;
        Ok(())
    }

    pub fn giveaway_sync(&self, id: i64, revision: i64) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE giveaway SET synced=MAX(synced,?2) WHERE id=?1",
            params![id, revision],
        )?;
        Ok(())
    }

    pub fn giveaway_error(&self, id: i64, error: &str) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE giveaway SET error=?2 WHERE id=?1",
            params![id, error],
        )?;
        Ok(())
    }

    /// Records that Discord refused the attempt made at `attempt`. Nothing was posted, so the
    /// attempt is forgotten, unless an earlier one is still unconfirmed.
    pub fn giveaway_publish_refused(
        &self,
        id: i64,
        attempt: i64,
        error: &str,
    ) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE giveaway SET error=?3,publish_attempt_at=NULLIF(publish_attempt_at,?2)
            WHERE id=?1",
            params![id, attempt, error],
        )?;
        Ok(())
    }

    /// Deletes participant data (free entries, votes, awards and winner-DM records) of giveaways
    /// that ended more than [`GIVEAWAY_PARTICIPANT_RETENTION_MS`] ago. The campaign row (prize,
    /// dates, no personal data) is kept. A giveaway with an accepted prize that is still waiting
    /// for delivery keeps its rows until the prize is delivered. Returns the rows removed.
    pub fn purge_finished_giveaway_participants(&self, now: i64) -> Result<usize, StoreError> {
        let cutoff = now.saturating_sub(GIVEAWAY_PARTICIPANT_RETENTION_MS);
        let finished = "SELECT g.id FROM giveaway g
            WHERE g.status IN ('closed','cancelled') AND g.ends_at < ?1
            AND NOT EXISTS (SELECT 1 FROM giveaway_award a WHERE a.giveaway_id=g.id
                AND a.accepted_at IS NOT NULL AND a.expires_at IS NULL)";
        let tx = self.connection().unchecked_transaction()?;
        let mut removed = tx.execute(
            &format!(
                "DELETE FROM giveaway_dm WHERE award_id IN
                 (SELECT id FROM giveaway_award WHERE giveaway_id IN ({finished}))"
            ),
            [cutoff],
        )?;
        for table in ["giveaway_award", "giveaway_vote", "giveaway_entry"] {
            removed += tx.execute(
                &format!("DELETE FROM {table} WHERE giveaway_id IN ({finished})"),
                [cutoff],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Shuffled tickets for a draw. The free entry and the TTS vote are the same ticket (one per
    /// person). Music votes only count while the two-bot card is live.
    pub fn giveaway_candidates(
        &self,
        id: i64,
        include_music_votes: bool,
    ) -> Result<Vec<String>, StoreError> {
        // Shuffle tickets, then the runtime skips users already selected for this draw.
        let mut stmt = self.connection().prepare("SELECT user_id FROM (
            SELECT user_id,giveaway_id,?3 AS source FROM giveaway_entry
            UNION SELECT user_id,giveaway_id,bot_id AS source FROM giveaway_vote WHERE bot_id=?3 OR (?2 AND bot_id=?4)
        ) e WHERE giveaway_id=?1
        AND NOT EXISTS(SELECT 1 FROM giveaway_award a WHERE a.giveaway_id=e.giveaway_id AND a.user_id=e.user_id)
        ORDER BY random()")?;
        Ok(stmt
            .query_map(
                params![
                    id,
                    include_music_votes,
                    vozen_core::GIVEAWAY_VOTE_BOTS[0].1,
                    vozen_core::GIVEAWAY_VOTE_BOTS[1].1
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?)
    }

    pub fn giveaway_draw(
        &self,
        id: i64,
        replace: Option<i64>,
        candidates: &[String],
        now: i64,
    ) -> Result<(), StoreError> {
        let tx = self.connection().unchecked_transaction()?;
        let mut eligible = Vec::with_capacity(candidates.len());
        for user in candidates {
            let exists: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM giveaway_entry WHERE giveaway_id=?1 AND user_id=?2
                    UNION ALL SELECT 1 FROM giveaway_vote WHERE giveaway_id=?1 AND user_id=?2)",
                params![id, user],
                |r| r.get(0),
            )?;
            if exists {
                eligible.push(user);
            }
        }
        let candidates = eligible;
        let count = if let Some(award) = replace {
            tx.execute(
                "UPDATE giveaway_award SET replace_requested=0,replaced=?3
                WHERE id=?1 AND giveaway_id=?2 AND replace_requested=1 AND accepted_at IS NULL",
                params![award, id, !candidates.is_empty()],
            )?
        } else {
            let changed = tx.execute(
                "UPDATE giveaway SET status='closed' WHERE id=?1 AND status='open' AND ends_at<=?2",
                params![id, now],
            )?;
            if changed == 0 {
                return Ok(());
            }
            candidates.len()
        };
        for user in candidates.iter().take(count) {
            tx.execute(
                "INSERT INTO giveaway_award (giveaway_id,user_id,deadline)
                SELECT g.id,?2,?3+g.claim_hours*3600000 FROM giveaway g
                WHERE g.id=?1",
                params![id, user, now],
            )?;
        }
        let error = (replace.is_some() && candidates.is_empty())
            .then_some("There are no eligible participants to replace this winner.");
        tx.execute(
            "UPDATE giveaway SET revision=revision+1,error=?2 WHERE id=?1",
            params![id, error],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn giveaway_click(
        &self,
        guild: &str,
        message: &str,
        id: i64,
        user: &str,
        action: &str,
        now: i64,
    ) -> Result<GiveawayClick, StoreError> {
        let db = self.connection();
        let context = db
            .query_row(
                "SELECT status,ends_at FROM giveaway WHERE id=?1 AND guild_id=?2 AND message_id=?3",
                params![id, guild, message],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((status, ends_at)) = context else {
            return Ok(GiveawayClick::Closed);
        };
        if action == "claim" && status == "closed" {
            let award = db
                .query_row(
                    "SELECT id,deadline,accepted_at,expires_at FROM giveaway_award
                WHERE giveaway_id=?1 AND user_id=?2 AND replaced=0",
                    params![id, user],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((award, deadline, accepted, delivered)) = award else {
                return Ok(GiveawayClick::NotWinner);
            };
            if let Some(expiry) = delivered {
                return Ok(GiveawayClick::Delivered(expiry));
            }
            if accepted.is_none() && deadline <= now {
                return Ok(GiveawayClick::Expired);
            }
            db.execute(
                "UPDATE giveaway_award SET accepted_at=COALESCE(accepted_at,?2) WHERE id=?1",
                params![award, now],
            )?;
            return self.giveaway_deliver(award, now);
        }
        if status != "open" || ends_at <= now {
            return Ok(GiveawayClick::Closed);
        }
        match action {
            "join" => {
                // The free way in: no top.gg account needed, one entry per person.
                if crate::processing_block::is_blocked_on(db, user)? {
                    return Ok(GiveawayClick::Closed);
                }
                let inserted = db.execute(
                    "INSERT OR IGNORE INTO giveaway_entry (giveaway_id,user_id) VALUES (?1,?2)",
                    params![id, user],
                )?;
                Ok(if inserted == 1 {
                    GiveawayClick::Joined
                } else {
                    GiveawayClick::AlreadyJoined
                })
            }
            "leave" => {
                db.execute(
                    "DELETE FROM giveaway_vote WHERE giveaway_id=?1 AND user_id=?2",
                    params![id, user],
                )?;
                db.execute(
                    "DELETE FROM giveaway_entry WHERE giveaway_id=?1 AND user_id=?2",
                    params![id, user],
                )?;
                Ok(GiveawayClick::Left)
            }
            _ => Ok(GiveawayClick::Closed),
        }
    }

    pub fn giveaway_dm_attempt(&self, award: i64, now: i64) -> Result<(), StoreError> {
        self.connection().execute(
            "INSERT INTO giveaway_dm (award_id,last_attempt) VALUES (?1,?2)
             ON CONFLICT(award_id) DO UPDATE SET last_attempt=excluded.last_attempt",
            params![award, now],
        )?;
        Ok(())
    }

    pub fn giveaway_dm_sent(
        &self,
        award: i64,
        channel: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE giveaway_dm SET channel_id=?2,message_id=?3 WHERE award_id=?1",
            params![award, channel, message],
        )?;
        Ok(())
    }

    pub fn giveaway_dm_blocked(&self, id: i64, award: i64) -> Result<(), StoreError> {
        let tx = self.connection().unchecked_transaction()?;
        tx.execute(
            "UPDATE giveaway_dm SET blocked=1 WHERE award_id=?1",
            [award],
        )?;
        tx.execute("UPDATE giveaway SET revision=revision+1 WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn giveaway_dm_original(
        &self,
        id: i64,
        user: &str,
        message: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(self.connection().query_row(
            "SELECT g.message_id FROM giveaway g JOIN giveaway_award a ON a.giveaway_id=g.id
             JOIN giveaway_dm d ON d.award_id=a.id WHERE g.id=?1 AND a.user_id=?2 AND d.message_id=?3",
            params![id,user,message],|r|r.get(0),
        ).optional()?)
    }

    pub fn giveaway_deliver(&self, award: i64, now: i64) -> Result<GiveawayClick, StoreError> {
        let db = self.connection();
        let result = (|| -> Result<GiveawayClick, StoreError> {
            let tx = db.unchecked_transaction()?;
            let paid = paid();
            let pending = tx
                .query_row(
                    &format!(
                        "SELECT a.user_id,g.plan,g.days,g.seats FROM giveaway_award a
                JOIN giveaway g ON g.id=a.giveaway_id WHERE a.id=?2 AND a.accepted_at IS NOT NULL
                AND a.replaced=0 AND a.expires_at IS NULL AND NOT EXISTS ({paid})"
                    ),
                    params![now, award],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((user, plan, days, seats)) = pending else {
                return Ok(GiveawayClick::Waiting);
            };
            let expires = if plan == "plus" {
                grant_user_premium_on(&tx, &user, days, "giveaway", now)?
            } else {
                grant_guild_pass_on(&tx, &user, seats, days, "giveaway", now)?
            };
            tx.execute(
                "UPDATE giveaway_award SET expires_at=?2,delivery_error=0 WHERE id=?1",
                params![award, expires],
            )?;
            tx.commit()?;
            Ok(GiveawayClick::Delivered(expires))
        })();
        if result.is_err() {
            let _ = db.execute("UPDATE giveaway_award SET delivery_error=1 WHERE id=?1 AND accepted_at IS NOT NULL", [award]);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::premium::DAY_MS;

    const NOW: i64 = 1_800_000_000_000;

    fn setup(plan: &str) -> (SqliteStore, i64) {
        let db = SqliteStore::open_in_memory().unwrap();
        let draft = serde_json::from_value::<GiveawayAction>(serde_json::json!({
            "action": "save", "request_id": "ea01298f-a728-489a-9639-856befd711cc",
            "channel_id": "200", "title": "Test", "description": "", "plan": plan,
            "days": 30, "seats": if plan=="premium" { 2 } else { 0 },
            "winner_count": 2, "starts_at": 0, "ends_at": NOW+HOUR, "claim_hours": 48
        }))
        .unwrap();
        let id = db.giveaway_admin("100", draft, NOW).unwrap().unwrap();
        assert!(
            db.giveaway_admin("999", GiveawayAction::Schedule { id }, NOW)
                .unwrap()
                .is_none()
        );
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, NOW)
            .unwrap()
            .unwrap();
        assert_eq!(db.giveaway_jobs("100", NOW).unwrap().len(), 1);
        assert!(db.giveaway_publish_attempt(id, NOW).unwrap());
        assert!(!db.giveaway_publish_attempt(id, NOW + 60_000).unwrap());
        db.giveaway_published(id, "300").unwrap();
        assert_eq!(
            db.giveaway_click("100", "999", id, "501", "join", NOW)
                .unwrap(),
            GiveawayClick::Closed
        );
        assert_eq!(
            db.giveaway_click("100", "300", id, "501", "join", NOW)
                .unwrap(),
            GiveawayClick::Joined
        );
        assert_eq!(
            db.giveaway_click("100", "300", id, "501", "join", NOW)
                .unwrap(),
            GiveawayClick::AlreadyJoined
        );
        for user in ["502", "503"] {
            db.connection()
                .execute(
                    "INSERT INTO giveaway_entry VALUES (?1,?2)",
                    params![id, user],
                )
                .unwrap();
        }
        assert_eq!(
            db.giveaway_click("100", "300", id, "504", "join", NOW + HOUR)
                .unwrap(),
            GiveawayClick::Closed
        );
        db.giveaway_draw(id, None, &["501".into(), "502".into()], NOW + HOUR)
            .unwrap();
        db.giveaway_draw(id, None, &["503".into()], NOW + HOUR)
            .unwrap();
        assert_eq!(db.giveaways("100").unwrap()[0].awards.len(), 2);
        for award in &db.giveaways("100").unwrap()[0].awards {
            db.giveaway_dm_attempt(award.id, NOW + HOUR).unwrap();
            db.giveaway_dm_sent(award.id, "test-dm", &format!("dm-{}", award.id))
                .unwrap();
        }
        (db, id)
    }

    fn premium_draft(seats: i64) -> GiveawayAction {
        serde_json::from_value(serde_json::json!({
            "action": "save", "request_id": uuid::Uuid::new_v4().to_string(),
            "channel_id": "200", "title": "Test", "description": "", "plan": "premium",
            "days": 30, "seats": seats, "winner_count": 1, "starts_at": 0, "ends_at": NOW+HOUR,
            "claim_hours": 48
        }))
        .unwrap()
    }

    #[test]
    fn premium_giveaway_seats_match_the_paid_plans() {
        let db = SqliteStore::open_in_memory().unwrap();
        for seats in [2, 5] {
            assert!(
                db.giveaway_admin("100", premium_draft(seats), NOW)
                    .unwrap()
                    .is_some(),
                "{seats} servers"
            );
        }
        for seats in [0, 1, 3, 4, 8] {
            assert!(
                db.giveaway_admin("100", premium_draft(seats), NOW)
                    .unwrap()
                    .is_none(),
                "{seats} servers"
            );
        }
        assert_eq!(db.giveaways("100").unwrap().len(), 2);
    }

    #[test]
    fn stored_premium_giveaways_keep_their_number_of_servers() {
        for seats in [3_i64, 8] {
            let db = SqliteStore::open_in_memory().unwrap();
            let id = db
                .giveaway_admin("100", premium_draft(2), NOW)
                .unwrap()
                .unwrap();
            db.connection()
                .execute("UPDATE giveaway SET seats=?1 WHERE id=?2", [seats, id])
                .unwrap();
            db.giveaway_admin("100", GiveawayAction::Schedule { id }, NOW)
                .unwrap()
                .unwrap();
            assert!(db.giveaway_publish_attempt(id, NOW).unwrap());
            db.giveaway_published(id, "300").unwrap();
            db.giveaway_click("100", "300", id, "501", "join", NOW)
                .unwrap();
            db.giveaway_draw(id, None, &["501".into()], NOW + HOUR)
                .unwrap();
            assert!(matches!(
                db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
                    .unwrap(),
                GiveawayClick::Delivered(_)
            ));
            assert_eq!(db.premium_pass("501").unwrap().unwrap().seats, seats);
        }
    }

    #[test]
    fn failed_publication_can_be_edited_and_published_again() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = db
            .giveaway_admin("100", premium_draft(2), NOW)
            .unwrap()
            .unwrap();
        let retry = |guild: &str| {
            let action = GiveawayAction::Retry {
                id,
                confirmed: false,
            };
            db.giveaway_admin(guild, action, NOW).unwrap()
        };
        assert_eq!(retry("100"), None, "a draft has nothing to retry");
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, NOW)
            .unwrap()
            .unwrap();
        assert_eq!(retry("100"), None, "still waiting to be published");
        assert!(db.giveaway_publish_attempt(id, NOW).unwrap());
        db.giveaway_publish_refused(id, NOW, "no permission")
            .unwrap();
        assert!(db.giveaway_jobs("100", NOW).unwrap().is_empty());
        assert_eq!(retry("999"), None, "another server");
        assert_eq!(retry("100"), Some(id));

        let edited = serde_json::from_value(serde_json::json!({
            "action": "save", "id": id, "request_id": uuid::Uuid::new_v4().to_string(),
            "channel_id": "201", "title": "Test", "description": "", "plan": "premium",
            "days": 30, "seats": 5, "winner_count": 1, "starts_at": 0, "ends_at": NOW+HOUR,
            "claim_hours": 48
        }))
        .unwrap();
        assert_eq!(db.giveaway_admin("100", edited, NOW).unwrap(), Some(id));
        let later = NOW + 10 * 60_000;
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, later)
            .unwrap()
            .unwrap();
        let jobs = db.giveaway_jobs("100", later).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].channel_id, "201");
        assert!(db.giveaway_publish_attempt(id, later).unwrap());
    }

    #[test]
    fn unconfirmed_publication_needs_explicit_confirmation() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = db
            .giveaway_admin("100", premium_draft(2), NOW)
            .unwrap()
            .unwrap();
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, NOW)
            .unwrap()
            .unwrap();
        let retry = |confirmed: bool| {
            db.giveaway_admin("100", GiveawayAction::Retry { id, confirmed }, NOW)
                .unwrap()
        };
        // The first attempt got no answer. A refusal of the next one says nothing about it.
        assert!(db.giveaway_publish_attempt(id, NOW).unwrap());
        assert!(db.giveaway_publish_attempt(id, NOW + 5_000).unwrap());
        db.giveaway_publish_refused(id, NOW + 5_000, "no permission")
            .unwrap();
        assert_eq!(retry(false), None);
        let stored = db.giveaways("100").unwrap().remove(0);
        assert_eq!(stored.status, "scheduled");
        assert_eq!(stored.publish_attempt_at, Some(NOW));
        assert_eq!(stored.error.as_deref(), Some("no permission"));

        assert_eq!(retry(true), Some(id));
        let later = NOW + 10 * 60_000;
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, later)
            .unwrap()
            .unwrap();
        assert!(db.giveaway_publish_attempt(id, later).unwrap());
        db.giveaway_published(id, "300").unwrap();
        db.giveaway_error(id, "later failure").unwrap();
        assert_eq!(retry(true), None, "a published giveaway stays published");
    }

    #[test]
    fn active_plus_extends_once_and_only_the_winner_can_claim() {
        let (db, id) = setup("plus");
        let current = db.grant_user_premium("501", 30, "manual", NOW).unwrap();
        let expiry = current + 30 * DAY_MS;
        assert_eq!(
            db.giveaway_click("100", "300", id, "503", "claim", NOW + HOUR)
                .unwrap(),
            GiveawayClick::NotWinner
        );
        for _ in 0..2 {
            assert_eq!(
                db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
                    .unwrap(),
                GiveawayClick::Delivered(expiry)
            );
        }
        assert_eq!(db.user_premium_expiry("501").unwrap(), Some(expiry));
    }

    #[test]
    fn active_premium_keeps_its_capacity_and_replaces_only_the_expired_prize() {
        let (db, id) = setup("premium");
        let current = db.grant_guild_pass("501", 8, 30, "manual", NOW).unwrap();
        let expiry = current + 30 * DAY_MS;
        assert_eq!(
            db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
                .unwrap(),
            GiveawayClick::Delivered(expiry)
        );
        assert_eq!(db.premium_pass("501").unwrap().unwrap().seats, 8);
        let expired = &db.giveaways("100").unwrap()[0].awards[1];
        assert_eq!(
            db.giveaway_click("100", "300", id, "502", "claim", expired.deadline)
                .unwrap(),
            GiveawayClick::Expired
        );
        let action = GiveawayAction::Replace {
            id,
            award_id: expired.id,
        };
        db.giveaway_admin("100", action, expired.deadline)
            .unwrap()
            .unwrap();
        assert_eq!(db.giveaway_candidates(id, true).unwrap(), vec!["503"]);
        db.giveaway_draw(id, Some(expired.id), &["503".into()], expired.deadline)
            .unwrap();
        let campaigns = db.giveaways("100").unwrap();
        let awards = &campaigns[0].awards;
        assert_eq!(awards[0].expires_at, Some(expiry));
        assert!(awards[1].replaced);
        assert_eq!(awards[2].deadline, expired.deadline + 48 * HOUR);
    }

    #[test]
    fn prize_waits_while_a_renewal_is_being_charged() {
        let (db, id) = setup("plus");
        let end = NOW + 30 * DAY_MS;
        db.connection()
            .execute(
                "INSERT INTO stripe_subscription VALUES ('sub','cus','501','plus',1,?1,'active',?2)",
                params![end, NOW],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO stripe_paid_entitlement VALUES
                ('sub','501','invoice',?1,?1,?2,'plus',1)",
                params![NOW, end],
            )
            .unwrap();
        db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
            .unwrap();
        let campaigns = db.giveaways("100").unwrap();
        let g = &campaigns[0];
        db.giveaway_sync(id, g.revision).unwrap();
        assert!(db.giveaway_jobs("100", end + HOUR).unwrap().is_empty());
        assert_eq!(
            db.giveaway_deliver(g.awards[0].id, end + HOUR).unwrap(),
            GiveawayClick::Waiting
        );
        db.connection()
            .execute("UPDATE stripe_subscription SET status='canceled'", [])
            .unwrap();
        assert_eq!(
            db.giveaway_deliver(g.awards[0].id, end + HOUR).unwrap(),
            GiveawayClick::Delivered(end + HOUR + 30 * DAY_MS)
        );
    }

    #[test]
    fn paid_period_reserves_prize_then_delivers_when_renewals_end() {
        for (campaign, paid) in [("plus", "plus"), ("premium", "premium"), ("premium", "max")] {
            let (db, id) = setup(campaign);
            db.connection()
                .execute(
                    "INSERT INTO stripe_paid_entitlement VALUES
                ('sub','501','invoice',?1,?1,?2,?3,5)",
                    params![NOW, NOW + 30 * DAY_MS, paid],
                )
                .unwrap();
            assert_eq!(
                db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
                    .unwrap(),
                GiveawayClick::Waiting
            );
            let campaigns = db.giveaways("100").unwrap();
            let g = &campaigns[0];
            let prize = &g.awards[0];
            db.giveaway_sync(id, g.revision).unwrap();
            assert_eq!(prize.accepted_at, Some(NOW + HOUR));
            assert!(prize.expires_at.is_none());
            assert!(
                db.giveaway_jobs("100", NOW + 29 * DAY_MS)
                    .unwrap()
                    .is_empty()
            );
            db.connection()
                .execute(
                    "UPDATE stripe_paid_entitlement SET expires_at=?1",
                    [NOW + 60 * DAY_MS],
                )
                .unwrap();
            assert!(
                db.giveaway_jobs("100", NOW + 30 * DAY_MS)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(db.giveaway_jobs("100", NOW + 60 * DAY_MS).unwrap().len(), 1);
            assert_eq!(
                db.giveaway_deliver(prize.id, NOW + 60 * DAY_MS).unwrap(),
                GiveawayClick::Delivered(NOW + 90 * DAY_MS)
            );
            assert_eq!(
                db.giveaway_click("100", "300", id, "501", "claim", NOW + 61 * DAY_MS)
                    .unwrap(),
                GiveawayClick::Delivered(NOW + 90 * DAY_MS)
            );
            let paid_expiry: i64 = db
                .connection()
                .query_row(
                    "SELECT expires_at FROM stripe_paid_entitlement WHERE subscription_id='sub'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(paid_expiry, NOW + 60 * DAY_MS);
        }
    }

    #[test]
    fn delivery_failure_preserves_claim_and_recovers() {
        let (db, id) = setup("plus");
        db.connection()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_grant BEFORE INSERT ON premium_user
            BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            )
            .unwrap();
        assert!(
            db.giveaway_click("100", "300", id, "501", "claim", NOW + HOUR)
                .is_err()
        );
        let campaigns = db.giveaways("100").unwrap();
        let award = &campaigns[0].awards[0];
        assert!(award.accepted_at.is_some() && award.delivery_error && award.expires_at.is_none());
        db.connection()
            .execute_batch("DROP TRIGGER fail_grant")
            .unwrap();
        let later = award.deadline + 1;
        assert_eq!(
            db.giveaway_deliver(award.id, later).unwrap(),
            GiveawayClick::Delivered(later + 30 * DAY_MS)
        );
    }
    #[test]
    fn dm_claim_context_is_bound_to_the_campaign_winner_and_message() {
        let (db, id) = setup("plus");
        let awards = &db.giveaways("100").unwrap()[0].awards;
        let award = awards[0].id;
        db.giveaway_dm_attempt(award, NOW).unwrap();
        db.giveaway_dm_sent(award, "dm-channel", "dm-message")
            .unwrap();
        assert_eq!(
            db.giveaway_dm_original(id, "501", "dm-message").unwrap(),
            Some("300".into())
        );
        assert_eq!(
            db.giveaway_dm_original(id, "502", "dm-message").unwrap(),
            None
        );
        assert_eq!(
            db.giveaway_dm_original(id + 1, "501", "dm-message")
                .unwrap(),
            None
        );
        assert_eq!(db.giveaway_dm_original(id, "501", "forged").unwrap(), None);
        db.giveaway_dm_blocked(id, award).unwrap();
        assert!(db.giveaways("100").unwrap()[0].awards[0].dm_blocked);
        db.erase_user_data("501").unwrap();
        assert_eq!(
            db.giveaway_dm_original(id, "501", "dm-message").unwrap(),
            None
        );
    }

    #[test]
    fn vote_tickets_respect_the_open_window_and_fail_atomically() {
        const USER: &str = "12345678901234567";
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let (db, id) = setup("plus");
        db.connection()
            .execute(
                "UPDATE giveaway SET status='open',starts_at=?2 WHERE id=?1",
                params![id, NOW],
            )
            .unwrap();
        db.claim_topgg_vote_reward_at(Some("old"), USER, NOW + 1, SECRET, Some(NOW - 1))
            .unwrap();
        assert_eq!(db.giveaways("100").unwrap()[0].entries, 3);
        db.connection().execute_batch("CREATE TEMP TRIGGER fail_vote BEFORE INSERT ON giveaway_vote BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(
            db.claim_topgg_vote_reward_at(Some("retry"), USER, NOW + 2, SECRET, Some(NOW + 1))
                .is_err()
        );
        db.connection()
            .execute_batch("DROP TRIGGER fail_vote")
            .unwrap();
        db.claim_topgg_vote_reward_at(Some("retry"), USER, NOW + 2, SECRET, Some(NOW + 1))
            .unwrap();
        assert_eq!(db.giveaways("100").unwrap()[0].entries, 4);
        db.claim_topgg_vote_reward_at(
            Some("after-end"),
            USER,
            NOW + HOUR,
            SECRET,
            Some(NOW + HOUR),
        )
        .unwrap();
        assert_eq!(db.giveaways("100").unwrap()[0].entries, 4);
    }
    #[test]
    fn two_bot_entry_cap_survives_legacy_schema_upgrade() {
        let (db, id) = setup("plus");
        db.connection()
            .execute(
                "UPDATE giveaway SET status='open',starts_at=?2 WHERE id=?1",
                params![id, NOW],
            )
            .unwrap();
        db.connection()
            .execute_batch("ALTER TABLE giveaway_vote DROP COLUMN bot_id")
            .unwrap();
        db.connection().execute("INSERT INTO giveaway_vote (giveaway_id,event_id,user_id,voted_at) VALUES (?1,'old-tts','501',?2)",params![id,NOW]).unwrap();
        crate::migration::migrate_legacy_schema(db.connection()).unwrap();
        crate::migration::migrate_legacy_schema(db.connection()).unwrap();
        for (_, bot) in vozen_core::GIVEAWAY_VOTE_BOTS {
            for event in ["new", "retry"] {
                db.record_giveaway_vote(bot, &format!("{bot}-{event}"), "501", NOW + 1, NOW + 2)
                    .unwrap();
            }
        }
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM giveaway_vote WHERE giveaway_id=?1 AND user_id='501'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        let music = vozen_core::GIVEAWAY_VOTE_BOTS[1].1;
        assert_eq!(
            db.record_giveaway_vote(music, "old", "502", NOW - 1, NOW + 1)
                .unwrap(),
            0
        );
        assert_eq!(
            db.record_giveaway_vote(music, "late", "502", NOW + HOUR, NOW + HOUR)
                .unwrap(),
            0
        );
        assert_eq!(
            db.record_giveaway_vote("1526211106081734666", "x", "502", NOW, NOW)
                .unwrap(),
            0
        );
        db.erase_user_data("501").unwrap();
        assert_eq!(
            db.connection()
                .query_row(
                    "SELECT COUNT(*) FROM giveaway_vote WHERE user_id='501'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
    #[test]
    fn music_votes_only_become_tickets_while_the_music_button_is_live() {
        let (db, id) = setup("plus");
        db.connection()
            .execute(
                "UPDATE giveaway SET status='open',starts_at=?2 WHERE id=?1",
                params![id, NOW],
            )
            .unwrap();
        let [(_, tts), (_, music)] = vozen_core::GIVEAWAY_VOTE_BOTS;
        assert_eq!(
            db.record_giveaway_vote(tts, "tts-1", "601", NOW + 1, NOW + 1)
                .unwrap(),
            1
        );
        assert_eq!(
            db.record_giveaway_vote(music, "music-1", "602", NOW + 1, NOW + 1)
                .unwrap(),
            1
        );
        let tts_only = db.giveaway_candidates(id, false).unwrap();
        assert!(tts_only.contains(&"601".to_owned()));
        assert!(!tts_only.contains(&"602".to_owned()));
        let all = db.giveaway_candidates(id, true).unwrap();
        assert!(all.contains(&"601".to_owned()) && all.contains(&"602".to_owned()));
    }

    #[test]
    fn slightly_early_vote_timestamps_still_enter_and_invalid_ids_never_do() {
        let (db, id) = setup("plus");
        db.connection()
            .execute(
                "UPDATE giveaway SET status='open',starts_at=?2 WHERE id=?1",
                params![id, NOW],
            )
            .unwrap();
        let music = vozen_core::GIVEAWAY_VOTE_BOTS[1].1;
        // Top.gg's clock a few seconds ahead of ours: the vote still counts.
        assert_eq!(
            db.record_giveaway_vote(music, "skew", "601", NOW + 3_000, NOW + 1)
                .unwrap(),
            1
        );
        // Far beyond the signature tolerance: ignored.
        assert_eq!(
            db.record_giveaway_vote(music, "future", "602", NOW + 10 * 60_000, NOW + 1)
                .unwrap(),
            0
        );
        // Zero is not a Discord user and would panic the draw.
        assert_eq!(
            db.record_giveaway_vote(music, "zero", "0", NOW + 1, NOW + 1)
                .unwrap(),
            0
        );
        assert_eq!(
            db.record_giveaway_vote(music, "zeros", "0000", NOW + 1, NOW + 1)
                .unwrap(),
            0
        );
        let candidates = db.giveaway_candidates(id, true).unwrap();
        assert!(candidates.contains(&"601".to_owned()));
        assert!(
            !candidates
                .iter()
                .any(|user| user == "602" || user == "0" || user == "0000")
        );
    }

    #[test]
    fn refreshing_cards_only_marks_open_giveaways_in_the_support_guild() {
        let (db, id) = setup("plus");
        assert_eq!(db.giveaway_refresh_open("100").unwrap(), 0);
        db.connection()
            .execute("UPDATE giveaway SET status='open' WHERE id=?1", [id])
            .unwrap();
        let before = db.giveaways("100").unwrap()[0].revision;
        assert_eq!(db.giveaway_refresh_open("other").unwrap(), 0);
        assert_eq!(db.giveaway_refresh_open("100").unwrap(), 1);
        assert_eq!(db.giveaways("100").unwrap()[0].revision, before + 1);
    }
}

#[cfg(test)]
mod free_entry_tests {
    use super::*;

    const NOW: i64 = 1_000_000;
    const HOUR: i64 = 3_600_000;

    fn open_giveaway(db: &SqliteStore) -> i64 {
        let draft = serde_json::from_value(serde_json::json!({
            "action": "save", "request_id": "ea01298f-a728-489a-9639-856befd711cc",
            "channel_id": "200", "title": "Test", "description": "", "plan": "plus",
            "days": 30, "seats": 0, "winner_count": 1, "starts_at": 0, "ends_at": NOW+HOUR,
            "claim_hours": 48
        }))
        .unwrap();
        let id = db.giveaway_admin("100", draft, NOW).unwrap().unwrap();
        db.giveaway_admin("100", GiveawayAction::Schedule { id }, NOW)
            .unwrap()
            .unwrap();
        db.giveaway_jobs("100", NOW).unwrap();
        db.giveaway_publish_attempt(id, NOW).unwrap();
        db.giveaway_published(id, "300").unwrap();
        id
    }

    fn vote(db: &SqliteStore, id: i64, user: &str, bot: usize, event: &str) {
        db.connection()
            .execute(
                "INSERT INTO giveaway_vote (giveaway_id,event_id,user_id,voted_at,bot_id)
                 VALUES (?1,?2,?3,?4,?5)",
                params![id, event, user, NOW, vozen_core::GIVEAWAY_VOTE_BOTS[bot].1],
            )
            .unwrap();
    }

    fn tickets(db: &SqliteStore, id: i64, music_votes: bool) -> Vec<String> {
        let mut tickets = db.giveaway_candidates(id, music_votes).unwrap();
        tickets.sort();
        tickets
    }

    #[test]
    fn free_entry_weighs_the_same_as_a_tts_vote_and_never_stacks_with_it() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = open_giveaway(&db);
        assert_eq!(
            db.giveaway_click("100", "300", id, "601", "join", NOW)
                .unwrap(),
            GiveawayClick::Joined
        );
        vote(&db, id, "602", 0, "evt-602");
        assert_eq!(
            db.giveaway_click("100", "300", id, "603", "join", NOW)
                .unwrap(),
            GiveawayClick::Joined
        );
        vote(&db, id, "603", 0, "evt-603");
        assert_eq!(tickets(&db, id, false), vec!["601", "602", "603"]);
        let giveaway = db.giveaways("100").unwrap().remove(0);
        assert_eq!(giveaway.entries, 3);
    }

    #[test]
    fn free_entry_needs_an_open_giveaway_and_an_unblocked_account() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = open_giveaway(&db);
        assert_eq!(
            db.giveaway_click("100", "300", id, "601", "join", NOW + HOUR)
                .unwrap(),
            GiveawayClick::Closed
        );
        db.erase_and_block_user(
            "123456789012345678",
            crate::ProcessingBlockReason::UnderAge,
            NOW,
        )
        .unwrap();
        assert_eq!(
            db.giveaway_click("100", "300", id, "123456789012345678", "join", NOW)
                .unwrap(),
            GiveawayClick::Closed
        );
        assert!(tickets(&db, id, false).is_empty());
    }

    fn participant_rows(db: &SqliteStore, id: i64) -> i64 {
        db.connection()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM giveaway_entry WHERE giveaway_id=?1)
                 + (SELECT COUNT(*) FROM giveaway_vote WHERE giveaway_id=?1)
                 + (SELECT COUNT(*) FROM giveaway_award WHERE giveaway_id=?1)",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn participant_data_is_deleted_90_days_after_the_giveaway_ends() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = open_giveaway(&db);
        db.giveaway_click("100", "300", id, "601", "join", NOW)
            .unwrap();
        vote(&db, id, "602", 0, "evt-602");
        db.giveaway_draw(id, None, &["601".into()], NOW + HOUR)
            .unwrap();
        assert_eq!(participant_rows(&db, id), 3);
        let ended = NOW + HOUR;
        assert_eq!(
            db.purge_finished_giveaway_participants(ended + GIVEAWAY_PARTICIPANT_RETENTION_MS)
                .unwrap(),
            0,
            "kept until the 90 days have passed"
        );
        assert!(
            db.purge_finished_giveaway_participants(ended + GIVEAWAY_PARTICIPANT_RETENTION_MS + 1)
                .unwrap()
                >= 3
        );
        assert_eq!(participant_rows(&db, id), 0);
        assert_eq!(db.giveaways("100").unwrap().len(), 1, "campaign row kept");
    }

    #[test]
    fn a_prize_waiting_for_delivery_keeps_its_giveaway_rows() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = open_giveaway(&db);
        db.giveaway_click("100", "300", id, "601", "join", NOW)
            .unwrap();
        db.giveaway_draw(id, None, &["601".into()], NOW + HOUR)
            .unwrap();
        db.connection()
            .execute(
                "UPDATE giveaway_award SET accepted_at=?2 WHERE giveaway_id=?1",
                params![id, NOW + HOUR],
            )
            .unwrap();
        let later = NOW + HOUR + GIVEAWAY_PARTICIPANT_RETENTION_MS + 1;
        assert_eq!(db.purge_finished_giveaway_participants(later).unwrap(), 0);
        assert_eq!(participant_rows(&db, id), 2);
    }

    #[test]
    fn music_votes_add_a_ticket_only_while_the_music_button_is_live() {
        let db = SqliteStore::open_in_memory().unwrap();
        let id = open_giveaway(&db);
        db.giveaway_click("100", "300", id, "601", "join", NOW)
            .unwrap();
        vote(&db, id, "601", 1, "evt-music");
        assert_eq!(tickets(&db, id, false), vec!["601"]);
        assert_eq!(tickets(&db, id, true), vec!["601", "601"]);
    }
}
