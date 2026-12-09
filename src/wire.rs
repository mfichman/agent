//! Shared wire format: one Noise session and one framed MessagePack RPC per binary WebSocket.
use crate::protocol::{Packet, Request, Response, VERSION};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use snow::{Builder, HandshakeState, TransportState};

const NOISE: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"agent/rpc/1";
const DEVICE_SIZE: usize = 16;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const TAG: usize = 16;
// Noise limits individual records to 65535 bytes. A binary WebSocket message groups the
// records, and the encrypted length prefix authenticates exactly how many bytes to expect.
const CHUNK: usize = 65535 - TAG;
pub(crate) const MAX_MESSAGE: usize = MAX_FRAME + 4 + (MAX_FRAME + 4).div_ceil(CHUNK) * TAG;
pub type DeviceId = [u8; DEVICE_SIZE];
pub type Key = [u8; 32];

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub address: String,
    device: String,
    key: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    vpn_http: bool,
}

fn decode<const N: usize>(value: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    ensure!(BASE64.decode_slice(value, &mut bytes).ok() == Some(N), "Invalid pairing credential");
    Ok(bytes)
}

#[cfg(feature = "host")]
pub(crate) fn device_label(id: &DeviceId) -> String {
    BASE64.encode(id)
}

#[cfg(any(feature = "host", all(feature = "web", target_arch = "wasm32")))]
fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

/// A candidate VPN endpoint must be a literal private IPv4 address, never a hostname or a public IP.
#[cfg(any(feature = "host", all(feature = "web", target_arch = "wasm32")))]
pub(crate) fn private_ws_address(endpoint: &url::Url) -> Option<std::net::SocketAddr> {
    match endpoint.host() {
        Some(url::Host::Ipv4(ip)) if endpoint.scheme() == "ws" && ip.is_private() => {
            Some((ip, endpoint.port_or_known_default()?).into())
        }
        _ => None,
    }
}

fn check_url(url: &url::Url, schemes: &[&str]) -> Result<()> {
    ensure!(
        schemes.contains(&url.scheme())
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none(),
        "Invalid endpoint URL"
    );
    Ok(())
}

impl Identity {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load(path: &std::path::Path) -> Result<Self> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(text.len() <= 4096, "Pairing profile is too large");
        let profile: Self = if let Some((_, code)) = text.split_once("#pair=") {
            let bytes = BASE64.decode(code).context("Invalid pairing link")?;
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid pairing link"))?
        } else {
            toml::from_str(text)
                .map_err(|_| anyhow!("Invalid device profile; pair again if it uses certificates"))?
        };
        profile.endpoint()?;
        profile.credentials()?;
        Ok(profile)
    }

    pub fn endpoint(&self) -> Result<url::Url> {
        let url = url::Url::parse(&self.address).map_err(|_| anyhow!("Invalid WebSocket URL"))?;
        check_url(&url, &["ws", "wss"])?;
        Ok(url)
    }

    #[cfg(feature = "host")]
    pub(crate) fn new(address: &str, device: &DeviceId, key: &Key) -> Result<Self> {
        let profile = Self {
            address: address.into(),
            device: device_label(device),
            key: BASE64.encode(key),
            vpn_http: false,
        };
        profile.endpoint()?;
        Ok(profile)
    }

    #[cfg(feature = "host")]
    pub(crate) fn enable_vpn_http(&mut self) {
        self.vpn_http = true;
    }

    #[cfg(any(feature = "host", all(feature = "web", target_arch = "wasm32")))]
    pub(crate) fn check_browser_transport(&self, web: &url::Url, endpoint: &url::Url) -> Result<()> {
        if self.vpn_http {
            ensure!(
                private_ws_address(endpoint).is_some()
                    && web.scheme() == "http"
                    && web.host() == endpoint.host()
                    && web.port_or_known_default() == endpoint.port_or_known_default(),
                "VPN HTTP pairing requires the page and WebSocket on the same private IPv4 address and port"
            );
        } else {
            ensure!(
                web.scheme() == "https" || (web.scheme() == "http" && loopback(web)),
                "Browser pairing over HTTP requires loopback or a link generated with allow_vpn_http on a trusted VPN"
            );
            ensure!(
                endpoint.scheme() == "wss" || loopback(endpoint),
                "Browser pairing requires WSS or loopback WS"
            );
        }
        Ok(())
    }

    #[cfg(feature = "host")]
    pub fn pairing_link(&self, web: &str) -> Result<String> {
        let mut url = url::Url::parse(web).map_err(|_| anyhow!("Invalid web app URL"))?;
        check_url(&url, &["http", "https"])?;
        self.check_browser_transport(&url, &self.endpoint()?)?;
        url.set_fragment(Some(&format!("pair={}", BASE64.encode(serde_json::to_vec(self)?))));
        Ok(url.into())
    }

    pub(crate) fn credentials(&self) -> Result<(DeviceId, Key)> {
        Ok((decode(&self.device)?, decode(&self.key)?))
    }
}

fn handshake(id: &DeviceId, key: &Key, initiator: bool) -> Result<HandshakeState> {
    let prologue = [PROLOGUE, id].concat();
    let builder = Builder::new(NOISE.parse()?).prologue(&prologue)?.psk(0, key)?;
    Ok(if initiator { builder.build_initiator()? } else { builder.build_responder()? })
}

pub(crate) fn initiate(identity: &Identity) -> Result<(HandshakeState, Vec<u8>)> {
    let (id, key) = identity.credentials()?;
    let mut state = handshake(&id, &key, true)?;
    let mut msg = [0; 128];
    let len = state.write_message(&[], &mut msg)?;
    Ok((state, [&id[..], &msg[..len]].concat()))
}

pub(crate) fn complete(mut state: HandshakeState, hello: &[u8]) -> Result<TransportState> {
    ensure!(hello.len() == 32 + TAG, "Invalid server handshake");
    state.read_message(hello, &mut [])?;
    Ok(state.into_transport_mode()?)
}

#[cfg(feature = "host")]
pub(crate) fn split_hello(hello: &[u8]) -> Result<(&DeviceId, &[u8])> {
    ensure!(hello.len() == DEVICE_SIZE + 32 + TAG, "Invalid client handshake");
    Ok((hello[..DEVICE_SIZE].try_into()?, &hello[DEVICE_SIZE..]))
}

#[cfg(feature = "host")]
pub(crate) fn respond(id: &DeviceId, key: &Key, hello: &[u8]) -> Result<(TransportState, Vec<u8>)> {
    let mut state = handshake(id, key, false)?;
    state.read_message(hello, &mut [])?;
    let mut msg = [0; 128];
    let len = state.write_message(&[], &mut msg)?;
    Ok((state.into_transport_mode()?, msg[..len].to_vec()))
}

pub(crate) fn seal(state: &mut TransportState, value: &impl Serialize) -> Result<Vec<u8>> {
    let mut clear = vec![0; 4];
    rmp_serde::encode::write_named(&mut clear, value)?;
    let len = clear.len() - 4;
    ensure!((1..=MAX_FRAME).contains(&len), "Message exceeds 8 MiB or is empty");
    clear[..4].copy_from_slice(&(len as u32).to_be_bytes());
    let mut encrypted = vec![0; clear.len() + clear.len().div_ceil(CHUNK) * TAG];
    for (chunk, output) in clear.chunks(CHUNK).zip(encrypted.chunks_mut(CHUNK + TAG)) {
        state.write_message(chunk, output)?;
    }
    Ok(encrypted)
}

pub(crate) fn open<T: DeserializeOwned>(state: &mut TransportState, message: &[u8]) -> Result<T> {
    ensure!((4 + TAG + 1..=MAX_MESSAGE).contains(&message.len()), "Invalid encrypted message size");
    let mut clear = Vec::with_capacity(message.len());
    for chunk in message.chunks(CHUNK + TAG) {
        ensure!(chunk.len() > TAG, "Truncated encrypted record");
        let start = clear.len();
        clear.resize(start + chunk.len() - TAG, 0);
        state.read_message(chunk, &mut clear[start..])?;
    }
    let body = &clear[4..];
    let len = u32::from_be_bytes(clear[..4].try_into()?) as usize;
    ensure!(len == body.len() && (1..=MAX_FRAME).contains(&len), "Invalid authenticated frame length");
    Ok(rmp_serde::from_slice(body)?)
}

pub(crate) fn request(state: &mut TransportState, request: &Request) -> Result<Vec<u8>> {
    seal(state, &Packet { version: VERSION, body: request })
}

pub(crate) fn reply(state: &mut TransportState, message: &[u8]) -> Result<Response> {
    let reply: Packet<Response> = open(state, message)?;
    if reply.version != VERSION {
        bail!("Unsupported protocol version: {}", reply.version);
    }
    Ok(reply.body)
}

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::RemoteAgent;
#[cfg(feature = "host")]
pub(crate) use native::{accept, binary};

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    fn pair() -> Result<(TransportState, TransportState)> {
        let identity = Identity::new("ws://127.0.0.1:7443/rpc", &[7; 16], &[8; 32])?;
        let (client, hello) = initiate(&identity)?;
        let (id, hello) = split_hello(&hello)?;
        let (server, reply) = respond(id, &[8; 32], hello)?;
        Ok((complete(client, &reply)?, server))
    }

    #[test]
    fn records_preserve_large_frames_and_reject_replays() -> Result<()> {
        let (mut client, mut server) = pair()?;
        let content = "public test pattern".repeat(CHUNK / 4);
        let ciphertext = seal(&mut client, &content)?;
        assert!(ciphertext.len() > 2 * (CHUNK + TAG));
        assert!(!ciphertext.windows(19).any(|bytes| bytes == b"public test pattern"));
        assert_eq!(open::<String>(&mut server, &ciphertext)?, content);
        assert!(open::<String>(&mut server, &ciphertext).is_err());
        let (_, mut different_session) = pair()?;
        assert!(open::<String>(&mut different_session, &ciphertext).is_err());
        assert!(seal(&mut client, &"x".repeat(MAX_FRAME)).is_err());
        Ok(())
    }

    #[test]
    fn rejects_truncated_tampered_and_reflected_frames() -> Result<()> {
        let (mut client, mut server) = pair()?;
        let mut data = seal(&mut client, &"x".repeat(CHUNK * 2))?;
        // The first record is whole and authentic but the inner length commits to all records.
        assert!(open::<String>(&mut server, &data[..CHUNK + TAG]).is_err());
        assert!(open::<String>(&mut client, &data).is_err());
        let (mut client, mut server) = pair()?;
        data = seal(&mut client, &"hello")?;
        data[4] ^= 1;
        assert!(open::<String>(&mut server, &data).is_err());
        Ok(())
    }

    #[test]
    fn pairing_link_round_trips_and_requires_a_trusted_web_origin() -> Result<()> {
        let identity = Identity::new("ws://127.0.0.1:7443/rpc", &[1; 16], &[2; 32])?;
        let link = identity.pairing_link("http://127.0.0.1:8080/")?;
        let (origin, fragment) = link.split_once('#').unwrap();
        assert_eq!(origin, "http://127.0.0.1:8080/");
        assert_eq!(Identity::parse(&link)?.credentials()?, identity.credentials()?);
        assert_eq!(Identity::parse(&format!("#{fragment}"))?.address, identity.address);
        assert!(identity.pairing_link("http://agent.example/").is_err());
        let remote = Identity::new("ws://agent.example/rpc", &[1; 16], &[2; 32])?;
        assert!(remote.pairing_link("https://agent.example/").is_err());
        Ok(())
    }

    #[test]
    fn vpn_http_pairing_keeps_the_opt_in_and_checks_the_page_origin() -> Result<()> {
        let page = url::Url::parse("http://10.25.0.4:7443/")?;
        let mut identity = Identity::new("ws://10.25.0.4:7443/rpc", &[1; 16], &[2; 32])?;
        assert!(identity.pairing_link(page.as_str()).is_err());
        identity.enable_vpn_http();
        let link = identity.pairing_link(page.as_str())?;
        let imported = Identity::parse(&link)?;
        let endpoint = imported.endpoint()?;
        assert_eq!(imported.credentials()?, identity.credentials()?);
        imported.check_browser_transport(&page, &endpoint)?;
        for other_page in [
            "http://10.25.0.5:7443/",
            "http://10.25.0.4:7444/",
            "https://10.25.0.4:7443/",
            "http://agent.example:7443/",
        ] {
            assert!(imported.check_browser_transport(&url::Url::parse(other_page)?, &endpoint).is_err());
        }
        for host in ["8.8.8.8", "agent.example", "0.0.0.0", "127.0.0.1"] {
            let mut other = Identity::new(&format!("ws://{host}:7443/rpc"), &[1; 16], &[2; 32])?;
            other.enable_vpn_http();
            assert!(other.pairing_link(&format!("http://{host}:7443/")).is_err());
        }
        let mut default_port = Identity::new("ws://192.168.1.10/rpc", &[1; 16], &[2; 32])?;
        default_port.enable_vpn_http();
        assert!(default_port.pairing_link("http://192.168.1.10:80/").is_ok());
        Ok(())
    }
}
