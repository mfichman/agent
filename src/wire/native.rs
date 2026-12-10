use super::{reply, request, Identity, MAX_MESSAGE};
use crate::{
    protocol::{Packet, Request, Response, ServerEvent, VERSION},
    session::{Agent, EventSource},
};
use anyhow::{bail, Context, Result};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    time::Duration,
};
use tungstenite::{protocol::WebSocketConfig, Message, WebSocket};

pub struct RemoteAgent {
    identity: Identity,
    endpoint: url::Url,
    connect_address: Option<SocketAddr>,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
}

impl RemoteAgent {
    pub fn new(identity: Identity) -> Result<Self> {
        let endpoint = identity.endpoint()?;
        Ok(Self { identity, endpoint, connect_address: None, tls: None })
    }

    /// Dial a local listener while validating TLS against the identity's hostname.
    pub fn connect_at(mut self, address: SocketAddr) -> Self {
        self.connect_address = Some(address);
        self
    }

    /// Verify the server against these roots instead of the public web roots.
    pub fn trusting(mut self, tls: std::sync::Arc<rustls::ClientConfig>) -> Self {
        self.tls = Some(tls);
        self
    }
}

fn limits() -> WebSocketConfig {
    WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE))
}

/// Dial, handshake, and (for streams) send the subscribe request. One-shot
/// calls pass a read timeout; a stream passes none and blocks in reads.
#[allow(clippy::too_many_arguments)]
fn dial(
    identity: &Identity,
    endpoint: &url::Url,
    connect_address: Option<SocketAddr>,
    tls: &Option<std::sync::Arc<rustls::ClientConfig>>,
    read_timeout: Option<Duration>,
    subscribe: Option<&Request>,
) -> Result<WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>> {
    let port = endpoint.port().unwrap_or(443);
    let addresses = match connect_address {
        Some(address) => vec![address],
        None => (endpoint.host_str().context("No WebSocket host")?.trim_matches(['[', ']']), port)
            .to_socket_addrs()?
            .collect(),
    };
    let mut socket = None;
    let mut failure = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(stream) => {
                socket = Some(stream);
                break;
            }
            Err(error) => failure = Some(error),
        }
    }
    let socket = socket.with_context(|| failure.map_or("No WebSocket address".into(), |e| e.to_string()))?;
    socket.set_read_timeout(read_timeout)?;
    socket.set_write_timeout(Some(Duration::from_secs(15)))?;
    let (mut ws, _) = tungstenite::client_tls_with_config(
        endpoint.as_str(),
        socket,
        Some(limits()),
        tls.clone().map(tungstenite::Connector::Rustls),
    )
    .map_err(|error| anyhow::anyhow!("WebSocket handshake: {error}"))?;
    if let Some(subscribe) = subscribe {
        ws.send(Message::Binary(request(identity, subscribe)?.into()))?;
    }
    Ok(ws)
}

/// The subscribed push stream. Transient drops reconnect with backoff inside
/// `next_event` (and the daemon re-snapshots pending queries on resubscribe)
/// instead of failing the session; only `Replaced` ends it.
struct RemoteStream {
    identity: Identity,
    endpoint: url::Url,
    connect_address: Option<SocketAddr>,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
    platform: String,
    capabilities: Vec<crate::protocol::Capability>,
    ws: Option<WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>>,
    backoff: Duration,
    /// The snapshot read during the subscribe handshake, delivered first.
    buffered: Option<ServerEvent>,
    refresh: bool,
}

impl RemoteStream {
    fn open(&mut self) -> Result<()> {
        let subscribe =
            Request::Subscribe { platform: self.platform.clone(), capabilities: self.capabilities.clone() };
        let mut ws = dial(
            &self.identity,
            &self.endpoint,
            self.connect_address,
            &self.tls,
            Some(Duration::from_secs(15)),
            Some(&subscribe),
        )?;
        // The daemon registers the subscription, then pushes its snapshot first.
        // Reading it here makes subscribe() synchronous with registration, so
        // presence is visible before the client reports itself connected.
        let bytes = binary(&mut ws)?;
        let packet: Packet<ServerEvent> = rmp_serde::from_slice(&bytes)?;
        anyhow::ensure!(packet.version == VERSION, "Unsupported protocol version: {}", packet.version);
        anyhow::ensure!(matches!(packet.body, ServerEvent::Snapshot(_)), "Expected subscription snapshot");
        self.buffered = Some(packet.body);
        match ws.get_mut() {
            tungstenite::stream::MaybeTlsStream::Plain(socket) => socket.set_read_timeout(None)?,
            tungstenite::stream::MaybeTlsStream::Rustls(socket) => socket.get_mut().set_read_timeout(None)?,
            _ => {}
        }
        self.ws = Some(ws);
        self.backoff = Duration::from_millis(250);
        Ok(())
    }
}

impl EventSource for RemoteStream {
    fn next_event(&mut self) -> Option<ServerEvent> {
        if let Some(event) = self.buffered.take() {
            return Some(event);
        }
        if std::mem::take(&mut self.refresh) {
            return Some(ServerEvent::Changed);
        }
        loop {
            if self.ws.is_none() {
                if !self.backoff.is_zero() {
                    // Reconnect backoff after a drop; not a refresh timer.
                    std::thread::sleep(self.backoff);
                }
                if self.open().is_err() {
                    self.backoff = (self.backoff * 2).min(Duration::from_secs(5));
                    if self.backoff.is_zero() {
                        self.backoff = Duration::from_millis(250);
                    }
                    continue;
                }
                // Changes during the outage may have happened before this stream registered.
                self.refresh = true;
                return self.buffered.take();
            }
            let event = {
                let ws = self.ws.as_mut().unwrap();
                match binary(ws) {
                    Ok(bytes) => match rmp_serde::from_slice::<Packet<ServerEvent>>(&bytes) {
                        Ok(packet) if packet.version == VERSION => Some(packet.body),
                        _ => None,
                    },
                    Err(_) => None,
                }
            };
            match event {
                Some(ServerEvent::Replaced) => return None,
                Some(event) => return Some(event),
                None => self.ws = None,
            }
        }
    }
}

impl Agent for RemoteAgent {
    fn subscribe(
        &mut self,
        platform: &str,
        capabilities: &[crate::protocol::Capability],
    ) -> Result<Box<dyn EventSource>> {
        let mut stream = RemoteStream {
            identity: self.identity.clone(),
            endpoint: self.endpoint.clone(),
            connect_address: self.connect_address,
            tls: self.tls.clone(),
            platform: platform.into(),
            capabilities: capabilities.to_vec(),
            ws: None,
            backoff: Duration::ZERO,
            buffered: None,
            refresh: false,
        };
        // Connect now, so presence is registered before the session reports
        // connected; later drops reconnect inside the reader thread.
        stream.open()?;
        Ok(Box::new(stream))
    }

    fn call(&mut self, value: &Request) -> Result<Response> {
        let mut ws = dial(
            &self.identity,
            &self.endpoint,
            self.connect_address,
            &self.tls,
            Some(Duration::from_secs(15)),
            Some(value),
        )?;
        reply(&binary(&mut ws)?)
    }
}

pub(crate) fn binary<S: Read + Write>(ws: &mut WebSocket<S>) -> Result<tungstenite::Bytes> {
    loop {
        match ws.read()? {
            Message::Binary(bytes) => return Ok(bytes),
            Message::Ping(_) => ws.flush()?,
            Message::Pong(_) => {}
            _ => bail!("Expected a binary WebSocket message"),
        }
    }
}

#[cfg(feature = "host")]
pub(crate) fn accept<S: Read + Write>(socket: S) -> Result<WebSocket<S>> {
    use tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tungstenite::http::StatusCode;
    let ws = tungstenite::accept_hdr_with_config(
        socket,
        |request: &Request, response: Response| {
            if request.uri().path_and_query().is_some_and(|target| target.as_str() == "/rpc") {
                Ok(response)
            } else {
                let mut rejection = ErrorResponse::new(None);
                *rejection.status_mut() = StatusCode::NOT_FOUND;
                Err(rejection)
            }
        },
        Some(limits()),
    )
    .map_err(|_| anyhow::anyhow!("Invalid WebSocket upgrade"))?;
    Ok(ws)
}
