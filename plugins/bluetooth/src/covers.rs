//! Covers from the phone.
//!
//! Since AVRCP 1.6 a phone can offer the picture of a track over OBEX, next to
//! the connection that names the track. `BlueZ` leaves fetching it to its
//! `obexd`, which this plugin runs while a phone that has covers is connected.
//! A phone names the cover in the track (`ImgHandle`), but only while the
//! OBEX session is open: so that is opened at once and kept.
//!
//! What is fetched is a file in this plugin's runtime directory, there until
//! the next one.

use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail, ensure};
use batahola_core::TrackMetadata;
use batahola_ipc::metadata::ARTWORK;
use futures_util::StreamExt as _;
use tokio::{
    process::{Child, Command},
    sync::{Notify, watch},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use zbus::{Connection, OwnedVariant, Variant, fdo::PropertiesProxy, proxy::CacheProperties};

use crate::{
    bluez::{ObexClient1Proxy, ObexImage1Proxy, ObexTransfer1Proxy},
    model::PropMap,
};

const OBEX_SERVICE: &str = "org.bluez.obex";
/// The larger ones that a phone offers only take longer.
const MAX_PIXELS: u32 = 640;
const MAX_BYTES: u64 = 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(25);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);
/// Between two looks at a transfer that says nothing.
const TRANSFER_POLL: Duration = Duration::from_millis(500);
/// Before each attempt to open a session. The first leaves the phone time to
/// set up what it plays through.
const ATTEMPTS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// A session that lasted this long was no failed attempt.
const LASTED: Duration = Duration::from_mins(1);

/// A picture on disk, for as long as this exists.
#[derive(Debug)]
struct Picture(PathBuf);

impl Drop for Picture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug)]
struct Phone {
    track: TrackMetadata,
    /// The cover of `track`, by the phone's name for it.
    wanted: watch::Sender<Option<String>>,
    picture: Option<(String, Picture)>,
    /// Whether `picture` has come after `track` was reported without it.
    late: bool,
    task: Option<JoinHandle<()>>,
}

impl Phone {
    fn track(&self) -> TrackMetadata {
        let wanted = self.wanted.borrow();
        let picture = self
            .picture
            .as_ref()
            .filter(|(handle, _)| wanted.as_ref() == Some(handle));
        TrackMetadata {
            artwork_uri: picture.map(|(_, Picture(path))| format!("file://{}", path.display())),
            ..self.track.clone()
        }
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// The covers of the tracks that connected phones play. Phones go by the
/// object path of their player.
#[derive(Debug, Clone)]
pub struct Covers {
    bus: Connection,
    program: PathBuf,
    directory: Option<PathBuf>,
    phones: Arc<Mutex<HashMap<String, Phone>>>,
    /// Runs while a phone needs it.
    obexd: Arc<tokio::sync::Mutex<Weak<Child>>>,
    arrived: Arc<Notify>,
}

impl Covers {
    #[must_use]
    pub fn new(bus: Connection, program: PathBuf) -> Self {
        Self {
            bus,
            program,
            // Set by systemd.
            directory: std::env::var_os("RUNTIME_DIRECTORY").map(PathBuf::from),
            phones: Arc::default(),
            obexd: Arc::default(),
            arrived: Arc::default(),
        }
    }

    fn phones(&self) -> MutexGuard<'_, HashMap<String, Phone>> {
        self.phones.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The phone with this `address` offers covers at `port`.
    pub fn open(&self, player: &str, address: &str, port: u16) {
        let Some(directory) = self.directory.clone().filter(|_| ARTWORK) else {
            return;
        };
        if !self.program.exists() {
            tracing::debug!(program = %self.program.display(), "not there; no covers");
            return;
        }
        let mut phones = self.phones();
        let phone = phones.entry(player.to_owned()).or_insert_with(Phone::new);
        if phone.task.is_none() {
            let session = Session {
                covers: self.clone(),
                directory,
                player: player.to_owned(),
                address: address.to_owned(),
                port,
            };
            phone.task = Some(tokio::spawn(session.keep(phone.wanted.subscribe())));
        }
    }

    /// `track` is on now, with the cover that the phone calls `handle`.
    /// Returns it with the picture, if that is here already.
    pub fn track(
        &self,
        player: &str,
        track: TrackMetadata,
        handle: Option<String>,
    ) -> TrackMetadata {
        let mut phones = self.phones();
        let phone = phones.entry(player.to_owned()).or_insert_with(Phone::new);
        phone.track = track;
        phone.late = false;
        phone.wanted.send_replace(handle);
        phone.track()
    }

    /// Forget the phones whose player is at `path` or below.
    pub fn close(&self, path: &str) {
        self.phones().retain(|player, _| {
            player
                .strip_prefix(path)
                .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('/'))
        });
    }

    pub fn clear(&self) {
        self.phones().clear();
    }

    /// Wait for a picture to come later than its track, then return the
    /// players and tracks that are to be reported again.
    pub async fn arrived(&self) -> Vec<(String, TrackMetadata)> {
        self.arrived.notified().await;
        self.phones()
            .iter_mut()
            .filter_map(|(player, phone)| {
                std::mem::take(&mut phone.late).then(|| (player.clone(), phone.track()))
            })
            .collect()
    }

    fn arrive(&self, player: &str, handle: String, picture: Picture) {
        if let Some(phone) = self.phones().get_mut(player) {
            phone.late = phone.wanted.borrow().as_ref() == Some(&handle);
            phone.picture = Some((handle, picture));
        }
        self.arrived.notify_one();
    }

    /// The running `obexd`, started if need be.
    async fn obexd(&self, directory: &Path) -> anyhow::Result<Arc<Child>> {
        let mut running = self.obexd.lock().await;
        if let Some(child) = running.upgrade() {
            return Ok(child);
        }
        let child = Command::new(&self.program)
            .args(["--nodetach", "--system-bus", "--root"])
            .arg(directory)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting obexd")?;
        let child = Arc::new(child);
        *running = Arc::downgrade(&child);
        let bus = zbus::fdo::DBusProxy::new(&self.bus).await?;
        let there = async {
            while !bus.name_has_owner(OBEX_SERVICE.try_into()?).await? {
                sleep(POLL).await;
            }
            anyhow::Ok(())
        };
        timeout(START_TIMEOUT, there)
            .await
            .context("obexd did not come up")??;
        Ok(child)
    }
}

impl Phone {
    fn new() -> Self {
        Self {
            track: TrackMetadata::default(),
            wanted: watch::Sender::new(None),
            picture: None,
            late: false,
            task: None,
        }
    }
}

/// The OBEX session with one phone.
struct Session {
    covers: Covers,
    directory: PathBuf,
    player: String,
    address: String,
    port: u16,
}

impl Session {
    async fn keep(self, mut wanted: watch::Receiver<Option<String>>) {
        let mut attempts = ATTEMPTS.into_iter();
        while let Some(delay) = attempts.next() {
            sleep(delay).await;
            let since = Instant::now();
            match self.run(&mut wanted).await {
                Ok(()) => return,
                Err(err) => tracing::debug!(%err, "no covers from the phone"),
            }
            if since.elapsed() > LASTED {
                attempts = ATTEMPTS.into_iter();
            }
        }
        tracing::info!("the phone does not give its covers");
    }

    /// Fetch what is `wanted` until nobody wants anything any more, or until
    /// the session is lost.
    async fn run(&self, wanted: &mut watch::Receiver<Option<String>>) -> anyhow::Result<()> {
        let _obexd = self.covers.obexd(&self.directory).await?;
        let client = ObexClient1Proxy::builder(&self.covers.bus)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let options = HashMap::from([
            ("Target", Variant::from("bip-avrcp")),
            ("PSM", Variant::from(self.port)),
        ]);
        let session = timeout(CALL_TIMEOUT, client.create_session(&self.address, options))
            .await
            .context("the phone does not answer")??;
        let image = ObexImage1Proxy::builder(&self.covers.bus)
            .path(session)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        tracing::info!("the phone has covers");

        let mut last = None;
        let mut size = None;
        loop {
            // Lost sessions are not announced, and without one the phone stops
            // naming covers: so look whenever there is a new track.
            image.inner().introspect().await.context("session lost")?;
            let handle = wanted.borrow_and_update().clone();
            if let Some(handle) = handle
                && last.as_ref() != Some(&handle)
            {
                match self.fetch(&image, &handle, &mut size).await {
                    Ok(picture) => self.covers.arrive(&self.player, handle.clone(), picture),
                    Err(err) => tracing::debug!(%err, "no cover for this track"),
                }
                last = Some(handle);
            }
            if wanted.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    /// Phones offer each cover in the same sizes, so the `known` one of the
    /// last cover is tried before asking.
    async fn fetch(
        &self,
        image: &ObexImage1Proxy<'_>,
        handle: &str,
        known: &mut Option<Size>,
    ) -> anyhow::Result<Picture> {
        if let Some(size) = known.take() {
            match self.transfer(image, handle, Some(&size)).await {
                Ok(picture) => {
                    *known = Some(size);
                    return Ok(picture);
                }
                Err(err) => tracing::debug!(%err, "asking for the sizes of the cover"),
            }
        }
        let offered = timeout(CALL_TIMEOUT, image.properties(handle)).await??;
        if let Some(size) = choose(&offered) {
            match self.transfer(image, handle, Some(&size)).await {
                Ok(picture) => {
                    *known = Some(size);
                    return Ok(picture);
                }
                Err(err) => tracing::debug!(%err, "taking the small cover"),
            }
        }
        // Every phone has this one: a JPEG of 200 by 200.
        self.transfer(image, handle, None).await
    }

    async fn transfer(
        &self,
        image: &ObexImage1Proxy<'_>,
        handle: &str,
        size: Option<&Size>,
    ) -> anyhow::Result<Picture> {
        // Never the same name again: players may keep a picture by its address.
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let path = self.directory.join(format!("cover-{now}"));
        let file = path.to_str().context("the directory's name")?;
        let picture = Picture(path.clone());
        let begin = async {
            match size {
                Some(size) => {
                    let wanted = HashMap::from([
                        ("pixel", Variant::from(size.pixel.as_str())),
                        ("encoding", Variant::from(size.encoding.as_str())),
                    ]);
                    image.get(file, handle, wanted).await
                }
                None => image.get_thumbnail(file, handle).await,
            }
        };
        let (transfer, _) = timeout(CALL_TIMEOUT, begin).await??;
        let transfer = ObexTransfer1Proxy::builder(&self.covers.bus)
            .path(transfer)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let mut news = PropertiesProxy::builder(&self.covers.bus)
            .destination(OBEX_SERVICE)
            .path(transfer.inner().path().to_owned())
            .build()
            .await?
            .receive_properties_changed()
            .await?;
        let done = async {
            // Its object goes away at the end, whichever way that was. A
            // picture that failed is removed by obexd.
            while transfer
                .status()
                .await
                .is_ok_and(|status| status != "complete" && status != "error")
            {
                let length = tokio::fs::metadata(&path)
                    .await
                    .map_or(0, |file| file.len());
                ensure!(length <= MAX_BYTES, "the picture is too large");
                let _ = timeout(TRANSFER_POLL, news.next()).await;
            }
            Ok(())
        };
        let done = timeout(TRANSFER_TIMEOUT, done).await;
        if !matches!(done, Ok(Ok(()))) {
            let _ = transfer.cancel().await;
        }
        done.context("the picture takes too long")??;

        let head = tokio::fs::read(&path).await.context("no picture came")?;
        if !(head.starts_with(b"\xff\xd8\xff") || head.starts_with(b"\x89PNG")) {
            bail!("this is no picture");
        }
        // obexd makes it for its own user only.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        Ok(picture)
    }
}

/// One size in which a phone offers a cover, in its own words.
#[derive(Debug, PartialEq, Eq)]
struct Size {
    pixel: String,
    encoding: String,
}

/// The largest that is not too large; of two like that, the JPEG.
fn choose(offered: &[PropMap]) -> Option<Size> {
    let text = |offer: &PropMap, key: &str| {
        let value: OwnedVariant = offer.get(key)?.try_clone().ok()?;
        String::try_from(value).ok()
    };
    offered
        .iter()
        .filter_map(|offer| {
            let (pixel, encoding) = (text(offer, "pixel")?, text(offer, "encoding")?);
            // A range of sizes, such as `80*80-640*640`, is left out.
            let (width, height) = pixel.split_once('*')?;
            let (width, height): (u32, u32) = (width.parse().ok()?, height.parse().ok()?);
            let jpeg = encoding.eq_ignore_ascii_case("jpeg");
            let fits = (1..=MAX_PIXELS).contains(&width) && (1..=MAX_PIXELS).contains(&height);
            (fits && (jpeg || encoding.eq_ignore_ascii_case("png")))
                .then_some(((width * height, jpeg), Size { pixel, encoding }))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, size)| size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(pixel: &str, encoding: &str) -> PropMap {
        [("pixel", pixel), ("encoding", encoding)]
            .into_iter()
            .map(|(key, value)| {
                let value = OwnedVariant::try_from(Variant::from(value)).unwrap();
                (key.to_owned(), value)
            })
            .collect()
    }

    #[test]
    fn the_largest_size_that_fits_is_chosen() {
        let chosen = |offers: &[(&str, &str)]| {
            let offers: Vec<_> = offers.iter().map(|(p, e)| offer(p, e)).collect();
            choose(&offers).map(|size| format!("{} {}", size.pixel, size.encoding))
        };
        assert_eq!(
            chosen(&[
                ("200*200", "JPEG"),
                ("300*300", "PNG"),
                ("300*300", "JPEG"),
                ("1200*1200", "JPEG"),
                ("80*80-640*640", "JPEG"),
                ("500*500", "GIF"),
            ]),
            Some("300*300 JPEG".to_owned())
        );
        assert_eq!(chosen(&[("1200*1200", "JPEG"), ("0*9", "PNG")]), None);
        assert_eq!(choose(&[PropMap::new()]), None);
    }

    fn track(title: &str) -> TrackMetadata {
        TrackMetadata {
            title: Some(title.to_owned()),
            ..TrackMetadata::default()
        }
    }

    async fn covers() -> Option<Covers> {
        // Only a handle that nothing here uses, but there has to be a bus.
        let bus = Connection::session().await.ok()?;
        Some(Covers::new(bus, PathBuf::new()))
    }

    fn picture(name: &str) -> (PathBuf, Picture) {
        let path = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        (path.clone(), Picture(path))
    }

    #[tokio::test]
    async fn a_picture_belongs_to_its_track_and_is_there_until_the_next() {
        let Some(covers) = covers().await else { return };
        let player = "/org/bluez/hci0/dev_A/avrcp/player0";
        let handle = |handle: &str| Some(handle.to_owned());

        assert_eq!(covers.track(player, track("a"), handle("1")), track("a"));
        let (first, file) = picture("cover-first");
        covers.arrive(player, "1".to_owned(), file);
        let late = covers.arrived().await;
        let uri = Some(format!("file://{}", first.display()));
        assert_eq!(late.len(), 1);
        assert_eq!((late[0].0.as_str(), &late[0].1.artwork_uri), (player, &uri));
        // The same track, told again.
        assert_eq!(
            covers.track(player, track("a"), handle("1")).artwork_uri,
            uri
        );

        // One that comes when the next track is on already is not shown.
        assert_eq!(covers.track(player, track("b"), None), track("b"));
        let (second, file) = picture("cover-second");
        covers.arrive(player, "2".to_owned(), file);
        assert!(covers.arrived().await.is_empty());
        assert!(!first.exists());
        assert!(second.exists());

        covers.close("/org/bluez/hci0/dev_AB");
        assert!(second.exists());
        covers.close("/org/bluez/hci0/dev_A");
        assert!(!second.exists());
    }
}
