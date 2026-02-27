use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sea_orm::sea_query::Index;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, Database, DatabaseConnection, DbBackend,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use sea_orm_migration::prelude::SchemaManager;

use crate::entities::{object, snapshot, snapshot_file};

#[derive(Clone)]
pub struct IndexDb {
    conn: DatabaseConnection,
    db_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct NewSnapshotFile {
    pub file_path: String,
    pub file_hash: String,
    pub mtime: i64,
    pub ctime: i64,
}

#[derive(Clone, Debug)]
pub struct SnapshotSummary {
    pub id: i64,
    pub created_at: i64,
    pub file_count: i64,
    pub added_count: Option<i64>,
    pub deleted_count: Option<i64>,
    pub modified_count: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct SnapshotDiffStats {
    pub added_count: i64,
    pub deleted_count: i64,
    pub modified_count: i64,
}

#[derive(Clone, Debug)]
pub struct SnapshotFileView {
    pub file_path: String,
    pub file_hash: String,
    pub mtime: i64,
    pub ctime: i64,
}

#[derive(Clone, Debug)]
pub struct FileVersionView {
    pub snapshot_id: i64,
    pub snapshot_created_at: i64,
    pub file_hash: String,
    pub mtime: i64,
    pub ctime: i64,
}

#[derive(Clone, Debug)]
pub struct SnapshotFileRecord {
    pub snapshot_id: i64,
    pub snapshot_created_at: i64,
    pub file_path: String,
    pub file_hash: String,
    pub mtime: i64,
    pub ctime: i64,
}

#[derive(Clone, Debug)]
pub struct PathHistoryEntry {
    pub id: i64,
    pub file_path: String,
    pub mtime: i64,
    pub snapshot_created_at: i64,
}

impl IndexDb {
    pub async fn connect(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory: {}", parent.display())
            })?;
        }

        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let conn = Database::connect(&url)
            .await
            .with_context(|| format!("failed to connect SQLite: {}", db_path.display()))?;

        let db = Self { conn, db_path };
        db.init_schema().await?;
        Ok(db)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub async fn init_schema(&self) -> Result<()> {
        let schema = sea_orm::Schema::new(DbBackend::Sqlite);
        let manager = SchemaManager::new(&self.conn);

        manager
            .create_table(
                schema
                    .create_table_from_entity(object::Entity)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create objects table")?;

        manager
            .create_table(
                schema
                    .create_table_from_entity(snapshot::Entity)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create snapshots table")?;

        manager
            .create_table(
                schema
                    .create_table_from_entity(snapshot_file::Entity)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create snapshot_files table")?;

        self.assert_schema_supported().await?;
        self.ensure_snapshot_file_indexes(&manager).await?;

        Ok(())
    }

    pub async fn has_object(&self, hash: &str) -> Result<bool> {
        Ok(object::Entity::find_by_id(hash.to_string())
            .one(&self.conn)
            .await?
            .is_some())
    }

    pub async fn insert_object_if_absent(
        &self,
        hash: &str,
        size: i64,
        uploaded_at: i64,
    ) -> Result<bool> {
        if self.has_object(hash).await? {
            return Ok(false);
        }

        let model = object::ActiveModel {
            hash: Set(hash.to_string()),
            size: Set(size),
            uploaded_at: Set(uploaded_at),
        };

        match model.insert(&self.conn).await {
            Ok(_) => Ok(true),
            Err(e) => {
                if e.to_string().contains("UNIQUE constraint failed") {
                    Ok(false)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    pub async fn create_snapshot_with_files(
        &self,
        created_at: i64,
        files: &[NewSnapshotFile],
        diff_stats: Option<SnapshotDiffStats>,
    ) -> Result<i64> {
        let txn = self.conn.begin().await?;

        let snapshot = snapshot::ActiveModel {
            created_at: Set(created_at),
            file_count: Set(Some(files.len() as i64)),
            added_count: Set(diff_stats.as_ref().map(|d| d.added_count)),
            deleted_count: Set(diff_stats.as_ref().map(|d| d.deleted_count)),
            modified_count: Set(diff_stats.as_ref().map(|d| d.modified_count)),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .context("failed to insert snapshots row")?;

        for file in files {
            snapshot_file::ActiveModel {
                snapshot_id: Set(snapshot.id),
                file_path: Set(file.file_path.clone()),
                file_hash: Set(file.file_hash.clone()),
                mtime: Set(file.mtime),
                ctime: Set(file.ctime),
                retained: Set(1),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .with_context(|| format!("failed to insert snapshot_files row: {}", file.file_path))?;
        }

        txn.commit().await?;
        Ok(snapshot.id)
    }

    pub async fn list_snapshots(&self, limit: u64) -> Result<Vec<SnapshotSummary>> {
        let snaps = snapshot::Entity::find()
            .order_by_desc(snapshot::Column::CreatedAt)
            .limit(limit)
            .all(&self.conn)
            .await?;

        let mut out = Vec::with_capacity(snaps.len());
        for snap in snaps {
            out.push(SnapshotSummary {
                id: snap.id,
                created_at: snap.created_at,
                file_count: snap.file_count.unwrap_or(0),
                added_count: snap.added_count,
                deleted_count: snap.deleted_count,
                modified_count: snap.modified_count,
            });
        }

        Ok(out)
    }

    pub async fn list_snapshot_files(&self, snapshot_id: i64) -> Result<Vec<SnapshotFileView>> {
        let Some(snapshot_row) = snapshot::Entity::find_by_id(snapshot_id)
            .one(&self.conn)
            .await?
        else {
            bail!("snapshot does not exist: {}", snapshot_id);
        };

        let rows = snapshot_file::Entity::find()
            .filter(snapshot_file::Column::SnapshotId.eq(snapshot_id))
            .order_by_asc(snapshot_file::Column::FilePath)
            .all(&self.conn)
            .await?;

        if let Some(expected) = snapshot_row.file_count {
            let actual = rows.len() as i64;
            if actual != expected {
                bail!(
                    "snapshot {} file mapping is incomplete (expected={}, actual={}); this snapshot may have been compacted by an old GC implementation and cannot produce an accurate diff; create a new snapshot first",
                    snapshot_id,
                    expected,
                    actual
                );
            }
        }

        Ok(rows
            .into_iter()
            .map(|m| SnapshotFileView {
                file_path: m.file_path,
                file_hash: m.file_hash,
                mtime: m.mtime,
                ctime: m.ctime,
            })
            .collect())
    }

    pub async fn list_distinct_file_versions(
        &self,
        file_path: &str,
        limit: u64,
    ) -> Result<Vec<FileVersionView>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let stmt = Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "
            SELECT
                sf.snapshot_id AS snapshot_id,
                s.created_at AS snapshot_created_at,
                sf.file_hash AS file_hash,
                sf.mtime AS mtime,
                sf.ctime AS ctime
            FROM snapshot_files AS sf
            INNER JOIN snapshots AS s ON sf.snapshot_id = s.id
            WHERE sf.file_path = ?
            ORDER BY s.created_at DESC, sf.id DESC
            ",
            [file_path.to_string().into()],
        );
        let rows = self.conn.query_all(stmt).await?;

        let mut out = Vec::new();
        let mut seen_hashes = HashSet::new();
        for row in rows {
            let item = file_version_view_from_row(row)?;
            if seen_hashes.insert(item.file_hash.clone()) {
                out.push(item);
                if out.len() as u64 >= limit {
                    break;
                }
            }
        }

        Ok(out)
    }

    pub async fn get_snapshot_file(
        &self,
        snapshot_id: i64,
        file_path: &str,
    ) -> Result<Option<SnapshotFileRecord>> {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "
            SELECT
                sf.snapshot_id AS snapshot_id,
                s.created_at AS snapshot_created_at,
                sf.file_path AS file_path,
                sf.file_hash AS file_hash,
                sf.mtime AS mtime,
                sf.ctime AS ctime
            FROM snapshot_files AS sf
            INNER JOIN snapshots AS s ON sf.snapshot_id = s.id
            WHERE sf.snapshot_id = ? AND sf.file_path = ?
            LIMIT 1
            ",
            [snapshot_id.into(), file_path.to_string().into()],
        );
        let row = self.conn.query_one(stmt).await?;
        row.map(snapshot_file_record_from_row).transpose()
    }

    pub async fn get_latest_snapshot_file(
        &self,
        file_path: &str,
    ) -> Result<Option<SnapshotFileRecord>> {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "
            SELECT
                sf.snapshot_id AS snapshot_id,
                s.created_at AS snapshot_created_at,
                sf.file_path AS file_path,
                sf.file_hash AS file_hash,
                sf.mtime AS mtime,
                sf.ctime AS ctime
            FROM snapshot_files AS sf
            INNER JOIN snapshots AS s ON sf.snapshot_id = s.id
            WHERE sf.file_path = ?
            ORDER BY s.created_at DESC, sf.id DESC
            LIMIT 1
            ",
            [file_path.to_string().into()],
        );
        let row = self.conn.query_one(stmt).await?;
        row.map(snapshot_file_record_from_row).transpose()
    }

    pub async fn load_path_histories(&self) -> Result<Vec<PathHistoryEntry>> {
        let rows = snapshot_file::Entity::find()
            .filter(snapshot_file::Column::Retained.eq(1))
            .find_also_related(snapshot::Entity)
            .all(&self.conn)
            .await?;

        let mut out = Vec::with_capacity(rows.len());
        for (file, snapshot) in rows {
            if let Some(snapshot) = snapshot {
                out.push(PathHistoryEntry {
                    id: file.id,
                    file_path: file.file_path,
                    mtime: file.mtime,
                    snapshot_created_at: snapshot.created_at,
                });
            }
        }

        Ok(out)
    }

    pub async fn load_latest_snapshot_paths(&self) -> Result<HashSet<String>> {
        let Some(latest) = snapshot::Entity::find()
            .order_by_desc(snapshot::Column::CreatedAt)
            .limit(1)
            .one(&self.conn)
            .await?
        else {
            return Ok(HashSet::new());
        };

        let rows = snapshot_file::Entity::find()
            .filter(snapshot_file::Column::SnapshotId.eq(latest.id))
            .all(&self.conn)
            .await?;

        Ok(rows.into_iter().map(|row| row.file_path).collect())
    }

    pub async fn delete_snapshot_file_ids(&self, ids: &[i64]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }

        let result = snapshot_file::Entity::update_many()
            .col_expr(snapshot_file::Column::Retained, 0.into())
            .filter(snapshot_file::Column::Id.is_in(ids.iter().copied()))
            .filter(snapshot_file::Column::Retained.eq(1))
            .exec(&self.conn)
            .await?;
        Ok(result.rows_affected)
    }

    pub async fn find_orphan_object_hashes(&self) -> Result<Vec<String>> {
        let stmt = Statement::from_string(
            DbBackend::Sqlite,
            "
            SELECT o.hash
            FROM objects AS o
            LEFT JOIN snapshot_files AS sf
                ON o.hash = sf.file_hash AND sf.retained = 1
            WHERE sf.id IS NULL
            "
            .to_string(),
        );
        let rows = self.conn.query_all(stmt).await?;
        let mut hashes = Vec::with_capacity(rows.len());
        for row in rows {
            let hash: String = row.try_get("", "hash")?;
            hashes.push(hash);
        }
        Ok(hashes)
    }

    pub async fn delete_objects_by_hashes(&self, hashes: &[String]) -> Result<u64> {
        if hashes.is_empty() {
            return Ok(0);
        }

        let result = object::Entity::delete_many()
            .filter(object::Column::Hash.is_in(hashes.iter().cloned()))
            .exec(&self.conn)
            .await?;
        Ok(result.rows_affected)
    }

    async fn assert_schema_supported(&self) -> Result<()> {
        for column in [
            "file_count",
            "added_count",
            "deleted_count",
            "modified_count",
        ] {
            if !self.table_has_column("snapshots", column).await? {
                bail!(
                    "unsupported database schema (snapshots missing column {}); delete old index_db and reinitialize",
                    column
                );
            }
        }

        if !self.table_has_column("snapshot_files", "retained").await? {
            bail!(
                "unsupported database schema (snapshot_files missing retained column); delete old index_db and reinitialize"
            );
        }
        if self
            .table_has_foreign_key_to("snapshot_files", "objects")
            .await?
        {
            bail!(
                "unsupported database schema (snapshot_files still has a foreign key to objects); delete old index_db and reinitialize"
            );
        }

        Ok(())
    }

    async fn ensure_snapshot_file_indexes(&self, manager: &SchemaManager<'_>) -> Result<()> {
        manager
            .create_index(
                Index::create()
                    .name("idx_snapshot_files_path_snapshot")
                    .table(snapshot_file::Entity)
                    .col(snapshot_file::Column::FilePath)
                    .col(snapshot_file::Column::SnapshotId)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create snapshot_files (file_path, snapshot_id) index")?;

        manager
            .create_index(
                Index::create()
                    .name("idx_snapshot_files_snapshot_path")
                    .table(snapshot_file::Entity)
                    .col(snapshot_file::Column::SnapshotId)
                    .col(snapshot_file::Column::FilePath)
                    .unique()
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create snapshot_files (snapshot_id, file_path) unique index")?;

        manager
            .create_index(
                Index::create()
                    .name("idx_snapshot_files_hash_retained")
                    .table(snapshot_file::Entity)
                    .col(snapshot_file::Column::FileHash)
                    .col(snapshot_file::Column::Retained)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .context("failed to create snapshot_files (file_hash, retained) index")?;

        Ok(())
    }

    async fn table_has_column(&self, table: &str, name: &str) -> Result<bool> {
        let rows = self
            .conn
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                format!("PRAGMA table_info({table})"),
            ))
            .await?;

        for row in rows {
            let column_name: String = row.try_get("", "name")?;
            if column_name == name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn table_has_foreign_key_to(&self, table: &str, referenced_table: &str) -> Result<bool> {
        let rows = self
            .conn
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                format!("PRAGMA foreign_key_list({table})"),
            ))
            .await?;

        for row in rows {
            let found: String = row.try_get("", "table")?;
            if found == referenced_table {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn snapshot_file_record_from_row(row: sea_orm::QueryResult) -> Result<SnapshotFileRecord> {
    Ok(SnapshotFileRecord {
        snapshot_id: row.try_get("", "snapshot_id")?,
        snapshot_created_at: row.try_get("", "snapshot_created_at")?,
        file_path: row.try_get("", "file_path")?,
        file_hash: row.try_get("", "file_hash")?,
        mtime: row.try_get("", "mtime")?,
        ctime: row.try_get("", "ctime")?,
    })
}

fn file_version_view_from_row(row: sea_orm::QueryResult) -> Result<FileVersionView> {
    Ok(FileVersionView {
        snapshot_id: row.try_get("", "snapshot_id")?,
        snapshot_created_at: row.try_get("", "snapshot_created_at")?,
        file_hash: row.try_get("", "file_hash")?,
        mtime: row.try_get("", "mtime")?,
        ctime: row.try_get("", "ctime")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    async fn setup_db(name: &str) -> (IndexDb, PathBuf) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brm-db-{name}-{}-{ts}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let db = IndexDb::connect(dir.join("index.db"))
            .await
            .expect("connect db");
        (db, dir)
    }

    #[tokio::test]
    async fn object_insert_is_idempotent() {
        let (db, dir) = setup_db("objects").await;

        assert!(!db.has_object("h1").await.expect("has_object"));
        assert!(
            db.insert_object_if_absent("h1", 12, 1)
                .await
                .expect("insert first")
        );
        assert!(db.has_object("h1").await.expect("has_object"));
        assert!(
            !db.insert_object_if_absent("h1", 12, 2)
                .await
                .expect("insert second")
        );

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn snapshot_queries_return_expected_versions() {
        let (db, dir) = setup_db("snapshots").await;

        db.insert_object_if_absent("hash-a", 10, 1)
            .await
            .expect("insert hash-a");
        db.insert_object_if_absent("hash-b", 11, 2)
            .await
            .expect("insert hash-b");

        let snap1 = db
            .create_snapshot_with_files(
                100,
                &[NewSnapshotFile {
                    file_path: "/p/doc.txt".to_string(),
                    file_hash: "hash-a".to_string(),
                    mtime: 10,
                    ctime: 1,
                }],
                Some(SnapshotDiffStats {
                    added_count: 1,
                    deleted_count: 0,
                    modified_count: 0,
                }),
            )
            .await
            .expect("create snapshot 1");
        let snap2 = db
            .create_snapshot_with_files(
                200,
                &[NewSnapshotFile {
                    file_path: "/p/doc.txt".to_string(),
                    file_hash: "hash-b".to_string(),
                    mtime: 20,
                    ctime: 1,
                }],
                Some(SnapshotDiffStats {
                    added_count: 0,
                    deleted_count: 0,
                    modified_count: 1,
                }),
            )
            .await
            .expect("create snapshot 2");

        let snapshots = db.list_snapshots(10).await.expect("list snapshots");
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].id, snap2);
        assert_eq!(snapshots[0].created_at, 200);
        assert_eq!(snapshots[0].file_count, 1);
        assert_eq!(snapshots[0].added_count, Some(0));
        assert_eq!(snapshots[0].deleted_count, Some(0));
        assert_eq!(snapshots[0].modified_count, Some(1));
        assert_eq!(snapshots[1].id, snap1);
        assert_eq!(snapshots[1].created_at, 100);
        assert_eq!(snapshots[1].added_count, Some(1));

        let snap1_files = db
            .list_snapshot_files(snap1)
            .await
            .expect("list snapshot files");
        assert_eq!(snap1_files.len(), 1);
        assert_eq!(snap1_files[0].file_hash, "hash-a");

        let exact = db
            .get_snapshot_file(snap1, "/p/doc.txt")
            .await
            .expect("get snapshot file")
            .expect("record");
        assert_eq!(exact.file_hash, "hash-a");
        assert_eq!(exact.snapshot_created_at, 100);

        let latest = db
            .get_latest_snapshot_file("/p/doc.txt")
            .await
            .expect("get latest")
            .expect("record");
        assert_eq!(latest.snapshot_id, snap2);
        assert_eq!(latest.file_hash, "hash-b");

        assert!(
            db.get_latest_snapshot_file("/missing.txt")
                .await
                .expect("latest missing")
                .is_none()
        );

        let histories = db.load_path_histories().await.expect("histories");
        assert_eq!(histories.len(), 2);

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn orphan_hash_query_tracks_mapping_deletions() {
        let (db, dir) = setup_db("orphans").await;

        db.insert_object_if_absent("hash-used", 10, 1)
            .await
            .expect("insert hash-used");
        db.insert_object_if_absent("hash-orphan", 11, 1)
            .await
            .expect("insert hash-orphan");

        let snap = db
            .create_snapshot_with_files(
                100,
                &[NewSnapshotFile {
                    file_path: "/p/file.txt".to_string(),
                    file_hash: "hash-used".to_string(),
                    mtime: 10,
                    ctime: 1,
                }],
                None,
            )
            .await
            .expect("create snapshot");

        let mut orphans = db.find_orphan_object_hashes().await.expect("find orphans");
        orphans.sort();
        assert_eq!(orphans, vec!["hash-orphan".to_string()]);

        let mappings = db.load_path_histories().await.expect("histories");
        assert_eq!(mappings.len(), 1);
        let removed = db
            .delete_snapshot_file_ids(&[mappings[0].id])
            .await
            .expect("delete mapping");
        assert_eq!(removed, 1);
        assert_eq!(
            db.delete_snapshot_file_ids(&[]).await.expect("delete none"),
            0
        );
        let snapshot_files = db
            .list_snapshot_files(snap)
            .await
            .expect("list snapshot files");
        assert_eq!(snapshot_files.len(), 1);
        assert_eq!(snapshot_files[0].file_hash, "hash-used");

        let mut orphans = db.find_orphan_object_hashes().await.expect("find orphans");
        orphans.sort();
        assert_eq!(
            orphans,
            vec!["hash-orphan".to_string(), "hash-used".to_string()]
        );

        let removed_objects = db
            .delete_objects_by_hashes(&orphans)
            .await
            .expect("delete objects");
        assert_eq!(removed_objects, 2);
        assert_eq!(
            db.delete_objects_by_hashes(&[]).await.expect("delete none"),
            0
        );
        assert!(!db.has_object("hash-used").await.expect("has hash-used"));
        assert!(!db.has_object("hash-orphan").await.expect("has hash-orphan"));

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn list_distinct_file_versions_dedups_same_hash_versions() {
        let (db, dir) = setup_db("file-versions").await;

        db.insert_object_if_absent("hash-a", 10, 1)
            .await
            .expect("insert hash-a");
        db.insert_object_if_absent("hash-b", 11, 1)
            .await
            .expect("insert hash-b");

        db.create_snapshot_with_files(
            100,
            &[NewSnapshotFile {
                file_path: "/p/doc.txt".to_string(),
                file_hash: "hash-a".to_string(),
                mtime: 10,
                ctime: 1,
            }],
            Some(SnapshotDiffStats {
                added_count: 1,
                deleted_count: 0,
                modified_count: 0,
            }),
        )
        .await
        .expect("create snapshot 1");
        db.create_snapshot_with_files(
            200,
            &[NewSnapshotFile {
                file_path: "/p/doc.txt".to_string(),
                file_hash: "hash-a".to_string(),
                mtime: 20,
                ctime: 1,
            }],
            Some(SnapshotDiffStats {
                added_count: 0,
                deleted_count: 0,
                modified_count: 0,
            }),
        )
        .await
        .expect("create snapshot 2");
        db.create_snapshot_with_files(
            300,
            &[NewSnapshotFile {
                file_path: "/p/doc.txt".to_string(),
                file_hash: "hash-b".to_string(),
                mtime: 30,
                ctime: 1,
            }],
            Some(SnapshotDiffStats {
                added_count: 0,
                deleted_count: 0,
                modified_count: 1,
            }),
        )
        .await
        .expect("create snapshot 3");

        let versions = db
            .list_distinct_file_versions("/p/doc.txt", 10)
            .await
            .expect("list versions");
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].file_hash, "hash-b");
        assert_eq!(versions[0].snapshot_created_at, 300);
        assert_eq!(versions[1].file_hash, "hash-a");
        assert_eq!(versions[1].snapshot_created_at, 200);

        let limited = db
            .list_distinct_file_versions("/p/doc.txt", 1)
            .await
            .expect("list versions limited");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].file_hash, "hash-b");

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn snapshot_file_count_is_frozen_after_gc_mapping_compaction() {
        let (db, dir) = setup_db("frozen-file-count").await;

        db.insert_object_if_absent("hash-a", 10, 1)
            .await
            .expect("insert hash-a");
        db.insert_object_if_absent("hash-b", 11, 1)
            .await
            .expect("insert hash-b");
        db.insert_object_if_absent("hash-c", 12, 1)
            .await
            .expect("insert hash-c");

        let snap1 = db
            .create_snapshot_with_files(
                100,
                &[
                    NewSnapshotFile {
                        file_path: "/p/a.txt".to_string(),
                        file_hash: "hash-a".to_string(),
                        mtime: 10,
                        ctime: 1,
                    },
                    NewSnapshotFile {
                        file_path: "/p/b.txt".to_string(),
                        file_hash: "hash-b".to_string(),
                        mtime: 10,
                        ctime: 1,
                    },
                ],
                Some(SnapshotDiffStats {
                    added_count: 2,
                    deleted_count: 0,
                    modified_count: 0,
                }),
            )
            .await
            .expect("create snapshot 1");

        let _snap2 = db
            .create_snapshot_with_files(
                200,
                &[NewSnapshotFile {
                    file_path: "/p/a.txt".to_string(),
                    file_hash: "hash-c".to_string(),
                    mtime: 20,
                    ctime: 1,
                }],
                Some(SnapshotDiffStats {
                    added_count: 0,
                    deleted_count: 1,
                    modified_count: 1,
                }),
            )
            .await
            .expect("create snapshot 2");

        let before = db.list_snapshots(10).await.expect("list snapshots before");
        let snap1_before = before.iter().find(|s| s.id == snap1).expect("snap1 exists");
        assert_eq!(snap1_before.file_count, 2);

        let to_remove: Vec<i64> = db
            .load_path_histories()
            .await
            .expect("histories")
            .into_iter()
            .filter(|h| h.snapshot_created_at == 100)
            .map(|h| h.id)
            .collect();
        assert_eq!(to_remove.len(), 2);
        db.delete_snapshot_file_ids(&to_remove)
            .await
            .expect("delete stale mappings");
        let snap1_files = db
            .list_snapshot_files(snap1)
            .await
            .expect("list snapshot files after compaction");
        assert_eq!(snap1_files.len(), 2);

        let after = db.list_snapshots(10).await.expect("list snapshots after");
        let snap1_after = after.iter().find(|s| s.id == snap1).expect("snap1 exists");
        assert_eq!(snap1_after.file_count, 2);

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn fresh_schema_has_expected_layout() {
        let (db, dir) = setup_db("schema-layout").await;
        assert!(
            db.table_has_column("snapshot_files", "retained")
                .await
                .expect("has retained column")
        );
        assert!(
            !db.table_has_foreign_key_to("snapshot_files", "objects")
                .await
                .expect("has object fk")
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn legacy_schema_is_rejected_without_compat_migration() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("brm-db-legacy-reject-{}-{ts}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("index.db");
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let conn = Database::connect(&url).await.expect("connect legacy db");

        conn.execute(Statement::from_string(
            DbBackend::Sqlite,
            "
            CREATE TABLE objects (
                hash TEXT PRIMARY KEY NOT NULL,
                size INTEGER NOT NULL,
                uploaded_at INTEGER NOT NULL
            )
            "
            .to_string(),
        ))
        .await
        .expect("create objects");
        conn.execute(Statement::from_string(
            DbBackend::Sqlite,
            "
            CREATE TABLE snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
                created_at INTEGER NOT NULL,
                file_count INTEGER,
                added_count INTEGER,
                deleted_count INTEGER,
                modified_count INTEGER
            )
            "
            .to_string(),
        ))
        .await
        .expect("create snapshots");
        conn.execute(Statement::from_string(
            DbBackend::Sqlite,
            "
            CREATE TABLE snapshot_files (
                id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
                snapshot_id INTEGER NOT NULL,
                file_path TEXT NOT NULL,
                file_hash TEXT NOT NULL,
                mtime INTEGER NOT NULL,
                ctime INTEGER NOT NULL,
                FOREIGN KEY(snapshot_id) REFERENCES snapshots(id) ON DELETE CASCADE ON UPDATE CASCADE,
                FOREIGN KEY(file_hash) REFERENCES objects(hash) ON DELETE CASCADE ON UPDATE CASCADE
            )
            "
            .to_string(),
        ))
        .await
        .expect("create legacy snapshot_files");
        drop(conn);

        let err = match IndexDb::connect(&db_path).await {
            Ok(_) => panic!("legacy schema should be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("unsupported database schema"));

        fs::remove_dir_all(dir).expect("cleanup");
    }
}
