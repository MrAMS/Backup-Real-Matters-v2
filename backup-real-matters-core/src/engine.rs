use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Result, bail};
use chrono::Utc;

use crate::config::AppConfig;
use crate::db::{
    FileVersionView, IndexDb, NewSnapshotFile, SnapshotDiffStats, SnapshotFileView, SnapshotSummary,
};
use crate::gc::{GcOutcome, RetentionPolicy, run_gc};
use crate::hash::sha256_file;
use crate::remote::{RemoteClient, UploadBatchProgress, UploadObject, UploadPhase};
use crate::scanner::scan_files;

#[derive(Clone)]
pub struct BackupEngine {
    config: AppConfig,
    db: IndexDb,
    remote: RemoteClient,
}

#[derive(Clone, Debug)]
pub struct BackupResult {
    pub snapshot_id: i64,
    pub scanned_files: usize,
    pub tracked_files: usize,
    pub uploaded_objects: usize,
    pub uploaded_bytes: i64,
    pub deduped_files: usize,
    pub gc_outcome: Option<GcOutcome>,
}

#[derive(Clone, Debug)]
pub enum BackupProgress {
    Hashing {
        done_files: usize,
        total_files: usize,
    },
    Uploading(UploadBatchProgress),
}

#[derive(Clone, Debug)]
pub struct RestoreRequest {
    pub snapshot_id: Option<i64>,
    pub file_path: PathBuf,
    pub output_path: Option<PathBuf>,
    pub overwrite: bool,
}

#[derive(Clone, Debug)]
pub struct RestoreResult {
    pub snapshot_id: i64,
    pub file_path: String,
    pub file_hash: String,
    pub restored_to: PathBuf,
}

#[derive(Clone, Debug)]
struct HashedFile {
    path: PathBuf,
    hash: String,
    mtime: i64,
    ctime: i64,
}

impl BackupEngine {
    pub async fn from_config(config: AppConfig) -> Result<Self> {
        let db = IndexDb::connect(&config.index_db).await?;
        let remote = RemoteClient::new(config.ssh_target.clone(), config.remote_root.clone());
        Ok(Self { config, db, remote })
    }

    pub fn db(&self) -> &IndexDb {
        &self.db
    }

    pub async fn run_backup(&self, with_gc: bool) -> Result<BackupResult> {
        self.run_backup_with_progress(with_gc, |_| {}).await
    }

    pub async fn run_backup_with_progress<F>(
        &self,
        with_gc: bool,
        mut on_progress: F,
    ) -> Result<BackupResult>
    where
        F: FnMut(BackupProgress),
    {
        self.remote.ensure_layout().await?;

        let scanned = scan_files(&self.config)?;
        let scanned_files = scanned.len();
        let total_scanned_files = scanned_files;

        let mut hashed_files = Vec::with_capacity(scanned.len());
        let mut unique: HashMap<String, (PathBuf, i64)> = HashMap::new();

        for (index, file) in scanned.into_iter().enumerate() {
            let hash = sha256_file(&file.path).await?;
            unique
                .entry(hash.clone())
                .or_insert_with(|| (file.path.clone(), file.size));
            hashed_files.push(HashedFile {
                path: file.path,
                hash,
                mtime: file.mtime,
                ctime: file.ctime,
            });
            on_progress(BackupProgress::Hashing {
                done_files: index + 1,
                total_files: total_scanned_files,
            });
        }

        let mut to_upload = Vec::new();
        for (hash, (source_path, size)) in unique {
            if self.db.has_object(&hash).await? {
                continue;
            }
            to_upload.push(UploadObject {
                hash,
                local_path: source_path,
                size,
            });
        }

        let uploaded_objects = to_upload.len();
        let uploaded_bytes: i64 = to_upload.iter().map(|o| o.size).sum();

        if uploaded_objects > 0 {
            on_progress(BackupProgress::Uploading(UploadBatchProgress {
                phase: UploadPhase::Staging,
                done_objects: 0,
                total_objects: uploaded_objects,
                done_bytes: 0,
                total_bytes: uploaded_bytes,
            }));
            self.remote
                .upload_objects_batch(&to_upload, |p| on_progress(BackupProgress::Uploading(p)))
                .await?;
        } else {
            on_progress(BackupProgress::Uploading(UploadBatchProgress {
                phase: UploadPhase::Completed,
                done_objects: 0,
                total_objects: 0,
                done_bytes: 0,
                total_bytes: 0,
            }));
        }

        for object in to_upload {
            self.db
                .insert_object_if_absent(&object.hash, object.size, Utc::now().timestamp())
                .await?;
        }

        let snapshot_files: Vec<NewSnapshotFile> = hashed_files
            .iter()
            .map(|file| NewSnapshotFile {
                file_path: file.path.to_string_lossy().to_string(),
                file_hash: file.hash.clone(),
                mtime: file.mtime,
                ctime: file.ctime,
            })
            .collect();

        let previous_map = self.load_previous_snapshot_map().await?;
        let current_map = snapshot_path_hash_map(&snapshot_files);
        let diff_stats = if previous_map.is_empty() {
            SnapshotDiffStats {
                added_count: current_map.len() as i64,
                deleted_count: 0,
                modified_count: 0,
            }
        } else {
            let (added, deleted, modified) = diff_counts(&current_map, &previous_map);
            SnapshotDiffStats {
                added_count: added as i64,
                deleted_count: deleted as i64,
                modified_count: modified as i64,
            }
        };

        let snapshot_id = self
            .db
            .create_snapshot_with_files(Utc::now().timestamp(), &snapshot_files, Some(diff_stats))
            .await?;

        let gc_outcome = if with_gc {
            Some(
                run_gc(
                    &self.db,
                    &self.remote,
                    &RetentionPolicy {
                        keep_recent_versions: self.config.keep_recent_versions,
                        stale_days: self.config.stale_days,
                        deleted_retention_days: self.config.deleted_retention_days,
                    },
                )
                .await?,
            )
        } else {
            None
        };

        self.remote.upload_index_db(self.db.db_path()).await?;

        let tracked_files = hashed_files.len();
        let deduped_files = tracked_files.saturating_sub(uploaded_objects);

        Ok(BackupResult {
            snapshot_id,
            scanned_files,
            tracked_files,
            uploaded_objects,
            uploaded_bytes,
            deduped_files,
            gc_outcome,
        })
    }

    pub async fn run_gc_only(&self) -> Result<GcOutcome> {
        self.remote.ensure_layout().await?;
        let outcome = run_gc(
            &self.db,
            &self.remote,
            &RetentionPolicy {
                keep_recent_versions: self.config.keep_recent_versions,
                stale_days: self.config.stale_days,
                deleted_retention_days: self.config.deleted_retention_days,
            },
        )
        .await?;
        self.remote.upload_index_db(self.db.db_path()).await?;
        Ok(outcome)
    }

    pub async fn list_snapshots(&self, limit: u64) -> Result<Vec<SnapshotSummary>> {
        self.db.list_snapshots(limit).await
    }

    pub async fn list_snapshot_files(&self, snapshot_id: i64) -> Result<Vec<SnapshotFileView>> {
        self.db.list_snapshot_files(snapshot_id).await
    }

    pub async fn list_file_versions(
        &self,
        file_path: PathBuf,
        limit: u64,
    ) -> Result<Vec<FileVersionView>> {
        let file_path = file_path.to_string_lossy().to_string();
        self.db.list_distinct_file_versions(&file_path, limit).await
    }

    pub async fn restore_file(&self, req: RestoreRequest) -> Result<RestoreResult> {
        let file_path = req.file_path.to_string_lossy().to_string();
        let record = if let Some(snapshot_id) = req.snapshot_id {
            self.db.get_snapshot_file(snapshot_id, &file_path).await?
        } else {
            self.db.get_latest_snapshot_file(&file_path).await?
        };

        let Some(record) = record else {
            if let Some(snapshot_id) = req.snapshot_id {
                bail!(
                    "no restorable version found: snapshot_id={} file_path={}",
                    snapshot_id,
                    file_path
                );
            }
            bail!("no restorable version found: file_path={}", file_path);
        };

        let restored_to = req
            .output_path
            .unwrap_or_else(|| PathBuf::from(record.file_path.clone()));

        if !self.db.has_object(&record.file_hash).await? {
            bail!(
                "restore target object has been removed by GC: snapshot_id={} file_path={} hash={}",
                record.snapshot_id,
                record.file_path,
                record.file_hash
            );
        }

        self.remote
            .download_object(&record.file_hash, &restored_to, req.overwrite)
            .await?;

        Ok(RestoreResult {
            snapshot_id: record.snapshot_id,
            file_path: record.file_path,
            file_hash: record.file_hash,
            restored_to,
        })
    }

    async fn load_previous_snapshot_map(&self) -> Result<HashMap<String, String>> {
        let Some(previous) = self.db.list_snapshots(1).await?.into_iter().next() else {
            return Ok(HashMap::new());
        };
        let files = self.db.list_snapshot_files(previous.id).await?;
        Ok(files
            .into_iter()
            .map(|f| (f.file_path, f.file_hash))
            .collect())
    }
}

fn snapshot_path_hash_map(files: &[NewSnapshotFile]) -> HashMap<String, String> {
    files
        .iter()
        .map(|f| (f.file_path.clone(), f.file_hash.clone()))
        .collect()
}

fn diff_counts(
    current: &HashMap<String, String>,
    previous: &HashMap<String, String>,
) -> (usize, usize, usize) {
    let mut added = 0usize;
    let mut modified = 0usize;
    for (path, hash) in current {
        match previous.get(path) {
            None => added += 1,
            Some(prev_hash) if prev_hash != hash => modified += 1,
            Some(_) => {}
        }
    }

    let mut deleted = 0usize;
    for path in previous.keys() {
        if !current.contains_key(path) {
            deleted += 1;
        }
    }

    (added, deleted, modified)
}
