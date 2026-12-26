//! The text that stations send along with the audio: what is on now.
//!
//! A station that is asked for it puts a block of text after every so many
//! bytes of audio, and says in its answer how many. Servers have done so since
//! SHOUTcast, whose headers start with `icy-`, and there is no specification.

use std::io::{ErrorKind, Read, Result};

use reqwest::{Url, header::HeaderMap};

use crate::artwork;

/// The header that asks for it.
pub const REQUEST: (&str, &str) = ("Icy-MetaData", "1");

/// Longest text passed on, in characters.
const MAX_TEXT: usize = 200;

/// What a station says is on. Both can be missing, between two songs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnAir {
    /// Usually `Artist - Title`, but nothing says so.
    pub text: Option<String>,
    pub artwork: Option<String>,
}

impl OnAir {
    /// Read a block such as `StreamTitle='...';StreamUrl='...';`. `None` if it
    /// does not say what is on.
    fn parse(block: &[u8]) -> Option<Self> {
        let block = std::str::from_utf8(block).map_or_else(
            // Old encoders send Latin-1, whose bytes are the code points.
            |_| block.iter().copied().map(char::from).collect(),
            str::to_owned,
        );
        let find = |key: &str| {
            let (_, rest) = block.split_once(key)?;
            // Quotes inside are not escaped.
            let (value, _) = rest.split_once("';")?;
            Some(value.trim())
        };
        let text = find("StreamTitle='")?;
        let text: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TEXT)
            .collect();
        Some(Self {
            // Some send the separator without anything around it.
            text: text.contains(char::is_alphanumeric).then_some(text),
            artwork: find("StreamUrl='")
                .filter(|url| is_picture(url))
                .and_then(|url| artwork::address(Some(url.to_owned()))),
        })
    }
}

/// The address is meant for a web page, and few stations name a cover.
fn is_picture(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        let path = url.path().to_ascii_lowercase();
        [".jpg", ".jpeg", ".png", ".webp"]
            .iter()
            .any(|kind| path.ends_with(kind))
    })
}

/// How many bytes of audio there are between two blocks, if the answer with
/// these `headers` has any.
pub fn interval(headers: &HeaderMap) -> Option<usize> {
    let interval = headers.get("icy-metaint")?.to_str().ok()?;
    interval
        .trim()
        .parse()
        .ok()
        .filter(|interval| *interval > 0)
}

/// The audio in `stream`, without the text, which goes to `tell`.
pub struct Audio<R, F> {
    stream: R,
    interval: Option<usize>,
    /// Until the next block.
    left: usize,
    tell: F,
}

impl<R: Read, F: FnMut(OnAir)> Audio<R, F> {
    pub fn new(stream: R, interval: Option<usize>, tell: F) -> Self {
        Self {
            stream,
            interval,
            left: interval.unwrap_or(0),
            tell,
        }
    }

    fn read_block(&mut self) -> Result<()> {
        let mut length = [0];
        self.stream.read_exact(&mut length)?;
        // Empty when nothing has changed.
        let mut block = vec![0; usize::from(length[0]) * 16];
        self.stream.read_exact(&mut block)?;
        if let Some(on_air) = OnAir::parse(&block) {
            (self.tell)(on_air);
        }
        Ok(())
    }
}

impl<R: Read, F: FnMut(OnAir)> Read for Audio<R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let Some(interval) = self.interval else {
            return self.stream.read(buffer);
        };
        if self.left == 0 && !buffer.is_empty() {
            match self.read_block() {
                Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Ok(0),
                result => result?,
            }
            self.left = interval;
        }
        let wanted = buffer.len().min(self.left);
        let length = self.stream.read(&mut buffer[..wanted])?;
        self.left -= length;
        Ok(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(block: &str) -> Option<String> {
        OnAir::parse(block.as_bytes()).unwrap().text
    }

    #[test]
    fn the_text_is_read_whatever_surrounds_it() {
        for (block, expected) in [
            ("StreamTitle='A - B';json='{}';\0\0", Some("A - B")),
            ("StreamTitle='Don't Stop';", Some("Don't Stop")),
            ("StreamTitle='A';StreamUrl='';\0", Some("A")),
            ("StreamTitle='';", None),
            ("StreamTitle=' - ';", None),
        ] {
            assert_eq!(text(block).as_deref(), expected, "{block}");
        }
        assert_eq!(OnAir::parse(b"StreamUrl='http://a/';"), None);
        assert_eq!(OnAir::parse(b"StreamTitle='cut of"), None);
        let latin = OnAir::parse(b"StreamTitle='F\xfcr immer jung';").unwrap();
        assert_eq!(latin.text.as_deref(), Some("Für immer jung"));
        let long = format!("StreamTitle='{}';", "ä".repeat(500));
        assert_eq!(text(&long).unwrap().chars().count(), MAX_TEXT);
    }

    #[test]
    fn only_a_picture_is_a_cover() {
        for (url, cover) in [
            ("http://a.example/covers/1.jpg", true),
            ("https://a.example/1.PNG?size=2", true),
            ("http://a.example/", false),
            ("&artist=A&title=B.jpg", false),
        ] {
            let block = format!("StreamTitle='A';StreamUrl='{url}';");
            let expected = (cover && artwork::ENABLED).then_some(url);
            let on_air = OnAir::parse(block.as_bytes()).unwrap();
            assert_eq!(on_air.artwork.as_deref(), expected);
        }
    }

    #[test]
    fn the_audio_comes_without_the_text() {
        let mut stream = b"abcd".to_vec();
        let block = b"StreamTitle='x';";
        stream.push(1);
        stream.extend(block);
        stream.extend(b"efgh\0ij");
        let mut told = Vec::new();
        let mut audio = Vec::new();
        Audio::new(&stream[..], Some(4), |on_air| told.push(on_air))
            .read_to_end(&mut audio)
            .unwrap();
        assert_eq!(audio, b"abcdefghij");
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].text.as_deref(), Some("x"));

        // One that sends none, and one that breaks off inside a block.
        for (stream, interval, expected) in [
            (&b"abcdef"[..], None, &b"abcdef"[..]),
            (b"abcd\x02Str", Some(4), b"abcd"),
        ] {
            audio.clear();
            Audio::new(stream, interval, |_| panic!("no text"))
                .read_to_end(&mut audio)
                .unwrap();
            assert_eq!(audio, expected);
        }
    }

    #[test]
    fn the_interval_is_in_the_answer() {
        let mut headers = HeaderMap::new();
        assert_eq!(interval(&headers), None);
        headers.insert("icy-metaint", "16000".parse().unwrap());
        assert_eq!(interval(&headers), Some(16_000));
        headers.insert("icy-metaint", "0".parse().unwrap());
        assert_eq!(interval(&headers), None);
    }
}
