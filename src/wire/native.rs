use super::{reply, request, Identity, MAX_MESSAGE};
use crate::{
    protocol::{Request, Response},
    session::Agent,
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

impl Agent for RemoteAgent {
    fn call(&mut self, value: &Request) -> Result<Response> {
        let port = self.endpoint.port().unwrap_or(443);
        let addresses = match self.connect_address {
            Some(address) => vec![address],
            None => (self.endpoint.host_str().context("No WebSocket host")?.trim_matches(['[', ']']), port)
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
        let socket =
            socket.with_context(|| failure.map_or("No WebSocket address".into(), |e| e.to_string()))?;
        socket.set_read_timeout(Some(Duration::from_secs(15)))?;
        socket.set_write_timeout(Some(Duration::from_secs(15)))?;
        let (mut ws, _) = tungstenite::client_tls_with_config(
            self.endpoint.as_str(),
            socket,
            Some(limits()),
            self.tls.clone().map(tungstenite::Connector::Rustls),
        )
        .map_err(|error| anyhow::anyhow!("WebSocket handshake: {error}"))?;
        ws.send(Message::Binary(request(&self.identity, value)?.into()))?;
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
