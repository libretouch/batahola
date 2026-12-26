//! A file on a web server, read as if it were local.

use std::io::{self, Read, Seek, SeekFrom};

use batahola_core::Error;
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header,
};
use symphonia::core::io::MediaSource;

use crate::decode;

/// Going ahead less than this reads on instead of asking the server again.
const SKIP: u64 = 128 * 1024;
/// How often a dropped connection is made again before giving up on it.
const RETRIES: u32 = 3;

pub struct HttpFile {
    client: Client,
    url: String,
    body: Option<Response>,
    /// Where `body` is.
    at: u64,
    /// Where the next read is to start.
    wanted: u64,
    length: Option<u64>,
    /// Whether the server can start anywhere.
    ranges: bool,
}

impl HttpFile {
    pub fn open(client: Client, url: &str) -> Result<Self, Error> {
        let body = decode::open(&client, url, false)?;
        let ranges = body
            .headers()
            .get(header::ACCEPT_RANGES)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"bytes"));
        Ok(Self {
            client,
            // Not `url`, which may have been a playlist or a redirection.
            url: body.url().to_string(),
            length: body.content_length(),
            body: Some(body),
            at: 0,
            wanted: 0,
            ranges,
        })
    }

    fn connect(&mut self) -> io::Result<()> {
        let response = self
            .client
            .get(&self.url)
            .header(header::RANGE, format!("bytes={}-", self.wanted))
            .send()
            .map_err(io::Error::other)?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(io::Error::other(format!(
                "{}: asked for a part, got {}",
                self.url,
                response.status()
            )));
        }
        self.body = Some(response);
        self.at = self.wanted;
        Ok(())
    }

    /// Get `body` to where it is wanted.
    fn catch_up(&mut self) -> io::Result<()> {
        if let Some(body) = &mut self.body
            && let Some(ahead) = self.wanted.checked_sub(self.at)
            && ahead <= SKIP
        {
            let skipped = io::copy(&mut body.take(ahead), &mut io::sink())?;
            self.at += skipped;
            if skipped == ahead {
                return Ok(());
            }
        }
        self.connect()
    }

    fn read_once(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.catch_up()?;
        let Some(body) = &mut self.body else {
            return Ok(0);
        };
        let count = body.read(buffer)?;
        if count == 0 && self.length.is_some_and(|length| self.at < length) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.at += count as u64;
        self.wanted = self.at;
        Ok(count)
    }
}

impl Read for HttpFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.length.is_some_and(|length| self.wanted >= length) {
            return Ok(0);
        }
        let mut attempt = 0;
        loop {
            match self.read_once(buffer) {
                // Servers hang up on whoever pauses for long.
                Err(err) if self.is_seekable() && attempt < RETRIES => {
                    tracing::debug!(%err, attempt, "reading a track, trying again");
                    self.body = None;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

impl Seek for HttpFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let wanted = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.wanted.checked_add_signed(offset),
            SeekFrom::End(offset) => self
                .length
                .and_then(|length| length.checked_add_signed(offset)),
        };
        self.wanted = wanted.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.wanted)
    }
}

impl MediaSource for HttpFile {
    fn is_seekable(&self) -> bool {
        self.ranges && self.length.is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.length
    }
}
