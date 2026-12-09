//! Serves the built workbench and routes WebSocket upgrades to the encrypted RPC transport.
use super::transport::Connection;
use anyhow::{bail, Context, Result};
use std::{
    fs::{self, File},
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};

const MAX_HEAD: usize = 16 * 1024;
include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

pub(super) enum WebRoot {
    Embedded,
    Directory(PathBuf),
}

impl WebRoot {
    pub(super) fn discover(data: &Path, configured: Option<&Path>) -> Result<Option<Self>> {
        if let Some(root) = configured {
            let root = data.join(root);
            if !regular_file(&root.join("index.html"))? {
                bail!("No built browser UI (index.html) in {}", root.display());
            }
            return Ok(Some(Self::Directory(root)));
        }
        Ok((!EMBEDDED_ASSETS.is_empty()).then_some(Self::Embedded))
    }

    fn serve(
        &self,
        file: &str,
        content_type: &str,
        head: bool,
        gzip: bool,
        socket: &mut impl Write,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        let log_download = !head && file.ends_with(".wasm");
        let cache =
            if file.starts_with("agent-web-") { "public, max-age=31536000, immutable" } else { "no-cache" };
        match self {
            Self::Embedded => {
                let compressed = gzip.then(|| GZIP_ASSETS.iter().find(|(name, _)| *name == file)).flatten();
                let Some((_, bytes)) =
                    compressed.or_else(|| EMBEDDED_ASSETS.iter().find(|(name, _)| *name == file))
                else {
                    return text(socket, "404 Not Found", "Not found\n", head);
                };
                headers(socket, "200 OK", content_type, bytes.len() as u64, cache, compressed.is_some())?;
                if !head {
                    if log_download {
                        eprintln!(
                            "WASM download: {file}, {} bytes, gzip={}",
                            bytes.len(),
                            compressed.is_some()
                        );
                    }
                    socket.write_all(bytes)?;
                }
            }
            Self::Directory(root) => {
                let path = root.join(file);
                if !regular_file(&path)? {
                    return text(socket, "404 Not Found", "Not found\n", head);
                }
                let mut asset = File::open(path)?;
                let len = asset.metadata()?.len();
                headers(socket, "200 OK", content_type, len, cache, false)?;
                if !head {
                    if log_download {
                        eprintln!("WASM download: {file}, {len} bytes");
                    }
                    io::copy(&mut (&mut asset).take(len), socket)?;
                }
            }
        }
        socket.flush()?;
        if log_download {
            eprintln!("WASM write complete: {file}, {:.3}s", started.elapsed().as_secs_f64());
        }
        Ok(())
    }
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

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

impl Write for RpcStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

pub(super) fn route<'a>(socket: &'a mut Connection, web: Option<&WebRoot>) -> Result<Option<RpcStream<'a>>> {
    let mut buffered = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        let room = (MAX_HEAD - buffered.len()).min(chunk.len());
        if room == 0 {
            text(socket, "431 Request Header Fields Too Large", "Request headers too large\n", false)?;
            return Ok(None);
        }
        let read = socket.read(&mut chunk[..room])?;
        if read == 0 {
            if !buffered.is_empty() {
                text(socket, "400 Bad Request", "Incomplete HTTP request\n", false)?;
            }
            return Ok(None);
        }
        let start = buffered.len().saturating_sub(3);
        buffered.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffered[start..].windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break start + end + 4;
        }
    };
    socket.finish_head()?;
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut fields);
    if !request
        .parse(&buffered[..head_end])
        .is_ok_and(|status| status == httparse::Status::Complete(head_end))
        || request.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("Transfer-Encoding")
                || (header.name.eq_ignore_ascii_case("Content-Length") && header.value != b"0")
        })
    {
        text(socket, "400 Bad Request", "Invalid HTTP request\n", false)?;
        return Ok(None);
    }
    let method = request.method.context("Missing HTTP method")?;
    let target = request.path.context("Missing HTTP target")?;
    let is_head = method == "HEAD";
    if method != "GET" && !is_head {
        socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET, HEAD\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(None);
    }
    if target == "/rpc" {
        if method == "GET"
            && request.headers.iter().any(|header| {
                header.name.eq_ignore_ascii_case("Upgrade") && header.value.eq_ignore_ascii_case(b"websocket")
            })
        {
            return Ok(Some(RpcStream { buffered: Cursor::new(buffered), socket }));
        }
        socket.write_all(b"HTTP/1.1 426 Upgrade Required\r\nUpgrade: websocket\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(None);
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    match (web, asset(path)) {
        (Some(web), Some((file, mime))) => web.serve(file, mime, is_head, accepts_gzip(request.headers), socket)?,
        (None, Some(("index.html", _))) => text(socket, "503 Service Unavailable", "Browser UI not embedded. Run trunk build --release, then rebuild the executable. WebSocket RPC is available at /rpc.\n", is_head)?,
        _ => text(socket, "404 Not Found", "Not found\n", is_head)?,
    }
    Ok(None)
}

/// Serve only the HTML entry point, icons, and top-level JS/WASM bundles.
/// Do not serve arbitrary files, subdirectories, or percent-encoded path components.
fn asset(path: &str) -> Option<(&str, &'static str)> {
    if matches!(path, "/" | "/index.html") {
        return Some(("index.html", "text/html; charset=utf-8"));
    }
    if path == "/icon.ico" {
        return Some(("icon.ico", "image/x-icon"));
    }
    if path == "/icon.png" {
        return Some(("icon.png", "image/png"));
    }
    if path == "/icon-192.png" {
        return Some(("icon-192.png", "image/png"));
    }
    if path == "/manifest.webmanifest" {
        return Some(("manifest.webmanifest", "application/manifest+json"));
    }
    if path == "/service-worker.js" {
        return Some(("service-worker.js", "text/javascript; charset=utf-8"));
    }
    if path == "/icon.svg" {
        return Some(("icon.svg", "image/svg+xml"));
    }
    let file = path.strip_prefix('/')?;
    let (stem, extension) = file.rsplit_once('.')?;
    if !(stem == "agent-web" || stem.starts_with("agent-web-") || stem.starts_with("agent-web_"))
        || !stem.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let content_type = match extension {
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        _ => return None,
    };
    Some((file, content_type))
}

fn accepts_gzip(headers: &[httparse::Header<'_>]) -> bool {
    headers.iter().filter(|h| h.name.eq_ignore_ascii_case("Accept-Encoding")).any(|h| {
        String::from_utf8_lossy(h.value).split(',').any(|coding| {
            let mut parts = coding.split(';');
            parts.next().unwrap_or("").trim().eq_ignore_ascii_case("gzip")
                && parts.all(|p| {
                    p.trim().strip_prefix("q=").is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0))
                })
        })
    })
}

fn headers(
    socket: &mut impl Write,
    status: &str,
    mime: &str,
    len: u64,
    cache: &str,
    gzip: bool,
) -> io::Result<()> {
    let encoding = if gzip { "Content-Encoding: gzip\r\n" } else { "" };
    write!(socket, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nCache-Control: {cache}\r\nVary: Accept-Encoding\r\n{encoding}X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n")
}

fn text(socket: &mut impl Write, status: &str, body: &str, head: bool) -> Result<()> {
    headers(socket, status, "text/plain; charset=utf-8", body.len() as u64, "no-store", false)?;
    if !head {
        socket.write_all(body.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{TcpListener, TcpStream},
        time::Duration,
    };

    fn without_bundle(request: &[u8]) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        client.write_all(request)?;
        let mut server = Connection::new(listener.accept()?.0, None, Duration::from_secs(5))?;
        assert!(route(&mut server, None)?.is_none());
        drop(server);
        let mut response = String::new();
        client.read_to_string(&mut response)?;
        Ok(response)
    }

    #[test]
    fn gzip_negotiation_respects_explicit_refusal() {
        for (value, expected) in
            [("gzip, deflate, br", true), ("gzip;q=0.5", true), ("gzip;q=0", false), ("br", false)]
        {
            assert_eq!(
                accepts_gzip(&[httparse::Header { name: "Accept-Encoding", value: value.as_bytes() }]),
                expected
            );
        }
    }

    #[test]
    fn embedded_wasm_supports_standard_http_gzip_and_head() -> Result<()> {
        let Some((file, compressed)) = GZIP_ASSETS.first() else { return Ok(()) };
        let raw = EMBEDDED_ASSETS.iter().find(|(name, _)| name == file).unwrap().1;
        assert!(raw.starts_with(b"\0asm"));
        assert!(compressed.starts_with(&[0x1f, 0x8b]));
        for gzip in [false, true] {
            let expected = if gzip { *compressed } else { raw };
            for head in [false, true] {
                let mut response = Vec::new();
                WebRoot::Embedded.serve(file, "application/wasm", head, gzip, &mut response)?;
                let start = response.windows(4).position(|p| p == b"\r\n\r\n").unwrap() + 4;
                let headers = std::str::from_utf8(&response[..start])?;
                assert!(headers.contains(&format!("Content-Length: {}\r\n", expected.len())));
                assert!(headers.contains("Vary: Accept-Encoding\r\n"));
                assert_eq!(headers.contains("Content-Encoding: gzip\r\n"), gzip);
                assert_eq!(&response[start..], if head { &[][..] } else { expected });
            }
        }
        Ok(())
    }

    #[test]
    fn missing_bundle_does_not_mask_the_rpc_route() -> Result<()> {
        assert!(without_bundle(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")?
            .starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(without_bundle(b"GET /rpc HTTP/1.1\r\nHost: localhost\r\n\r\n")?
            .starts_with("HTTP/1.1 426 Upgrade Required\r\n"));
        Ok(())
    }

    #[test]
    fn rejects_oversized_or_body_framed_requests() -> Result<()> {
        let mut oversized = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
        oversized.resize(MAX_HEAD, b'x');
        assert!(without_bundle(&oversized)?.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"));
        assert!(without_bundle(b"GET /rpc HTTP/1.1\r\nContent-Length: 1\r\nUpgrade: websocket\r\n\r\n")?
            .starts_with("HTTP/1.1 400 Bad Request\r\n"));
        Ok(())
    }
}
