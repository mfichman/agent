//! The daemon's data directory: its config, first-run setup, and device pairing.
use crate::{store::Store, wire::Identity};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    /// The WebSocket URL devices dial, such as `wss://pc.example.net:8443/rpc`. Pairing links
    /// use it, and the desktop checks the server certificate against its hostname.
    pub url: String,
    /// HTTPS listeners. The desktop window dials the first.
    pub listen: Vec<SocketAddr>,
    /// PEM certificate chain (leaf first) and its unencrypted private key, relative to the data directory.
    pub cert: PathBuf,
    pub key: PathBuf,
    pub max_steps: usize,
    pub max_output_tokens: u32,
    pub run_budget_nanousd: u64,
    /// For development: serve the browser bundle from this directory instead of the executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_dist: Option<PathBuf>,
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        let path = directory.join("config.toml");
        let text = fs::read_to_string(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        let config: Self = toml::from_str(&text).with_context(|| format!("Invalid {}", path.display()))?;
        if config.listen.is_empty()
            || config.max_steps == 0
            || config.max_output_tokens == 0
            || config.run_budget_nanousd == 0
        {
            bail!("Configure a listener and positive run limits");
        }
        if url::Url::parse(&config.url).map_or(true, |url| url.scheme() != "wss") {
            bail!("url must be a wss:// URL");
        }
        Ok(config)
    }

    /// The first listener, as an address the desktop can dial.
    pub fn local_address(&self) -> SocketAddr {
        let mut address = self.listen[0];
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            });
        }
        address
    }

    /// The web app's address: the page served alongside `url`.
    pub fn web_url(&self) -> Result<String> {
        let mut url = url::Url::parse(&self.url)?;
        url.set_scheme("https").map_err(|_| anyhow::anyhow!("Invalid url"))?;
        url.set_path("/");
        Ok(url.into())
    }
}

pub fn secret(path: &Path, contents: &str) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())?;
    Ok(())
}

pub fn init(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    secret(&directory.join("config.toml"), include_str!("../../config.example.toml"))?;
    Store::open(directory)?;
    Ok(())
}

pub fn local_identity(directory: &Path, address: &str) -> Result<Identity> {
    local_window_identity(directory, address, 1)
}

pub fn local_window_identity(directory: &Path, address: &str, window: usize) -> Result<Identity> {
    let name = if window == 1 { "local-desktop".into() } else { format!("local-desktop-{window}") };
    private_directory(directory)?;
    let mut store = Store::open(directory)?;
    let identity = Identity::generate(address)?;
    // Reuse the key for this window slot across restarts.
    let tx = store.transaction()?;
    Store::add_device(&tx, &name, &identity.device, &identity.key_bytes())?;
    tx.commit()?;
    let (id, key) = store.device_named(&name)?;
    Identity::stored(address, id, &key)
}

/// The database and its WAL hold device and API keys.
fn private_directory(directory: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let _ = directory;
    Ok(())
}

pub struct Pairing {
    pub name: String,
    /// The pairing link and its QR code, for a browser.
    pub link: Option<(String, String)>,
}

/// Pairs a new device. With `output`, writes a native profile there; otherwise makes a link.
pub fn pair(directory: &Path, name: Option<&str>, output: Option<&Path>) -> Result<Pairing> {
    if name.is_some_and(|name| name.trim().is_empty() || name.len() > 64) {
        bail!("Device name must contain 1–64 bytes");
    }
    let config = Config::load(directory)?;
    let identity = Identity::generate(&config.url)?;
    let link = match output {
        Some(_) => None,
        None => {
            let link = identity.pairing_link(&config.web_url()?)?;
            let qr =
                qrcode::QrCode::new(link.as_bytes())?.render::<qrcode::render::unicode::Dense1x2>().build();
            Some((link, qr))
        }
    };
    private_directory(directory)?;
    let mut store = Store::open(directory)?;
    let tx = store.transaction()?;
    let base = if output.is_some() { "desktop" } else { "browser" };
    let mut suffix = 1;
    let name = loop {
        let candidate = match name {
            Some(name) => name.to_owned(),
            None if suffix == 1 => base.to_owned(),
            None => format!("{base}-{suffix}"),
        };
        if Store::add_device(&tx, &candidate, &identity.device, &identity.key_bytes())? {
            break candidate;
        }
        if name.is_some() {
            bail!("A device named {candidate:?} is already paired. Choose another name or revoke it first.");
        }
        suffix += 1;
    };
    if let Some(output) = output {
        secret(output, &toml::to_string_pretty(&identity)?)
            .with_context(|| format!("Cannot write device profile {}", output.display()))?;
    }
    tx.commit()?;
    Ok(Pairing { name, link })
}
