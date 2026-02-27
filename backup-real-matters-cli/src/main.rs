use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use backup_real_matters_core::hash::sha256_file;
use backup_real_matters_core::scanner::scan_files;
use backup_real_matters_core::{
    AppConfig, BackupEngine, BackupProgress, RestoreRequest, UploadBatchProgress, UploadPhase,
};
use chrono::{Local, Utc};
use clap::{Parser, Subcommand};
use notify_rust::Notification;

#[derive(Debug, Parser)]
#[command(name = "backup-real-matters-cli")]
#[command(about = "Backup the most valuable files with CAS deduplication")]
struct Cli {
    /// Config directory (default: ~/.config/backup-real-matters)
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize sample config files and database
    Init {
        /// Overwrite existing config files
        #[arg(long)]
        force: bool,
    },
    /// Run one scan + backup cycle
    Run {
        /// Skip the GC phase
        #[arg(long)]
        no_gc: bool,
        /// Preview snapshot file changes only (no upload/snapshot/GC)
        #[arg(long = "dry")]
        dry: bool,
        /// Send a desktop notification
        #[arg(long)]
        notify: bool,
    },
    /// Run GC only
    Gc,
    /// List snapshots
    Snapshots {
        #[arg(long, default_value_t = 20)]
        limit: u64,
    },
    /// List files in a snapshot
    Files { snapshot_id: i64 },
    /// List distinct content versions for one file (newest snapshot first)
    Versions {
        /// Logical path (must exactly match file_path in snapshot records)
        file_path: PathBuf,
        /// Maximum number of distinct versions to show
        #[arg(long, default_value_t = 50)]
        limit: u64,
    },
    /// Diff file changes between two snapshots (A -> B)
    Diff {
        /// Base snapshot ID (from)
        snapshot_a: i64,
        /// Target snapshot ID (to)
        snapshot_b: i64,
    },
    /// Restore a file (defaults to latest snapshot version for the same path)
    Restore {
        /// Logical path (must exactly match file_path in snapshot records)
        file_path: PathBuf,
        /// Snapshot ID to restore from (defaults to latest version)
        #[arg(long)]
        snapshot_id: Option<i64>,
        /// Restore to a custom output path (defaults to original path)
        #[arg(long)]
        output: Option<PathBuf>,
        /// Overwrite existing file
        #[arg(long)]
        overwrite: bool,
    },
    /// Install systemd user service/timer templates
    InstallSystemd {
        /// Daily run time in local time (HH:MM, 24-hour)
        #[arg(long, default_value = "03:00")]
        daily_at: String,
        #[arg(long)]
        notify: bool,
    },
    /// Uninstall systemd user service/timer templates
    UninstallSystemd,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init { force } => {
            let dir = AppConfig::init_scaffold(cli.config_dir, force)?;
            let cfg = AppConfig::load(Some(dir.clone()))?;
            let engine = BackupEngine::from_config(cfg).await?;
            println!("config_ready: {}", dir.display());
            println!("index_db: {}", engine.db().db_path().display());
        }
        Commands::Run { no_gc, dry, notify } => {
            let config = AppConfig::load(cli.config_dir)?;
            if dry {
                let engine = BackupEngine::from_config(config.clone()).await?;
                let dry_diff = compute_dry_run_diff(&engine, &config).await?;
                print!("{}", format_dry_run_report(&dry_diff));
                return Ok(());
            }

            let engine = BackupEngine::from_config(config).await?;
            let base_snapshot_id = engine
                .list_snapshots(1)
                .await?
                .into_iter()
                .next()
                .map(|s| s.id);
            let mut hash_reported = 0usize;
            let mut upload_reported = 0usize;
            let result = engine
                .run_backup_with_progress(!no_gc, |progress| match progress {
                    BackupProgress::Hashing {
                        done_files,
                        total_files,
                    } => {
                        if done_files == total_files
                            || done_files.saturating_sub(hash_reported) >= 200
                        {
                            eprintln!("hashing: {done_files}/{total_files}");
                            hash_reported = done_files;
                        }
                    }
                    BackupProgress::Uploading(upload) => {
                        report_upload_progress(upload, &mut upload_reported);
                    }
                })
                .await?;

            println!("snapshot_id: {}", result.snapshot_id);
            println!("scanned_files: {}", result.scanned_files);
            println!("tracked_files: {}", result.tracked_files);
            println!("uploaded_objects: {}", result.uploaded_objects);
            println!(
                "uploaded_size: {}",
                format_size_with_bytes(result.uploaded_bytes)
            );
            println!("deduped_files: {}", result.deduped_files);
            if let Some(gc) = &result.gc_outcome {
                println!("gc_removed_mappings: {}", gc.removed_mappings);
                println!("gc_removed_objects: {}", gc.removed_objects);
            }
            let committed_diff =
                compute_committed_snapshot_diff(&engine, base_snapshot_id, result.snapshot_id)
                    .await?;
            print!("{}", format_run_report(base_snapshot_id, &committed_diff));

            if notify {
                notify_desktop(
                    "Backup Real Matters",
                    &format!(
                        "Backup completed: snapshot #{}, uploaded {} objects",
                        result.snapshot_id, result.uploaded_objects
                    ),
                );
            }
        }
        Commands::Gc => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let result = engine.run_gc_only().await?;
            println!("gc_removed_mappings: {}", result.removed_mappings);
            println!("gc_removed_objects: {}", result.removed_objects);
        }
        Commands::Snapshots { limit } => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let snapshots = engine.list_snapshots(limit).await?;
            for snap in snapshots {
                let ts = chrono::DateTime::<Utc>::from_timestamp(snap.created_at, 0)
                    .map(|t| {
                        t.with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_else(|| "invalid-timestamp".to_string());
                let diff_text = match (snap.added_count, snap.deleted_count, snap.modified_count) {
                    (Some(added), Some(deleted), Some(modified)) => {
                        format!("added={added} deleted={deleted} modified={modified}")
                    }
                    _ => "added=NA deleted=NA modified=NA (stats-unavailable)".to_string(),
                };
                println!(
                    "id={} created_at={} file_count={} {}",
                    snap.id, ts, snap.file_count, diff_text
                );
            }
        }
        Commands::Files { snapshot_id } => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let files = engine.list_snapshot_files(snapshot_id).await?;
            for f in files {
                println!(
                    "{}\t{}\tmtime={}\tctime={}",
                    f.file_path, f.file_hash, f.mtime, f.ctime
                );
            }
        }
        Commands::Versions { file_path, limit } => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let versions = engine.list_file_versions(file_path.clone(), limit).await?;
            if versions.is_empty() {
                println!("no_versions: {}", file_path.display());
            } else {
                for (idx, v) in versions.iter().enumerate() {
                    let ts = chrono::DateTime::<Utc>::from_timestamp(v.snapshot_created_at, 0)
                        .map(|t| {
                            t.with_timezone(&Local)
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_else(|| "invalid-timestamp".to_string());
                    println!(
                        "version={} snapshot_id={} created_at={} hash={} mtime={} ctime={}",
                        idx + 1,
                        v.snapshot_id,
                        ts,
                        v.file_hash,
                        v.mtime,
                        v.ctime
                    );
                }
            }
        }
        Commands::Diff {
            snapshot_a,
            snapshot_b,
        } => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let files_a = engine.list_snapshot_files(snapshot_a).await?;
            let files_b = engine.list_snapshot_files(snapshot_b).await?;
            let diff = compute_snapshot_diff(&files_a, &files_b);

            println!("snapshot_a: {}", snapshot_a);
            println!("snapshot_b: {}", snapshot_b);
            println!("added_count: {}", diff.added.len());
            println!("deleted_count: {}", diff.deleted.len());
            println!("modified_count: {}", diff.modified.len());

            if !diff.added.is_empty() {
                println!("[added]");
                for (path, hash) in &diff.added {
                    println!("+ {}\thash={}", path, hash);
                }
            }
            if !diff.deleted.is_empty() {
                println!("[deleted]");
                for (path, hash) in &diff.deleted {
                    println!("- {}\thash={}", path, hash);
                }
            }
            if !diff.modified.is_empty() {
                println!("[modified]");
                for (path, hash_a, hash_b) in &diff.modified {
                    println!("~ {}\tfrom={}\tto={}", path, hash_a, hash_b);
                }
            }
        }
        Commands::Restore {
            file_path,
            snapshot_id,
            output,
            overwrite,
        } => {
            let config = AppConfig::load(cli.config_dir)?;
            let engine = BackupEngine::from_config(config).await?;
            let result = engine
                .restore_file(RestoreRequest {
                    snapshot_id,
                    file_path,
                    output_path: output,
                    overwrite,
                })
                .await?;
            println!("snapshot_id: {}", result.snapshot_id);
            println!("file_path: {}", result.file_path);
            println!("file_hash: {}", result.file_hash);
            println!("restored_to: {}", result.restored_to.display());
        }
        Commands::InstallSystemd { daily_at, notify } => {
            let config_dir = cli.config_dir.unwrap_or(
                AppConfig::default_config_dir()
                    .context("failed to get default config directory")?,
            );
            install_systemd_templates(&config_dir, &daily_at, notify)?;
        }
        Commands::UninstallSystemd => {
            uninstall_systemd_templates()?;
        }
    }

    Ok(())
}

fn notify_desktop(summary: &str, body: &str) {
    if let Err(err) = Notification::new().summary(summary).body(body).show() {
        eprintln!("failed to send desktop notification: {err}");
    }
}

fn install_systemd_templates(
    config_dir: &std::path::Path,
    daily_at: &str,
    notify: bool,
) -> Result<()> {
    let on_calendar = parse_daily_at_to_on_calendar(daily_at)?;
    let home = dirs::home_dir().context("failed to locate HOME directory")?;
    let user_dir = home.join(".config/systemd/user");
    fs::create_dir_all(&user_dir).with_context(|| {
        format!(
            "failed to create systemd user directory: {}",
            user_dir.display()
        )
    })?;

    let exe = std::env::current_exe().context("failed to read current executable path")?;
    let mut exec_start = format!(
        "{} --config-dir {} run",
        shell_escape(exe.to_string_lossy().as_ref()),
        shell_escape(config_dir.to_string_lossy().as_ref())
    );
    if notify {
        exec_start.push_str(" --notify");
    }

    let service = format!(
        "[Unit]\n\
         Description=Backup Real Matters\n\
         Wants=network-online.target\n\
         After=network-online.target\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={}\n\n\
         [Install]\n\
         WantedBy=default.target\n",
        exec_start
    );

    let timer = format!(
        "[Unit]\n\
         Description=Run Backup Real Matters daily\n\n\
         [Timer]\n\
         OnCalendar={}\n\
         Unit=backup-real-matters.service\n\
         Persistent=true\n\n\
         [Install]\n\
         WantedBy=timers.target\n",
        on_calendar
    );

    let service_path = user_dir.join("backup-real-matters.service");
    let timer_path = user_dir.join("backup-real-matters.timer");
    fs::write(&service_path, service)
        .with_context(|| format!("failed to write {}", service_path.display()))?;
    fs::write(&timer_path, timer)
        .with_context(|| format!("failed to write {}", timer_path.display()))?;

    println!("written: {}", service_path.display());
    println!("written: {}", timer_path.display());
    println!("next_steps:");
    println!("  systemctl --user daemon-reload");
    println!("  systemctl --user enable --now backup-real-matters.timer");

    Ok(())
}

fn parse_daily_at_to_on_calendar(raw: &str) -> Result<String> {
    let (h, m) = raw
        .split_once(':')
        .with_context(|| format!("invalid --daily-at format: {raw} (expected HH:MM)"))?;
    if h.len() != 2 || m.len() != 2 {
        anyhow::bail!("invalid --daily-at format: {raw} (expected HH:MM)");
    }
    let hour: u8 = h
        .parse()
        .with_context(|| format!("invalid --daily-at hour: {h}"))?;
    let minute: u8 = m
        .parse()
        .with_context(|| format!("invalid --daily-at minute: {m}"))?;
    if hour > 23 {
        anyhow::bail!("--daily-at hour out of range: {hour} (expected 00..23)");
    }
    if minute > 59 {
        anyhow::bail!("--daily-at minute out of range: {minute} (expected 00..59)");
    }
    Ok(format!("*-*-* {:02}:{:02}:00", hour, minute))
}

fn uninstall_systemd_templates() -> Result<()> {
    let home = dirs::home_dir().context("failed to locate HOME directory")?;
    let user_dir = home.join(".config/systemd/user");
    let service_path = user_dir.join("backup-real-matters.service");
    let timer_path = user_dir.join("backup-real-matters.timer");

    match std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", "backup-real-matters.timer"])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => {
            eprintln!(
                "warning: failed to disable/stop timer with systemctl (exit={})",
                status
            );
        }
        Err(err) => {
            eprintln!("warning: systemctl unavailable, skip stop/disable step: {err}");
        }
    }

    let mut removed_any = false;
    for path in [&service_path, &timer_path] {
        if path.exists() {
            fs::remove_file(path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            println!("removed: {}", path.display());
            removed_any = true;
        }
    }
    if !removed_any {
        println!(
            "no systemd template files found under {}",
            user_dir.display()
        );
    }

    println!("next_steps:");
    println!("  systemctl --user daemon-reload");
    println!(
        "  systemctl --user reset-failed backup-real-matters.timer backup-real-matters.service"
    );
    Ok(())
}

fn shell_escape(raw: &str) -> String {
    if raw.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", raw.replace('\'', "'\\''"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DryRunDiff {
    base_snapshot_id: Option<i64>,
    diff: SnapshotDiff,
}

async fn compute_dry_run_diff(engine: &BackupEngine, config: &AppConfig) -> Result<DryRunDiff> {
    let scanned = scan_files(config)?;
    let mut current_map = BTreeMap::new();
    for file in scanned {
        let hash = sha256_file(&file.path).await.with_context(|| {
            format!(
                "failed to hash file for dry preview: {}",
                file.path.display()
            )
        })?;
        current_map.insert(file.path.to_string_lossy().to_string(), hash);
    }

    let latest_snapshot = engine.list_snapshots(1).await?.into_iter().next();
    let (base_snapshot_id, previous_map) = match latest_snapshot {
        Some(snapshot) => {
            let previous_map: BTreeMap<String, String> = engine
                .list_snapshot_files(snapshot.id)
                .await?
                .into_iter()
                .map(|f| (f.file_path, f.file_hash))
                .collect();
            (Some(snapshot.id), previous_map)
        }
        None => (None, BTreeMap::new()),
    };

    let diff = compute_path_hash_diff(&previous_map, &current_map);
    Ok(DryRunDiff {
        base_snapshot_id,
        diff,
    })
}

async fn compute_committed_snapshot_diff(
    engine: &BackupEngine,
    base_snapshot_id: Option<i64>,
    snapshot_id: i64,
) -> Result<SnapshotDiff> {
    let current_files = engine.list_snapshot_files(snapshot_id).await?;
    let previous_files = match base_snapshot_id {
        Some(id) => engine.list_snapshot_files(id).await?,
        None => Vec::new(),
    };
    Ok(compute_snapshot_diff(&previous_files, &current_files))
}

fn format_dry_run_report(dry_diff: &DryRunDiff) -> String {
    let mut out = String::new();
    out.push_str("dry: true\n");
    out.push_str(&format_snapshot_change_report(
        dry_diff.base_snapshot_id,
        &dry_diff.diff,
    ));
    out
}

fn format_run_report(base_snapshot_id: Option<i64>, diff: &SnapshotDiff) -> String {
    let mut out = String::new();
    out.push_str("dry: false\n");
    out.push_str(&format_snapshot_change_report(base_snapshot_id, diff));
    out
}

fn format_snapshot_change_report(base_snapshot_id: Option<i64>, diff: &SnapshotDiff) -> String {
    let total_changed = diff.added.len() + diff.deleted.len() + diff.modified.len();
    let mut out = String::new();
    match base_snapshot_id {
        Some(id) => out.push_str(&format!("base_snapshot: {id}\n")),
        None => out.push_str("base_snapshot: none\n"),
    }
    out.push_str(&format!("added_count: {}\n", diff.added.len()));
    out.push_str(&format!("deleted_count: {}\n", diff.deleted.len()));
    out.push_str(&format!("modified_count: {}\n", diff.modified.len()));
    out.push_str(&format!("changed_files: {total_changed}\n"));
    if total_changed == 0 {
        out.push_str("no_changes: true\n");
        return out;
    }

    if !diff.added.is_empty() {
        out.push_str("[added]\n");
        for (path, hash) in &diff.added {
            out.push_str(&format!("+ {}\thash={}\n", path, hash));
        }
    }
    if !diff.deleted.is_empty() {
        out.push_str("[deleted]\n");
        for (path, hash) in &diff.deleted {
            out.push_str(&format!("- {}\thash={}\n", path, hash));
        }
    }
    if !diff.modified.is_empty() {
        out.push_str("[modified]\n");
        for (path, hash_a, hash_b) in &diff.modified {
            out.push_str(&format!("~ {}\tfrom={}\tto={}\n", path, hash_a, hash_b));
        }
    }
    out
}

fn report_upload_progress(progress: UploadBatchProgress, upload_reported: &mut usize) {
    match progress.phase {
        UploadPhase::Staging => {
            if progress.done_objects == progress.total_objects
                || progress.done_objects.saturating_sub(*upload_reported) >= 200
            {
                eprintln!(
                    "upload staging: {}/{} objects ({} / {})",
                    progress.done_objects,
                    progress.total_objects,
                    format_size_with_bytes(progress.done_bytes),
                    format_size_with_bytes(progress.total_bytes)
                );
                *upload_reported = progress.done_objects;
            }
        }
        UploadPhase::Transferring => {
            eprintln!(
                "upload transfer: start ({} objects, {})",
                progress.total_objects,
                format_size_with_bytes(progress.total_bytes)
            );
        }
        UploadPhase::Finalizing => {
            eprintln!(
                "upload finalize: {}/{} objects",
                progress.done_objects, progress.total_objects
            );
        }
        UploadPhase::Completed => {
            eprintln!(
                "upload done: {}/{} objects, {}",
                progress.done_objects,
                progress.total_objects,
                format_size_with_bytes(progress.done_bytes)
            );
        }
    }
}

fn format_size_with_bytes(bytes: i64) -> String {
    format!("{} ({} bytes)", format_size_human(bytes), bytes)
}

fn format_size_human(bytes: i64) -> String {
    let negative = bytes < 0;
    let mut value = bytes.unsigned_abs() as f64;
    let units = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut idx = 0usize;
    while value >= 1024.0 && idx < units.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    let body = if idx == 0 {
        format!("{} {}", value as u64, units[idx])
    } else {
        format!("{value:.2} {}", units[idx])
    };
    if negative { format!("-{body}") } else { body }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotDiff {
    added: Vec<(String, String)>,
    deleted: Vec<(String, String)>,
    modified: Vec<(String, String, String)>,
}

fn compute_snapshot_diff(
    files_a: &[backup_real_matters_core::SnapshotFileView],
    files_b: &[backup_real_matters_core::SnapshotFileView],
) -> SnapshotDiff {
    let map_a: BTreeMap<String, String> = files_a
        .iter()
        .map(|f| (f.file_path.clone(), f.file_hash.clone()))
        .collect();
    let map_b: BTreeMap<String, String> = files_b
        .iter()
        .map(|f| (f.file_path.clone(), f.file_hash.clone()))
        .collect();

    compute_path_hash_diff(&map_a, &map_b)
}

fn compute_path_hash_diff(
    map_a: &BTreeMap<String, String>,
    map_b: &BTreeMap<String, String>,
) -> SnapshotDiff {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    for (path, hash_b) in map_b {
        match map_a.get(path) {
            None => added.push((path.clone(), hash_b.clone())),
            Some(hash_a) if hash_a != hash_b => {
                modified.push((path.clone(), hash_a.clone(), hash_b.clone()))
            }
            Some(_) => {}
        }
    }

    let mut deleted = Vec::new();
    for (path, hash_a) in map_a {
        if !map_b.contains_key(path) {
            deleted.push((path.clone(), hash_a.clone()));
        }
    }

    SnapshotDiff {
        added,
        deleted,
        modified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_escape_quotes_for_systemd_execstart() {
        assert_eq!(shell_escape(""), "''");
        assert_eq!(shell_escape("abc"), "'abc'");
        assert_eq!(shell_escape("a'b"), "'a'\\''b'");
        assert_eq!(shell_escape("/tmp/with space"), "'/tmp/with space'");
    }

    #[test]
    fn dry_report_contains_only_diff_sections() {
        let dry_diff = DryRunDiff {
            base_snapshot_id: Some(12),
            diff: SnapshotDiff {
                added: vec![("/tmp/c.txt".to_string(), "hc".to_string())],
                deleted: vec![("/tmp/a.txt".to_string(), "ha".to_string())],
                modified: vec![("/tmp/b.txt".to_string(), "h1".to_string(), "h2".to_string())],
            },
        };

        let report = format_dry_run_report(&dry_diff);
        assert!(report.contains("dry: true"));
        assert!(report.contains("base_snapshot: 12"));
        assert!(report.contains("added_count: 1"));
        assert!(report.contains("deleted_count: 1"));
        assert!(report.contains("modified_count: 1"));
        assert!(report.contains("changed_files: 3"));
        assert!(report.contains("[added]\n+ /tmp/c.txt\thash=hc"));
        assert!(report.contains("[deleted]\n- /tmp/a.txt\thash=ha"));
        assert!(report.contains("[modified]\n~ /tmp/b.txt\tfrom=h1\tto=h2"));
    }

    #[test]
    fn dry_report_marks_no_changes() {
        let dry_diff = DryRunDiff {
            base_snapshot_id: None,
            diff: SnapshotDiff {
                added: vec![],
                deleted: vec![],
                modified: vec![],
            },
        };

        let report = format_dry_run_report(&dry_diff);
        assert!(report.contains("base_snapshot: none"));
        assert!(report.contains("changed_files: 0"));
        assert!(report.contains("no_changes: true"));
        assert!(!report.contains("[added]"));
    }

    #[test]
    fn run_report_contains_diff_sections() {
        let diff = SnapshotDiff {
            added: vec![("/tmp/c.txt".to_string(), "hc".to_string())],
            deleted: vec![("/tmp/a.txt".to_string(), "ha".to_string())],
            modified: vec![("/tmp/b.txt".to_string(), "h1".to_string(), "h2".to_string())],
        };
        let report = format_run_report(Some(20), &diff);
        assert!(report.contains("dry: false"));
        assert!(report.contains("base_snapshot: 20"));
        assert!(report.contains("changed_files: 3"));
        assert!(report.contains("[added]\n+ /tmp/c.txt\thash=hc"));
        assert!(report.contains("[deleted]\n- /tmp/a.txt\thash=ha"));
        assert!(report.contains("[modified]\n~ /tmp/b.txt\tfrom=h1\tto=h2"));
    }

    #[test]
    fn upload_progress_reports_key_phases() {
        let mut reported = 0usize;
        report_upload_progress(
            UploadBatchProgress {
                phase: UploadPhase::Staging,
                done_objects: 2,
                total_objects: 2,
                done_bytes: 20,
                total_bytes: 20,
            },
            &mut reported,
        );
        assert_eq!(reported, 2);
    }

    #[test]
    fn format_size_human_uses_readable_units() {
        assert_eq!(format_size_human(0), "0 B");
        assert_eq!(format_size_human(1023), "1023 B");
        assert_eq!(format_size_human(1024), "1.00 KB");
        assert_eq!(format_size_human(1_048_576), "1.00 MB");
    }

    #[test]
    fn compute_snapshot_diff_tracks_path_level_changes() {
        let files_a = vec![
            backup_real_matters_core::SnapshotFileView {
                file_path: "/a".to_string(),
                file_hash: "h1".to_string(),
                mtime: 0,
                ctime: 0,
            },
            backup_real_matters_core::SnapshotFileView {
                file_path: "/b".to_string(),
                file_hash: "h2".to_string(),
                mtime: 0,
                ctime: 0,
            },
        ];
        let files_b = vec![
            backup_real_matters_core::SnapshotFileView {
                file_path: "/a".to_string(),
                file_hash: "h1x".to_string(),
                mtime: 0,
                ctime: 0,
            },
            backup_real_matters_core::SnapshotFileView {
                file_path: "/c".to_string(),
                file_hash: "h3".to_string(),
                mtime: 0,
                ctime: 0,
            },
        ];

        let diff = compute_snapshot_diff(&files_a, &files_b);
        assert_eq!(diff.added, vec![("/c".to_string(), "h3".to_string())]);
        assert_eq!(diff.deleted, vec![("/b".to_string(), "h2".to_string())]);
        assert_eq!(
            diff.modified,
            vec![("/a".to_string(), "h1".to_string(), "h1x".to_string())]
        );
    }

    #[test]
    fn run_accepts_dry_flag() {
        let cli = Cli::try_parse_from(["backup-real-matters-cli", "run", "--dry"]).expect("parse");
        match cli.command {
            Commands::Run { dry, .. } => assert!(dry),
            _ => panic!("expected run command"),
        }
    }

    #[test]
    fn run_rejects_dry_run_flag() {
        let parsed = Cli::try_parse_from(["backup-real-matters-cli", "run", "--dry-run"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn parse_daily_at_to_on_calendar_accepts_valid_time() {
        assert_eq!(
            parse_daily_at_to_on_calendar("09:30").expect("parse"),
            "*-*-* 09:30:00"
        );
        assert_eq!(
            parse_daily_at_to_on_calendar("00:00").expect("parse"),
            "*-*-* 00:00:00"
        );
    }

    #[test]
    fn parse_daily_at_to_on_calendar_rejects_invalid_time() {
        assert!(parse_daily_at_to_on_calendar("9:30").is_err());
        assert!(parse_daily_at_to_on_calendar("24:00").is_err());
        assert!(parse_daily_at_to_on_calendar("23:60").is_err());
        assert!(parse_daily_at_to_on_calendar("abc").is_err());
    }
}
