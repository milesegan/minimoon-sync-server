//! Persistent server identity used in Bonjour TXT records (`id`).

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

const SERVER_ID_FILE: &str = "server-id";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns the default app-data directory for persistent Sync Server state.
pub fn default_data_dir() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .context("no app-data folder on this system")?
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
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            if let Ok(id) = Uuid::parse_str(contents.trim()) {
                return Ok(id);
            }
            tracing::warn!(
                "invalid Bonjour server id in {}, generating a new one",
                path.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("can't read {}", path.display()));
        }
    }

    let id = Uuid::new_v4();
    if let Err(error) = write_atomically(&path, id.to_string().as_bytes()) {
        // Another instance starting concurrently may have written a valid id first.
        if let Ok(contents) = std::fs::read_to_string(&path) {
            if let Ok(existing) = Uuid::parse_str(contents.trim()) {
                return Ok(existing);
            }
        }
        return Err(error);
    }

    Ok(id)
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

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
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

    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error).with_context(|| format!("can't replace {}", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
