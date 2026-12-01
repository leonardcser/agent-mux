//! The state directory and its JSON files. Each file has a lock next to it,
//! so the daemon, sidebars and commands that change it take turns.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Where agent-mux keeps its state: `$AGENT_MUX_STATE_DIR`, else
/// `~/.local/state/agent-mux`.
pub fn state_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("AGENT_MUX_STATE_DIR") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/state/agent-mux")
}

/// The value in the file at `path`, or none when it is missing or invalid.
pub fn load<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Replaces `path` atomically: readers see the old or the new file, never a
/// partial one. It skips fsync, which would stall the sidebar on every
/// selection change; a power loss can lose only the latest write.
pub fn save<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .context("state file has no parent directory")?;
    fs::create_dir_all(parent).context("create state dir")?;
    let data = serde_json::to_vec_pretty(value).context("encode state")?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp_path = parent.join(format!(".{file_name}-{}.tmp", std::process::id()));
    File::create(&tmp_path)
        .and_then(|mut tmp| tmp.write_all(&data))
        .context("write tmp state")?;
    fs::rename(&tmp_path, path).context("rename state")?;
    Ok(())
}

/// Holds the lock of the file at `path` until it is dropped.
pub fn lock(path: &Path) -> Result<File> {
    let path = path.with_extension("lock");
    fs::create_dir_all(
        path.parent()
            .context("state file has no parent directory")?,
    )
    .context("create state dir")?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .context("open state lock")?;
    file.lock_exclusive().context("lock state")?;
    Ok(file)
}

/// Changes the value in the file at `path` under its lock, a default one
/// when the file is missing, and writes it back when `f` changed it.
/// Returns the value after `f`, and what `f` returned.
pub fn update<T, R>(path: &Path, f: impl FnOnce(&mut T) -> R) -> Result<(T, R)>
where
    T: Serialize + DeserializeOwned + Default + Clone + PartialEq,
{
    let _lock = lock(path)?;
    let mut value: T = load(path).unwrap_or_default();
    let previous = value.clone();
    let result = f(&mut value);
    if value != previous {
        save(path, &value)?;
    }
    Ok((value, result))
}

/// For `skip_serializing_if`: whether a field has its default value.
pub fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_writes_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("count.json");
        let (value, ()) = update(&path, |count: &mut u32| *count += 1).unwrap();
        assert_eq!(value, 1);
        assert_eq!(load::<u32>(&path), Some(1));
        std::fs::remove_file(&path).unwrap();
        update(&path, |_: &mut u32| {}).unwrap();
        assert!(!path.exists());
    }
}
