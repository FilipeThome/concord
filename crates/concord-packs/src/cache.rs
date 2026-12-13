use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Largest file `import_from` reads. A grammar is a few hundred kilobytes to
/// a few megabytes; the cap keeps a wrong directory from filling memory.
pub const MAX_PACK_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `^[0-9a-f]{64}$`. The hash is the file name inside the cache, so this is
/// what keeps a pin from naming a path outside it.
fn valid_sha256(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Pack files on disk, each named by the SHA-256 of its content.
///
/// The directory is shared by every clone of the repository's state and by
/// concurrent processes. Nothing read from it is trusted: the hash is
/// computed again on every read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// A cache in `dir`, by convention `<state dir>/languages`. The directory
    /// is created on the first insert.
    pub fn new(dir: impl Into<PathBuf>) -> Cache {
        Cache { dir: dir.into() }
    }

    /// The cache directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the file with this hash lives, whether or not it is there.
    /// Anything that is not 64 lowercase hex digits is refused.
    pub fn path(&self, sha: &str) -> Result<PathBuf> {
        if !valid_sha256(sha) {
            bail!("a pack file is named by 64 lowercase hex digits of SHA-256");
        }
        Ok(self.dir.join(sha))
    }

    /// The content with this hash, `None` when it is not cached. Content
    /// that no longer matches its name is an error, never returned.
    pub fn read(&self, sha: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path(sha)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read pack file {}", path.display()));
            }
        };
        let actual = sha256_hex(&bytes);
        if actual != sha {
            bail!(
                "pack file {} is corrupt: its SHA-256 is {actual}; run `concord lang sync`",
                path.display()
            );
        }
        Ok(Some(bytes))
    }

    /// Stores `bytes` under their hash and returns it.
    ///
    /// The content goes to a temporary file created exclusively in the same
    /// directory and is renamed into place, so a reader sees the whole file
    /// or none of it. A corrupt entry of the same name is replaced.
    pub fn insert(&self, bytes: &[u8]) -> Result<String> {
        let sha = sha256_hex(bytes);
        let path = self.path(&sha)?;
        // Already there and intact: leave it alone. A worker may have the
        // file open, and Windows refuses to rename over an open file.
        if matches!(self.read(&sha), Ok(Some(_))) {
            return Ok(sha);
        }
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let (temp, mut file) = self.create_temp()?;
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .map(|()| drop(file))
            .and_then(|()| fs::rename(&temp, &path));
        if let Err(e) = written {
            let _ = fs::remove_file(&temp);
            return Err(e).with_context(|| format!("cannot write pack file {}", path.display()));
        }
        Ok(sha)
    }

    /// Copies the file named `sha` from `dir` into the cache, for machines
    /// without network access. The file must hash to its name.
    pub fn import_from(&self, dir: &Path, sha: &str) -> Result<()> {
        // Validates the hash before it becomes part of a source path.
        self.path(sha)?;
        let source = dir.join(sha);
        let mut bytes = Vec::new();
        File::open(&source)
            .and_then(|file| file.take(MAX_PACK_FILE_BYTES + 1).read_to_end(&mut bytes))
            .with_context(|| format!("cannot read {}", source.display()))?;
        if bytes.len() as u64 > MAX_PACK_FILE_BYTES {
            bail!(
                "{} is larger than {MAX_PACK_FILE_BYTES} bytes",
                source.display()
            );
        }
        let actual = sha256_hex(&bytes);
        if actual != sha {
            bail!(
                "{} does not match its name: its SHA-256 is {actual}",
                source.display()
            );
        }
        self.insert(&bytes).map(|_| ())
    }

    /// A new, empty file in the cache directory that no other writer has.
    fn create_temp(&self) -> Result<(PathBuf, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let temp = self.dir.join(format!(".tmp-{}-{n}", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => return Ok((temp, file)),
                // Left behind by a process that had this id before.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot create {}", temp.display()));
                }
            }
        }
        Err(anyhow!(
            "cannot create a temporary file in {}",
            self.dir.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().join("languages"));
        (dir, cache)
    }

    #[test]
    fn what_is_inserted_is_read_back_under_its_sha256() {
        let (_dir, cache) = cache();
        let sha = cache.insert(b"abc").unwrap();
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(cache.read(&sha).unwrap().as_deref(), Some(&b"abc"[..]));
        assert_eq!(cache.path(&sha).unwrap(), cache.dir().join(&sha));
        // Inserting again is a no-op and leaves no temporary file behind.
        assert_eq!(cache.insert(b"abc").unwrap(), sha);
        let names: Vec<_> = fs::read_dir(cache.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [sha]);
    }

    #[test]
    fn a_hash_that_is_not_cached_reads_as_none() {
        let (_dir, cache) = cache();
        assert_eq!(cache.read(&sha256_hex(b"absent")).unwrap(), None);
    }

    #[test]
    fn a_flipped_byte_is_refused_on_read_and_repaired_by_insert() {
        let (_dir, cache) = cache();
        let sha = cache.insert(b"grammar bytes").unwrap();
        let path = cache.path(&sha).unwrap();
        fs::write(&path, b"grammar bytez").unwrap();
        let err = cache.read(&sha).unwrap_err().to_string();
        assert!(err.contains("corrupt"), "{err}");
        assert_eq!(cache.insert(b"grammar bytes").unwrap(), sha);
        assert_eq!(
            cache.read(&sha).unwrap().as_deref(),
            Some(&b"grammar bytes"[..])
        );
    }

    #[test]
    fn a_traversal_shaped_hash_is_refused() {
        let (dir, cache) = cache();
        fs::write(dir.path().join("secret"), b"x").unwrap();
        let upper = sha256_hex(b"abc").to_uppercase();
        let long = format!("{}0", sha256_hex(b"abc"));
        for sha in [
            "../secret",
            "..\\secret",
            "",
            ".",
            "/etc/passwd",
            "C:\\x",
            "a\0b",
            &upper,
            &long,
            &sha256_hex(b"abc")[..63],
        ] {
            assert!(cache.path(sha).is_err(), "{sha:?}");
            assert!(cache.read(sha).is_err(), "{sha:?}");
            assert!(cache.import_from(dir.path(), sha).is_err(), "{sha:?}");
        }
    }

    #[test]
    fn a_file_is_imported_by_hash_only_when_it_matches_its_name() {
        let (dir, cache) = cache();
        let offline = dir.path().join("offline");
        fs::create_dir(&offline).unwrap();
        let good = sha256_hex(b"tags query");
        fs::write(offline.join(&good), b"tags query").unwrap();
        cache.import_from(&offline, &good).unwrap();
        assert_eq!(
            cache.read(&good).unwrap().as_deref(),
            Some(&b"tags query"[..])
        );

        let wrong = sha256_hex(b"something else");
        fs::write(offline.join(&wrong), b"not that").unwrap();
        assert!(cache.import_from(&offline, &wrong).is_err());
        assert_eq!(cache.read(&wrong).unwrap(), None);

        let absent = sha256_hex(b"absent");
        assert!(cache.import_from(&offline, &absent).is_err());
    }
}
