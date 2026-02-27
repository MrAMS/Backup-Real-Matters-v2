use std::collections::{HashMap, HashSet};

use anyhow::Result;
use chrono::Utc;

use crate::db::{IndexDb, PathHistoryEntry};
use crate::remote::RemoteClient;

#[derive(Clone, Debug)]
pub struct RetentionPolicy {
    pub keep_recent_versions: usize,
    pub stale_days: i64,
    pub deleted_retention_days: i64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            keep_recent_versions: 5,
            stale_days: 7,
            deleted_retention_days: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GcOutcome {
    pub removed_mappings: u64,
    pub removed_objects: u64,
}

pub async fn run_gc(
    db: &IndexDb,
    remote: &RemoteClient,
    policy: &RetentionPolicy,
) -> Result<GcOutcome> {
    let histories = db.load_path_histories().await?;
    let latest_snapshot_paths = db.load_latest_snapshot_paths().await?;
    let mapping_delete_ids = collect_stale_mapping_ids(
        histories,
        &latest_snapshot_paths,
        policy,
        Utc::now().timestamp(),
    );

    let removed_mappings = db.delete_snapshot_file_ids(&mapping_delete_ids).await?;

    let orphan_hashes = db.find_orphan_object_hashes().await?;
    for hash in &orphan_hashes {
        remote.delete_object(hash).await?;
    }
    let removed_objects = db.delete_objects_by_hashes(&orphan_hashes).await?;

    Ok(GcOutcome {
        removed_mappings,
        removed_objects,
    })
}

fn collect_stale_mapping_ids(
    histories: Vec<PathHistoryEntry>,
    latest_snapshot_paths: &HashSet<String>,
    policy: &RetentionPolicy,
    now_ts: i64,
) -> Vec<i64> {
    let stale_threshold = now_ts - policy.stale_days.max(1) * 24 * 60 * 60;
    let deleted_purge_threshold = if policy.deleted_retention_days > 0 {
        Some(now_ts - policy.deleted_retention_days.max(1) * 24 * 60 * 60)
    } else {
        None
    };
    let keep_recent = policy.keep_recent_versions.max(1);

    let mut grouped: HashMap<String, Vec<PathHistoryEntry>> = HashMap::new();
    for entry in histories {
        grouped
            .entry(entry.file_path.clone())
            .or_default()
            .push(entry);
    }

    let mut mapping_delete_ids = Vec::new();
    for entries in grouped.values_mut() {
        entries.sort_by(|a, b| {
            b.snapshot_created_at
                .cmp(&a.snapshot_created_at)
                .then_with(|| b.id.cmp(&a.id))
        });

        let keep = entries.first().map_or(keep_recent, |latest| {
            let is_deleted_in_latest_snapshot = !latest_snapshot_paths.contains(&latest.file_path);
            if is_deleted_in_latest_snapshot
                && deleted_purge_threshold
                    .map(|threshold| latest.snapshot_created_at < threshold)
                    .unwrap_or(false)
            {
                0
            } else if latest.mtime < stale_threshold {
                1
            } else {
                keep_recent
            }
        });

        for stale in entries.iter().skip(keep) {
            mapping_delete_ids.push(stale.id);
        }
    }

    mapping_delete_ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, path: &str, mtime: i64, snapshot_created_at: i64) -> PathHistoryEntry {
        PathHistoryEntry {
            id,
            file_path: path.to_string(),
            mtime,
            snapshot_created_at,
        }
    }

    #[test]
    fn stale_path_keeps_only_latest_version() {
        let now = 1_000_000;
        let policy = RetentionPolicy {
            keep_recent_versions: 5,
            stale_days: 7,
            deleted_retention_days: 0,
        };
        let histories = vec![
            entry(1, "/a.txt", now - 20 * 24 * 60 * 60, 100),
            entry(2, "/a.txt", now - 20 * 24 * 60 * 60, 200),
            entry(3, "/a.txt", now - 20 * 24 * 60 * 60, 300),
        ];
        let latest_paths = HashSet::from(["/a.txt".to_string()]);

        let mut deleted = collect_stale_mapping_ids(histories, &latest_paths, &policy, now);
        deleted.sort();
        assert_eq!(deleted, vec![1, 2]);
    }

    #[test]
    fn fresh_path_respects_keep_recent_versions() {
        let now = 1_000_000;
        let policy = RetentionPolicy {
            keep_recent_versions: 2,
            stale_days: 7,
            deleted_retention_days: 0,
        };
        let histories = vec![
            entry(1, "/a.txt", now - 60, 100),
            entry(2, "/a.txt", now - 60, 200),
            entry(3, "/a.txt", now - 60, 300),
            entry(4, "/b.txt", now - 60, 110),
            entry(5, "/b.txt", now - 60, 210),
            entry(6, "/b.txt", now - 60, 310),
        ];
        let latest_paths = HashSet::from(["/a.txt".to_string(), "/b.txt".to_string()]);

        let mut deleted = collect_stale_mapping_ids(histories, &latest_paths, &policy, now);
        deleted.sort();
        assert_eq!(deleted, vec![1, 4]);
    }

    #[test]
    fn keep_recent_and_stale_days_are_clamped_to_minimum_one() {
        let now = 1_000_000;
        let policy = RetentionPolicy {
            keep_recent_versions: 0,
            stale_days: 0,
            deleted_retention_days: 0,
        };
        let histories = vec![
            entry(1, "/a.txt", now - 120, 100),
            entry(2, "/a.txt", now - 120, 200),
        ];
        let latest_paths = HashSet::from(["/a.txt".to_string()]);

        let deleted = collect_stale_mapping_ids(histories, &latest_paths, &policy, now);
        assert_eq!(deleted, vec![1]);
    }

    #[test]
    fn deleted_path_is_fully_purged_after_retention_days() {
        let now = 1_000_000;
        let policy = RetentionPolicy {
            keep_recent_versions: 5,
            stale_days: 7,
            deleted_retention_days: 3,
        };
        let histories = vec![
            entry(1, "/deleted.txt", now - 60, now - 10 * 24 * 60 * 60),
            entry(2, "/deleted.txt", now - 60, now - 12 * 24 * 60 * 60),
            entry(3, "/alive.txt", now - 60, now - 60),
            entry(4, "/alive.txt", now - 60, now - 120),
        ];
        let latest_paths = HashSet::from(["/alive.txt".to_string()]);

        let mut deleted = collect_stale_mapping_ids(histories, &latest_paths, &policy, now);
        deleted.sort();
        assert_eq!(deleted, vec![1, 2]);
    }

    #[test]
    fn deleted_path_is_kept_before_retention_threshold() {
        let now = 1_000_000;
        let policy = RetentionPolicy {
            keep_recent_versions: 5,
            stale_days: 30,
            deleted_retention_days: 7,
        };
        let histories = vec![
            entry(1, "/deleted.txt", now - 60, now - 2 * 24 * 60 * 60),
            entry(2, "/deleted.txt", now - 60, now - 3 * 24 * 60 * 60),
        ];
        let latest_paths = HashSet::new();

        let deleted = collect_stale_mapping_ids(histories, &latest_paths, &policy, now);
        assert!(deleted.is_empty());
    }
}
