//! Daemon setup shared by the integration tests: a test certificate, a fake model, and a listener.
#![allow(dead_code)]
use ::agent::{
    model::{Model, Rates},
    server::{self, Config, Server},
    store::Store,
    wire::{Identity, RemoteAgent},
};
use anyhow::Result;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::{ClientConfig, RootCertStore};
use std::{
    fs,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Initializes `dir` with a certificate for 127.0.0.1 and these listeners. Returns a client
/// TLS configuration that trusts the certificate.
pub fn init(dir: &Path, listen: &[SocketAddr]) -> Result<Arc<ClientConfig>> {
    server::init(dir)?;
    certify(dir, listen)
}

/// Gives an initialized `dir` a certificate for 127.0.0.1 and these listeners.
pub fn certify(dir: &Path, listen: &[SocketAddr]) -> Result<Arc<ClientConfig>> {
    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key)?;
    let key = KeyPair::generate()?;
    let cert = CertificateParams::new(vec!["127.0.0.1".into()])?.signed_by(&key, &ca, &ca_key)?;
    fs::write(dir.join("cert.pem"), cert.pem())?;
    fs::write(dir.join("key.pem"), key.serialize_pem())?;
    let mut config = Config::load(dir)?;
    config.url = format!("wss://{}/rpc", listen[0]);
    config.listen = listen.to_vec();
    config.cert = "cert.pem".into();
    config.key = "key.pem".into();
    fs::write(dir.join("config.toml"), toml::to_string(&config)?)?;
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone())?;
    Ok(Arc::new(ClientConfig::builder().with_root_certificates(roots).with_no_client_auth()))
}

/// Pairs a native device and returns a client for it.
pub fn pair(dir: &Path, name: &str, tls: &Arc<ClientConfig>) -> Result<RemoteAgent> {
    let profile = dir.join(format!("{name}.toml"));
    server::pair(dir, Some(name), Some(&profile))?;
    Ok(RemoteAgent::new(Identity::load(&profile)?)?.trusting(tls.clone()))
}

/// Adds a model named "fake" that speaks Chat Completions to `endpoint`.
pub fn fake_model(dir: &Path, endpoint: &str) -> Result<()> {
    let store = Store::open(dir)?;
    store.cache_model_bodies(&[serde_json::to_string(&Model {
        name: "fake".into(),
        label: "Fake".into(),
        provider: "mistral".into(),
        model: "fake".into(),
        rates: Some(Rates { input: 2_000_000, cached: 100_000, written: 2_500_000, output: 10_000_000 }),
        long_context: None,
        max_output_tokens: None,
        context_tokens: None,
        endpoint: Some(endpoint.into()),
    })?])?;
    store.set_api_key("MISTRAL_API_KEY", "test")?;
    Ok(())
}

/// Accepts connections until dropped.
pub struct Serving(Arc<AtomicBool>, Option<JoinHandle<()>>);

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}

pub fn serve(server: Arc<Server>, listener: TcpListener) -> Result<Serving> {
    let tls = server::tls_config(
        &server.directory.join(&server.config.cert),
        &server.directory.join(&server.config.key),
    )?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let worker = thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((socket, _)) => {
                    let _ = socket.set_nonblocking(false);
                    // A subscribed stream stays open, so each connection needs
                    // its own thread or later RPCs would never be accepted.
                    let (server, tls) = (server.clone(), tls.clone());
                    thread::spawn(move || {
                        if let Err(error) = server.connection(socket, tls) {
                            eprintln!("Test connection: {error:#}");
                        }
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    Ok(Serving(stop, Some(worker)))
}
