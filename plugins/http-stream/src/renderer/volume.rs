//! The device's volume, which the daemon keeps.

use batahola_ipc::proxy::ControlProxy;
use futures_util::StreamExt as _;
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Volume {
    /// 0 to 100.
    pub level: u8,
    pub muted: bool,
}

#[derive(Debug, Clone)]
pub struct VolumeControl {
    control: ControlProxy<'static>,
    pub state: watch::Receiver<Volume>,
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn percent(volume: f64) -> u8 {
    (volume.clamp(0.0, 1.0) * 100.0).round() as u8
}

impl VolumeControl {
    pub async fn new(connection: &zbus::Connection) -> zbus::Result<Self> {
        let control = ControlProxy::new(connection).await?;
        let mut levels = control.receive_volume_changed().await;
        let mut switches = control.receive_muted_changed().await;
        let (state, seen) = watch::channel(Volume {
            level: control.volume().await.map_or(0, percent),
            muted: control.muted().await.unwrap_or_default(),
        });
        tokio::spawn(async move {
            loop {
                let mut now = *state.borrow();
                tokio::select! {
                    Some(change) = levels.next() => {
                        let Ok(level) = change.get().await else { continue };
                        now.level = percent(level);
                    }
                    Some(change) = switches.next() => {
                        let Ok(muted) = change.get().await else { continue };
                        now.muted = muted;
                    }
                    () = state.closed() => return,
                    else => return,
                }
                state.send_if_modified(|state| std::mem::replace(state, now) != now);
            }
        });
        Ok(Self {
            control,
            state: seen,
        })
    }

    pub async fn set_level(&self, level: u8) -> zbus::Result<()> {
        self.control
            .set_volume(f64::from(level.min(100)) / 100.0)
            .await
    }

    pub async fn set_muted(&self, muted: bool) -> zbus::Result<()> {
        self.control.set_muted(muted).await
    }
}
