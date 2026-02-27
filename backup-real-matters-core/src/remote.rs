use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

#[derive(Clone, Debug)]
pub struct UploadObject {
    pub hash: String,
    pub local_path: PathBuf,
    pub size: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPhase {
    Staging,
    Transferring,
    Finalizing,
    Completed,
}

#[derive(Clone, Debug)]
pub struct UploadBatchProgress {
    pub phase: UploadPhase,
    pub done_objects: usize,
    pub total_objects: usize,
    pub done_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Clone, Debug)]
pub struct RemoteClient {
    target: String,
    remote_root: String,
}

impl RemoteClient {
    pub fn new(target: String, remote_root: String) -> Self {
        Self {
            target,
            remote_root,
        }
    }

    pub async fn ensure_layout(&self) -> Result<()> {
        let objects_dir = self.objects_dir();
        let db_dir = self.db_dir();
        let script = format!(
            "mkdir -p {} {}",
            shell_quote(&objects_dir),
            shell_quote(&db_dir)
        );
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            bail!(
                "failed to initialize remote directory: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    pub async fn upload_object(&self, hash: &str, local_path: &Path) -> Result<bool> {
        let final_path = self.object_path(hash);
        if self.remote_file_exists(&final_path).await? {
            return Ok(false);
        }

        let tmp_path = format!("{}.tmp-{}", final_path, std::process::id());
        let remote_tmp = format!("{}:{}", self.target, escape_for_scp_remote_path(&tmp_path));

        let output = Command::new("scp")
            .arg("-q")
            .arg(local_path)
            .arg(&remote_tmp)
            .output()
            .await
            .with_context(|| {
                format!(
                    "failed to execute scp: {} -> {}",
                    local_path.display(),
                    remote_tmp
                )
            })?;
        if !output.status.success() {
            bail!(
                "failed to upload object via scp: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let script = format!(
            "if [ -f {final_file} ]; then rm -f {tmp_file}; else mv {tmp_file} {final_file}; fi",
            final_file = shell_quote(&final_path),
            tmp_file = shell_quote(&tmp_path)
        );
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            bail!(
                "failed to finalize remote object: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        Ok(true)
    }

    pub async fn upload_objects_batch<F>(
        &self,
        objects: &[UploadObject],
        mut on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(UploadBatchProgress),
    {
        if objects.is_empty() {
            on_progress(UploadBatchProgress {
                phase: UploadPhase::Completed,
                done_objects: 0,
                total_objects: 0,
                done_bytes: 0,
                total_bytes: 0,
            });
            return Ok(());
        }

        let total_objects = objects.len();
        let total_bytes: i64 = objects.iter().map(|o| o.size).sum();
        let batch_token = format!("{}-{}", std::process::id(), now_unix_nanos());

        let local_staging =
            std::env::temp_dir().join(format!("brm-upload-staging-{}", batch_token));
        let local_archive = std::env::temp_dir().join(format!("brm-upload-{}.tar.gz", batch_token));
        tokio::fs::create_dir_all(&local_staging)
            .await
            .with_context(|| {
                format!(
                    "failed to create local staging directory: {}",
                    local_staging.display()
                )
            })?;

        let mut staged_objects = 0usize;
        let mut staged_bytes = 0i64;
        for object in objects {
            let staged_path = local_staging.join(&object.hash);
            if let Err(_err) = tokio::fs::hard_link(&object.local_path, &staged_path).await {
                tokio::fs::copy(&object.local_path, &staged_path)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to stage upload file: {} -> {}",
                            object.local_path.display(),
                            staged_path.display()
                        )
                    })?;
            }

            staged_objects += 1;
            staged_bytes += object.size;
            on_progress(UploadBatchProgress {
                phase: UploadPhase::Staging,
                done_objects: staged_objects,
                total_objects,
                done_bytes: staged_bytes,
                total_bytes,
            });
        }

        create_tar_gz_archive(&local_staging, &local_archive).await?;

        let remote_incoming = format!(
            "{}/.incoming-{}-{}",
            self.objects_dir(),
            std::process::id(),
            now_unix_nanos()
        );
        self.ensure_remote_dir(&remote_incoming).await?;
        let remote_archive = format!("{}.tar.gz", remote_incoming);

        on_progress(UploadBatchProgress {
            phase: UploadPhase::Transferring,
            done_objects: staged_objects,
            total_objects,
            done_bytes: staged_bytes,
            total_bytes,
        });

        // Upload a single tar.gz once to avoid per-object SSH/SCP round trips.
        let remote_spec = format!(
            "{}:{}",
            self.target,
            escape_for_scp_remote_path(&remote_archive)
        );
        let status = Command::new("scp")
            .arg("-q")
            .arg(&local_archive)
            .arg(&remote_spec)
            .status()
            .await
            .with_context(|| {
                format!(
                    "failed to execute scp: {} -> {}",
                    local_archive.display(),
                    remote_spec
                )
            })?;
        if !status.success() {
            let _ = tokio::fs::remove_dir_all(&local_staging).await;
            let _ = tokio::fs::remove_file(&local_archive).await;
            bail!("batch upload failed via scp; check scp output above");
        }

        on_progress(UploadBatchProgress {
            phase: UploadPhase::Finalizing,
            done_objects: total_objects,
            total_objects,
            done_bytes: total_bytes,
            total_bytes,
        });

        let finalize_script = format!(
            "set -e\n\
             objects_dir={objects_dir}\n\
             incoming_dir={incoming_dir}\n\
             incoming_archive={incoming_archive}\n\
             mkdir -p \"$incoming_dir\"\n\
             if ! command -v tar >/dev/null 2>&1; then\n\
               echo \"missing tar on remote host\" >&2\n\
               exit 1\n\
             fi\n\
             tar -xzf \"$incoming_archive\" -C \"$incoming_dir\"\n\
             rm -f \"$incoming_archive\"\n\
             if [ -d \"$incoming_dir\" ]; then\n\
               for f in \"$incoming_dir\"/*; do\n\
                 [ -e \"$f\" ] || continue\n\
                 base=${{f##*/}}\n\
                 final=\"$objects_dir/$base\"\n\
                 if [ -f \"$final\" ]; then\n\
                   rm -f \"$f\"\n\
                 else\n\
                   mv \"$f\" \"$final\"\n\
                 fi\n\
               done\n\
               rmdir \"$incoming_dir\" 2>/dev/null || true\n\
            fi",
            objects_dir = shell_quote(&self.objects_dir()),
            incoming_dir = shell_quote(&remote_incoming),
            incoming_archive = shell_quote(&remote_archive)
        );
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(finalize_script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            let _ = tokio::fs::remove_dir_all(&local_staging).await;
            bail!(
                "failed to finalize remote batch objects: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        tokio::fs::remove_dir_all(&local_staging)
            .await
            .with_context(|| {
                format!(
                    "failed to clean local staging directory: {}",
                    local_staging.display()
                )
            })?;
        tokio::fs::remove_file(&local_archive)
            .await
            .with_context(|| {
                format!(
                    "failed to remove local archive: {}",
                    local_archive.display()
                )
            })?;

        on_progress(UploadBatchProgress {
            phase: UploadPhase::Completed,
            done_objects: total_objects,
            total_objects,
            done_bytes: total_bytes,
            total_bytes,
        });

        Ok(())
    }

    pub async fn upload_index_db(&self, local_db_path: &Path) -> Result<()> {
        if !local_db_path.is_file() {
            bail!(
                "local index.db does not exist or is not a file: {}",
                local_db_path.display()
            );
        }

        let batch_token = format!("{}-{}", std::process::id(), now_unix_nanos());
        let local_staging = std::env::temp_dir().join(format!("brm-db-staging-{}", batch_token));
        let local_archive = std::env::temp_dir().join(format!("brm-db-{}.tar.gz", batch_token));

        tokio::fs::create_dir_all(&local_staging)
            .await
            .with_context(|| {
                format!(
                    "failed to create local db staging directory: {}",
                    local_staging.display()
                )
            })?;

        let staged_db_path = local_staging.join("index.db");
        tokio::fs::copy(local_db_path, &staged_db_path)
            .await
            .with_context(|| {
                format!(
                    "failed to stage index.db for upload: {} -> {}",
                    local_db_path.display(),
                    staged_db_path.display()
                )
            })?;
        create_tar_gz_archive(&local_staging, &local_archive).await?;

        let remote_incoming = format!(
            "{}/.incoming-{}-{}",
            self.db_dir(),
            std::process::id(),
            now_unix_nanos()
        );
        self.ensure_remote_dir(&remote_incoming).await?;
        let remote_archive = format!("{}.tar.gz", remote_incoming);

        let remote_spec = format!(
            "{}:{}",
            self.target,
            escape_for_scp_remote_path(&remote_archive)
        );
        let status = Command::new("scp")
            .arg("-q")
            .arg(&local_archive)
            .arg(&remote_spec)
            .status()
            .await
            .with_context(|| {
                format!(
                    "failed to upload index.db archive via scp: {} -> {}",
                    local_archive.display(),
                    remote_spec
                )
            })?;
        if !status.success() {
            let _ = tokio::fs::remove_dir_all(&local_staging).await;
            let _ = tokio::fs::remove_file(&local_archive).await;
            bail!("failed to upload index.db archive via scp; check scp output above");
        }

        let finalize_script = format!(
            "set -e\n\
             db_dir={db_dir}\n\
             final_db={final_db}\n\
             incoming_dir={incoming_dir}\n\
             incoming_archive={incoming_archive}\n\
             mkdir -p \"$db_dir\" \"$incoming_dir\"\n\
             if ! command -v tar >/dev/null 2>&1; then\n\
               echo \"missing tar on remote host\" >&2\n\
               exit 1\n\
             fi\n\
             tar -xzf \"$incoming_archive\" -C \"$incoming_dir\"\n\
             rm -f \"$incoming_archive\"\n\
             if [ ! -f \"$incoming_dir/index.db\" ]; then\n\
               echo \"index.db is missing in uploaded archive\" >&2\n\
               exit 1\n\
             fi\n\
             mv -f \"$incoming_dir/index.db\" \"$final_db\"\n\
             rmdir \"$incoming_dir\" 2>/dev/null || true\n",
            db_dir = shell_quote(&self.db_dir()),
            final_db = shell_quote(&self.remote_index_db_path()),
            incoming_dir = shell_quote(&remote_incoming),
            incoming_archive = shell_quote(&remote_archive),
        );
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(finalize_script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            let _ = tokio::fs::remove_dir_all(&local_staging).await;
            let _ = tokio::fs::remove_file(&local_archive).await;
            bail!(
                "failed to finalize uploaded index.db on remote: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        tokio::fs::remove_dir_all(&local_staging)
            .await
            .with_context(|| {
                format!(
                    "failed to clean local db staging directory: {}",
                    local_staging.display()
                )
            })?;
        tokio::fs::remove_file(&local_archive)
            .await
            .with_context(|| {
                format!(
                    "failed to remove local db archive: {}",
                    local_archive.display()
                )
            })?;

        Ok(())
    }

    pub async fn delete_object(&self, hash: &str) -> Result<()> {
        let path = self.object_path(hash);
        let script = format!("rm -f {}", shell_quote(&path));
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            bail!(
                "failed to delete remote object: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    pub async fn download_object(
        &self,
        hash: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<()> {
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!("failed to create restore directory: {}", parent.display())
            })?;
        }

        if local_path.exists() && !overwrite {
            bail!(
                "restore target already exists; set overwrite=true to replace it: {}",
                local_path.display()
            );
        }

        let remote_path = self.object_path(hash);
        let remote_spec = format!(
            "{}:{}",
            self.target,
            escape_for_scp_remote_path(&remote_path)
        );
        let tmp_path = download_tmp_path(local_path);

        let output = Command::new("scp")
            .arg("-q")
            .arg(&remote_spec)
            .arg(&tmp_path)
            .output()
            .await
            .with_context(|| {
                format!(
                    "failed to execute scp download: {} -> {}",
                    remote_spec,
                    tmp_path.display()
                )
            })?;
        if !output.status.success() {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            bail!(
                "failed to download object via scp: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        if local_path.exists() {
            tokio::fs::remove_file(local_path).await.with_context(|| {
                format!(
                    "failed to remove existing target file: {}",
                    local_path.display()
                )
            })?;
        }
        tokio::fs::rename(&tmp_path, local_path)
            .await
            .with_context(|| format!("failed to write restored file: {}", local_path.display()))?;

        Ok(())
    }

    async fn remote_file_exists(&self, remote_path: &str) -> Result<bool> {
        let script = format!("test -f {}", shell_quote(remote_path));
        let status = Command::new("ssh")
            .arg(&self.target)
            .arg(script)
            .status()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        Ok(status.success())
    }

    async fn ensure_remote_dir(&self, remote_path: &str) -> Result<()> {
        let script = format!("mkdir -p {}", shell_quote(remote_path));
        let output = Command::new("ssh")
            .arg(&self.target)
            .arg(script)
            .output()
            .await
            .with_context(|| format!("failed to execute ssh: {}", self.target))?;
        if !output.status.success() {
            bail!(
                "failed to initialize remote directory: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    fn objects_dir(&self) -> String {
        format!("{}/objects", self.remote_root_path())
    }

    fn db_dir(&self) -> String {
        format!("{}/db", self.remote_root_path())
    }

    fn object_path(&self, hash: &str) -> String {
        format!("{}/{}", self.objects_dir(), hash)
    }

    fn remote_index_db_path(&self) -> String {
        format!("{}/index.db", self.db_dir())
    }

    fn remote_root_path(&self) -> String {
        if self.remote_root.starts_with('/') {
            return self.remote_root.clone();
        }
        if let Some(stripped) = self.remote_root.strip_prefix("~/") {
            return stripped.to_string();
        }
        self.remote_root.trim_start_matches("./").to_string()
    }
}

fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn download_tmp_path(target: &Path) -> PathBuf {
    let mut tmp = target.to_path_buf();
    let suffix = format!(".brm-downloading-{}", std::process::id());
    if let Some(name) = target.file_name() {
        let mut name = name.to_os_string();
        name.push(suffix);
        tmp.set_file_name(name);
    } else {
        tmp = PathBuf::from(format!("{}{}", target.display(), suffix));
    }
    tmp
}

fn escape_for_scp_remote_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(
            ch,
            ' ' | '\\' | '"' | '\'' | '$' | '`' | '!' | '&' | '(' | ')' | ';'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

async fn create_tar_gz_archive(staging_dir: &Path, archive_path: &Path) -> Result<()> {
    let output = Command::new("tar")
        .arg("-czf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging_dir)
        .arg(".")
        .output()
        .await
        .context("failed to run tar to create archive (make sure tar is installed locally)")?;
    if !output.status.success() {
        bail!(
            "failed to create upload archive: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_empty_and_single_quote() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn download_tmp_path_appends_suffix() {
        let target = PathBuf::from("/tmp/demo.txt");
        let tmp = download_tmp_path(&target);
        let tmp_name = tmp.file_name().expect("name").to_string_lossy();
        assert!(tmp_name.starts_with("demo.txt.brm-downloading-"));
        assert_eq!(
            tmp.parent().expect("parent"),
            target.parent().expect("parent")
        );
    }

    #[test]
    fn scp_remote_path_escapes_special_characters() {
        let escaped = escape_for_scp_remote_path("~/backup dir/a'b\"c$(x)!&;`");
        assert_eq!(escaped, "~/backup\\ dir/a\\'b\\\"c\\$\\(x\\)\\!\\&\\;\\`");
    }

    #[test]
    fn remote_root_path_normalizes_relative_paths() {
        let client = RemoteClient::new("user@host".to_string(), ".backup-recent".to_string());
        assert_eq!(client.remote_root_path(), ".backup-recent");

        let client = RemoteClient::new("user@host".to_string(), "./nested".to_string());
        assert_eq!(client.remote_root_path(), "nested");

        let client = RemoteClient::new("user@host".to_string(), "/abs/path".to_string());
        assert_eq!(client.remote_root_path(), "/abs/path");

        let client = RemoteClient::new("user@host".to_string(), "~/already".to_string());
        assert_eq!(client.remote_root_path(), "already");
    }

    #[test]
    fn remote_paths_include_objects_and_db_targets() {
        let client = RemoteClient::new("user@host".to_string(), "./backup-root".to_string());
        assert_eq!(client.objects_dir(), "backup-root/objects");
        assert_eq!(client.db_dir(), "backup-root/db");
        assert_eq!(client.remote_index_db_path(), "backup-root/db/index.db");
    }
}
