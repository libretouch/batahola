//! The web server that describes this device and takes its orders.

use std::{convert::Infallible, fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, body::Incoming, service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{net::TcpListener, sync::Semaphore};

use super::{
    device, events::Subscriptions, player::Player, service::Service, volume::VolumeControl, xml,
};

/// Longest request accepted. Descriptions of a track are a few kilobytes.
const MAX_BODY: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 32;
const IDLE: Duration = Duration::from_secs(30);

pub const DEVICE: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
pub const DESCRIPTION_PATH: &str = "/device.xml";

#[derive(Debug)]
pub struct Server {
    /// The configured name, see [`device::name`].
    pub name: String,
    pub id: String,
    pub player: Player,
    pub volume: VolumeControl,
    pub subscriptions: Subscriptions,
}

type Answer = Response<Full<Bytes>>;

fn status(status: StatusCode) -> Answer {
    let mut answer = Answer::default();
    *answer.status_mut() = status;
    answer
}

fn document(status: StatusCode, body: String) -> Answer {
    let mut answer = Answer::new(Full::new(Bytes::from(body)));
    *answer.status_mut() = status;
    answer.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("text/xml; charset=\"utf-8\""),
    );
    answer
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// Whether a request was made to this device by its address, not by a name
/// that a web page has pointed here to get at it from someone's browser.
fn is_addressed_directly(headers: &HeaderMap) -> bool {
    let Some(host) = header(headers, "host") else {
        return true;
    };
    let name = host.parse::<hyper::http::uri::Authority>();
    name.is_ok_and(|name| {
        let host = name.host().trim_start_matches('[').trim_end_matches(']');
        host.parse::<std::net::IpAddr>().is_ok()
            || host.eq_ignore_ascii_case("localhost")
            || !host.contains('.')
            || host.to_ascii_lowercase().ends_with(".local")
    })
}

impl Server {
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                return;
            };
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    tracing::warn!(%err, "cannot accept a connection");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let server = Arc::clone(&self);
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let server = Arc::clone(&server);
                    async move { Ok::<_, Infallible>(server.answer(request, peer).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    // Also ends connections that stay idle.
                    .header_read_timeout(IDLE)
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
                drop(slot);
            });
        }
    }

    async fn answer(&self, request: Request<Incoming>, peer: SocketAddr) -> Answer {
        if !device::is_local(peer.ip()) || !is_addressed_directly(request.headers()) {
            return status(StatusCode::FORBIDDEN);
        }
        let path = request.uri().path().to_owned();
        if matches!(*request.method(), Method::GET | Method::HEAD) {
            if path == DESCRIPTION_PATH {
                return document(StatusCode::OK, self.description());
            }
            let service = Service::ALL
                .into_iter()
                .find(|service| path == format!("/{}.xml", service.name()));
            return service.map_or_else(
                || status(StatusCode::NOT_FOUND),
                |service| document(StatusCode::OK, service.description()),
            );
        }
        for service in Service::ALL {
            if path == format!("/{}/control", service.name()) {
                return self.control(service, request).await;
            }
            if path == format!("/{}/events", service.name()) {
                return self.events(service, &request, peer);
            }
        }
        status(StatusCode::NOT_FOUND)
    }

    async fn control(&self, service: Service, request: Request<Incoming>) -> Answer {
        // Web pages cannot send this header to other servers.
        if request.method() != Method::POST || !request.headers().contains_key("soapaction") {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        let body = Limited::new(request.into_body(), MAX_BODY);
        let Ok(body) = tokio::time::timeout(IDLE, body.collect()).await else {
            return status(StatusCode::REQUEST_TIMEOUT);
        };
        let Ok(body) = body else {
            return status(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let body = body.to_bytes();
        let Some(call) = xml::Call::parse(&String::from_utf8_lossy(&body)) else {
            return status(StatusCode::BAD_REQUEST);
        };
        match service.call(&call, &self.player, &self.volume).await {
            Ok(values) => {
                tracing::debug!(action = %call.action, "done");
                let body = xml::answer(&service.kind(), &call.action, &values);
                document(StatusCode::OK, body)
            }
            Err((code, reason)) => {
                tracing::debug!(action = %call.action, code, reason, "refused");
                let body = xml::fault(code, reason);
                document(StatusCode::INTERNAL_SERVER_ERROR, body)
            }
        }
    }

    fn events(&self, service: Service, request: &Request<Incoming>, peer: SocketAddr) -> Answer {
        let get = |name| header(request.headers(), name);
        let (id, time) = match (request.method().as_str(), get("sid")) {
            ("SUBSCRIBE", Some(id)) => {
                let Some(time) = self.subscriptions.renew(id, get("timeout")) else {
                    return status(StatusCode::PRECONDITION_FAILED);
                };
                (id.to_owned(), time)
            }
            ("SUBSCRIBE", None) => {
                let added = self.subscriptions.add(
                    service,
                    peer.ip(),
                    get("callback").unwrap_or_default(),
                    get("timeout"),
                    &self.player,
                    &self.volume,
                );
                let Some(added) = added else {
                    return status(StatusCode::PRECONDITION_FAILED);
                };
                added
            }
            ("UNSUBSCRIBE", Some(id)) if self.subscriptions.remove(id) => {
                return status(StatusCode::OK);
            }
            ("UNSUBSCRIBE", _) => return status(StatusCode::PRECONDITION_FAILED),
            _ => return status(StatusCode::METHOD_NOT_ALLOWED),
        };
        Response::builder()
            .header("SID", id)
            .header("TIMEOUT", format!("Second-{}", time.as_secs()))
            .body(Full::default())
            .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
    }

    fn description(&self) -> String {
        let mut services = String::new();
        for service in Service::ALL {
            let _ = write!(
                services,
                "<service><serviceType>{}</serviceType>\
                 <serviceId>urn:upnp-org:serviceId:{name}</serviceId>\
                 <SCPDURL>/{name}.xml</SCPDURL><controlURL>/{name}/control</controlURL>\
                 <eventSubURL>/{name}/events</eventSubURL></service>",
                service.kind(),
                name = service.name(),
            );
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <root xmlns=\"urn:schemas-upnp-org:device-1-0\">\
             <specVersion><major>1</major><minor>0</minor></specVersion><device>\
             <deviceType>{DEVICE}</deviceType><friendlyName>{}</friendlyName>\
             <manufacturer>Batahola</manufacturer>\
             <manufacturerURL>https://github.com/libretouch/batahola</manufacturerURL>\
             <modelName>Batahola</modelName><modelNumber>{}</modelNumber>\
             <UDN>uuid:{}</UDN>\
             <dlna:X_DLNADOC xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">DMR-1.50</dlna:X_DLNADOC>\
             <serviceList>{services}</serviceList></device></root>",
            xml::escape(&device::name(&self.name)),
            env!("CARGO_PKG_VERSION"),
            self.id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_on_the_internet_does_not_lead_here() {
        let check = |host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            is_addressed_directly(&headers)
        };
        assert!(check("192.168.1.2:49494"));
        assert!(check("[fe80::1]:49494"));
        assert!(check("speaker.local:49494"));
        assert!(check("speaker"));
        assert!(!check("evil.example:49494"));
        assert!(is_addressed_directly(&HeaderMap::new()));
    }
}
