use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serenity::all::{Context, Interaction, Message, ShardInfo};
use vozen_discord::{GatewayEventDispatchError, GatewayEventSink};
use vozen_store::{
    OperationalMetric, OperationalProvider, ProviderHealth, SqliteStore, StoreError,
};

use crate::topgg_metrics::TopggMetricsTrigger;

pub struct GuildLifecycleGatewaySink {
    store: Arc<Mutex<SqliteStore>>,
    topgg_trigger: Option<TopggMetricsTrigger>,
}

impl GuildLifecycleGatewaySink {
    pub fn new(store: Arc<Mutex<SqliteStore>>, topgg_trigger: Option<TopggMetricsTrigger>) -> Self {
        Self {
            store,
            topgg_trigger,
        }
    }
}

/// Starts the 30-day grace period of a server and counts the departure once.
fn record_departure(store: &SqliteStore, guild_id: &str, now: i64) -> Result<bool, StoreError> {
    store.mark_guild_departed(guild_id, now)?;
    let left = store.record_guild_departure(guild_id, now)?;
    if left {
        store.add_operational_metric(
            OperationalMetric::GuildLeave,
            OperationalProvider::Internal,
            1.0,
            None,
        )?;
    }
    Ok(left)
}

#[async_trait]
impl GatewayEventSink for GuildLifecycleGatewaySink {
    async fn on_ready(&self, _context: Context) -> Result<(), GatewayEventDispatchError> {
        let Ok(store) = self.store.lock() else {
            return Err(GatewayEventDispatchError);
        };
        store
            .set_provider_health(
                OperationalProvider::Internal,
                ProviderHealth::Healthy,
                now_ms(),
            )
            .map_err(|_| GatewayEventDispatchError)
    }

    async fn on_ready_guilds(
        &self,
        shard: ShardInfo,
        guild_ids: &[String],
    ) -> Result<(), GatewayEventDispatchError> {
        let now = now_ms();
        let Ok(store) = self.store.lock() else {
            return Err(GatewayEventDispatchError);
        };
        let missing = store
            .guilds_missing_from_ready(shard.id.0, shard.total, guild_ids, now)
            .map_err(|_| GatewayEventDispatchError)?;
        let mut failed = 0_usize;
        for guild_id in &missing {
            if record_departure(&store, guild_id, now).is_err() {
                failed += 1;
            }
        }
        let marked = missing.len() - failed;
        eprintln!(
            "[guild-retention] shard={} ready={} newly_departed={marked} failed={failed}",
            shard.id.0,
            guild_ids.len()
        );
        if marked > 0
            && let Some(trigger) = &self.topgg_trigger
        {
            trigger.request_sync();
        }
        if failed > 0 {
            return Err(GatewayEventDispatchError);
        }
        Ok(())
    }

    async fn on_message(
        &self,
        _context: Context,
        _message: Message,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_interaction(
        &self,
        _context: Context,
        _interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_guild_create(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        let Ok(store) = self.store.lock() else {
            return Err(GatewayEventDispatchError);
        };
        let now = now_ms();
        store
            .unmark_guild_departed(guild_id)
            .map_err(|_| GatewayEventDispatchError)?;
        let joined = store
            .record_guild_join(guild_id, None, now)
            .map_err(|_| GatewayEventDispatchError)?;
        if joined {
            store
                .add_operational_metric(
                    OperationalMetric::GuildJoin,
                    OperationalProvider::Internal,
                    1.0,
                    None,
                )
                .map_err(|_| GatewayEventDispatchError)?;
            if let Some(trigger) = &self.topgg_trigger {
                trigger.request_sync();
            }
        }
        Ok(())
    }

    async fn on_guild_role_delete(
        &self,
        guild_id: &str,
        role_id: &str,
    ) -> Result<(), GatewayEventDispatchError> {
        let Ok(store) = self.store.lock() else {
            return Err(GatewayEventDispatchError);
        };
        store
            .clear_deleted_guild_role(guild_id, role_id)
            .map(|_| ())
            .map_err(|_| GatewayEventDispatchError)
    }

    async fn on_guild_delete(&self, guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        let Ok(store) = self.store.lock() else {
            return Err(GatewayEventDispatchError);
        };
        if record_departure(&store, guild_id, now_ms()).map_err(|_| GatewayEventDispatchError)?
            && let Some(trigger) = &self.topgg_trigger
        {
            trigger.request_sync();
        }
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().try_into().unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processing_block_filter::ProcessingBlockGatewayFilter;
    use vozen_discord::CompositeGatewayEventSink;
    use vozen_store::GuildConfigPatch;

    /// The same wrapping as the running bot, so a hook that is not forwarded fails here.
    fn gateway(store: &Arc<Mutex<SqliteStore>>) -> ProcessingBlockGatewayFilter {
        let sink: Arc<dyn GatewayEventSink> =
            Arc::new(GuildLifecycleGatewaySink::new(store.clone(), None));
        ProcessingBlockGatewayFilter::new(
            store.clone(),
            Arc::new(CompositeGatewayEventSink::new(vec![sink])),
        )
    }

    #[tokio::test]
    async fn ready_marks_servers_missing_from_the_shard_as_departed_once() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let (present, missing) = ("900000000000000001", "900000000000000002");
        for guild_id in [present, missing] {
            store
                .lock()
                .expect("store")
                .record_guild_join(guild_id, None, 1)
                .expect("join");
        }
        let gateway = gateway(&store);
        let shard = ShardInfo {
            id: serenity::all::ShardId(0),
            total: 1,
        };
        let departed = || {
            let store = store.lock().expect("store");
            let overview = store.growth_overview(now_ms()).expect("overview");
            (overview.current_guilds, overview.leaves)
        };

        gateway.on_ready_guilds(shard, &[]).await.expect("empty");
        assert_eq!(departed(), (2, 0));
        for _ in 0..2 {
            gateway
                .on_ready_guilds(shard, &[present.to_owned()])
                .await
                .expect("ready");
            assert_eq!(departed(), (1, 1));
        }
        // The grace period starts at the first detection, never at the unknown removal date.
        let purge = |now: i64| {
            store
                .lock()
                .expect("store")
                .purge_departed_guilds(now, vozen_store::DEPARTURE_GRACE_MS)
                .expect("purge")
        };
        assert!(purge(now_ms()).is_empty());
        assert_eq!(
            purge(now_ms() + vozen_store::DEPARTURE_GRACE_MS),
            vec![missing.to_owned()]
        );
    }

    #[tokio::test]
    async fn a_role_delete_event_clears_only_the_matching_settings() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .expect("store")
            .update_guild_config(
                "900",
                GuildConfigPatch {
                    tts_role_id: Some(Some("123".into())),
                    blocked_role_id: Some(Some("456".into())),
                    ..GuildConfigPatch::default()
                },
            )
            .expect("config");
        gateway(&store)
            .on_guild_role_delete("900", "123")
            .await
            .expect("role delete");
        let config = store
            .lock()
            .expect("store")
            .guild_config("900")
            .expect("config");
        assert_eq!(config.tts_role_id, None);
        assert_eq!(config.blocked_role_id.as_deref(), Some("456"));
    }
}
