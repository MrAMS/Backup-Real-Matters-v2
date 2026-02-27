use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const APP_DIR_NAME: &str = "backup-real-matters";
const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 1_048_576;
const DEFAULT_MTIME_CREATED_EQUAL_THRESHOLD_SECS: u64 = 3;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub config_dir: PathBuf,
    pub dirs: Vec<PathBuf>,
    pub ignore_patterns: Vec<String>,
    pub ssh_target: String,
    pub remote_root: String,
    pub index_db: PathBuf,
    pub keep_recent_versions: usize,
    pub stale_days: i64,
    pub deleted_retention_days: i64,
    pub max_file_size_bytes: u64,
    pub mtime_created_equal_threshold_secs: u64,
}

impl AppConfig {
    pub fn default_config_dir() -> Result<PathBuf> {
        let base = dirs::config_dir().context("failed to locate system config directory")?;
        Ok(base.join(APP_DIR_NAME))
    }

    pub fn load(config_dir: Option<PathBuf>) -> Result<Self> {
        let config_dir = config_dir
            .map(|p| normalize_path(&p))
            .unwrap_or(Self::default_config_dir()?);

        let dirs_conf = config_dir.join("dirs.conf");
        let server_conf = config_dir.join("server.conf");
        let ignores_conf = config_dir.join("ignores.conf");

        let dirs = read_path_list(&dirs_conf)?;
        if dirs.is_empty() {
            bail!("dirs.conf is empty: {}", dirs_conf.display());
        }

        let ignore_patterns = if ignores_conf.exists() {
            read_string_list(&ignores_conf)?
        } else {
            Vec::new()
        };

        let server = read_server_config(&server_conf)?;

        Ok(Self {
            config_dir: config_dir.clone(),
            dirs,
            ignore_patterns,
            ssh_target: server
                .target
                .context("server.conf is missing target (or first-line SSH target)")?,
            remote_root: server
                .settings
                .get("remote_root")
                .cloned()
                .unwrap_or_else(|| ".backup-recent".to_string()),
            index_db: server
                .settings
                .get("index_db")
                .map(PathBuf::from)
                .map(|p| normalize_path(&p))
                .unwrap_or_else(|| config_dir.join("index.db")),
            keep_recent_versions: parse_or_default(&server.settings, "keep_recent_versions", 5)?,
            stale_days: parse_or_default(&server.settings, "stale_days", 7)?,
            deleted_retention_days: parse_or_default(
                &server.settings,
                "deleted_retention_days",
                0,
            )?,
            max_file_size_bytes: parse_or_default(
                &server.settings,
                "max_file_size_bytes",
                DEFAULT_MAX_FILE_SIZE_BYTES,
            )?,
            mtime_created_equal_threshold_secs: parse_or_default(
                &server.settings,
                "mtime_created_equal_threshold_secs",
                DEFAULT_MTIME_CREATED_EQUAL_THRESHOLD_SECS,
            )?,
        })
    }

    pub fn init_scaffold(config_dir: Option<PathBuf>, force: bool) -> Result<PathBuf> {
        let config_dir = config_dir
            .map(|p| normalize_path(&p))
            .unwrap_or(Self::default_config_dir()?);
        fs::create_dir_all(&config_dir).with_context(|| {
            format!(
                "failed to create config directory: {}",
                config_dir.display()
            )
        })?;

        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/home/user"));
        let sample_dirs = format!("{}/Documents\n", home.display());

        write_file(
            &config_dir.join("dirs.conf"),
            &sample_dirs,
            force,
            "backup root list (one path per line)",
        )?;

        write_file(
            &config_dir.join("server.conf"),
            "# Set the SSH target directly, e.g. user@example.com\n\
             target=user@example.com\n\
             remote_root=.backup-recent\n\
             keep_recent_versions=5\n\
             stale_days=7\n\
             deleted_retention_days=0\n\
             max_file_size_bytes=1048576\n\
             mtime_created_equal_threshold_secs=3\n",
            force,
            "remote connection and retention settings",
        )?;

        write_file(
            &config_dir.join("ignores.conf"),
            "# .gitignore-style rules\n\
             node_modules/\n\
             target/\n\
             .git/\n",
            force,
            "ignore rules",
        )?;

        Ok(config_dir)
    }
}

#[derive(Debug)]
struct ServerConfig {
    target: Option<String>,
    settings: HashMap<String, String>,
}

fn read_server_config(path: &Path) -> Result<ServerConfig> {
    let mut settings = HashMap::new();
    let mut target = None;

    for line in read_non_comment_lines(path)? {
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let value = v.trim().to_string();
            if key == "target" || key == "ssh_target" {
                target = Some(value.clone());
            }
            settings.insert(key, value);
        } else if target.is_none() {
            target = Some(line.to_string());
        }
    }

    Ok(ServerConfig { target, settings })
}

fn read_path_list(path: &Path) -> Result<Vec<PathBuf>> {
    Ok(read_non_comment_lines(path)?
        .into_iter()
        .map(|line| normalize_path(Path::new(line.trim())))
        .collect())
}

fn read_string_list(path: &Path) -> Result<Vec<String>> {
    Ok(read_non_comment_lines(path)?
        .into_iter()
        .map(|line| line.trim().to_string())
        .collect())
}

fn read_non_comment_lines(path: &Path) -> Result<Vec<String>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read config file: {}", path.display()))?;
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        lines.push(trimmed.to_string());
    }
    Ok(lines)
}

fn parse_or_default<T>(settings: &HashMap<String, String>, key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match settings.get(key) {
        Some(v) => v
            .parse::<T>()
            .map_err(|e| anyhow::anyhow!("failed to parse config {}={}: {}", key, v, e)),
        None => Ok(default),
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(stripped) = text.strip_prefix("~/") {
        return dirs::home_dir()
            .map(|h| h.join(stripped))
            .unwrap_or_else(|| PathBuf::from(path));
    }
    PathBuf::from(path)
}

fn write_file(path: &Path, content: &str, force: bool, desc: &str) -> Result<()> {
    if path.exists() && !force {
        return Ok(());
    }
    fs::write(path, content)
        .with_context(|| format!("failed to write {}: {}", desc, path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brm-{name}-{}-{ts}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn load_reads_defaults_from_minimal_files() {
        let config_dir = temp_dir("config-defaults");
        let source_dir = config_dir.join("data");
        fs::create_dir_all(&source_dir).expect("create source dir");

        fs::write(
            config_dir.join("dirs.conf"),
            format!("{}\n", source_dir.display()),
        )
        .expect("write dirs.conf");
        fs::write(config_dir.join("server.conf"), "user@example.com\n").expect("write server.conf");

        let cfg = AppConfig::load(Some(config_dir.clone())).expect("load config");
        assert_eq!(cfg.ssh_target, "user@example.com");
        assert_eq!(cfg.remote_root, ".backup-recent");
        assert_eq!(cfg.index_db, config_dir.join("index.db"));
        assert_eq!(cfg.keep_recent_versions, 5);
        assert_eq!(cfg.stale_days, 7);
        assert_eq!(cfg.deleted_retention_days, 0);
        assert_eq!(cfg.max_file_size_bytes, DEFAULT_MAX_FILE_SIZE_BYTES);
        assert_eq!(
            cfg.mtime_created_equal_threshold_secs,
            DEFAULT_MTIME_CREATED_EQUAL_THRESHOLD_SECS
        );

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn load_parses_server_values_and_expands_home_path() {
        let config_dir = temp_dir("config-server-values");
        let source_dir = config_dir.join("data");
        fs::create_dir_all(&source_dir).expect("create source dir");

        fs::write(
            config_dir.join("dirs.conf"),
            format!("{}\n", source_dir.display()),
        )
        .expect("write dirs.conf");
        fs::write(
            config_dir.join("server.conf"),
            "target=host-a\nremote_root=/srv/backup\nindex_db=~/brm-index.db\nkeep_recent_versions=9\nstale_days=3\ndeleted_retention_days=14\nmax_file_size_bytes=2048\nmtime_created_equal_threshold_secs=4\n",
        )
        .expect("write server.conf");
        fs::write(config_dir.join("ignores.conf"), "*.tmp\n").expect("write ignores.conf");

        let cfg = AppConfig::load(Some(config_dir.clone())).expect("load config");
        assert_eq!(cfg.ssh_target, "host-a");
        assert_eq!(cfg.remote_root, "/srv/backup");
        assert_eq!(cfg.keep_recent_versions, 9);
        assert_eq!(cfg.stale_days, 3);
        assert_eq!(cfg.deleted_retention_days, 14);
        assert_eq!(cfg.max_file_size_bytes, 2048);
        assert_eq!(cfg.mtime_created_equal_threshold_secs, 4);
        assert_eq!(cfg.ignore_patterns, vec!["*.tmp".to_string()]);

        let home = dirs::home_dir().expect("home dir should exist in test env");
        assert_eq!(cfg.index_db, home.join("brm-index.db"));

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn load_rejects_empty_dirs_conf() {
        let config_dir = temp_dir("config-empty-dirs");
        fs::write(config_dir.join("dirs.conf"), "# comment only\n").expect("write dirs.conf");
        fs::write(config_dir.join("server.conf"), "target=host-a\n").expect("write server.conf");

        let err = AppConfig::load(Some(config_dir.clone())).expect_err("should fail");
        assert!(err.to_string().contains("dirs.conf is empty"));

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn load_rejects_invalid_numeric_values() {
        let config_dir = temp_dir("config-invalid-number");
        let source_dir = config_dir.join("data");
        fs::create_dir_all(&source_dir).expect("create source dir");

        fs::write(
            config_dir.join("dirs.conf"),
            format!("{}\n", source_dir.display()),
        )
        .expect("write dirs.conf");
        fs::write(
            config_dir.join("server.conf"),
            "target=host-a\nkeep_recent_versions=oops\n",
        )
        .expect("write server.conf");

        let err = AppConfig::load(Some(config_dir.clone())).expect_err("should fail");
        assert!(err.to_string().contains("keep_recent_versions"));

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn init_scaffold_respects_force_flag() {
        let config_dir = temp_dir("config-scaffold");
        fs::write(config_dir.join("dirs.conf"), "/tmp/custom\n").expect("seed dirs.conf");

        AppConfig::init_scaffold(Some(config_dir.clone()), false).expect("scaffold no force");
        let keep_content =
            fs::read_to_string(config_dir.join("dirs.conf")).expect("read dirs.conf");
        assert_eq!(keep_content, "/tmp/custom\n");

        AppConfig::init_scaffold(Some(config_dir.clone()), true).expect("scaffold force");
        let new_content = fs::read_to_string(config_dir.join("dirs.conf")).expect("read dirs.conf");
        assert_ne!(new_content, "/tmp/custom\n");
        assert!(new_content.contains('\n'));

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn normalize_path_expands_tilde_forms() {
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(normalize_path(Path::new("~")), home);
        assert_eq!(normalize_path(Path::new("~/docs")), home.join("docs"));
        assert_eq!(normalize_path(Path::new("/tmp/a")), PathBuf::from("/tmp/a"));
    }
}
