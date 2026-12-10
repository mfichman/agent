//! Shared wire format: one MessagePack request and one reply per binary WebSocket, over TLS.
//! Each request carries the paired device's ID and key, which the daemon checks before acting.
use crate::protocol::{Packet, Request, Response, VERSION};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use serde::{Deserialize, Serialize};

pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;

/// A paired device's profile: where the daemon is, and the device's ID and key.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub address: String,
    pub(crate) device: String,
    pub(crate) key: String,
}

/// A request as sent: the device's credentials and one request.
#[derive(Serialize, Deserialize)]
pub(crate) struct Call<T> {
    pub version: u16,
    pub device: String,
    pub key: String,
    pub body: T,
}

fn check_url(url: &url::Url, scheme: &str) -> Result<()> {
    ensure!(
        url.scheme() == scheme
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

    /// Reads a TOML profile or a pairing link.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(text.len() <= 4096, "Pairing profile is too large");
        let profile: Self = if let Some((_, code)) = text.split_once("#pair=") {
            let bytes = BASE64.decode(code).context("Invalid pairing link")?;
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid pairing link"))?
        } else {
            toml::from_str(text).map_err(|_| anyhow!("Invalid device profile"))?
        };
        profile.endpoint()?;
        ensure!(BASE64.decode(&profile.key).is_ok_and(|key| key.len() == 32), "Invalid pairing credential");
        Ok(profile)
    }

    pub fn endpoint(&self) -> Result<url::Url> {
        let url = url::Url::parse(&self.address).map_err(|_| anyhow!("Invalid WebSocket URL"))?;
        check_url(&url, "wss")?;
        Ok(url)
    }

    /// A new device with a random ID and 256-bit key.
    #[cfg(feature = "host")]
    pub(crate) fn generate(address: &str) -> Result<Self> {
        let mut id = [0; 16];
        let mut key = [0; 32];
        getrandom::fill(&mut id)?;
        getrandom::fill(&mut key)?;
        Self::stored(address, BASE64.encode(id), &key)
    }

    /// A device as the daemon stores it: its ID and its raw key.
    #[cfg(feature = "host")]
    pub(crate) fn stored(address: &str, device: String, key: &[u8]) -> Result<Self> {
        let identity = Self { address: address.into(), device, key: BASE64.encode(key) };
        identity.endpoint()?;
        Ok(identity)
    }

    #[cfg(feature = "host")]
    pub(crate) fn key_bytes(&self) -> Vec<u8> {
        BASE64.decode(&self.key).unwrap_or_default()
    }

    /// The web app's address with this profile in the fragment, which browsers never send.
    #[cfg(feature = "host")]
    pub fn pairing_link(&self, web: &str) -> Result<String> {
        let mut url = url::Url::parse(web).map_err(|_| anyhow!("Invalid web app URL"))?;
        check_url(&url, "https")?;
        url.set_fragment(Some(&format!("pair={}", BASE64.encode(serde_json::to_vec(self)?))));
        Ok(url.into())
    }
}

/// Whether `given` is the base64 form of `key`, taking the same time wherever they differ.
#[cfg(feature = "host")]
pub(crate) fn key_matches(key: &[u8], given: &str) -> bool {
    let key = BASE64.encode(key);
    key.len() == given.len() && key.bytes().zip(given.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = rmp_serde::to_vec_named(value)?;
    ensure!(bytes.len() <= MAX_MESSAGE, "Message exceeds 8 MiB");
    Ok(bytes)
}

pub(crate) fn request(identity: &Identity, body: &Request) -> Result<Vec<u8>> {
    encode(&Call { version: VERSION, device: identity.device.clone(), key: identity.key.clone(), body })
}

pub(crate) fn reply(message: &[u8]) -> Result<Response> {
    let reply: Packet<Response> = rmp_serde::from_slice(message)?;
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
mod tests;
