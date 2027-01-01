//! Tiny atomic blob cache under the system temp directory
//! (`<temp>/rubik-solver`), used to persist generated solver tables.
//!
//! File format: 4-byte magic, u32 format version (LE), u64 payload length
//! (LE), then the payload. [`load`] rejects any mismatch — magic, version,
//! declared length, actual length, short read — with `None` (cache miss).

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::RwLock;

/// Magic every cached blob starts with.
pub const MAGIC: [u8; 4] = *b"RSP2";
/// Bump on any semantic change to a payload's derivation, even if the
/// payload length is unchanged: the cache key is magic + version + length,
/// NOT a content hash, so a stale-length semantic change would otherwise
/// silently reuse outdated tables.
const FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 16; // 4 magic + 4 version + 8 payload length

static TMP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Process-wide cache-root override (CLI `--data-dir`/`--tables-dir`).
static CACHE_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Override the cache root for the rest of the process; must be called
/// before the first solve (solvers resolve [`cache_dir`] lazily per
/// load/save).
pub fn set_cache_dir(dir: PathBuf) {
    *CACHE_ROOT.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// Cache root: `<system temp dir>/rubik-solver`, or [`set_cache_dir`]'s
/// value once set.
pub fn cache_dir() -> PathBuf {
    CACHE_ROOT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("rubik-solver"))
}

fn unique_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Reject cache names that could escape the cache directory: no drive
/// prefixes, no empty/`.`/.. path components (subdirectories themselves
/// are allowed, e.g. `twophase/tables.bin`).
fn validate_name(name: &str) -> io::Result<()> {
    let ok = !name.is_empty()
        && !name.contains(':')
        && name
            .split(['/', '\\'])
            .all(|c| !c.is_empty() && c != "." && c != "..");
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cache name {name:?}"),
        ))
    }
}

/// Atomically write `payload` (prefixed by the standard header) to `name`,
/// relative to [`cache_dir`]; `name` may contain subdirectories. Writes to
/// a unique temporary file first, then renames — readers never see a
/// half-written blob.
pub fn save(name: &str, payload: &[u8]) -> io::Result<()> {
    validate_name(name)?;
    let path = cache_dir().join(name);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob")
        .to_string();
    let tmp = path.with_file_name(format!("{}.{}.tmp", file_name, unique_suffix()));
    let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(payload);
    fs::write(&tmp, &bytes)?;
    // `fs::rename` replaces an existing destination on every supported
    // platform (MoveFileExW with MOVEFILE_REPLACE_EXISTING on Windows), so
    // no pre-remove is needed; readers only ever see a complete blob. If
    // the rename fails, clean up the temporary file best-effort instead of
    // leaking it in the cache directory.
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Read `name` and return the payload iff magic, version and lengths all
/// match; any mismatch or IO error yields `None` (cache miss).
pub fn load(name: &str, expected_magic: &[u8; 4], expected_len: usize) -> Option<Vec<u8>> {
    validate_name(name).ok()?;
    let bytes = fs::read(cache_dir().join(name)).ok()?;
    if bytes.len() < HEADER_LEN {
        return None;
    }
    if bytes[..4] != expected_magic[..] {
        return None;
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if version != FORMAT_VERSION {
        return None;
    }
    let len = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if len != expected_len as u64 || bytes.len() != HEADER_LEN + expected_len {
        return None;
    }
    Some(bytes[HEADER_LEN..].to_vec())
}

/// Delete the whole cache directory (best effort; missing dir is fine).
pub fn clear() -> io::Result<()> {
    match fs::remove_dir_all(cache_dir()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_name(tag: &str) -> String {
        format!("test-{tag}-{}.bin", unique_suffix())
    }

    #[test]
    fn roundtrip_preserves_payload() {
        let name = test_name("roundtrip");
        let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        save(&name, &payload).expect("save succeeds");
        assert_eq!(load(&name, &MAGIC, payload.len()), Some(payload.clone()));
        assert_eq!(
            load(&name, &MAGIC, payload.len() + 1),
            None,
            "wrong expected length is a miss"
        );
        assert_eq!(
            load(&name, b"XXXX", payload.len()),
            None,
            "wrong magic is a miss"
        );
        let _ = fs::remove_file(cache_dir().join(&name));
    }

    #[test]
    fn corrupted_header_is_rejected() {
        let name = test_name("corrupt");
        let payload = b"hello cache".to_vec();
        let path = cache_dir().join(&name);

        save(&name, &payload).expect("save succeeds");
        let mut bytes = fs::read(&path).expect("read back");
        bytes[0] = b'X'; // flip the magic
        fs::write(&path, &bytes).expect("rewrite");
        assert_eq!(load(&name, &MAGIC, payload.len()), None);

        fs::write(&path, b"RSP2").expect("truncate below header");
        assert_eq!(load(&name, &MAGIC, payload.len()), None);

        save(&name, &payload).expect("resave");
        let mut bytes = fs::read(&path).expect("read back");
        bytes.pop(); // short payload
        fs::write(&path, &bytes).expect("rewrite");
        assert_eq!(load(&name, &MAGIC, payload.len()), None);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn traversal_names_are_rejected() {
        let payload = b"x".to_vec();
        for bad in [
            "../escape.bin",
            "a/../../escape.bin",
            "a\\..\\escape.bin",
            "..",
            ".",
            "a//b",
            "",
            "C:evil.bin",
            "sub/../x.bin",
        ] {
            assert!(save(bad, &payload).is_err(), "save must reject {bad:?}");
            assert!(load(bad, &MAGIC, 1).is_none(), "load must reject {bad:?}");
        }
        // Subdirectories stay legal (the twophase cache uses one).
        assert!(save("subdir-ok/inner.bin", &payload).is_ok());
        assert_eq!(load("subdir-ok/inner.bin", &MAGIC, 1), Some(payload));
        let _ = fs::remove_file(cache_dir().join("subdir-ok/inner.bin"));
        let _ = fs::remove_dir(cache_dir().join("subdir-ok"));
    }

    #[test]
    fn cache_lives_under_the_system_temp_dir() {
        let dir = cache_dir();
        assert!(dir.is_absolute(), "cache dir must be absolute");
        assert!(
            dir.starts_with(std::env::temp_dir()),
            "cache dir {dir:?} must sit under {:?}",
            std::env::temp_dir()
        );
    }
}
