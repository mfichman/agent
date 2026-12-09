//! The HTTP router and WebSocket RPC share the same connection, with optional TLS.
use anyhow::{ensure, Context, Result};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig, ServerConnection, Stream,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct HttpsConfig {
    pub listen: SocketAddr,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen_extra: Vec<SocketAddr>,
    /// PEM certificate chain (leaf first); relative paths are based at the data directory.
    pub cert: PathBuf,
    /// Unencrypted PEM private key matching the leaf certificate.
    pub key: PathBuf,
}

impl HttpsConfig {
    pub(super) fn load(&self, data: &Path) -> Result<Arc<ServerConfig>> {
        let cert_path = data.join(&self.cert);
        let key_path = data.join(&self.key);
        let certs = CertificateDer::pem_file_iter(&cert_path)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .with_context(|| format!("Cannot read HTTPS certificate chain {}", cert_path.display()))?;
        ensure!(!certs.is_empty(), "No PEM certificates in {}", cert_path.display());
        let key = PrivateKeyDer::from_pem_file(&key_path)
            .with_context(|| format!("Cannot read HTTPS private key {}", key_path.display()))?;
        let mut tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("Invalid HTTPS certificate chain or private key")?;
        // The router implements HTTP/1.1, including the WebSocket upgrade.
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(tls))
    }
}

struct Socket {
    tcp: TcpStream,
    // Enforce one deadline on the raw socket so reads inside rustls cannot extend it
    // by receiving partial TLS records or handshake messages.
    head_deadline: Option<Instant>,
    timeout: Duration,
}

impl Socket {
    fn remaining(&self) -> io::Result<Duration> {
        let timeout =
            self.head_deadline.map_or(self.timeout, |end| end.saturating_duration_since(Instant::now()));
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TLS handshake or HTTP request header timed out",
            ));
        }
        Ok(timeout)
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.head_deadline.is_some() {
            self.tcp.set_read_timeout(Some(self.remaining()?))?;
        }
        self.tcp.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.head_deadline.is_some() {
            self.tcp.set_write_timeout(Some(self.remaining()?))?;
        }
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

pub(super) struct Connection {
    socket: Socket,
    tls: Option<ServerConnection>,
}

impl Connection {
    pub(super) fn new(tcp: TcpStream, tls: Option<Arc<ServerConfig>>, timeout: Duration) -> Result<Self> {
        tcp.set_nonblocking(false)?;
        tcp.set_nodelay(true)?;
        #[cfg(windows)]
        limit_packet_size(&tcp)?;
        Ok(Self {
            socket: Socket { tcp, head_deadline: Some(Instant::now() + timeout), timeout },
            tls: tls.map(ServerConnection::new).transpose()?,
        })
    }

    pub(super) fn finish_head(&mut self) -> io::Result<()> {
        self.socket.head_deadline = None;
        self.socket.tcp.set_read_timeout(Some(self.socket.timeout))?;
        self.socket.tcp.set_write_timeout(Some(self.socket.timeout))
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        if let Some(tls) = &mut self.tls {
            tls.send_close_notify();
        }
        self.flush()
    }
}

#[cfg(windows)]
fn limit_packet_size(tcp: &TcpStream) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, WSAGetLastError, IPPROTO_IP, IPPROTO_IPV6, IPV6_USER_MTU, IP_USER_MTU, SOCKET_ERROR,
    };

    // VPN paths can drop larger packets without reporting their MTU. Limit only this
    // connection so Windows segments TCP safely without changing the network interface.
    let mtu = 1280u32;
    let (level, option) = if tcp.local_addr()?.ip().to_canonical().is_ipv4() {
        (IPPROTO_IP, IP_USER_MTU)
    } else {
        (IPPROTO_IPV6, IPV6_USER_MTU)
    };
    let result = unsafe {
        setsockopt(
            tcp.as_raw_socket() as _,
            level,
            option,
            (&mtu as *const u32).cast(),
            size_of_val(&mtu) as i32,
        )
    };
    if result == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{net::TcpListener, os::windows::io::AsRawSocket};
    use windows_sys::Win32::Networking::WinSock::{getsockopt, IPPROTO_IP, IP_USER_MTU};

    #[test]
    fn packet_limit_is_local_to_the_accepted_connection() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let client = TcpStream::connect(listener.local_addr()?)?;
        let server = listener.accept()?.0;
        let mtu = |socket| {
            let mut value = 0u32;
            let mut size = size_of_val(&value) as i32;
            assert_eq!(
                unsafe {
                    getsockopt(socket, IPPROTO_IP, IP_USER_MTU, (&mut value as *mut u32).cast(), &mut size)
                },
                0
            );
            value
        };
        let original = mtu(client.as_raw_socket() as _);
        let connection = Connection::new(server, None, Duration::from_secs(5))?;
        assert_eq!(mtu(connection.socket.tcp.as_raw_socket() as _), 1280);
        assert_eq!(mtu(client.as_raw_socket() as _), original);
        assert_eq!(mtu(listener.as_raw_socket() as _), original);
        Ok(())
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.tls {
            Some(tls) => Stream::new(tls, &mut self.socket).read(buf),
            None => self.socket.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.tls {
            Some(tls) => Stream::new(tls, &mut self.socket).write(buf),
            None => self.socket.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.tls {
            Some(tls) => Stream::new(tls, &mut self.socket).flush(),
            None => self.socket.flush(),
        }
    }
}
