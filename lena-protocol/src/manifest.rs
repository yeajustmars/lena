//! Pre-processing manifest schema, streaming atomic I/O, and cross-platform relative path
//! normalization shared between `lena-core`, `lena-cli`, and language adapters.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Current `AdapterManifest` schema version.
pub const MANIFEST_VERSION: u32 = 1;

const fn default_manifest_version() -> u32 {
    MANIFEST_VERSION
}

/// A single source file queued for an adapter invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// Disk path the adapter should open and read.
    pub path: String,
    /// Normalized POSIX relative path (forward slashes, no leading `./`) used for
    /// `:location/file`, logical module derivation, and checkpoint keys.
    pub rel_path: String,
    /// File size in bytes at pre-scan time.
    pub bytes: u64,
    /// 32-character lowercase hexadecimal 128-bit FNV-1a content fingerprint.
    pub content_hash: String,
}

/// An existing internal symbol hydrated from `MesoDB` so incremental and `--resume` runs can
/// resolve cross-file calls to unchanged files without emitting false external stubs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeededSymbol {
    pub fqsn: String,
    pub name: String,
    pub module: String,
}

/// Ephemeral per-run manifest passed to official adapters via `--manifest <path>`.
#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    pub adapter: String,
    pub target_dir: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub total_discovered_files: usize,
    #[serde(default)]
    pub skipped_unchanged_files: usize,
    #[serde(default)]
    pub seeded_symbols: Vec<SeededSymbol>,
}

impl AdapterManifest {
    /// Stream-reads an [`AdapterManifest`] from `path` via [`BufReader`] without loading the raw
    /// JSON file into a giant intermediate `String`.
    ///
    /// # Errors
    /// Returns an I/O error if opening the file fails or if JSON deserialization fails
    /// (`io::ErrorKind::InvalidData`).
    pub fn read_from_path(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        serde_json::from_reader(reader)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Atomically stream-writes this [`AdapterManifest`] to `path` via a sibling `.tmp` file
    /// followed by `fs::rename`.
    ///
    /// # Errors
    /// Returns any filesystem creation, serialization, flush, or rename error.
    pub fn write_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let mut tmp_name = path
            .file_name()
            .map_or_else(|| OsString::from("manifest"), OsStr::to_os_string);
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp_path = path.with_file_name(tmp_name);

        let write_result = (|| -> io::Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, self).map_err(io::Error::other)?;
            writer.flush()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }
}

fn clean_posix_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

/// Normalizes `file_path` relative to `target_root` as a forward-slash POSIX path stripped of
/// any leading `./`.
#[must_use]
pub fn normalize_rel_path(target_root: &Path, file_path: &Path) -> String {
    let stripped = file_path.strip_prefix(target_root).unwrap_or(file_path);
    let normalized = clean_posix_path(&stripped.to_string_lossy());
    let clean_root = clean_posix_path(&target_root.to_string_lossy());
    let trimmed_root = clean_root.trim_end_matches('/');

    if trimmed_root.is_empty() || trimmed_root == "." {
        return normalized;
    }

    if let Some(rest) = normalized
        .strip_prefix(trimmed_root)
        .and_then(|after_root| after_root.strip_prefix('/'))
    {
        return rest.to_string();
    }

    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_manifest_streaming_atomic_roundtrip() {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lena-protocol-manifest-test-{}-{seq}",
            std::process::id()
        ));
        let path = dir.join("manifest-rust.json");

        let manifest = AdapterManifest {
            version: MANIFEST_VERSION,
            adapter: "rust".to_string(),
            target_dir: "/workspace/demo".to_string(),
            files: vec![
                ManifestFile {
                    path: "/workspace/demo/src/lib.rs".to_string(),
                    rel_path: "src/lib.rs".to_string(),
                    bytes: 4096,
                    content_hash: "0123456789abcdef0123456789abcdef".to_string(),
                },
                ManifestFile {
                    path: "/workspace/demo/src/main.rs".to_string(),
                    rel_path: "src/main.rs".to_string(),
                    bytes: 1024,
                    content_hash: "fedcba9876543210fedcba9876543210".to_string(),
                },
            ],
            total_bytes: 5120,
            total_discovered_files: 10,
            skipped_unchanged_files: 8,
            seeded_symbols: vec![SeededSymbol {
                fqsn: "rust:demo::helper".to_string(),
                name: "helper".to_string(),
                module: "demo".to_string(),
            }],
        };

        manifest
            .write_atomic(&path)
            .expect("atomic manifest write failed");

        // Ensure no sibling .tmp file remains
        let mut tmp_name = path.file_name().unwrap().to_os_string();
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        assert!(!path.with_file_name(tmp_name).exists());

        let loaded = AdapterManifest::read_from_path(&path).expect("manifest read failed");
        assert_eq!(loaded, manifest);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_normalize_rel_path_cross_platform() {
        assert_eq!(
            normalize_rel_path(Path::new("."), Path::new("./src/main.rs")),
            "src/main.rs"
        );
        assert_eq!(
            normalize_rel_path(Path::new("repo"), Path::new("repo/src/lib.rs")),
            "src/lib.rs"
        );
        assert_eq!(
            normalize_rel_path(Path::new("repo"), Path::new("./repo/src/lib.rs")),
            "src/lib.rs"
        );
        assert_eq!(
            normalize_rel_path(Path::new("repo"), Path::new(r"repo\pkg\worker.py")),
            "pkg/worker.py"
        );
        assert_eq!(
            normalize_rel_path(Path::new("/abs/root"), Path::new("/abs/root/a/b.go")),
            "a/b.go"
        );
    }
}
