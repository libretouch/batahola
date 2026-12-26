//! The little XML that UPnP needs.

use std::{fmt::Write as _, time::Duration};

use batahola_core::TrackMetadata;
use roxmltree::{Document, Node};

use crate::artwork;

use super::{player::Media, service::FORMATS};

/// `text` for use in an element or attribute. Applied twice where a document
/// is carried inside another.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not allowed in XML in any form.
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

/// `document` with those ampersands escaped that begin nothing. Some servers
/// forget it for the name that they have been given.
pub fn repair(document: &str) -> String {
    let mut parts = document.split('&');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let entity = part.split_once(';').is_some_and(|(name, _)| {
            let name = name.strip_prefix('#').unwrap_or(name);
            !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        out.push_str(if entity { "&" } else { "&amp;" });
        out.push_str(part);
    }
    out
}

/// `H:MM:SS`, as UPnP writes times.
pub fn time(time: Duration) -> String {
    let seconds = time.as_secs();
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// `H+:MM:SS[.F+]`, or `None` if it is not one.
pub fn parse_time(text: &str) -> Option<Duration> {
    let mut parts = text.trim().split(':');
    let hours: u32 = parts.next()?.parse().ok()?;
    let minutes: u32 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || minutes >= 60 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    let whole = u64::from(hours) * 3600 + u64::from(minutes) * 60;
    Some(Duration::from_secs(whole) + Duration::from_secs_f64(seconds))
}

fn text(node: Node<'_, '_>) -> Option<String> {
    let text = node.text()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The media at `uri`, which the DIDL-Lite document `description` is about.
/// Senders get these wrong in many ways, so whatever is missing or cannot be
/// read is left out.
pub fn media(uri: String, description: String) -> Media {
    let mut metadata = Document::parse(&description)
        .map(|document| describe(&document, &uri))
        .unwrap_or_default();
    if metadata.title.is_none() {
        metadata.title = file_name(&uri);
    }
    Media {
        uri,
        description,
        metadata,
    }
}

fn describe(document: &Document<'_>, uri: &str) -> TrackMetadata {
    let Some(item) = document
        .descendants()
        .find(|node| node.tag_name().name() == "item")
    else {
        return TrackMetadata::default();
    };
    describe_item(item, uri)
}

fn describe_item(item: Node<'_, '_>, uri: &str) -> TrackMetadata {
    let find = |name: &str| {
        item.children()
            .filter(|node| node.tag_name().name() == name)
            .find_map(text)
    };
    let resources = || {
        item.children()
            .filter(|node| node.tag_name().name() == "res")
    };
    let duration = resources()
        .find(|res| res.text().map(str::trim) == Some(uri))
        .or_else(|| resources().next())
        .and_then(|res| parse_time(res.attribute("duration")?))
        .filter(|duration| !duration.is_zero());
    TrackMetadata {
        title: find("title"),
        artist: find("artist").or_else(|| find("creator")),
        album: find("album"),
        genre: find("genre"),
        track_number: find("originalTrackNumber").and_then(|number| number.parse().ok()),
        artwork_uri: artwork::address(find("albumArtURI")),
        duration,
        ..TrackMetadata::default()
    }
}

/// Something that a media server has.
#[derive(Debug, PartialEq, Eq)]
pub enum Object {
    Container {
        id: String,
        title: String,
        artwork: Option<String>,
    },
    Track {
        id: String,
        parent: String,
        media: Box<Media>,
    },
}

/// What is in the DIDL-Lite document `text` that can be opened or played,
/// and how many objects there are in all.
pub fn objects(text: &str) -> Option<(Vec<Object>, usize)> {
    let document = Document::parse(text).ok()?;
    let root = document.root_element();
    // Declares the namespaces, which each item needs when it is on its own.
    let first = root.first_child().map_or(0, |child| child.range().start);
    let opening = text.get(root.range().start..first).unwrap_or_default();
    let mut count = 0;
    let objects = root
        .children()
        .filter(Node::is_element)
        .inspect(|_| count += 1)
        .filter_map(|object| {
            let id = object.attribute("id")?.to_owned();
            if object.tag_name().name() == "container" {
                let find = |name: &str| {
                    object
                        .children()
                        .filter(|node| node.tag_name().name() == name)
                        .find_map(self::text)
                };
                return Some(Object::Container {
                    id,
                    title: find("title")?,
                    artwork: artwork::address(find("albumArtURI")),
                });
            }
            let uri = playable(object)?;
            let mut metadata = describe_item(object, &uri);
            if metadata.title.is_none() {
                metadata.title = file_name(&uri);
            }
            Some(Object::Track {
                id,
                parent: object.attribute("parentID").unwrap_or_default().to_owned(),
                media: Box::new(Media {
                    description: format!("{opening}{}</DIDL-Lite>", &text[object.range()]),
                    uri,
                    metadata,
                }),
            })
        })
        .collect();
    Some((objects, count))
}

/// Where to get `item` in a form that can be decoded.
fn playable(item: Node<'_, '_>) -> Option<String> {
    item.children()
        .filter(|node| node.tag_name().name() == "res")
        .find_map(|res| {
            let mut protocol = res.attribute("protocolInfo")?.split(':');
            let web = protocol.next()? == "http-get";
            let kind = protocol.nth(1)?.split(';').next()?.trim();
            let known = FORMATS.iter().any(|known| kind.eq_ignore_ascii_case(known));
            text(res).filter(|_| web && known)
        })
}

/// The last part of the path, without its extension.
fn file_name(uri: &str) -> Option<String> {
    let url = reqwest::Url::parse(uri).ok()?;
    let name = url.path_segments()?.next_back()?.to_owned();
    let name = name.rsplit_once('.').map_or(&*name, |(name, _)| name);
    let mut bytes = Vec::new();
    let mut rest = name.as_bytes();
    while let [first, tail @ ..] = rest {
        if let (b'%', Some(byte)) = (first, tail.get(..2).and_then(hex)) {
            bytes.push(byte);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    let name = String::from_utf8_lossy(&bytes).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

fn hex(digits: &[u8]) -> Option<u8> {
    u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// A SOAP request.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub action: String,
    arguments: Vec<(String, String)>,
}

impl Call {
    /// Read the envelope in `body`.
    pub fn parse(body: &str) -> Option<Self> {
        let document = Document::parse(body).ok()?;
        let action = document
            .descendants()
            .find(|node| node.tag_name().name() == "Body")?
            .children()
            .find(Node::is_element)?;
        Some(Self {
            action: action.tag_name().name().to_owned(),
            arguments: action
                .children()
                .filter(Node::is_element)
                .map(|argument| {
                    let name = argument.tag_name().name().to_owned();
                    // Some senders put CDATA next to plain text.
                    let value = argument.children().filter_map(|part| part.text());
                    (name, value.collect())
                })
                .collect(),
        })
    }

    pub fn argument(&self, name: &str) -> Option<&str> {
        self.arguments
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

const ENVELOPE: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
    s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>";
const ENVELOPE_END: &str = "</s:Body></s:Envelope>";

/// A SOAP request.
pub fn request(service: &str, action: &str, arguments: &[(&str, &str)]) -> String {
    let mut out = format!("{ENVELOPE}<u:{action} xmlns:u=\"{service}\">");
    for (name, value) in arguments {
        let _ = write!(out, "<{name}>{}</{name}>", escape(value));
    }
    let _ = write!(out, "</u:{action}>{ENVELOPE_END}");
    out
}

/// The answer to a SOAP request.
pub fn answer(service: &str, action: &str, arguments: &[(&str, String)]) -> String {
    let mut out = format!("{ENVELOPE}<u:{action}Response xmlns:u=\"{service}\">");
    for (name, value) in arguments {
        let _ = write!(out, "<{name}>{}</{name}>", escape(value));
    }
    let _ = write!(out, "</u:{action}Response>{ENVELOPE_END}");
    out
}

/// The answer to a SOAP request that failed.
pub fn fault(code: u16, description: &str) -> String {
    format!(
        "{ENVELOPE}<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>\
         <detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode>\
         <errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault>{ENVELOPE_END}"
    )
}

/// The body of an event.
pub fn properties(variables: &[(&str, String)]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">",
    );
    for (name, value) in variables {
        let _ = write!(
            out,
            "<e:property><{name}>{}</{name}></e:property>",
            escape(value)
        );
    }
    out.push_str("</e:propertyset>");
    out
}

/// The value of `LastChange`, whose variables are collected in one document.
pub fn last_change(namespace: &str, variables: &[(&str, String)]) -> String {
    let mut out = format!("<Event xmlns=\"{namespace}\"><InstanceID val=\"0\">");
    for (name, value) in variables {
        let channel = if matches!(*name, "Volume" | "Mute") {
            " channel=\"Master\""
        } else {
            ""
        };
        let _ = write!(out, "<{name}{channel} val=\"{}\"/>", escape(value));
    }
    out.push_str("</InstanceID></Event>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_and_written() {
        assert_eq!(time(Duration::from_secs(3_725)), "1:02:05");
        assert_eq!(parse_time("1:02:05"), Some(Duration::from_secs(3_725)));
        assert_eq!(
            parse_time("00:00:01.500"),
            Some(Duration::from_millis(1_500))
        );
        for bad in [
            "", "5", "1:60:00", "0:00:-1", "0:00:inf", "0:00:NaN", "1:2:3:4",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_bare_ampersand_is_repaired() {
        assert_eq!(
            repair("<a>R&B &amp; Jazz &#38; &; & so; on</a>"),
            "<a>R&amp;B &amp; Jazz &#38; &amp;; &amp; so; on</a>"
        );
    }

    #[test]
    fn a_description_is_read() {
        let media = media(
            "http://a/2.flac".into(),
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/">
            <item id="1"><dc:title>Rock &amp; Roll</dc:title><dc:creator>Someone</dc:creator>
            <upnp:artist>The Band</upnp:artist><upnp:album>First</upnp:album>
            <upnp:albumArtURI>http://a/cover.jpg</upnp:albumArtURI>
            <res protocolInfo="x" duration="0:01:00">http://a/1.mp3</res>
            <res protocolInfo="x" duration="0:03:20.5">http://a/2.flac</res></item></DIDL-Lite>"#
                .into(),
        );
        let metadata = media.metadata;
        assert_eq!(metadata.title.as_deref(), Some("Rock & Roll"));
        assert_eq!(metadata.artist.as_deref(), Some("The Band"));
        assert_eq!(metadata.album.as_deref(), Some("First"));
        assert_eq!(
            metadata.artwork_uri.as_deref(),
            artwork::ENABLED.then_some("http://a/cover.jpg")
        );
        assert_eq!(metadata.duration, Some(Duration::from_millis(200_500)));
    }

    #[test]
    fn without_a_description_the_file_name_has_to_do() {
        let title = |uri: &str| media(uri.into(), "not xml".into()).metadata.title;
        assert_eq!(
            title("http://a/b/My%20Song%C3%A4.v2.mp3?x=1").as_deref(),
            Some("My Songä.v2")
        );
        assert_eq!(title("http://a/100%").as_deref(), Some("100%"));
        assert_eq!(title("http://a/"), None);
    }

    #[test]
    fn the_objects_of_a_media_server_are_read() {
        let document = r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/">
<container id="1$7" parentID="1"><dc:title>Album &amp; more</dc:title><upnp:albumArtURI>http://10.0.0.1/7.jpg</upnp:albumArtURI></container>
<item id="1$8" parentID="1"><dc:title>Song</dc:title><upnp:artist>Band</upnp:artist>
<res protocolInfo="http-get:*:audio/x-unknown:*">http://10.0.0.1/1.x</res>
<res protocolInfo="http-get:*:audio/mpeg:DLNA.ORG_PN=MP3" duration="0:01:00">http://10.0.0.1/1.mp3?a=1&amp;b=2</res></item>
<item id="1$9" parentID="1"><dc:title>Film</dc:title><res protocolInfo="http-get:*:video/mp4:*">http://10.0.0.1/2.mp4</res></item>
</DIDL-Lite>"#;
        let (objects, count) = objects(document).unwrap();
        assert_eq!((objects.len(), count), (2, 3));
        assert_eq!(
            objects[0],
            Object::Container {
                id: "1$7".into(),
                title: "Album & more".into(),
                artwork: artwork::address(Some("http://10.0.0.1/7.jpg".into())),
            }
        );
        let Object::Track { id, parent, media } = &objects[1] else {
            panic!("not a track");
        };
        assert_eq!((id.as_str(), parent.as_str()), ("1$8", "1"));
        assert_eq!(media.uri, "http://10.0.0.1/1.mp3?a=1&b=2");
        assert_eq!(media.metadata.duration, Some(Duration::from_mins(1)));
        // What is passed on about it can be read on its own.
        let again = super::media(media.uri.clone(), media.description.clone());
        assert_eq!(again, **media);
        assert!(super::objects("nonsense").is_none());
    }

    #[test]
    fn a_call_is_read() {
        let call = Call::parse(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>
            <Speed>1</Speed><Empty/></u:Play></s:Body></s:Envelope>"#,
        )
        .unwrap();
        assert_eq!(call.action, "Play");
        assert_eq!(call.argument("InstanceID"), Some("0"));
        assert_eq!(call.argument("Empty"), Some(""));
        assert_eq!(call.argument("Else"), None);
        assert_eq!(Call::parse("<a/>"), None);
        assert_eq!(Call::parse("GET /"), None);
    }

    #[test]
    fn what_is_written_can_be_read() {
        let inner = last_change(
            "ns",
            &[("CurrentTrackMetaData", "<a b=\"c\">&amp;</a>".into())],
        );
        let outer = properties(&[("LastChange", inner.clone())]);
        let outer = Document::parse(&outer).unwrap();
        let carried = outer
            .descendants()
            .find(|node| node.has_tag_name("LastChange"))
            .and_then(|node| node.text())
            .unwrap();
        assert_eq!(carried, inner);
        let inner = Document::parse(carried).unwrap();
        let value = inner
            .descendants()
            .find_map(|node| node.attribute("val").filter(|value| *value != "0"));
        assert_eq!(value, Some("<a b=\"c\">&amp;</a>"));
        Document::parse(&fault(701, "x")).unwrap();
        Document::parse(&answer("urn:x", "Play", &[("A", "\u{1}<".into())])).unwrap();
    }
}
