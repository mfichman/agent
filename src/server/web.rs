//! Serves the embedded browser app and routes WebSocket upgrades at /rpc to the RPC.
use super::transport::Connection;
use anyhow::{Context, Result};
use std::{
    borrow::Cow,
    io::{self, Cursor, Read, Write},
    path::Path,
    time::Duration,
};

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

/// Replays the bytes consumed while routing. Tungstenite still validates the full upgrade.
pub(super) struct RpcStream<'a> {
    buffered: Cursor<Vec<u8>>,
    socket: &'a mut Connection,
}

impl Read for RpcStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.buffered.position() < self.buffered.get_ref().len() as u64 {
            self.buffered.read(buf)
        } else {
            self.socket.read(buf)
        }
    }
}

impl RpcStream<'_> {
    pub(super) fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }
}

impl Write for RpcStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// Answers a plain HTTP request itself, or returns the stream of a WebSocket upgrade. With
/// `dist`, files come from that development bundle directory instead of the executable.
pub(super) fn route<'a>(socket: &'a mut Connection, dist: Option<&Path>) -> Result<Option<RpcStream<'a>>> {
    let mut buffered = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        if buffered.len() > 16 * 1024 {
            return text(socket, "431 Request Header Fields Too Large", "Request headers too large\n");
        }
        let read = socket.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        let start = buffered.len().saturating_sub(3);
        buffered.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffered[start..].windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break start + end + 4;
        }
    };
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut fields);
    if !request.parse(&buffered[..head_end]).is_ok_and(|status| status.is_complete()) {
        return text(socket, "400 Bad Request", "Invalid HTTP request\n");
    }
    let header =
        |name: &str| request.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name)).map(|h| h.value);
    let target = request.path.context("Missing HTTP target")?;
    let head = request.method == Some("HEAD");
    if !head && request.method != Some("GET") {
        return text(socket, "405 Method Not Allowed", "Use GET\n");
    }
    if target == "/rpc" {
        if header("Upgrade").is_some_and(|value| value.eq_ignore_ascii_case(b"websocket")) {
            return Ok(Some(RpcStream { buffered: Cursor::new(buffered), socket }));
        }
        return text(socket, "426 Upgrade Required", "Connect with a WebSocket\n");
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let file = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
    let plain_name =
        !file.starts_with('.') && file.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    let bytes: Option<Cow<[u8]>> = match dist {
        Some(dist) => plain_name.then(|| std::fs::read(dist.join(file)).ok().map(Cow::Owned)).flatten(),
        None => {
            EMBEDDED_ASSETS.iter().find(|(name, _)| *name == file).map(|(_, bytes)| Cow::Borrowed(*bytes))
        }
    };
    let Some(bytes) = bytes else {
        return text(socket, "404 Not Found", "Not found\n");
    };
    // Precompressed WASM keeps decoding in the browser's network stack.
    let gzip = header("Accept-Encoding").is_some_and(|value| String::from_utf8_lossy(value).contains("gzip"));
    let compressed = GZIP_ASSETS.iter().find(|(name, _)| gzip && dist.is_none() && *name == file);
    let compressed = compressed.map(|(_, bytes)| *bytes);
    let mime = match file.rsplit_once('.').map_or("", |(_, extension)| extension) {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    };
    // Bundle names include a content hash, so they never change.
    let cache =
        if file.starts_with("agent-web-") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let encoding = if compressed.is_some() { "Content-Encoding: gzip\r\n" } else { "" };
    let body = compressed.unwrap_or(&bytes);
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: {cache}\r\n\
         Vary: Accept-Encoding\r\n{encoding}X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if !head {
        socket.write_all(body)?;
    }
    Ok(None)
}

fn text<'a>(socket: &mut impl Write, status: &str, body: &str) -> Result<Option<RpcStream<'a>>> {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(None)
}
