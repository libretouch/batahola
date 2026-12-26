//! SSDP: lets others on the local network find this device, and hears of the
//! media servers there.

use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdSocket},
    sync::Arc,
    time::Duration,
};

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::{net::UdpSocket, sync::Semaphore, time::Instant};

use super::{
    device,
    server::{DESCRIPTION_PATH, DEVICE},
    servers::{Notice, Servers},
    service::Service,
};

pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const PORT: u16 = 1900;
/// How long others may believe an announcement.
const MAX_AGE: Duration = Duration::from_mins(30);
/// Often, because searches do not arrive everywhere: some access points and
/// switches lose them.
const REPEAT: Duration = Duration::from_secs(30);
/// How often to look for new network interfaces and addresses.
const LOOK: Duration = Duration::from_secs(10);
/// Longest delay accepted of an answer, in seconds.
const MAX_DELAY: u32 = 3;
const MAX_ANSWERS: usize = 16;

pub struct Discovery {
    socket: Arc<UdpSocket>,
    /// Targets to announce, and the name of each.
    targets: Arc<Vec<(String, String)>>,
    /// Port of the web server.
    port: u16,
    addresses: BTreeSet<Ipv4Addr>,
    servers: Arc<Servers>,
}

fn targets(id: &str) -> Vec<(String, String)> {
    let id = format!("uuid:{id}");
    let services = Service::ALL.into_iter().map(Service::kind);
    let mut targets = vec![(id.clone(), id.clone())];
    targets.extend(
        ["upnp:rootdevice".to_owned(), DEVICE.to_owned()]
            .into_iter()
            .chain(services)
            .map(|target| (target.clone(), format!("{id}::{target}"))),
    );
    targets
}

pub fn local_addresses() -> BTreeSet<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| !interface.is_loopback())
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(address) if device::is_local(interface.ip()) => Some(address),
            _ => None,
        })
        .collect()
}

fn common_headers(address: Ipv4Addr, port: u16) -> String {
    format!(
        "CACHE-CONTROL: max-age={}\r\nLOCATION: http://{address}:{port}{DESCRIPTION_PATH}\r\n\
         SERVER: Linux UPnP/1.0 Batahola/{}\r\n",
        MAX_AGE.as_secs(),
        env!("CARGO_PKG_VERSION")
    )
}

/// What an `M-SEARCH` is looking for, and within how many seconds it wants to
/// know.
fn search(packet: &[u8]) -> Option<(String, u32)> {
    let text = std::str::from_utf8(packet).ok()?;
    let mut lines = text.split("\r\n");
    if !lines.next()?.starts_with("M-SEARCH * HTTP/1.") {
        return None;
    }
    let (mut target, mut delay, mut discover) = (None, 1, false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_uppercase().as_str() {
            "ST" => target = Some(value.to_owned()),
            "MX" => delay = value.parse().ok()?,
            "MAN" => discover = value.trim_matches('"') == "ssdp:discover",
            _ => {}
        }
    }
    target.filter(|_| discover).map(|target| (target, delay))
}

impl Discovery {
    pub fn new(id: &str, port: u16, servers: Arc<Servers>) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        // Other programs on this device may listen as well.
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.set_multicast_ttl_v4(2)?;
        socket.set_multicast_loop_v4(true)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
        Ok(Self {
            socket: Arc::new(UdpSocket::from_std(StdSocket::from(socket))?),
            targets: Arc::new(targets(id)),
            port,
            addresses: BTreeSet::new(),
            servers,
        })
    }

    /// Announce this device and answer searches until `stop` is done.
    pub async fn run(mut self, stop: impl Future<Output = ()>) {
        tokio::pin!(stop);
        let answers = Arc::new(Semaphore::new(MAX_ANSWERS));
        let mut look = tokio::time::interval(LOOK);
        let mut announced = Instant::now();
        let mut packet = [0; 2048];
        loop {
            tokio::select! {
                () = &mut stop => break,
                _ = look.tick() => {
                    let addresses = local_addresses();
                    let new: BTreeSet<_> = addresses.difference(&self.addresses).copied().collect();
                    for address in &new {
                        // Fails if the interface has another address already.
                        let _ = self.socket.join_multicast_v4(GROUP, *address);
                    }
                    self.addresses = addresses;
                    if !new.is_empty() {
                        let servers = Arc::clone(&self.servers);
                        tokio::spawn(async move { servers.search().await });
                    }
                    // Half a look early rather than a whole one late.
                    if announced.elapsed() + LOOK / 2 >= REPEAT {
                        announced = Instant::now();
                        self.announce(&self.addresses, true).await;
                    } else if !new.is_empty() {
                        // Packets get lost.
                        self.announce(&new, true).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        self.announce(&new, true).await;
                    }
                }
                received = self.socket.recv_from(&mut packet) => {
                    let Ok((length, from)) = received else {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    if !device::is_local(from.ip()) {
                        continue;
                    }
                    if Notice::parse(&packet[..length]).is_some() {
                        let (servers, packet) =
                            (Arc::clone(&self.servers), packet[..length].to_vec());
                        tokio::spawn(async move { servers.hear(&packet).await });
                    } else if let Some((target, delay)) = search(&packet[..length])
                        && let Ok(slot) = Arc::clone(&answers).try_acquire_owned()
                    {
                        let answer = self.answer(target, delay, from);
                        tokio::spawn(async move {
                            answer.await;
                            drop(slot);
                        });
                    }
                }
            }
        }
        self.announce(&self.addresses, false).await;
    }

    /// Say on the networks of `addresses` that this device is there, or that
    /// it is leaving.
    async fn announce(&self, addresses: &BTreeSet<Ipv4Addr>, here: bool) {
        let group = SocketAddrV4::new(GROUP, PORT);
        for address in addresses {
            if SockRef::from(&*self.socket)
                .set_multicast_if_v4(address)
                .is_err()
            {
                continue;
            }
            for (target, name) in &*self.targets {
                let (headers, kind) = if here {
                    (common_headers(*address, self.port), "alive")
                } else {
                    (String::new(), "byebye")
                };
                let message = format!(
                    "NOTIFY * HTTP/1.1\r\nHOST: {group}\r\n{headers}NT: {target}\r\n\
                     NTS: ssdp:{kind}\r\nUSN: {name}\r\n\r\n"
                );
                if let Err(err) = self.socket.send_to(message.as_bytes(), group).await {
                    tracing::debug!(%err, %address, "cannot announce the renderer");
                }
            }
        }
    }

    fn answer(
        &self,
        wanted: String,
        delay: u32,
        to: SocketAddr,
    ) -> impl Future<Output = ()> + Send + 'static {
        let (socket, targets, port) = (
            Arc::clone(&self.socket),
            Arc::clone(&self.targets),
            self.port,
        );
        async move {
            let matching: Vec<_> = targets
                .iter()
                .filter(|(target, _)| wanted == "ssdp:all" || wanted == *target)
                .collect();
            let Some(IpAddr::V4(address)) = address_towards(to) else {
                return;
            };
            if matching.is_empty() {
                return;
            }
            // Devices are to spread their answers. The port differs from
            // search to search, which is random enough.
            let within = delay.clamp(1, MAX_DELAY) * 1000;
            let wait = u32::from(to.port()).wrapping_mul(2_654_435_761) % within;
            tokio::time::sleep(Duration::from_millis(u64::from(wait / 2))).await;
            for (target, name) in matching {
                let message = format!(
                    "HTTP/1.1 200 OK\r\n{}EXT:\r\nST: {target}\r\nUSN: {name}\r\n\
                     CONTENT-LENGTH: 0\r\n\r\n",
                    common_headers(address, port)
                );
                let _ = socket.send_to(message.as_bytes(), to).await;
            }
        }
    }
}

/// The address of this device that `peer` can reach. Sends nothing.
fn address_towards(peer: SocketAddr) -> Option<IpAddr> {
    let socket = StdSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(peer).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_is_read() {
        let packet = |st: &str| {
            format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMan: \"ssdp:discover\"\r\nmx:2\r\n{st}\r\n"
            )
        };
        assert_eq!(
            search(packet("ST: ssdp:all\r\n").as_bytes()),
            Some(("ssdp:all".into(), 2))
        );
        assert_eq!(search(packet("").as_bytes()), None);
        assert_eq!(search(b"NOTIFY * HTTP/1.1\r\nST: ssdp:all\r\n\r\n"), None);
        assert_eq!(search(&[0xff; 20]), None);
    }

    #[test]
    fn every_target_is_announced() {
        let targets = targets("x");
        assert_eq!(targets.len(), 6);
        assert_eq!(targets[0], ("uuid:x".into(), "uuid:x".into()));
        assert!(targets.contains(&(DEVICE.into(), format!("uuid:x::{DEVICE}"))));
    }
}
