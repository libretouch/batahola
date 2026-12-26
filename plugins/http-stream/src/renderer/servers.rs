//! The media servers on the local network, and what they have to play.
//!
//! These are MediaServers of UPnP AV, which is what DLNA calls a DMS. They
//! announce themselves, are searched for at the start and whenever someone
//! looks at the list, and are asked for their contents only on behalf of a
//! person who browses or plays.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::Context as _;
use batahola_core::{Error, Result, SourceId, TrackId, TrackMetadata};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use reqwest::{Url, header};
use roxmltree::{Document, Node};
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::watch,
    time::{Instant, timeout},
};

use crate::artwork;

use super::{
    device,
    discovery::{self, GROUP, PORT},
    player::Media,
    xml::{self, Object},
};

const DEVICE: &str = "urn:schemas-upnp-org:device:MediaServer:";
const DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:";
/// The object that contains all others.
const ROOT: &str = "0";
const WANTED: &str = if artwork::ENABLED {
    "dc:title,dc:creator,upnp:artist,upnp:album,upnp:genre,\
     upnp:originalTrackNumber,upnp:albumArtURI,res,res@duration"
} else {
    "dc:title,dc:creator,upnp:artist,upnp:album,upnp:genre,\
     upnp:originalTrackNumber,res,res@duration"
};
/// Objects listed at once; the rest is behind an entry of its own.
pub const PAGE: usize = 200;
const MAX_SERVERS: usize = 16;
/// Longest answer accepted.
const MAX_BODY: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);
/// How long to wait for answers to a search, which servers spread over one
/// second.
const SEARCH: Duration = Duration::from_millis(1500);

/// What a server is known by, for as long as it exists.
type Id = String;

#[derive(Debug, Clone)]
struct Server {
    name: String,
    icon: Option<String>,
    location: Url,
    /// The version of its content directory, and where to ask it.
    service: String,
    control: Url,
    expires: Instant,
}

#[derive(Debug, Default)]
struct Known {
    servers: BTreeMap<Id, Server>,
    /// Those being asked who they are.
    asking: BTreeSet<Id>,
}

#[derive(Debug, Default)]
pub struct Servers {
    known: Mutex<Known>,
    /// Whether there has been one.
    pub any: watch::Sender<bool>,
}

/// What someone says about a device, in an announcement or in the answer to a
/// search.
#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
    Here {
        id: Id,
        location: Url,
        lasts: Duration,
    },
    Gone(Id),
}

impl Notice {
    /// `None` if `packet` is not about a media server.
    pub fn parse(packet: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(packet);
        let mut lines = text.lines();
        let start = lines.next()?;
        if !start.starts_with("NOTIFY * HTTP/1.") && !start.starts_with("HTTP/1.1 200") {
            return None;
        }
        let headers: Vec<(String, &str)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_uppercase(), value.trim()))
            .collect();
        let find = |wanted: &str| {
            headers
                .iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, value)| *value)
        };
        let (id, _) = find("USN")?
            .strip_prefix("uuid:")?
            .split_once("::")
            .filter(|(id, target)| target.starts_with(DEVICE) && !id.contains('/'))?;
        let id = id.to_owned();
        if find("NTS") == Some("ssdp:byebye") {
            return Some(Self::Gone(id));
        }
        let lasts = find("CACHE-CONTROL")
            .and_then(|value| value.split_once('=')?.1.trim().parse().ok())
            .unwrap_or(1800);
        Some(Self::Here {
            id,
            location: Url::parse(find("LOCATION")?)
                .ok()
                .filter(|url| address(url).is_some())?,
            lasts: Duration::from_secs(lasts)
                .clamp(Duration::from_mins(1), Duration::from_hours(24)),
        })
    }
}

/// Where `url` leads, if that is a local address given as a number: this
/// device must not be used to reach anything else.
fn address(url: &Url) -> Option<SocketAddr> {
    let host = url.host_str()?.trim_matches(['[', ']']);
    let ip: IpAddr = host.parse().ok()?;
    (url.scheme() == "http" && device::is_local(ip))
        .then(|| SocketAddr::new(ip, url.port().unwrap_or(80)))
}

/// Get the document at `url`, or the answer to the SOAP request `call`, which
/// is the action and the body.
async fn fetch(url: &Url, call: Option<(String, String)>) -> anyhow::Result<(StatusCode, String)> {
    let address = address(url).context("not a local address")?;
    let answer = async {
        let stream = TcpStream::connect(address).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let connection = tokio::spawn(connection);
        let mut path = url.path().to_owned();
        if let Some(query) = url.query() {
            path = format!("{path}?{query}");
        }
        let mut request = Request::builder()
            .uri(path)
            .header(header::HOST, address.to_string())
            .header(header::CONNECTION, "close");
        let mut body = String::new();
        if let Some((action, envelope)) = call {
            request = request
                .method("POST")
                .header(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
                .header("SOAPACTION", format!("\"{action}\""));
            body = envelope;
        }
        let answer = async {
            let request = request.body(Full::new(Bytes::from(body)))?;
            let answer = sender.send_request(request).await?;
            let status = answer.status();
            let body = Limited::new(answer.into_body(), MAX_BODY).collect().await;
            let body = body.map_err(|err| anyhow::anyhow!("{err}"))?;
            anyhow::Ok((
                status,
                String::from_utf8_lossy(&body.to_bytes()).into_owned(),
            ))
        }
        .await;
        connection.abort();
        answer
    };
    timeout(TIMEOUT, answer)
        .await
        .context("no answer in time")?
}

fn child<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.tag_name().name() == name)?
        .text()
        .map(str::trim)
}

/// The largest picture of itself that `device` offers.
fn icon(device: Node<'_, '_>, base: &Url) -> Option<String> {
    let list = device
        .children()
        .find(|child| child.tag_name().name() == "iconList")?;
    let icon = list
        .children()
        .filter(|icon| child(*icon, "url").is_some_and(|url| !url.is_empty()))
        // The last of equal ones, which tends to be the PNG after the JPEG.
        .max_by_key(|icon| child(*icon, "width").and_then(|width| width.parse::<u32>().ok()))?;
    artwork::address(Some(base.join(child(icon, "url")?).ok()?.into()))
}

/// Read the description of a device, which is at `location`.
fn server(description: &str, location: Url, expires: Instant) -> Option<Server> {
    let description = xml::repair(description);
    let document = Document::parse(&description).ok()?;
    let base = child(document.root_element(), "URLBase")
        .and_then(|base| Url::parse(base).ok())
        .unwrap_or_else(|| location.clone());
    let service = document.descendants().find(|node| {
        node.tag_name().name() == "service"
            && child(*node, "serviceType").is_some_and(|kind| kind.starts_with(DIRECTORY))
    })?;
    // The device that has the service, which may be inside another.
    let name = service
        .ancestors()
        .find_map(|node| child(node, "friendlyName"))
        .filter(|name| !name.is_empty())
        .unwrap_or("Media server");
    let icon = service.ancestors().find_map(|node| icon(node, &base));
    let control = base.join(child(service, "controlURL")?).ok()?;
    address(&control)?;
    Some(Server {
        name: name.to_owned(),
        icon,
        service: child(service, "serviceType")?.to_owned(),
        control,
        location,
        expires,
    })
}

/// A part of what a container has.
#[derive(Debug)]
pub struct Page {
    pub objects: Vec<Object>,
    /// Where the next part starts, if there is one.
    pub next: Option<usize>,
}

/// Read the answer to `Browse`, which was asked to start at `start`.
fn page(answer: &str, start: usize) -> Option<Page> {
    let document = Document::parse(answer).ok()?;
    let result = |name: &str| {
        document
            .descendants()
            .find(|node| node.tag_name().name() == name)?
            .text()
    };
    let (objects, count) = xml::objects(result("Result")?.trim())?;
    let number = |name| result(name)?.trim().parse::<usize>().ok();
    let end = start + count;
    let more = match number("TotalMatches") {
        // Zero means that it does not know.
        None | Some(0) => count >= PAGE,
        Some(total) => count > 0 && end < total,
    };
    Some(Page {
        objects,
        next: more.then_some(end),
    })
}

/// A place in the tree that [`Servers::browse`] shows:
/// `/<server>/<start>/<object>`.
fn path(server: &str, start: usize, object: &str) -> String {
    format!("/{server}/{start}/{object}")
}

fn parse_path(path: &str) -> Option<(&str, usize, &str)> {
    let (server, rest) = path.strip_prefix('/')?.split_once('/')?;
    let (start, object) = rest.split_once('/')?;
    Some((server, start.parse().ok()?, object))
}

/// The server and object that a track's id is made of.
pub fn parse_track(id: &str) -> Option<(&str, &str)> {
    id.split_once('/')
}

fn container(
    source: &SourceId,
    title: String,
    artwork_uri: Option<String>,
    path: String,
) -> TrackMetadata {
    TrackMetadata {
        source: Some(source.clone()),
        title: Some(title),
        artwork_uri,
        container_path: Some(path),
        ..TrackMetadata::default()
    }
}

impl Servers {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take note of what a packet from the network says.
    pub async fn hear(&self, packet: &[u8]) {
        let (id, location, lasts) = match Notice::parse(packet) {
            None => return,
            Some(Notice::Gone(id)) => {
                self.known().servers.remove(&id);
                return;
            }
            Some(Notice::Here {
                id,
                location,
                lasts,
            }) => (id, location, lasts),
        };
        let expires = Instant::now() + lasts;
        {
            let mut known = self.known();
            if let Some(server) = known.servers.get_mut(&id)
                && server.location == location
            {
                server.expires = expires;
                return;
            }
            let count = known.servers.len() + known.asking.len();
            if count >= MAX_SERVERS || !known.asking.insert(id.clone()) {
                return;
            }
        }
        let description = fetch(&location, None).await;
        let mut known = self.known();
        known.asking.remove(&id);
        match description.map(|(_, text)| server(&text, location, expires)) {
            Ok(Some(server)) => {
                tracing::info!(name = %server.name, "found a media server");
                known.servers.insert(id, server);
                self.any.send_replace(true);
            }
            Ok(None) => tracing::debug!(%id, "a media server without a content directory"),
            Err(err) => tracing::debug!(%id, "cannot ask a media server who it is: {err:#}"),
        }
    }

    /// Ask on all networks who is there, and wait for the answers.
    pub async fn search(&self) {
        let searches = discovery::local_addresses()
            .into_iter()
            .map(|address| self.search_from(address));
        futures_util::future::join_all(searches).await;
    }

    async fn search_from(&self, address: Ipv4Addr) {
        let group = SocketAddrV4::new(GROUP, PORT);
        let message = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {group}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
             ST: {DEVICE}1\r\n\r\n"
        );
        // Bound to an address, so it sends from the interface that has it.
        let Ok(socket) = UdpSocket::bind((address, 0)).await else {
            return;
        };
        let _ = socket2::SockRef::from(&socket).set_multicast_if_v4(&address);
        // Packets get lost.
        for _ in 0..2 {
            if let Err(err) = socket.send_to(message.as_bytes(), group).await {
                tracing::debug!(%err, %address, "cannot search for media servers");
                return;
            }
        }
        let mut answers = Vec::new();
        let _ = timeout(SEARCH, async {
            let mut packet = [0; 2048];
            while let Ok((length, from)) = socket.recv_from(&mut packet).await {
                if device::is_local(from.ip()) && answers.len() < 2 * MAX_SERVERS {
                    answers.push(packet[..length].to_vec());
                }
            }
        })
        .await;
        futures_util::future::join_all(answers.iter().map(|answer| self.hear(answer))).await;
    }

    fn list(&self) -> Vec<(Id, Server)> {
        let mut known = self.known();
        let now = Instant::now();
        known.servers.retain(|_, server| server.expires > now);
        let mut servers: Vec<_> = known
            .servers
            .iter()
            .map(|(id, server)| (id.clone(), server.clone()))
            .collect();
        servers.sort_by_key(|(_, server)| server.name.to_lowercase());
        servers
    }

    async fn find(&self, id: &str) -> Result<Server> {
        for searched in [false, true] {
            let mut servers = self.list().into_iter();
            if let Some((_, server)) = servers.find(|(known, _)| known == id) {
                return Ok(server);
            }
            if !searched {
                self.search().await;
            }
        }
        Err(Error::Unavailable(
            "the media server cannot be found".to_owned(),
        ))
    }

    async fn ask(&self, server: &str, object: &str, flag: &str, start: usize) -> Result<Page> {
        let server = self.find(server).await?;
        let envelope = xml::request(
            &server.service,
            "Browse",
            &[
                ("ObjectID", object),
                ("BrowseFlag", flag),
                ("Filter", WANTED),
                ("StartingIndex", &start.to_string()),
                ("RequestedCount", &PAGE.to_string()),
                ("SortCriteria", ""),
            ],
        );
        let action = format!("{}#Browse", server.service);
        let (status, answer) = fetch(&server.control, Some((action, envelope)))
            .await
            .map_err(|err| {
                tracing::warn!(server = %server.name, "browsing failed: {err:#}");
                Error::Unavailable(format!("{} does not answer: {err}", server.name))
            })?;
        if !status.is_success() {
            // It says why, but in words that are not for people.
            return Err(Error::Unavailable(format!(
                "{} no longer has it",
                server.name
            )));
        }
        page(&answer, start).ok_or_else(|| {
            Error::Unavailable(format!(
                "{} gave an answer that makes no sense",
                server.name
            ))
        })
    }

    /// What `container` has, from `start` on.
    pub async fn children(&self, server: &str, container: &str, start: usize) -> Result<Page> {
        self.ask(server, container, "BrowseDirectChildren", start)
            .await
    }

    /// The track that `id` stands for, and the container it is in.
    pub async fn track(&self, id: &str) -> Result<(Media, String)> {
        let unknown = || Error::UnknownItem(id.to_owned());
        let (server, object) = parse_track(id).ok_or_else(unknown)?;
        let page = self.ask(server, object, "BrowseMetadata", 0).await?;
        page.objects
            .into_iter()
            .find_map(|object| match object {
                Object::Track { media, parent, .. } => Some((*media, parent)),
                Object::Container { .. } => None,
            })
            .ok_or_else(unknown)
    }

    /// The servers, or what is at `at`, which an earlier answer contained.
    pub async fn browse(&self, source: &SourceId, at: &str) -> Result<Vec<TrackMetadata>> {
        if at.is_empty() {
            // Those that have left without a word expire by themselves.
            self.search().await;
            return Ok(self
                .list()
                .into_iter()
                .map(|(id, server)| container(source, server.name, server.icon, path(&id, 0, ROOT)))
                .collect());
        }
        let (server, start, object) =
            parse_path(at).ok_or_else(|| Error::UnknownItem(at.to_owned()))?;
        let page = self.children(server, object, start).await?;
        let mut entries: Vec<_> = page
            .objects
            .into_iter()
            .map(|object| match object {
                Object::Container { id, title, artwork } => {
                    container(source, title, artwork, path(server, 0, &id))
                }
                Object::Track { id, media, .. } => TrackMetadata {
                    source: Some(source.clone()),
                    id: Some(TrackId::new(format!("{server}/{id}"))),
                    ..media.metadata
                },
            })
            .collect();
        if let Some(next) = page.next {
            entries.push(container(
                source,
                "More…".to_owned(),
                None,
                path(server, next, object),
            ));
        }
        Ok(entries)
    }
}

#[cfg(test)]
pub mod tests {
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    use super::*;

    /// A server with one album of `tracks` tracks.
    pub async fn servers(tracks: usize) -> Servers {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("http://{}/dir/desc.xml", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                let mut buffer = [0; 4096];
                while !request.contains("</s:Envelope>") && !request.starts_with("GET") {
                    let length = stream.read(&mut buffer).await.unwrap();
                    request.push_str(std::str::from_utf8(&buffer[..length]).unwrap());
                }
                let body = answer(&request, tracks);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                stream.write_all((head + &body).as_bytes()).await.unwrap();
            }
        });
        let servers = Servers::default();
        let notice = format!(
            "NOTIFY * HTTP/1.1\r\nNT: {DEVICE}1\r\nNTS: ssdp:alive\r\nLocation: {location}\r\n\
             USN: uuid:s::{DEVICE}1\r\nCache-Control: max-age = 1800\r\n\r\n"
        );
        servers.hear(notice.as_bytes()).await;
        servers
    }

    fn answer(request: &str, tracks: usize) -> String {
        if request.starts_with("GET /dir/desc.xml") {
            return format!(
                "<root xmlns=\"urn:schemas-upnp-org:device-1-0\"><device><friendlyName>Music &amp; so</friendlyName>\
                 <iconList><icon><width>48</width><url>/small.png</url></icon>\
                 <icon><width>120</width><url>/large.png</url></icon></iconList>\
                 <serviceList><service><serviceType>{DIRECTORY}1</serviceType><controlURL>/ctl</controlURL>\
                 </service></serviceList></device></root>"
            );
        }
        assert!(request.starts_with("POST /ctl"), "{request}");
        let call = request.split_once("\r\n\r\n").unwrap().1;
        let call = xml::Call::parse(call).unwrap();
        let object = call.argument("ObjectID").unwrap();
        let item = |at: usize| {
            format!(
                "<item id=\"album/{at}\" parentID=\"album\"><title>Track {at}</title>\
                 <res protocolInfo=\"http-get:*:audio/flac:*\">http://127.0.0.1:1/{at}.flac</res></item>"
            )
        };
        let (content, total) = match (object, call.argument("BrowseFlag").unwrap()) {
            ("0", _) => (
                "<container id=\"album\"><title>Album</title></container>".to_owned(),
                1,
            ),
            ("album", "BrowseDirectChildren") => {
                let start: usize = call.argument("StartingIndex").unwrap().parse().unwrap();
                let end = tracks.min(start + PAGE);
                ((start..end).map(item).collect(), tracks)
            }
            (object, "BrowseMetadata") => (item(object[6..].parse().unwrap()), 1),
            other => panic!("{other:?}"),
        };
        let result = format!("<DIDL-Lite>{content}</DIDL-Lite>");
        xml::answer(
            "x",
            "Browse",
            &[("Result", result), ("TotalMatches", total.to_string())],
        )
    }

    #[tokio::test]
    async fn a_server_is_browsed_page_by_page() {
        let source = SourceId::new("dlna");
        let servers = servers(PAGE + 5).await;
        assert!(*servers.any.borrow());
        let top = servers.browse(&source, "/s/0/0").await.unwrap();
        assert_eq!(top[0].title.as_deref(), Some("Album"));
        assert!(top[0].id.is_none());

        let album = top[0].container_path.as_deref().unwrap();
        let first = servers.browse(&source, album).await.unwrap();
        assert_eq!(first.len(), PAGE + 1);
        let more = first[PAGE].container_path.as_deref().unwrap();
        let rest = servers.browse(&source, more).await.unwrap();
        assert_eq!(rest.len(), 5);
        assert_eq!(rest[4].title.as_deref(), Some("Track 204"));

        let id = rest[4].id.as_ref().unwrap();
        let (media, parent) = servers.track(id.as_str()).await.unwrap();
        assert_eq!(media.uri, "http://127.0.0.1:1/204.flac");
        assert_eq!(parent, "album");
        let err = servers.track("nonsense").await.unwrap_err();
        assert!(matches!(err, Error::UnknownItem(_)));
    }

    #[tokio::test]
    async fn a_server_that_leaves_is_forgotten() {
        let servers = servers(1).await;
        let server = servers.list().remove(0).1;
        assert_eq!(server.name, "Music & so");
        let icon = server.location.join("/large.png").unwrap();
        assert_eq!(server.icon, artwork::address(Some(icon.into())));
        let bye =
            format!("NOTIFY * HTTP/1.1\r\nNTS: ssdp:byebye\r\nUSN: uuid:s::{DEVICE}1\r\n\r\n");
        servers.hear(bye.as_bytes()).await;
        assert!(servers.list().is_empty());
    }

    #[test]
    fn only_local_media_servers_are_noticed() {
        let notice = |target: &str, location: &str| {
            Notice::parse(
                format!("HTTP/1.1 200 OK\r\nLOCATION: {location}\r\nUSN: uuid:a::{target}\r\n\r\n")
                    .as_bytes(),
            )
        };
        let server = format!("{DEVICE}4");
        assert!(notice(&server, "http://192.168.1.2:8200/d.xml").is_some());
        assert!(notice(&server, "http://192.0.2.1/d.xml").is_none());
        assert!(notice(&server, "http://example.org/d.xml").is_none());
        assert!(notice(&server, "https://192.168.1.2/d.xml").is_none());
        assert!(notice("upnp:rootdevice", "http://192.168.1.2/d.xml").is_none());
    }

    #[test]
    fn a_path_may_contain_anything_at_its_end() {
        let written = path("s", 200, "a/b$1");
        assert_eq!(parse_path(&written), Some(("s", 200, "a/b$1")));
        assert_eq!(parse_path("/s"), None);
        assert_eq!(parse_path("nonsense"), None);
    }
}
