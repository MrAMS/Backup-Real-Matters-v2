use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use ignore::gitignore::GitignoreBuilder;

use crate::config::AppConfig;

#[derive(Clone, Debug)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub birth: i64,
}

pub fn scan_files(config: &AppConfig) -> Result<Vec<ScannedFile>> {
    let mut files = Vec::new();

    for root in &config.dirs {
        if !root.exists() {
            bail!("backup root does not exist: {}", root.display());
        }

        let matcher = build_ignore_matcher(root, &config.ignore_patterns, &config.config_dir)?;

        let walker = WalkBuilder::new(root)
            .hidden(false)
            // Apply local .gitignore rules even when the root is not a Git repo.
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .ignore(false)
            .parents(false)
            .follow_links(false)
            .build();

        for entry in walker {
            let entry =
                entry.with_context(|| format!("failed to scan root: {}", root.display()))?;
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }

            let path = entry.path();
            if matcher.matched_path_or_any_parents(path, false).is_ignore() {
                continue;
            }

            let metadata = fs::metadata(path)
                .with_context(|| format!("failed to read file metadata: {}", path.display()))?;
            let size = metadata.len() as i64;
            if metadata.len() > config.max_file_size_bytes {
                continue;
            }

            let mtime = to_unix(metadata.modified(), path)?;
            let ctime = read_ctime(&metadata, path)?;
            let (created_time, has_created_time) = read_created_time(&metadata, path)?;
            // Filter only by mtime and created/birth time; do not fall back to ctime.
            if !passes_timestamp_filter(
                mtime,
                created_time,
                has_created_time,
                config.mtime_created_equal_threshold_secs,
            ) {
                continue;
            }

            files.push(ScannedFile {
                path: path.to_path_buf(),
                size,
                mtime,
                ctime,
                birth: if has_created_time { created_time } else { 0 },
            });
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn build_ignore_matcher(
    root: &std::path::Path,
    ignore_patterns: &[String],
    config_dir: &std::path::Path,
) -> Result<ignore::gitignore::Gitignore> {
    // Build matcher per scan root so ignores.conf works across different roots.
    let mut matcher_builder = GitignoreBuilder::new(root);
    for pattern in ignore_patterns {
        for candidate in ignore_pattern_candidates(pattern, root) {
            matcher_builder
                .add_line(None, &candidate)
                .with_context(|| {
                    format!(
                        "failed to parse ignores.conf pattern: {} (config_dir: {}, scan_root: {})",
                        candidate,
                        config_dir.display(),
                        root.display()
                    )
                })?;
        }
    }
    matcher_builder
        .build()
        .context("failed to build ignores.conf matcher")
}

fn ignore_pattern_candidates(pattern: &str, root: &std::path::Path) -> Vec<String> {
    let mut out = vec![pattern.to_string()];

    let absolute = if std::path::Path::new(pattern).is_absolute() {
        Some(PathBuf::from(pattern))
    } else if let Some(stripped) = pattern.strip_prefix("~/") {
        dirs::home_dir().map(|home| home.join(stripped))
    } else {
        None
    };

    let Some(absolute) = absolute else {
        return out;
    };

    let Ok(relative) = absolute.strip_prefix(root) else {
        return out;
    };

    let mut relative_text = relative.to_string_lossy().replace('\\', "/");
    if relative_text.is_empty() {
        return out;
    }
    if pattern.ends_with('/') && !relative_text.ends_with('/') {
        relative_text.push('/');
    }

    let anchored = format!("/{}", relative_text.trim_start_matches('/'));
    if !out.contains(&anchored) {
        out.push(anchored);
    }
    if !out.contains(&relative_text) {
        out.push(relative_text);
    }

    out
}

fn to_unix(time: std::io::Result<SystemTime>, path: &std::path::Path) -> Result<i64> {
    let t = time.with_context(|| format!("failed to read timestamp: {}", path.display()))?;
    let duration = t
        .duration_since(UNIX_EPOCH)
        .with_context(|| format!("system time is before UNIX_EPOCH: {}", path.display()))?;
    Ok(duration.as_secs() as i64)
}

fn read_ctime(metadata: &fs::Metadata, path: &std::path::Path) -> Result<i64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Ok(metadata.ctime())
    }

    #[cfg(not(unix))]
    {
        match metadata.created() {
            Ok(t) => to_unix(Ok(t), path),
            Err(_) => Ok(0),
        }
    }
}

fn read_created_time(metadata: &fs::Metadata, path: &std::path::Path) -> Result<(i64, bool)> {
    match metadata.created() {
        Ok(t) => Ok((to_unix(Ok(t), path)?, true)),
        Err(_) => Ok((0, false)),
    }
}

fn passes_timestamp_filter(
    mtime: i64,
    created_time: i64,
    has_created_time: bool,
    equal_threshold_secs: u64,
) -> bool {
    !has_created_time || mtime.abs_diff(created_time) > equal_threshold_secs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use std::path::Path;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("brm-scanner-{name}-{}-{ts}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn make_config(
        config_dir: PathBuf,
        dirs: Vec<PathBuf>,
        ignore_patterns: Vec<String>,
    ) -> AppConfig {
        AppConfig {
            config_dir,
            dirs,
            ignore_patterns,
            ssh_target: "local-test".to_string(),
            remote_root: ".backup-recent".to_string(),
            index_db: PathBuf::from("/tmp/unused-index.db"),
            keep_recent_versions: 5,
            stale_days: 7,
            deleted_retention_days: 0,
            max_file_size_bytes: 16,
            mtime_created_equal_threshold_secs: 0,
        }
    }

    fn force_mtime_older_than_ctime(path: &Path) {
        #[cfg(unix)]
        {
            let status = Command::new("touch")
                .arg("-m")
                .arg("-d")
                .arg("2001-01-01 00:00:00")
                .arg(path)
                .status()
                .expect("run touch");
            assert!(
                status.success(),
                "touch should succeed for {}",
                path.display()
            );
        }

        #[cfg(not(unix))]
        {
            // On non-Unix platforms use created time as ctime for test consistency.
            let _ = path;
        }
    }

    fn write_modified_file(path: &Path) {
        fs::write(path, "x").expect("write file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(path, "xx").expect("rewrite file");
        force_mtime_older_than_ctime(path);
    }

    #[test]
    fn scan_rejects_missing_root_directory() {
        let config_dir = temp_dir("missing-root");
        let missing = config_dir.join("not-exist");
        let config = make_config(config_dir.clone(), vec![missing], vec![]);

        let err = scan_files(&config).expect_err("should fail");
        assert!(err.to_string().contains("backup root does not exist"));

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn scan_applies_max_size_ignore_and_timestamp_filters() {
        let config_dir = temp_dir("filters");
        let root = config_dir.join("root");
        fs::create_dir_all(&root).expect("create root");

        let keep_file = root.join("keep.txt");
        fs::write(&keep_file, "a").expect("write keep file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&keep_file, "ab").expect("rewrite keep file");
        force_mtime_older_than_ctime(&keep_file);

        let big_file = root.join("too-large.txt");
        fs::write(&big_file, "0123456789-0123456789").expect("write big file");

        let ignored_file = root.join("note.skip");
        fs::write(&ignored_file, "ab").expect("write ignored file");

        let mut config = make_config(config_dir.clone(), vec![root], vec!["*.skip".to_string()]);
        config.max_file_size_bytes = 10;

        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().any(|p| p.ends_with("keep.txt")),
            "expected keep.txt to be included, got: {paths:?}"
        );
        assert!(
            paths.iter().all(|p| !p.ends_with(".skip")),
            "ignored pattern should exclude *.skip: {paths:?}"
        );
        assert!(
            paths.iter().all(|p| !p.ends_with("too-large.txt")),
            "max size should exclude too-large.txt: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn scan_results_are_sorted_by_path() {
        let config_dir = temp_dir("sorted");
        let root = config_dir.join("root");
        fs::create_dir_all(&root).expect("create root");

        let file_b = root.join("b.txt");
        fs::write(&file_b, "x").expect("write b");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&file_b, "xx").expect("rewrite b");
        force_mtime_older_than_ctime(&file_b);

        let file_a = root.join("a.txt");
        fs::write(&file_a, "x").expect("write a");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&file_a, "xx").expect("rewrite a");
        force_mtime_older_than_ctime(&file_a);

        let config = make_config(config_dir.clone(), vec![root], vec![]);
        let files = scan_files(&config).expect("scan");
        let names: Vec<String> = files
            .iter()
            .map(|f| {
                f.path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["a.txt".to_string(), "b.txt".to_string()]);

        fs::remove_dir_all(config_dir).expect("cleanup");
    }

    #[test]
    fn scan_honors_directory_ignore_pattern_across_roots() {
        let config_dir = temp_dir("config-separate");
        let data_dir = temp_dir("data-separate");

        let target_dir = data_dir.join("target");
        fs::create_dir_all(&target_dir).expect("create target dir");
        let ignored_file = target_dir.join("ignored.txt");
        fs::write(&ignored_file, "x").expect("write ignored file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&ignored_file, "xx").expect("rewrite ignored file");

        let src_dir = data_dir.join("src");
        fs::create_dir_all(&src_dir).expect("create src dir");
        let kept_file = src_dir.join("kept.txt");
        fs::write(&kept_file, "x").expect("write kept file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&kept_file, "xx").expect("rewrite kept file");
        force_mtime_older_than_ctime(&kept_file);

        let config = make_config(
            config_dir.clone(),
            vec![data_dir.clone()],
            vec!["target/".to_string()],
        );
        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().all(|p| !p.contains("/target/")),
            "target/ should be ignored: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("/src/kept.txt")),
            "src/kept.txt should remain: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup config");
        fs::remove_dir_all(data_dir).expect("cleanup data");
    }

    #[test]
    fn scan_honors_absolute_directory_ignore_pattern() {
        let config_dir = temp_dir("config-abs-ignore");
        let data_dir = temp_dir("data-abs-ignore");

        let target_dir = data_dir.join("target");
        fs::create_dir_all(&target_dir).expect("create target dir");
        let ignored_file = target_dir.join("ignored.txt");
        fs::write(&ignored_file, "x").expect("write ignored file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&ignored_file, "xx").expect("rewrite ignored file");

        let src_dir = data_dir.join("src");
        fs::create_dir_all(&src_dir).expect("create src dir");
        let kept_file = src_dir.join("kept.txt");
        fs::write(&kept_file, "x").expect("write kept file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&kept_file, "xx").expect("rewrite kept file");
        force_mtime_older_than_ctime(&kept_file);

        let abs_pattern = format!("{}/", target_dir.display());
        let config = make_config(
            config_dir.clone(),
            vec![data_dir.clone()],
            vec![abs_pattern],
        );
        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().all(|p| !p.contains("/target/")),
            "absolute target dir should be ignored: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("/src/kept.txt")),
            "src/kept.txt should remain: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup config");
        fs::remove_dir_all(data_dir).expect("cleanup data");
    }

    #[test]
    fn scan_honors_gitignore_rules_when_present() {
        let config_dir = temp_dir("config-gitignore");
        let data_dir = temp_dir("data-gitignore");

        fs::write(data_dir.join(".gitignore"), "ignored/\n").expect("write .gitignore");

        let ignored_dir = data_dir.join("ignored");
        fs::create_dir_all(&ignored_dir).expect("create ignored dir");
        let ignored_file = ignored_dir.join("skip.txt");
        fs::write(&ignored_file, "x").expect("write ignored file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&ignored_file, "xx").expect("rewrite ignored file");

        let src_dir = data_dir.join("src");
        fs::create_dir_all(&src_dir).expect("create src dir");
        let kept_file = src_dir.join("keep.txt");
        fs::write(&kept_file, "x").expect("write kept file");
        thread::sleep(Duration::from_millis(1200));
        fs::write(&kept_file, "xx").expect("rewrite kept file");
        force_mtime_older_than_ctime(&kept_file);

        let config = make_config(config_dir.clone(), vec![data_dir.clone()], vec![]);
        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().all(|p| !p.contains("/ignored/")),
            ".gitignore should exclude ignored/: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("/src/keep.txt")),
            "src/keep.txt should remain: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup config");
        fs::remove_dir_all(data_dir).expect("cleanup data");
    }

    #[test]
    fn scan_gitignore_supports_wildcard_and_negation() {
        let config_dir = temp_dir("config-gitignore-wildcard-negation");
        let data_dir = temp_dir("data-gitignore-wildcard-negation");

        fs::write(data_dir.join(".gitignore"), "*.log\n!keep.log\n").expect("write .gitignore");

        let keep = data_dir.join("keep.log");
        write_modified_file(&keep);
        let drop = data_dir.join("drop.log");
        write_modified_file(&drop);
        let plain = data_dir.join("plain.txt");
        write_modified_file(&plain);

        let config = make_config(config_dir.clone(), vec![data_dir.clone()], vec![]);
        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().any(|p| p.ends_with("/keep.log")),
            "negated keep.log should remain: {paths:?}"
        );
        assert!(
            paths.iter().all(|p| !p.ends_with("/drop.log")),
            "wildcard should ignore drop.log: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("/plain.txt")),
            "non-matching plain.txt should remain: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup config");
        fs::remove_dir_all(data_dir).expect("cleanup data");
    }

    #[test]
    fn scan_gitignore_supports_recursive_wildcard_and_negation() {
        let config_dir = temp_dir("config-gitignore-recursive-negation");
        let data_dir = temp_dir("data-gitignore-recursive-negation");

        fs::write(data_dir.join(".gitignore"), "**/*.tmp\n!src/keep.tmp\n")
            .expect("write .gitignore");

        let src_dir = data_dir.join("src");
        fs::create_dir_all(&src_dir).expect("create src");
        let keep = src_dir.join("keep.tmp");
        write_modified_file(&keep);
        let drop = src_dir.join("drop.tmp");
        write_modified_file(&drop);

        let nested_dir = data_dir.join("nested/deeper");
        fs::create_dir_all(&nested_dir).expect("create nested");
        let nested_tmp = nested_dir.join("x.tmp");
        write_modified_file(&nested_tmp);
        let nested_txt = nested_dir.join("x.txt");
        write_modified_file(&nested_txt);

        let config = make_config(config_dir.clone(), vec![data_dir.clone()], vec![]);
        let files = scan_files(&config).expect("scan");
        let paths: Vec<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();

        assert!(
            paths.iter().any(|p| p.ends_with("/src/keep.tmp")),
            "negated src/keep.tmp should remain: {paths:?}"
        );
        assert!(
            paths.iter().all(|p| !p.ends_with("/src/drop.tmp")),
            "recursive wildcard should ignore src/drop.tmp: {paths:?}"
        );
        assert!(
            paths.iter().all(|p| !p.ends_with("/nested/deeper/x.tmp")),
            "recursive wildcard should ignore nested tmp files: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("/nested/deeper/x.txt")),
            "non-tmp file should remain: {paths:?}"
        );

        fs::remove_dir_all(config_dir).expect("cleanup config");
        fs::remove_dir_all(data_dir).expect("cleanup data");
    }

    #[test]
    fn timestamp_filter_keeps_files_when_creation_time_unknown() {
        assert!(passes_timestamp_filter(10, 10, false, 0));
        assert!(!passes_timestamp_filter(10, 10, true, 0));
        assert!(passes_timestamp_filter(11, 10, true, 0));
    }

    #[test]
    fn timestamp_filter_treats_near_equal_as_equal_by_threshold() {
        assert!(!passes_timestamp_filter(100, 100, true, 2));
        assert!(!passes_timestamp_filter(101, 100, true, 2));
        assert!(!passes_timestamp_filter(98, 100, true, 2));
        assert!(passes_timestamp_filter(103, 100, true, 2));
    }
}
