use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

pub async fn sha256_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("failed to open file: {}", path.display()))?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 1024 * 64];

    loop {
        let n = file
            .read(&mut buf)
            .await
            .with_context(|| format!("failed to read file: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("brm-hash-{name}-{}-{ts}.txt", std::process::id()))
    }

    #[tokio::test]
    async fn sha256_matches_known_digest() {
        let path = temp_file("known");
        tokio::fs::write(&path, "abc").await.expect("write");

        let digest = sha256_file(&path).await.expect("hash");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn sha256_empty_file_is_stable() {
        let path = temp_file("empty");
        tokio::fs::write(&path, "").await.expect("write");

        let digest = sha256_file(&path).await.expect("hash");
        assert_eq!(
            digest,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let _ = tokio::fs::remove_file(path).await;
    }
}
