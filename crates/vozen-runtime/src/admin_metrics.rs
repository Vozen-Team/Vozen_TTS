//! Owner-only runtime measurements for the administration console.
//!
//! The snapshot intentionally contains only coarse process/storage values. It never returns
//! database content, Discord identifiers, or paths from the production host.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use vozen_api::admin_api::{
    AdminActiveVoiceServer, AdminDatabaseUsageSample, AdminPostgresOutboxMetrics,
    AdminSupabaseMetrics, AdminSupabaseUsageSample, AdminSystemMetrics,
};
use vozen_store::RuntimeOutboxMetrics;

const HISTORY_DAYS: usize = 7;
/// How long one storage reading answers the panel, which asks several times a minute.
const STORAGE_CACHE_WINDOW: Duration = Duration::from_secs(60);

/// The costly part of the snapshot: it walks folders, runs `df` and writes the history files.
#[derive(Clone, Default)]
struct StorageReadings {
    database_bytes: u64,
    product_bytes: u64,
    volume: Option<VolumeUsage>,
    database_history: Vec<AdminDatabaseUsageSample>,
    supabase_history: Vec<AdminSupabaseUsageSample>,
}

type StorageCache = Mutex<Option<(Instant, StorageReadings)>>;

/// Shared by the panel and the history job. The lock is held during a scan, so parallel requests
/// reuse one reading and two scans never write the same temporary history file.
static STORAGE_CACHE: StorageCache = Mutex::new(None);

fn cached_storage(
    cache: &StorageCache,
    now: Instant,
    scan: impl FnOnce() -> StorageReadings,
) -> StorageReadings {
    let mut cached = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((taken_at, readings)) = cached.as_ref()
        && now.saturating_duration_since(*taken_at) < STORAGE_CACHE_WINDOW
    {
        return readings.clone();
    }
    let readings = scan();
    *cached = Some((now, readings.clone()));
    readings
}

fn scan_storage(database_path: &Path, supabase: Option<&AdminSupabaseMetrics>) -> StorageReadings {
    let database_bytes = database_bytes(database_path);
    let product_bytes = configured_product_bytes(database_path);
    let volume = volume_usage(database_path.parent().unwrap_or_else(|| Path::new(".")));
    StorageReadings {
        database_bytes,
        product_bytes,
        volume,
        database_history: record_database_history(
            database_path,
            database_bytes,
            product_bytes,
            volume,
        ),
        supabase_history: supabase
            .map(|metrics| record_supabase_history(database_path, metrics))
            .unwrap_or_default(),
    }
}

pub fn snapshot_with_supabase(
    database_path: &Path,
    active_voice_servers: Vec<AdminActiveVoiceServer>,
    supabase: Option<AdminSupabaseMetrics>,
    outbox: Option<RuntimeOutboxMetrics>,
) -> AdminSystemMetrics {
    let storage = cached_storage(&STORAGE_CACHE, Instant::now(), || {
        scan_storage(database_path, supabase.as_ref())
    });
    let volume = storage.volume;
    let supabase = supabase.map(|metrics| AdminSupabaseMetrics {
        history: storage.supabase_history,
        ..metrics
    });
    AdminSystemMetrics {
        product_bytes: storage.product_bytes,
        database_bytes: storage.database_bytes,
        volume_total_bytes: volume.map(|value| value.total_bytes),
        volume_used_bytes: volume.map(|value| value.used_bytes),
        volume_available_bytes: volume.map(|value| value.available_bytes),
        active_voice_sessions: u64::try_from(active_voice_servers.len()).unwrap_or(u64::MAX),
        active_voice_servers,
        database_history: storage.database_history,
        supabase,
        postgres_outbox: outbox.map(|value| AdminPostgresOutboxMetrics {
            pending_rows: value.pending_rows,
            pending_bytes: value.pending_bytes,
            oldest_created_at: value.oldest_created_at,
            mirror_state: "enabled".into(),
        }),
    }
}

/// Records today's aggregate database reading. Repeated calls replace the same day's value, so
/// the file remains small and never turns a dashboard refresh into a time-series write storm.
pub fn record_daily_history(database_path: &Path, supabase: Option<AdminSupabaseMetrics>) {
    cached_storage(&STORAGE_CACHE, Instant::now(), || {
        scan_storage(database_path, supabase.as_ref())
    });
}

fn record_database_history(
    database_path: &Path,
    database_bytes: u64,
    product_bytes: u64,
    volume: Option<VolumeUsage>,
) -> Vec<AdminDatabaseUsageSample> {
    let history_path = history_path(database_path);
    let sample = AdminDatabaseUsageSample {
        day: time::OffsetDateTime::now_utc().date().to_string(),
        product_bytes,
        database_bytes,
        volume_total_bytes: volume.map(|value| value.total_bytes),
        volume_used_bytes: volume.map(|value| value.used_bytes),
    };
    let history = merge_history(read_history(&history_path), sample);
    write_history(&history_path, &history);
    history
}

fn configured_product_bytes(database_path: &Path) -> u64 {
    let mut roots = vec![
        database_path.to_path_buf(),
        PathBuf::from(format!("{}-wal", database_path.display())),
        PathBuf::from(format!("{}-shm", database_path.display())),
    ];
    for name in [
        "MODELS_DIR",
        "PIPER_PATH",
        "RUST_VOICE_CACHE_DIR",
        "RUST_GTTS_CACHE_DIR",
        "RUST_NEURAL_CACHE_DIR",
        "RUST_GCLOUD_CACHE_DIR",
        "RUST_KOKORO_CACHE_DIR",
        "RUST_TTS_FILE_CACHE_DIR",
    ] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            roots.push(PathBuf::from(value));
        }
    }
    product_bytes_from_roots(&roots)
}

fn product_bytes_from_roots(roots: &[PathBuf]) -> u64 {
    let mut roots = roots.to_vec();
    roots.sort_by_key(|path| path.components().count());
    let mut accepted = Vec::new();
    let mut total = 0u64;
    for root in roots {
        if accepted
            .iter()
            .any(|parent: &PathBuf| root.starts_with(parent))
        {
            continue;
        }
        total = total.saturating_add(path_bytes(&root));
        accepted.push(root);
    }
    total
}

fn path_bytes(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.file_type().is_symlink() {
        return fs::canonicalize(path)
            .ok()
            .map(|target| path_bytes(&target))
            .unwrap_or(0);
    }
    if metadata.is_dir() {
        return fs::read_dir(path)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| path_bytes(&entry.path()))
            .sum();
    }
    metadata.len()
}

fn history_path(database_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.metrics-history.json", database_path.display()))
}

fn supabase_history_path(database_path: &Path) -> PathBuf {
    PathBuf::from(format!(
        "{}.supabase-metrics-history.json",
        database_path.display()
    ))
}

fn record_supabase_history(
    database_path: &Path,
    metrics: &AdminSupabaseMetrics,
) -> Vec<AdminSupabaseUsageSample> {
    let history_path = supabase_history_path(database_path);
    let sample = AdminSupabaseUsageSample {
        day: time::OffsetDateTime::now_utc().date().to_string(),
        database_bytes: metrics.database_bytes,
        capacity_bytes: metrics.capacity_bytes,
    };
    let history = merge_supabase_history(read_supabase_history(&history_path), sample);
    write_history(&history_path, &history);
    history
}

fn read_supabase_history(path: &Path) -> Vec<AdminSupabaseUsageSample> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn read_history(path: &Path) -> Vec<AdminDatabaseUsageSample> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_history<T: serde::Serialize>(path: &Path, history: &[T]) {
    let Ok(encoded) = serde_json::to_vec(history) else {
        return;
    };
    let temporary = path.with_extension("tmp");
    if fs::write(&temporary, encoded).is_ok() {
        let _ = fs::rename(temporary, path);
    }
}

fn merge_history(
    mut history: Vec<AdminDatabaseUsageSample>,
    sample: AdminDatabaseUsageSample,
) -> Vec<AdminDatabaseUsageSample> {
    history.retain(|entry| entry.day != sample.day);
    history.push(sample);
    history.sort_by(|left, right| left.day.cmp(&right.day));
    if history.len() > HISTORY_DAYS {
        history.drain(..history.len() - HISTORY_DAYS);
    }
    history
}

fn merge_supabase_history(
    mut history: Vec<AdminSupabaseUsageSample>,
    sample: AdminSupabaseUsageSample,
) -> Vec<AdminSupabaseUsageSample> {
    history.retain(|entry| entry.day != sample.day);
    history.push(sample);
    history.sort_by(|left, right| left.day.cmp(&right.day));
    if history.len() > HISTORY_DAYS {
        history.drain(..history.len() - HISTORY_DAYS);
    }
    history
}

fn database_bytes(database_path: &Path) -> u64 {
    [
        database_path.to_path_buf(),
        Path::new(&format!("{}-wal", database_path.display())).to_path_buf(),
        Path::new(&format!("{}-shm", database_path.display())).to_path_buf(),
    ]
    .into_iter()
    .filter_map(|path| fs::metadata(path).ok().map(|metadata| metadata.len()))
    .sum()
}

#[derive(Clone, Copy)]
struct VolumeUsage {
    total_bytes: u64,
    used_bytes: u64,
    available_bytes: u64,
}

fn volume_usage(path: &Path) -> Option<VolumeUsage> {
    let output = Command::new("df").arg("-Pk").arg(path).output().ok()?;
    output.status.success().then_some(())?;
    parse_df_output(std::str::from_utf8(&output.stdout).ok()?)
}

fn parse_df_output(output: &str) -> Option<VolumeUsage> {
    let row = output.lines().rev().find(|line| !line.trim().is_empty())?;
    let mut fields = row.split_whitespace();
    let _filesystem = fields.next()?;
    let total_kib = fields.next()?.parse::<u64>().ok()?;
    let used_kib = fields.next()?.parse::<u64>().ok()?;
    let available_kib = fields.next()?.parse::<u64>().ok()?;
    Some(VolumeUsage {
        total_bytes: total_kib.checked_mul(1_024)?,
        used_bytes: used_kib.checked_mul(1_024)?,
        available_bytes: available_kib.checked_mul(1_024)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn metrics_snapshot_is_reused_within_its_cache_window() {
        let cache = StorageCache::new(None);
        let scans = AtomicU64::new(0);
        let read = |now| {
            cached_storage(&cache, now, || StorageReadings {
                database_bytes: scans.fetch_add(1, Ordering::SeqCst) + 1,
                ..StorageReadings::default()
            })
            .database_bytes
        };
        let start = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| assert_eq!(read(start), 1));
            }
        });
        let almost = start + STORAGE_CACHE_WINDOW - Duration::from_millis(1);
        assert_eq!(read(almost), 1);
        assert_eq!(read(start + STORAGE_CACHE_WINDOW), 2);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn parses_posix_df_capacity_without_leaking_mount_data() {
        let usage = parse_df_output(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 4096000 1024000 3072000 25% /data\n",
        )
        .expect("usage");
        assert_eq!(usage.total_bytes, 4_194_304_000);
        assert_eq!(usage.used_bytes, 1_048_576_000);
        assert_eq!(usage.available_bytes, 3_145_728_000);
    }

    #[test]
    fn history_replaces_a_daily_reading_and_keeps_only_the_latest_week() {
        let history = (1..=7)
            .map(|day| AdminDatabaseUsageSample {
                day: format!("2026-07-{day:02}"),
                product_bytes: u64::try_from(day).expect("positive test day"),
                database_bytes: u64::try_from(day).expect("positive test day"),
                volume_total_bytes: Some(100),
                volume_used_bytes: Some(10),
            })
            .collect();
        let history = merge_history(
            history,
            AdminDatabaseUsageSample {
                day: "2026-07-08".into(),
                product_bytes: 8,
                database_bytes: 8,
                volume_total_bytes: Some(100),
                volume_used_bytes: Some(20),
            },
        );
        assert_eq!(history.len(), HISTORY_DAYS);
        assert_eq!(
            history.first().map(|sample| sample.day.as_str()),
            Some("2026-07-02")
        );
        assert_eq!(history.last().map(|sample| sample.database_bytes), Some(8));

        let updated = merge_history(
            history,
            AdminDatabaseUsageSample {
                day: "2026-07-08".into(),
                product_bytes: 9,
                database_bytes: 9,
                volume_total_bytes: Some(100),
                volume_used_bytes: Some(21),
            },
        );
        assert_eq!(updated.len(), HISTORY_DAYS);
        assert_eq!(updated.last().map(|sample| sample.database_bytes), Some(9));
    }

    #[test]
    fn supabase_history_replaces_a_daily_reading_and_keeps_only_the_latest_week() {
        let history = (1..=7)
            .map(|day| AdminSupabaseUsageSample {
                day: format!("2026-07-{day:02}"),
                database_bytes: u64::try_from(day).expect("positive test day"),
                capacity_bytes: 500,
            })
            .collect();
        let history = merge_supabase_history(
            history,
            AdminSupabaseUsageSample {
                day: "2026-07-08".into(),
                database_bytes: 8,
                capacity_bytes: 500,
            },
        );
        assert_eq!(history.len(), HISTORY_DAYS);
        assert_eq!(
            history.first().map(|sample| sample.day.as_str()),
            Some("2026-07-02")
        );
        assert_eq!(history.last().map(|sample| sample.database_bytes), Some(8));
    }
}
