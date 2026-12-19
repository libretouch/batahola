//! The speaker's master volume, kept across restarts.
//!
//! One number in a file under the daemon's state directory (systemd's
//! `StateDirectory=`, handed over as `$STATE_DIRECTORY`). Without it every
//! start, and so every boot, came up at the built-in default instead of the
//! level the device was left at.

use std::{
    io,
    path::{Path, PathBuf},
};

use batahola_core::Volume;

/// File name inside the state directory.
const FILE_NAME: &str = "master-volume";

/// Where the master volume is kept.
#[derive(Debug, Clone)]
pub struct VolumeStore {
    path: PathBuf,
}

impl VolumeStore {
    /// The store inside `state_dir`.
    #[must_use]
    pub fn in_dir(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(FILE_NAME),
        }
    }

    /// The store systemd's `StateDirectory=` provides, if it is set.
    #[must_use]
    pub fn from_environment() -> Option<Self> {
        let dir = std::env::var_os("STATE_DIRECTORY")?;
        // Several directories are colon-separated; the first is ours.
        let first = dir.to_string_lossy().split(':').next()?.to_owned();
        (!first.is_empty()).then(|| Self::in_dir(Path::new(&first)))
    }

    /// The saved volume, or `None` if there is none or it does not parse.
    #[must_use]
    pub fn load(&self) -> Option<Volume> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let value: f32 = text.trim().parse().ok()?;
        Volume::new(value).ok()
    }

    /// Save `volume`, replacing the file atomically so a power cut leaves
    /// either the old value or the new one, never a torn file.
    pub fn save(&self, volume: Volume) -> io::Result<()> {
        let temporary = self.path.with_extension("tmp");
        std::fs::write(&temporary, format!("{:.6}\n", volume.get()))?;
        std::fs::rename(&temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "batahola-volume-store-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_volume_loads_back() {
        let dir = scratch("roundtrip");
        let store = VolumeStore::in_dir(&dir);
        store.save(Volume::new(0.3).unwrap()).unwrap();
        let loaded = store.load().unwrap();
        assert!((loaded.get() - 0.3).abs() < 1e-6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nothing_saved_loads_as_none() {
        let dir = scratch("empty");
        assert!(VolumeStore::in_dir(&dir).load().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_corrupt_or_out_of_range_file_loads_as_none() {
        let dir = scratch("corrupt");
        let store = VolumeStore::in_dir(&dir);
        for text in ["loud", "1.5", "-0.1", ""] {
            std::fs::write(dir.join(FILE_NAME), text).unwrap();
            assert!(store.load().is_none(), "{text:?} should not load");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
