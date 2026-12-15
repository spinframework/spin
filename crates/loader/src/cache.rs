//! Cache for OCI registry entities.

use anyhow::{Context, Result, ensure};
use spin_common::fs::write_file_atomically_stream;
use spin_common::sha256::ContentDigest;

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::fs::{create_dir_all, write_file_atomically};

const CONFIG_DIR: &str = "spin";
const REGISTRY_CACHE_DIR: &str = "registry";
const MANIFESTS_DIR: &str = "manifests";
const WASM_DIR: &str = "wasm";
const DATA_DIR: &str = "data";
const WASM_MAGIC_NUMBER: [u8; 4] = [0, b'a', b's', b'm'];

/// Cache for registry entities.
#[derive(Debug)]
pub struct Cache {
    /// Root directory for the cache instance.
    root: PathBuf,
    /// Whether the cache directories have been checked to exist (and
    /// created if necessary).
    dirs_ensured_once: AtomicBool,
}

impl Cache {
    /// Create a new cache given an optional root directory.
    pub async fn new(root: Option<PathBuf>) -> Result<Self> {
        let root = match root {
            Some(root) => root,
            None => dirs::cache_dir()
                .context("cannot get cache directory")?
                .join(CONFIG_DIR),
        };
        let root = root.join(REGISTRY_CACHE_DIR);

        Ok(Self {
            root,
            dirs_ensured_once: AtomicBool::new(false),
        })
    }

    /// The manifests directory for the current cache.
    pub fn manifests_dir(&self) -> PathBuf {
        self.root.join(MANIFESTS_DIR)
    }

    /// The Wasm bytes directory for the current cache.
    fn wasm_dir(&self) -> PathBuf {
        self.root.join(WASM_DIR)
    }

    /// The data directory for the current cache.
    fn data_dir(&self) -> PathBuf {
        self.root.join(DATA_DIR)
    }

    /// Return the path to a wasm file given its digest.
    pub fn wasm_file(&self, digest: &ContentDigest) -> Result<PathBuf> {
        // Check the expected wasm directory first; else check the data directory as a fallback.
        // (Layers with unknown media types are currently saved to the data directory in client.pull())
        // This adds a bit of futureproofing for fetching wasm layers with different/updated media types
        // (see WASM_LAYER_MEDIA_TYPE, which is subject to change in future versions).
        let mut path = self.wasm_path(digest);
        if !path.exists() {
            path = self.data_path(digest);
            if !is_wasm(&path)? {
                anyhow::bail!("cached data for digest {digest} is not Wasm");
            }
        }
        ensure!(path.exists(), "cannot find wasm file for digest {digest}");
        Ok(path)
    }

    /// Return the path to a data file given its digest.
    pub fn data_file(&self, digest: &ContentDigest) -> Result<PathBuf> {
        let path = self.data_path(digest);
        ensure!(path.exists(), "cannot find data file for digest {digest}");
        Ok(path)
    }

    /// Write the contents in the cache's wasm directory.
    pub async fn write_wasm(&self, bytes: impl AsRef<[u8]>, digest: &ContentDigest) -> Result<()> {
        self.ensure_dirs().await?;
        write_file_atomically(&self.wasm_path(digest), bytes.as_ref()).await?;
        Ok(())
    }

    /// Write the contents in the cache's wasm directory.
    pub async fn write_wasm_stream(
        &self,
        bytes: impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
        digest: &ContentDigest,
    ) -> Result<()> {
        self.ensure_dirs().await?;
        write_file_atomically_stream(&self.wasm_path(digest), bytes).await?;
        Ok(())
    }

    /// Write the contents in the cache's data directory.
    pub async fn write_data(&self, bytes: impl AsRef<[u8]>, digest: &ContentDigest) -> Result<()> {
        self.ensure_dirs().await?;
        write_file_atomically(&self.data_path(digest), bytes.as_ref()).await?;
        Ok(())
    }

    /// Write the contents in the cache's data directory.
    pub async fn write_data_stream(
        &self,
        bytes: impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
        digest: &ContentDigest,
    ) -> Result<()> {
        self.ensure_dirs().await?;
        write_file_atomically_stream(&self.data_path(digest), bytes).await?;
        Ok(())
    }

    /// The path of contents in the cache's wasm directory, which may or may not exist.
    pub fn wasm_path(&self, digest: &ContentDigest) -> PathBuf {
        self.wasm_dir().join(digest.safe_name().as_ref())
    }

    /// The path of contents in the cache's wasm directory, which may or may not exist.
    pub fn data_path(&self, digest: &ContentDigest) -> PathBuf {
        self.data_dir().join(digest.safe_name().as_ref())
    }

    /// Ensure the expected configuration directories are found in the root.
    ///
    /// ```text
    /// └── <configuration-root>
    ///     └── registry
    ///             └──manifests
    ///             └──wasm
    ///             └──data
    /// ```
    pub async fn ensure_dirs(&self) -> Result<()> {
        tracing::debug!("using cache root directory {}", self.root.display());

        // We don't care about ordering as this function is idempotent -
        // we are using an Atomic only for interior mutability.
        if self.dirs_ensured_once.load(Ordering::Relaxed) {
            return Ok(());
        }

        let root = &self.root;

        let p = root.join(MANIFESTS_DIR);
        if !p.is_dir() {
            create_dir_all(&p).await.with_context(|| {
                format!("failed to create manifests directory `{}`", p.display())
            })?;
        }

        let p = root.join(WASM_DIR);
        if !p.is_dir() {
            create_dir_all(&p)
                .await
                .with_context(|| format!("failed to create wasm directory `{}`", p.display()))?;
        }

        let p = root.join(DATA_DIR);
        if !p.is_dir() {
            create_dir_all(&p)
                .await
                .with_context(|| format!("failed to create assets directory `{}`", p.display()))?;
        }

        self.dirs_ensured_once.store(true, Ordering::Relaxed);

        Ok(())
    }

    /// Places a file alongside an OCI archive data file path to indicate that
    /// the archive has not yet been unpacked.
    /// This allows a puller to distinguish the case of "we pulled the
    /// archive and unpacked it and now everything is in the cache" from
    /// "we pulled the archive but something went wrong while unpacking so
    /// please re-unpack even though the archive itself is present in the cache."
    ///
    /// Call [Cache::unmark_archive_pending] to remove the mark once
    /// processing is complete and the cache contents can be relied on.
    pub async fn mark_archive_pending(&self, digest: &ContentDigest) -> Result<()> {
        self.ensure_dirs().await?;
        let guard_path = self.pending_path(digest);
        tokio::fs::write(&guard_path, b"processing incomplete").await?;
        Ok(())
    }

    /// Removes the "archive pending" guard file - see [Cache::mark_archive_pending].
    pub async fn unmark_archive_pending(&self, digest: &ContentDigest) -> Result<()> {
        let guard_path = self.pending_path(digest);
        match tokio::fs::remove_file(&guard_path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == tokio::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Indicates if the cache entry has an "archive pending" guard file - see
    /// [Cache::mark_archive_pending].
    pub fn is_archive_pending(&self, digest: &ContentDigest) -> bool {
        let guard_path = self.pending_path(digest);
        guard_path.exists()
    }

    fn pending_path(&self, digest: &ContentDigest) -> PathBuf {
        self.data_path(digest)
            .with_added_extension("archive-pending")
    }
}

fn is_wasm(path: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Read;

    let mut buf = [0; 4];
    let mut file = std::fs::File::open(path)?;
    match file.read_exact(&mut buf) {
        Ok(()) => Ok(buf == WASM_MAGIC_NUMBER),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn accepts_prefixed_digests() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let cache = Cache::new(Some(temp_dir.path().to_owned())).await?;

        let wasm = "Wasm".as_bytes();
        let digest = ContentDigest::from_content(wasm);
        cache.write_wasm(wasm, &digest).await?;
        assert_eq!(wasm, std::fs::read(cache.wasm_path(&digest))?);

        let data = "hello".as_bytes();
        let digest = ContentDigest::from_content(data);
        cache.write_data(data, &digest).await?;
        assert_eq!(data, std::fs::read(cache.data_path(&digest))?);

        Ok(())
    }

    #[tokio::test]
    async fn writes_leave_no_temporary_files() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let cache = Cache::new(Some(temp_dir.path().to_owned())).await?;

        let wasm = "Wasm".as_bytes();
        let digest = ContentDigest::from_content(wasm);
        // Writing the same content again replaces it in place.
        cache.write_wasm(wasm, &digest).await?;
        cache.write_wasm(wasm, &digest).await?;
        assert_eq!(wasm, std::fs::read(cache.wasm_file(&digest)?)?);
        assert_eq!(std::fs::read_dir(cache.wasm_dir())?.count(), 1);

        // The file gets the mode `std::fs::write` would give it, not 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let reference = temp_dir.path().join("reference");
            std::fs::write(&reference, b"")?;
            let expected = std::fs::metadata(&reference)?.permissions().mode();
            let actual = std::fs::metadata(cache.wasm_path(&digest))?
                .permissions()
                .mode();
            assert_eq!(actual, expected);
        }

        Ok(())
    }
}
