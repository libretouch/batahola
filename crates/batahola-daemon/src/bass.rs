//! The bass setting: a user bass cut in whole steps from 0 (flat) to -9.
//!
//! The cut is a blend of the signal with a copy through a fixed low shelf
//! (-12 dB at the lowest frequencies), done by a filter-chain in front of the
//! speaker (`[sink] filter`): a mixer named `bass` takes the dry signal on its
//! first input and the shelved one on its second. The setting picks the
//! weight of the shelved copy; a change glides there in a few short steps so
//! it does not click.
//!
//! The setting is kept in a file under the daemon's state directory, next to
//! the master volume.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Flat.
pub const BASS_MAX: i32 = 0;
/// The strongest cut.
pub const BASS_MIN: i32 = -9;

/// Weight of the shelved copy for each setting, 0 down to -9: about 1.1 dB
/// of cut at the lowest frequencies per step.
const WEIGHTS: [f32; 10] = [0.0, 0.16, 0.30, 0.43, 0.55, 0.64, 0.72, 0.82, 0.88, 0.95];

/// The filter-chain controls the weight goes to.
const DRY: &str = "bass:Gain 1";
const SHELVED: &str = "bass:Gain 2";

/// How a change glides from the old weight to the new one.
pub const RAMP_STEPS: u32 = 4;
pub const RAMP_STEP: Duration = Duration::from_millis(10);

/// Clamp a requested setting into range.
#[must_use]
pub fn clamp(level: i32) -> i32 {
    level.clamp(BASS_MIN, BASS_MAX)
}

/// The shelved copy's weight for a setting (clamped into range).
#[must_use]
pub fn weight(level: i32) -> f32 {
    WEIGHTS[clamp(level).unsigned_abs() as usize]
}

/// The filter controls for a weight: the dry signal at `1 - w`, the shelved
/// copy at `w`.
#[must_use]
pub fn controls(weight: f32) -> Vec<(String, f32)> {
    vec![(DRY.to_owned(), 1.0 - weight), (SHELVED.to_owned(), weight)]
}

/// The weights a change from `from` to `to` steps through, ending at `to`.
#[must_use]
pub fn ramp(from: f32, to: f32) -> Vec<f32> {
    (1..=RAMP_STEPS)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let t = i as f32 / RAMP_STEPS as f32;
            from + (to - from) * t
        })
        .collect()
}

/// File name inside the state directory.
const FILE_NAME: &str = "bass";

/// Where the bass setting is kept.
#[derive(Debug, Clone)]
pub struct BassStore {
    path: PathBuf,
}

impl BassStore {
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
        let first = dir.to_string_lossy().split(':').next()?.to_owned();
        (!first.is_empty()).then(|| Self::in_dir(Path::new(&first)))
    }

    /// The saved setting, or `None` if there is none or it is not a setting.
    #[must_use]
    pub fn load(&self) -> Option<i32> {
        let level: i32 = std::fs::read_to_string(&self.path)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (BASS_MIN..=BASS_MAX).contains(&level).then_some(level)
    }

    /// Save `level`, replacing the file atomically.
    pub fn save(&self, level: i32) -> io::Result<()> {
        let temporary = self.path.with_extension("tmp");
        std::fs::write(&temporary, format!("{level}\n"))?;
        std::fs::rename(&temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_leaves_the_signal_dry() {
        assert_eq!(
            controls(weight(0)),
            vec![(DRY.to_owned(), 1.0), (SHELVED.to_owned(), 0.0)]
        );
    }

    #[test]
    fn the_weight_grows_with_every_step_down() {
        let weights: Vec<f32> = (BASS_MIN..=BASS_MAX).rev().map(weight).collect();
        assert!(weights.windows(2).all(|w| w[1] > w[0]), "{weights:?}");
        assert!((weight(BASS_MIN) - 0.95).abs() < 1e-6);
    }

    #[test]
    fn out_of_range_settings_are_clamped() {
        assert_eq!(clamp(-20), BASS_MIN);
        assert_eq!(clamp(3), BASS_MAX);
        assert!((weight(5) - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_ramp_ends_on_the_target() {
        let steps = ramp(0.0, 0.95);
        assert_eq!(steps.len(), RAMP_STEPS as usize);
        assert!((steps[steps.len() - 1] - 0.95).abs() < 1e-6);
        assert!(steps.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn a_saved_setting_loads_back_and_junk_does_not() {
        let dir = std::env::temp_dir().join(format!("batahola-bass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = BassStore::in_dir(&dir);
        assert!(store.load().is_none());
        store.save(-4).unwrap();
        assert_eq!(store.load(), Some(-4));
        for text in ["loud", "-10", "1", ""] {
            std::fs::write(dir.join(FILE_NAME), text).unwrap();
            assert!(store.load().is_none(), "{text:?} should not load");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
