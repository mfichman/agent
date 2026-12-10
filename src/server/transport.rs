//! A TLS connection carrying the HTTP router and the WebSocket RPC.
use anyhow::{ensure, Context, Result};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig, ServerConnection, StreamOwned,
};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    path::Path,
    sync::Arc,
    time::Duration,
};

pub fn tls_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("Cannot read HTTPS certificate chain {}", cert.display()))?;
    ensure!(!certs.is_empty(), "No PEM certificates in {}", cert.display());
    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("Cannot read HTTPS private key {}", key.display()))?;
    let mut tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("Invalid HTTPS certificate chain or private key")?;
    // The router implements HTTP/1.1, including the WebSocket upgrade.
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(tls))
}

pub(super) struct Connection(StreamOwned<ServerConnection, TcpStream>);

impl Connection {
    pub(super) fn new(tcp: TcpStream, tls: Arc<ServerConfig>) -> Result<Self> {
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        #[cfg(windows)]
        limit_packet_size(&tcp)?;
        Ok(Self(StreamOwned::new(ServerConnection::new(tls)?, tcp)))
    }

    pub(super) fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.0.get_mut().set_read_timeout(Some(timeout))
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.0.conn.send_close_notify();
        self.0.flush()
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// VPN paths can drop larger packets without reporting their MTU. Limit only this
/// connection so Windows segments TCP safely without changing the network interface.
#[cfg(windows)]
fn limit_packet_size(tcp: &TcpStream) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, WSAGetLastError, IPPROTO_IP, IPPROTO_IPV6, IPV6_USER_MTU, IP_USER_MTU, SOCKET_ERROR,
    };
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
