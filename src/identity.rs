//! Persistent server identity used in Bonjour TXT records (`id`).

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

const SERVER_ID_FILE: &str = "server-id";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns the default machine-local app-data directory for persistent Sync Server state.
///
/// Uses `dirs::data_local_dir()` so Windows roaming profiles do not copy one machine's
/// server UUID onto another PC (macOS and Linux map to the same app-data root as `data_dir()`).
pub fn default_data_dir() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("no local app-data folder on this system")?
        .join("com.plastaq.sync-server")
        .join("sync-server"))
}

/// Returns the path where the persistent server UUID is stored inside `data_dir`.
pub fn server_id_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SERVER_ID_FILE)
}

/// Loads the persisted server UUID from `data_dir`, creating and saving one if missing or invalid.
pub fn load_or_create_server_id(data_dir: &Path) -> Result<Uuid> {
    let path = server_id_path(data_dir);
    let replace_existing = match std::fs::read(&path) {
        Ok(bytes) => {
            if let Some(id) = parse_server_id(&bytes) {
                return Ok(id);
            }
            tracing::warn!(
                "invalid Bonjour server id in {}, generating a new one",
                path.display()
            );
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| format!("can't read {}", path.display()));
        }
    };

    let id = Uuid::new_v4();
    match persist_server_id(&path, id.to_string().as_bytes(), replace_existing) {
        Ok(PersistOutcome::Written) => Ok(id),
        Ok(PersistOutcome::AlreadyExists) => {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Some(existing) = parse_server_id(&bytes) {
                    return Ok(existing);
                }
            }
            // The winning file disappeared or was corrupt; overwrite atomically.
            persist_server_id(&path, id.to_string().as_bytes(), true)?;
            Ok(id)
        }
        Err(error) => {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Some(existing) = parse_server_id(&bytes) {
                    return Ok(existing);
                }
            }
            Err(error)
        }
    }
}

fn parse_server_id(bytes: &[u8]) -> Option<Uuid> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|contents| Uuid::parse_str(contents.trim()).ok())
}

/// Resolves the server UUID to advertise, falling back to an ephemeral UUID on persistence error.
pub(crate) fn resolve_server_id(configured_id: Option<Uuid>, data_dir: Option<&Path>) -> Uuid {
    if let Some(id) = configured_id {
        return id;
    }

    let dir = match data_dir {
        Some(dir) => Ok(dir.to_path_buf()),
        None => default_data_dir(),
    };

    match dir.and_then(|dir| load_or_create_server_id(&dir)) {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!("could not persist Bonjour server id, using a temporary id: {error:#}");
            Uuid::new_v4()
        }
    }
}

enum PersistOutcome {
    Written,
    AlreadyExists,
}

fn persist_server_id(path: &Path, bytes: &[u8], replace_existing: bool) -> Result<PersistOutcome> {
    let dir = path.parent().context("server id path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(
        ".{}.tmp-{}-{seq}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(SERVER_ID_FILE),
        std::process::id()
    ));

    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&temp)
            .with_context(|| format!("can't write {}", temp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }

    if !replace_existing {
        match std::fs::hard_link(&temp, path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&temp);
                return Ok(PersistOutcome::Written);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&temp);
                return Ok(PersistOutcome::AlreadyExists);
            }
            Err(_) => {
                // Fall back to atomic rename on filesystems without hard-link support.
            }
        }
    }

    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error).with_context(|| format!("can't replace {}", path.display()));
    }

    Ok(PersistOutcome::Written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn round_trips_and_keeps_the_server_id() {
        let dir = tempfile::tempdir().unwrap();
        let created = load_or_create_server_id(dir.path()).unwrap();
        let loaded = load_or_create_server_id(dir.path()).unwrap();
        assert_eq!(created, loaded);
    }

    #[test]
    fn reads_trimmed_server_id_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let expected = Uuid::new_v4();
        std::fs::write(server_id_path(dir.path()), format!("  {expected}\n")).unwrap();

        let loaded = load_or_create_server_id(dir.path()).unwrap();
        assert_eq!(loaded, expected);
    }

    #[test]
    fn regenerates_corrupt_server_id_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(server_id_path(dir.path()), b"not-a-uuid").unwrap();

        let regenerated = load_or_create_server_id(dir.path()).unwrap();
        let loaded = load_or_create_server_id(dir.path()).unwrap();
        assert_eq!(regenerated, loaded);
    }

    #[test]
    fn regenerates_non_utf8_corrupt_server_id_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(server_id_path(dir.path()), [0xff, 0xfe, 0x00]).unwrap();

        let regenerated = load_or_create_server_id(dir.path()).unwrap();
        let loaded = load_or_create_server_id(dir.path()).unwrap();
        assert_eq!(regenerated, loaded);
    }

    #[test]
    fn concurrent_creation_returns_single_server_id() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let path = dir.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                load_or_create_server_id(&path).unwrap()
            }));
        }

        let ids: Vec<Uuid> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = ids[0];
        assert!(ids.iter().all(|id| *id == first));
        assert_eq!(load_or_create_server_id(dir.path()).unwrap(), first);
    }

    #[test]
    fn resolve_server_id_prefers_configured_id() {
        let dir = tempfile::tempdir().unwrap();
        let expected = Uuid::new_v4();

        let resolved = resolve_server_id(Some(expected), Some(dir.path()));
        assert_eq!(resolved, expected);
        assert!(!server_id_path(dir.path()).exists());
    }

    #[test]
    fn resolve_server_id_falls_back_when_persistence_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file_instead_of_dir = dir.path().join("blocked");
        std::fs::write(&file_instead_of_dir, b"file").unwrap();

        let resolved = resolve_server_id(None, Some(&file_instead_of_dir));
        assert_eq!(resolved.get_version_num(), 4);
    }
}
