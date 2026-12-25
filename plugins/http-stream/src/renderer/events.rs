//! Tells subscribers what has changed.
//!
//! Each subscription is a task that watches for changes and sends the whole
//! state, so that nothing has to be kept for it but a sequence number.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use tokio::{
    net::TcpStream,
    sync::watch,
    time::{Instant, timeout},
};

use super::{
    device,
    player::{Player, State},
    service::Service,
    volume::{Volume, VolumeControl},
};

const MAX_SUBSCRIPTIONS: usize = 32;
const MAX_TIME: Duration = Duration::from_mins(30);
/// Changes are collected for this long, as the services demand.
const MODERATION: Duration = Duration::from_millis(200);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// A subscriber that cannot be reached this often is gone.
const MAX_FAILURES: u32 = 3;

type Expiries = HashMap<String, watch::Sender<Instant>>;

#[derive(Debug, Clone, Default)]
pub struct Subscriptions {
    /// Dropping a sender ends its subscription.
    expiries: Arc<Mutex<Expiries>>,
}

/// Where to send events to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Callback {
    address: SocketAddr,
    path: String,
}

impl Callback {
    /// The first usable of the addresses in a `CALLBACK` header.
    ///
    /// Only `subscriber` itself or another local address will do, given as a
    /// number: this device must not be used to reach anything else.
    fn parse(header: &str, subscriber: IpAddr) -> Option<Self> {
        header.split(['<', '>']).find_map(|address| {
            let uri: Uri = address.trim().parse().ok()?;
            if uri.scheme_str() != Some("http") {
                return None;
            }
            let ip: IpAddr = uri
                .host()?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .ok()?;
            let known = ip == subscriber.to_canonical() || device::is_local(ip);
            known.then(|| Self {
                address: SocketAddr::new(ip, uri.port_u16().unwrap_or(80)),
                path: uri
                    .path_and_query()
                    .map_or_else(|| "/".to_owned(), ToString::to_string),
            })
        })
    }

    async fn send(&self, id: &str, sequence: u32, body: String) -> anyhow::Result<()> {
        let stream = TcpStream::connect(self.address).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let connection = tokio::spawn(connection);
        let request = Request::builder()
            .method("NOTIFY")
            .uri(&self.path)
            .header("HOST", self.address.to_string())
            .header("CONTENT-TYPE", "text/xml; charset=\"utf-8\"")
            .header("NT", "upnp:event")
            .header("NTS", "upnp:propchange")
            .header("SID", id)
            .header("SEQ", sequence.to_string())
            .header("CONNECTION", "close")
            .body(Full::new(Bytes::from(body)))?;
        let status = sender.send_request(request).await.map(|r| r.status());
        connection.abort();
        anyhow::ensure!(status?.is_success(), "refused");
        Ok(())
    }
}

/// How long a subscription is asked for in a `TIMEOUT` header.
fn duration(header: Option<&str>) -> Duration {
    header
        .and_then(|value| {
            value
                .trim()
                .to_ascii_lowercase()
                .strip_prefix("second-")?
                .parse()
                .ok()
        })
        .map_or(MAX_TIME, Duration::from_secs)
        .clamp(Duration::from_mins(1), MAX_TIME)
}

impl Subscriptions {
    fn lock(&self) -> MutexGuard<'_, Expiries> {
        self.expiries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Begin a subscription. Returns its id and how long it lasts.
    pub fn add(
        &self,
        service: Service,
        subscriber: IpAddr,
        callback: &str,
        time: Option<&str>,
        player: &Player,
        volume: &VolumeControl,
    ) -> Option<(String, Duration)> {
        let callback = Callback::parse(callback, subscriber)?;
        let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid").ok()?;
        let id = format!("uuid:{}", uuid.trim());
        let time = duration(time);
        let (expiry, ends) = watch::channel(Instant::now() + time);
        {
            let mut expiries = self.lock();
            if expiries.len() >= MAX_SUBSCRIPTIONS {
                return None;
            }
            expiries.insert(id.clone(), expiry);
        }
        let subscriptions = self.clone();
        let subscription = Subscription {
            service,
            id: id.clone(),
            callback,
            state: player.state.clone(),
            volume: volume.state.clone(),
        };
        tokio::spawn(async move {
            subscription.serve(ends).await;
            subscriptions.remove(&subscription.id);
        });
        Some((id, time))
    }

    /// Make a subscription last longer. `None` if there is no such one.
    pub fn renew(&self, id: &str, time: Option<&str>) -> Option<Duration> {
        let time = duration(time);
        let expiries = self.lock();
        expiries.get(id)?.send(Instant::now() + time).ok()?;
        Some(time)
    }

    pub fn remove(&self, id: &str) -> bool {
        self.lock().remove(id).is_some()
    }
}

struct Subscription {
    service: Service,
    id: String,
    callback: Callback,
    state: watch::Receiver<State>,
    volume: watch::Receiver<Volume>,
}

impl Subscription {
    async fn serve(&self, mut expires: watch::Receiver<Instant>) {
        let (mut state, mut volume) = (self.state.clone(), self.volume.clone());
        let mut sequence = 0u32;
        let mut failures = 0;
        // The first event has to follow the answer to the subscription.
        tokio::time::sleep(MODERATION).await;
        loop {
            let body = {
                let volume = *volume.borrow_and_update();
                self.service.event(&state.borrow_and_update(), volume)
            };
            let sent = timeout(SEND_TIMEOUT, self.callback.send(&self.id, sequence, body)).await;
            if matches!(sent, Ok(Ok(()))) {
                failures = 0;
            } else {
                failures += 1;
                if failures >= MAX_FAILURES {
                    tracing::debug!(to = %self.callback.address, "a subscriber is gone");
                    return;
                }
            }
            // 0 is for the first event only.
            sequence = sequence.checked_add(1).unwrap_or(1);
            tokio::time::sleep(MODERATION).await;

            loop {
                let expiry = *expires.borrow_and_update();
                tokio::select! {
                    changed = state.changed(), if self.service == Service::AvTransport => {
                        if changed.is_err() { return }
                        break;
                    }
                    changed = volume.changed(), if self.service == Service::RenderingControl => {
                        if changed.is_err() { return }
                        break;
                    }
                    renewed = expires.changed() => if renewed.is_err() { return },
                    () = tokio::time::sleep_until(expiry) => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_only_go_to_local_addresses() {
        let subscriber = "192.168.1.9".parse().unwrap();
        let parse = |header| Callback::parse(header, subscriber);
        assert_eq!(
            parse("<http://192.168.1.9:8080/a?b=1>"),
            Some(Callback {
                address: "192.168.1.9:8080".parse().unwrap(),
                path: "/a?b=1".into()
            })
        );
        assert_eq!(
            parse("<http://example.com/><http://10.0.0.1/x>").map(|c| c.address),
            Some("10.0.0.1:80".parse().unwrap())
        );
        assert_eq!(
            parse("<http://[fe80::1]:81/>").map(|c| c.address),
            Some("[fe80::1]:81".parse().unwrap())
        );
        assert_eq!(parse("<http://8.8.8.8/>"), None);
        assert_eq!(parse("<https://192.168.1.9/>"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn subscriptions_last_within_limits() {
        assert_eq!(duration(Some("Second-300")), Duration::from_mins(5));
        assert_eq!(duration(Some("Second-1")), Duration::from_mins(1));
        assert_eq!(duration(Some("Second-infinite")), MAX_TIME);
        assert_eq!(duration(None), MAX_TIME);
    }
}
