//! Which devices were used last, kept across restarts.
//!
//! BlueZ remembers every paired device but not when it was last here, and a
//! list of every phone that ever visited is no use to anyone choosing one.

use std::path::PathBuf;

const FILE_NAME: &str = "recent-devices";
/// More than are ever shown, so that unpairing one lets an older one return.
const KEPT: usize = 16;

/// Device addresses, the most recently used first.
#[derive(Debug, Clone, Default)]
pub struct Recent {
    addresses: Vec<String>,
    file: Option<PathBuf>,
}

impl Recent {
    /// The list in systemd's `$STATE_DIRECTORY`; without one it lasts only as
    /// long as the process.
    #[must_use]
    pub fn from_environment() -> Self {
        let dir = std::env::var_os("STATE_DIRECTORY").map(PathBuf::from);
        Self::load(dir.map(|dir| dir.join(FILE_NAME)))
    }

    fn load(file: Option<PathBuf>) -> Self {
        let text = file
            .as_ref()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .unwrap_or_default();
        Self {
            addresses: text.lines().take(KEPT).map(str::to_owned).collect(),
            file,
        }
    }

    /// Note that the device at `address` is in use now.
    pub fn touch(&mut self, address: &str) {
        if self.addresses.first().is_some_and(|first| first == address) {
            return;
        }
        self.addresses.retain(|known| known != address);
        self.addresses.insert(0, address.to_owned());
        self.addresses.truncate(KEPT);
        if let Some(file) = &self.file {
            let new = file.with_extension("new");
            if let Err(err) = std::fs::write(&new, self.addresses.join("\n"))
                .and_then(|()| std::fs::rename(&new, file))
            {
                tracing::warn!(%err, "cannot keep the list of recent devices");
            }
        }
    }

    /// Position in the list, 0 being the latest; a device never seen in use
    /// comes after all others.
    #[must_use]
    pub fn rank(&self, address: &str) -> usize {
        self.addresses
            .iter()
            .position(|known| known == address)
            .unwrap_or(usize::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("batahola-recent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = Some(dir.join(FILE_NAME));
        let mut recent = Recent::load(file.clone());
        for address in ["A", "B", "C", "A"] {
            recent.touch(address);
        }
        let recent = Recent::load(file);
        assert_eq!(recent.addresses, ["A", "C", "B"]);
        assert!(recent.rank("B") < recent.rank("never seen"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
