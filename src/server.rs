use crate::{
    agent::{self, RunContext, RunLimits},
    connected_clients::ConnectedClients,
    model::{HttpModel, Model, ModelProvider},
    protocol::*,
    store::{SqliteMemory, Store},
    wire::{self, Identity},
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

mod transport;
mod web;

use transport::Connection;
pub use transport::HttpsConfig;

const MAX_SPAWNED_THREADS_PER_TURN: usize = 3;

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub listen: String,
    /// Additional bind addresses. Pairing defaults still use the primary `listen` address.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen_extra: Vec<String>,
    /// Browser-facing WebSocket URL for QR pairing when the command does not supply one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_ws_url: Option<String>,
    /// Optional HTTPS/WSS listener, separate from the plaintext desktop listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https: Option<HttpsConfig>,
    /// Disable every plaintext listener, including the local desktop listener.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub https_only: bool,
    /// Trust the VPN to protect browser downloads on explicitly bound private IPv4 addresses.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_vpn_http: bool,
    /// Built Trunk frontend; relative paths are resolved from the daemon's data directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_dist: Option<PathBuf>,
    pub max_steps: usize,
    pub max_output_tokens: u32,
    pub run_budget_nanousd: u64,
    /// Model profiles, best first, to move a chat to when its provider runs out of credits.
    /// The chat moves to the next one after its model that comes from a provider with credit.
    /// An order saved in settings replaces this one.
    #[serde(default)]
    pub fallback: Vec<String>,
    pub models: Vec<Model>,
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        let mut config: Self = toml::from_str(&fs::read_to_string(directory.join("config.toml"))?)?;
        if config.models.is_empty()
            || config.max_steps == 0
            || config.max_output_tokens == 0
            || config.run_budget_nanousd == 0
        {
            bail!("Configure models and positive run limits");
        }
        if config.https_only && config.https.is_none() {
            bail!("https_only requires an HTTPS listener");
        }
        let mut names = std::collections::HashSet::new();
        for model in &config.models {
            if model.name.is_empty() || !names.insert(model.name.clone()) {
                bail!("Model names must be nonempty and unique");
            }
        }
        // New bundled providers must also be available in Settings for existing installations.
        let providers: HashSet<_> = config.models.iter().map(|m| m.key_env.clone()).collect();
        let defaults: Self = toml::from_str(include_str!("../config.example.toml"))?;
        for model in defaults.models {
            if !providers.contains(&model.key_env) && names.insert(model.name.clone()) {
                config.models.push(model);
            }
        }
        if let Some(name) = config.fallback.iter().find(|name| !names.contains(*name)) {
            bail!("Fallback names unknown model profile {name}");
        }
        Ok(config)
    }

    fn binds_to(&self, address: SocketAddr) -> bool {
        !self.https_only
            && std::iter::once(&self.listen)
                .chain(&self.listen_extra)
                .any(|bind| bind.parse::<SocketAddr>().ok() == Some(address))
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

/// Lists subfolders by name, sorted, for the client's folder picker.
fn list_directory(path: &str) -> Result<Directory> {
    let separator = std::path::MAIN_SEPARATOR_STR;
    let mut path = path.trim().to_string();
    if path.is_empty() {
        path = std::env::home_dir().context("No home folder")?.to_string_lossy().into_owned();
    }
    if !path.ends_with(['/', '\\']) {
        path.push_str(separator);
    }
    let mut folders = Vec::new();
    for entry in fs::read_dir(&path).with_context(|| format!("Cannot open {path}"))? {
        let entry = entry?;
        // Follows links to folders; unreadable entries are skipped.
        if fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
            folders.push(entry.file_name().to_string_lossy().into_owned());
        }
        if folders.len() >= 5000 {
            break;
        }
    }
    folders.sort_by_key(|name| name.to_lowercase());
    Ok(Directory { path, separator: separator.into(), folders })
}

pub fn init(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    let config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    secret(&directory.join("config.toml"), &toml::to_string_pretty(&config)?)?;
    Store::open(directory)?;
    Ok(())
}

pub fn local_identity(directory: &Path, address: &str) -> Result<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let store = Store::open(directory)?;
    let saved: Option<(String, Vec<u8>)> = store
        .0
        .query_row("SELECT id,psk FROM paired_devices WHERE name='local-desktop'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if let Some((id, key)) = saved {
        let id = BASE64.decode(id)?.try_into().map_err(|_| anyhow::anyhow!("Invalid local device ID"))?;
        let key = key.try_into().map_err(|_| anyhow::anyhow!("Invalid local device key"))?;
        return Identity::new(address, &id, &key);
    }
    let mut id = [0; 16];
    let mut key = [0; 32];
    getrandom::fill(&mut id)?;
    getrandom::fill(&mut key)?;
    let identity = Identity::new(address, &id, &key)?;
    let inserted = store.0.execute(
        "INSERT INTO paired_devices(name,id,psk) VALUES ('local-desktop',?1,?2) ON CONFLICT(name) DO NOTHING",
        rusqlite::params![wire::device_label(&id), key.as_slice()],
    )?;
    if inserted != 0 {
        return Ok(identity);
    }
    // Another UI process may have created the shared local pairing first.
    local_identity(directory, address)
}

pub struct PairingCode {
    pub link: String,
    pub qr: String,
    pub vpn_http: bool,
}

pub struct Pairing {
    pub name: String,
    pub code: Option<PairingCode>,
}

pub fn pair(
    directory: &Path,
    name: Option<&str>,
    address: &str,
    output: Option<&Path>,
    web: Option<&str>,
) -> Result<Pairing> {
    if output.is_none() && web.is_none() {
        bail!("Choose a device profile file or a web app URL for a pairing code");
    }
    if name.is_some_and(|name| name.trim().is_empty() || name.len() > 64) {
        bail!("Device name must contain 1–64 bytes");
    }
    if !directory.join("config.toml").is_file() {
        bail!("Initialize the daemon data directory before pairing");
    }
    let mut id = [0; 16];
    let mut key = [0; 32];
    getrandom::fill(&mut id)?;
    getrandom::fill(&mut key)?;
    let mut identity = Identity::new(address, &id, &key)?;
    let code = if let Some(web) = web {
        let mut vpn_http = false;
        if let Some(bind) = wire::private_ws_address(&identity.endpoint()?) {
            let config = Config::load(directory)?;
            if !config.allow_vpn_http {
                bail!("HTTP pairing at {bind} requires allow_vpn_http = true in config.toml; enable it only on a trusted VPN");
            }
            if !config.binds_to(bind) {
                bail!("VPN HTTP pairing requires {bind} in listen or listen_extra");
            }
            identity.enable_vpn_http();
            vpn_http = true;
        }
        let link = identity.pairing_link(web)?;
        let qr = qrcode::QrCode::new(link.as_bytes())?.render::<qrcode::render::unicode::Dense1x2>().build();
        Some(PairingCode { link, qr, vpn_http })
    } else {
        None
    };
    // The database and WAL now contain credentials, not just public fingerprints.
    // Restrict the directory before writing any PSK, including when upgrading old data.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let mut store = Store::open(directory)?;
    let tx = store.0.transaction()?;
    let base = if output.is_some() { "desktop" } else { "browser" };
    let id = wire::device_label(&id);
    let mut suffix = 1;
    let name = loop {
        let candidate = match name {
            Some(name) => name.to_owned(),
            None if suffix == 1 => base.to_owned(),
            None => format!("{base}-{suffix}"),
        };
        let inserted = tx.execute(
            "INSERT INTO paired_devices(name,id,psk) VALUES (?1,?2,?3) ON CONFLICT(name) DO NOTHING",
            rusqlite::params![candidate, id, key.as_slice()],
        )?;
        if inserted != 0 {
            break candidate;
        }
        if name.is_some() {
            bail!("A device named {candidate:?} is already paired. Choose a different name or revoke the old device first.");
        }
        suffix += 1;
    };
    if let Some(output) = output {
        secret(output, &toml::to_string_pretty(&identity)?)
            .with_context(|| format!("Cannot write device profile {}", output.display()))?;
    }
    if let Err(error) = tx.commit() {
        if let Some(output) = output {
            let _ = fs::remove_file(output);
        }
        return Err(error.into());
    }
    Ok(Pairing { name, code })
}

pub struct Server {
    pub directory: PathBuf,
    pub config: Config,
    web: Option<web::WebRoot>,
    runs: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    models: Mutex<Vec<Model>>,
    /// API keys saved from settings, by environment variable name.
    keys: Mutex<std::collections::BTreeMap<String, String>>,
    /// The fallback order: the one saved in settings, or else the config's.
    fallback: Mutex<Vec<String>>,
    pub clients: ConnectedClients,
}

impl Server {
    pub fn new(directory: PathBuf, config: Config) -> Result<Arc<Self>> {
        let web = web::WebRoot::discover(&directory, config.web_dist.as_deref())?;
        let store = Store::open(&directory)?;
        for thread in store.threads()?.iter().filter(|t| t.state == "running") {
            store.finish(
                thread.id,
                Some("Daemon restarted during this run. Check the workspace before continuing."),
            )?;
        }
        let models = crate::catalog::merge(&config.models, store.cached_models()?);
        let keys = Mutex::new(store.api_keys()?);
        let fallback = Mutex::new(store.fallback()?.unwrap_or_else(|| config.fallback.clone()));
        Ok(Arc::new(Self {
            keys,
            fallback,
            directory,
            config,
            web,
            runs: Mutex::new(HashMap::new()),
            models: Mutex::new(models),
            clients: ConnectedClients::default(),
        }))
    }

    pub fn handle(self: &Arc<Self>, request: Request) -> Result<Response> {
        let mut store = Store::open(&self.directory)?;
        match request {
            Request::PollClient { .. } => bail!("Client polling requires an authenticated connection"),
            Request::List => {
                // Each lock is let go before the next is taken: a guard held in a field of the
                // struct literal below would last until the end of the whole statement.
                let (models, fallback) = {
                    let models = self.models.lock().unwrap();
                    let order = self.fallback.lock().unwrap();
                    // Only models whose provider has a key can run, so only those are offered.
                    let usable = models
                        .iter()
                        .filter(|m| m.key_env.is_empty() || self.key(&m.key_env).is_some())
                        .map(Model::info)
                        .collect();
                    let fallback = order
                        .iter()
                        .filter_map(|name| models.iter().find(|m| m.name == *name))
                        .map(Model::info)
                        .collect();
                    (usable, fallback)
                };
                Ok(Response::Overview(Overview {
                    models,
                    projects: store.projects()?,
                    threads: store.threads()?,
                    providers: self.providers(),
                    fallback,
                }))
            }
            Request::SetFallback { order } => {
                let mut seen = HashSet::new();
                let models = self.models.lock().unwrap();
                if let Some(name) =
                    order.iter().find(|name| !seen.insert(*name) || !models.iter().any(|m| m.name == **name))
                {
                    bail!("Fallback order repeats or names an unknown model profile: {name}");
                }
                store.set_fallback(&order)?;
                *self.fallback.lock().unwrap() = order;
                Ok(Response::Ok)
            }
            Request::SetKey { key_env, key } => {
                if !self.config.models.iter().any(|m| !m.key_env.is_empty() && m.key_env == key_env) {
                    bail!("Unknown provider key");
                }
                store.set_api_key(&key_env, &key)?;
                *self.keys.lock().unwrap() = store.api_keys()?;
                // Look up the new provider's models without waiting for the hourly refresh.
                let server = self.clone();
                std::thread::spawn(move || server.discover());
                Ok(Response::Ok)
            }
            Request::CreateProject { name, path } => {
                store.create_project(&name, &path)?;
                Ok(Response::Ok)
            }
            Request::ListDirectory { path } => Ok(Response::Directory(list_directory(&path)?)),
            Request::DeleteProject { project } => {
                // Holding the run lock keeps a chat in this project from starting meanwhile.
                let _runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                store.delete_project(project)?;
                Ok(Response::Ok)
            }
            Request::CreateThread { project, title, model } => {
                if !self.models.lock().unwrap().iter().any(|m| m.name == model) {
                    bail!("Unknown model profile");
                }
                let id = store.create_thread(project, &title, &model)?;
                Ok(Response::Thread(store.view(id)?))
            }
            Request::DeleteThread { thread } => {
                let runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                if runs.contains_key(&thread) {
                    bail!("Stop the thread before deleting it");
                }
                store.delete_thread(thread)?;
                Ok(Response::Ok)
            }
            Request::DeleteThreadsBelow { thread } => {
                // Starting and finishing runs both take this lock, so the store's running-state
                // check remains valid through deletion.
                let _runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                store.delete_threads_below(thread)?;
                Ok(Response::Ok)
            }
            Request::Open { thread } => Ok(Response::Thread(store.view(thread)?)),
            Request::GetAttachment { thread, attachment } => {
                Ok(Response::Attachment(store.attachment(thread, attachment)?))
            }
            Request::SetModel { thread, model } => {
                if !self.models.lock().unwrap().iter().any(|m| m.name == model) {
                    bail!("Unknown model profile");
                }
                let _runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                store.set_model(thread, &model)?;
                Ok(Response::Thread(store.view(thread)?))
            }
            Request::SetEffort { thread, effort } => {
                let _runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                store.set_effort(thread, &effort)?;
                Ok(Response::Thread(store.view(thread)?))
            }
            Request::Cancel { thread } => {
                if let Some(cancel) =
                    self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?.get(&thread)
                {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(Response::Ok)
            }
            Request::Send { thread, text } => {
                let mut runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                // A paused queue also takes new messages, but only ResumeQueue can restart it.
                if runs.contains_key(&thread) || store.has_queued(thread)? {
                    store.enqueue(thread, &text)?;
                } else {
                    Self::check_run_capacity(runs.len())?;
                    let (info, model) = self.thread_model(&store, thread)?;
                    store.start(thread, &text)?;
                    self.launch_turns(&mut runs, info, model);
                }
                Ok(Response::Ok)
            }
            Request::RemoveQueuedMessage { thread, message } => {
                let _runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                store.remove_queued(thread, message)?;
                Ok(Response::Ok)
            }
            Request::ResumeQueue { thread } => {
                let mut runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
                if !runs.contains_key(&thread) && store.has_queued(thread)? {
                    Self::check_run_capacity(runs.len())?;
                    let (info, model) = self.thread_model(&store, thread)?;
                    store.start_next(thread)?;
                    self.launch_turns(&mut runs, info, model);
                }
                Ok(Response::Ok)
            }
        }
    }

    fn check_run_capacity(active: usize) -> Result<()> {
        if active >= 4 {
            bail!("At most four runs may execute at once");
        }
        Ok(())
    }

    fn thread_model(&self, store: &Store, thread: i64) -> Result<(Thread, Model)> {
        let info = store.thread(thread)?;
        let model = self
            .models
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.name == info.model)
            .context("Thread's model profile was removed")?
            .clone();
        Ok((info, model))
    }

    fn spawn_thread(self: &Arc<Self>, parent: i64, title: &str, task: Option<&str>) -> Result<i64> {
        let mut runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
        let cancelled = runs.get(&parent).context("Parent thread is not running")?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("Parent run cancelled");
        }
        let mut store = Store::open(&self.directory)?;
        if task.is_some() {
            Self::check_run_capacity(runs.len())?;
            // Reload the parent: its run may have switched models since it started.
            let (parent, model) = self.thread_model(&store, parent)?;
            let child = store.create_delegated_thread(&parent, title, task)?;
            let id = child.id;
            self.launch_turns(&mut runs, child, model);
            Ok(id)
        } else {
            let parent = store.thread(parent)?;
            Ok(store.create_delegated_thread(&parent, title, None)?.id)
        }
    }

    /// One worker owns this thread's run slot for as long as it keeps draining its queue.
    fn launch_turns(
        self: &Arc<Self>,
        runs: &mut HashMap<i64, Arc<AtomicBool>>,
        mut info: Thread,
        mut model: Model,
    ) {
        let thread = info.id;
        let cancelled = Arc::new(AtomicBool::new(false));
        runs.insert(thread, cancelled.clone());
        let server = self.clone();
        std::thread::spawn(move || loop {
            let result = server.run_turn(&info, &model, &cancelled);
            match server.complete_turn(thread, &cancelled, result) {
                Ok(Some(next)) => (info, model) = next,
                Ok(None) => break,
                Err(error) => {
                    eprintln!("Finishing thread {thread}: {error:#}");
                    break;
                }
            }
        });
    }

    fn run_turn(self: &Arc<Self>, info: &Thread, model: &Model, cancelled: &AtomicBool) -> Result<()> {
        let provider = self.provider(model, info);
        let fallback = |current: &Model, exhausted: &HashSet<String>| {
            let next = self.fallback(current, exhausted)?;
            let provider: Box<dyn ModelProvider> = Box::new(self.provider(&next, info));
            Some((next, provider))
        };
        let limits =
            RunLimits { steps: self.config.max_steps, budget_nanousd: self.config.run_budget_nanousd };
        let mut memory = SqliteMemory::open(&self.directory.join("memory.sqlite"))?;
        let spawned = Cell::new(0);
        let spawn_thread = |title: &str, task: Option<&str>| {
            if spawned.get() >= MAX_SPAWNED_THREADS_PER_TURN {
                bail!("At most {MAX_SPAWNED_THREADS_PER_TURN} threads may be spawned per user turn");
            }
            let id = self.spawn_thread(info.id, title, task)?;
            spawned.set(spawned.get() + 1);
            Ok(id)
        };
        agent::run(
            &self.directory,
            info.id,
            model,
            &provider,
            &limits,
            RunContext {
                cancelled,
                memory: &mut memory,
                clients: &self.clients,
                fallback: &fallback,
                spawn_thread: Some(&spawn_thread),
            },
        )
    }

    fn complete_turn(
        &self,
        thread: i64,
        cancelled: &AtomicBool,
        result: Result<()>,
    ) -> Result<Option<(Thread, Model)>> {
        // Serialize cancellation, new sends, and handoff so we never lose a queued message or start two workers.
        let mut runs = self.runs.lock().map_err(|_| anyhow::anyhow!("Run lock poisoned"))?;
        let next = (|| {
            let store = Store::open(&self.directory)?;
            let mut error = result.err().map(|e| format!("{e:#}"));
            if error.is_none() && cancelled.load(Ordering::Relaxed) {
                error = Some("Run cancelled".into());
            }
            let mut next = None;
            if error.is_none() && store.has_queued(thread)? {
                match self.thread_model(&store, thread) {
                    Ok(model) => next = Some(model),
                    Err(e) => error = Some(format!("Queue paused: {e:#}")),
                }
            }
            store.finish_turn(thread, error.as_deref(), next.is_some())?;
            Ok(next)
        })();
        if !matches!(next, Ok(Some(_))) {
            runs.remove(&thread);
        }
        next
    }

    pub fn connection(self: &Arc<Self>, socket: TcpStream) -> Result<()> {
        self.connection_with_tls(socket, None)
    }

    fn connection_with_tls(
        self: &Arc<Self>,
        socket: TcpStream,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<()> {
        let mut connection = Connection::new(socket, tls, Duration::from_secs(10))?;
        self.serve_request(&mut connection)?;
        connection.finish()?;
        Ok(())
    }

    fn serve_request(self: &Arc<Self>, connection: &mut Connection) -> Result<()> {
        let Some(socket) = web::route(connection, self.web.as_ref())? else { return Ok(()) };
        let mut ws = wire::accept(socket)?;
        let hello = wire::binary(&mut ws)?;
        let (id, hello) = wire::split_hello(&hello)?;
        let label = wire::device_label(id);
        let store = Store::open(&self.directory)?;
        let key = store.device_key(&label)?.context("Unknown or revoked device")?;
        let (mut state, server_hello) = wire::respond(id, &key, hello)?;
        ws.send(tungstenite::Message::Binary(server_hello.into()))?;
        let packet: Packet<Request> = wire::open(&mut state, &wire::binary(&mut ws)?)?;
        // Only an authenticated, live session may dispatch a request. Recheck revocation after
        // reading the request so a connection paused at the handshake cannot bypass it.
        let name = store.device_name(&label)?.context("Device was revoked")?;
        let reply = if packet.version != VERSION {
            Response::Error(format!("Expected protocol version {VERSION}"))
        } else {
            let result = match packet.body {
                Request::PollClient { platform, capabilities, replies } => self
                    .clients
                    .poll(ClientInfo { id: label, name, platform, capabilities }, replies)
                    .map(Response::ClientQueries),
                request => self.handle(request),
            };
            result.unwrap_or_else(|e| Response::Error(format!("{e:#}")))
        };
        let reply = wire::seal(&mut state, &Packet { version: VERSION, body: reply })?;
        ws.send(tungstenite::Message::Binary(reply.into()))?;
        let _ = ws.close(None);
        Ok(())
    }

    /// Providers named by the configured models, in config order, with where each key comes from.
    fn providers(&self) -> Vec<Provider> {
        let saved = self.keys.lock().unwrap().clone();
        let mut providers: Vec<Provider> = Vec::new();
        for model in self.config.models.iter().filter(|m| !m.key_env.is_empty()) {
            if providers.iter().any(|p| p.key_env == model.key_env) {
                continue;
            }
            let source = if saved.contains_key(&model.key_env) {
                "saved"
            } else if std::env::var(&model.key_env).is_ok_and(|key| !key.trim().is_empty()) {
                "environment"
            } else {
                ""
            };
            providers.push(Provider {
                name: model.provider_name().into(),
                key_env: model.key_env.clone(),
                source: source.into(),
            });
        }
        providers
    }

    fn provider(&self, model: &Model, thread: &Thread) -> HttpModel {
        HttpModel {
            model: Model { key: self.key(&model.key_env), ..model.clone() },
            max_output: self.config.max_output_tokens,
            effort: thread.effort.clone(),
            cache_key: format!("thread-{}", thread.id),
        }
    }

    /// The next profile in the fallback order after `current` whose provider has a key and has
    /// not run out of credits, wrapping around to the start of the order.
    fn fallback(&self, current: &Model, exhausted: &HashSet<String>) -> Option<Model> {
        // Locks in the same order as everywhere else: models, then the fallback order.
        let models = self.models.lock().unwrap();
        let order = self.fallback.lock().unwrap();
        let start = order.iter().position(|name| *name == current.name).map_or(0, |at| at + 1);
        order[start..]
            .iter()
            .chain(&order[..start])
            .filter_map(|name| models.iter().find(|m| m.name == *name))
            .find(|m| {
                !exhausted.contains(&m.key_env) && (m.key_env.is_empty() || self.key(&m.key_env).is_some())
            })
            .cloned()
    }

    /// A key saved in settings wins over the daemon's environment.
    fn key(&self, key_env: &str) -> Option<String> {
        let saved = self.keys.lock().unwrap().get(key_env).cloned();
        saved.or_else(|| std::env::var(key_env).ok()).filter(|key| !key.trim().is_empty())
    }

    /// Refreshes the model list from providers that have keys.
    fn discover(&self) {
        let result = (|| -> Result<()> {
            let previous = self.models.lock().unwrap().clone();
            let models = crate::catalog::refresh(&self.config.models, &previous, &|env| self.key(env))?;
            Store::open(&self.directory)?.cache_models(&models)?;
            *self.models.lock().unwrap() = models;
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("Model discovery: {error:#}; keeping cached models");
        }
    }

    pub fn serve(self: Arc<Self>) -> Result<()> {
        // Bind every configured interface before announcing that the daemon is ready.
        let mut listeners = std::iter::once(&self.config.listen)
            .chain(&self.config.listen_extra)
            .filter(|_| !self.config.https_only)
            .map(|bind| -> Result<_> {
                let listener = TcpListener::bind(bind).with_context(|| format!("Cannot listen on {bind}"))?;
                Ok((listener.local_addr()?, listener, None))
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(https) = &self.config.https {
            let tls = https.load(&self.directory)?;
            for address in std::iter::once(&https.listen).chain(&https.listen_extra) {
                let listener = TcpListener::bind(address)
                    .with_context(|| format!("Cannot listen for HTTPS on {address}"))?;
                listeners.push((listener.local_addr()?, listener, Some(tls.clone())));
            }
        }
        for (address, _, tls) in &listeners {
            if tls.is_some() {
                println!("Listening on {address} (HTTPS and Noise-encrypted WebSocket RPC at /rpc)");
            } else {
                println!("Listening on {address} (Noise-encrypted WebSocket RPC at /rpc)");
            }
            if self.web.is_some() {
                if tls.is_some() {
                    println!("Browser UI: https://{address}/");
                } else if address.ip().is_loopback() {
                    println!("Browser UI: http://{address}/");
                } else if self.config.allow_vpn_http
                    && matches!(address.ip(), IpAddr::V4(ip) if ip.is_private())
                    && self.config.binds_to(*address)
                {
                    println!(
                        "Browser UI (trusted VPN only): http://{address}/; run agent pair for the QR code."
                    );
                } else {
                    println!("Browser UI is served at /; use HTTPS for remote browsers.");
                }
            }
        }
        if self.web.is_none() {
            println!("Browser UI not embedded; rebuild the full app. Native clients can still connect.");
        }
        let weak = Arc::downgrade(&self);
        std::thread::spawn(move || loop {
            let Some(server) = weak.upgrade() else {
                break;
            };
            server.discover();
            drop(server);
            std::thread::sleep(Duration::from_secs(3600));
        });
        let active = Arc::new(AtomicUsize::new(0));
        let (done, results) = mpsc::channel();
        for (address, listener, tls) in listeners {
            let (server, active, done) = (self.clone(), active.clone(), done.clone());
            std::thread::spawn(move || {
                let result = server
                    .accept_connections(listener, active, tls)
                    .with_context(|| format!("Accepting on {address}"));
                let _ = done.send(result);
            });
        }
        drop(done);
        results.recv().context("All daemon listeners stopped")?
    }

    fn accept_connections(
        self: Arc<Self>,
        listener: TcpListener,
        active: Arc<AtomicUsize>,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<()> {
        for socket in listener.incoming() {
            let socket = socket?;
            if active.fetch_add(1, Ordering::Relaxed) >= 64 {
                active.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let (server, active, tls) = (self.clone(), active.clone(), tls.clone());
            std::thread::spawn(move || {
                if let Err(error) = server.connection_with_tls(socket, tls) {
                    eprintln!("Client: {error:#}");
                }
                active.fetch_sub(1, Ordering::Relaxed);
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::Agent, wire::RemoteAgent};

    #[test]
    fn https_serves_the_app_and_upgrades_to_authenticated_wss() -> Result<()> {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        use rustls::{pki_types::ServerName, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
        use std::io::Read;
        use tungstenite::{Connector, Message};

        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        fs::create_dir(dir.path().join("web"))?;
        let body = format!("<title>Agent over HTTPS</title>{}", "x".repeat(8 * 1024 * 1024));
        fs::write(dir.path().join("web/index.html"), &body)?;
        let ca_key = KeyPair::generate()?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key)?;
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new(vec!["127.0.0.1".into()])?.signed_by(&key, &ca, &ca_key)?;
        fs::write(dir.path().join("server.pem"), cert.pem())?;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let endpoint = format!("wss://{address}/rpc");
        let base = format!("https://{address}/");
        let https = HttpsConfig {
            listen: address,
            listen_extra: vec![],
            cert: "server.pem".into(),
            key: "key.pem".into(),
        };
        assert!(https.load(dir.path()).unwrap_err().to_string().contains("Cannot read HTTPS private key"));
        fs::write(dir.path().join("key.pem"), ca_key.serialize_pem())?;
        assert!(https
            .load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("Invalid HTTPS certificate chain or private key"));
        fs::write(dir.path().join("key.pem"), key.serialize_pem())?;
        let tls = https.load(dir.path())?;
        let mut config = Config::load(dir.path())?;
        config.web_dist = Some("web".into());
        config.https = Some(https);
        let daemon = Server::new(dir.path().to_owned(), config)?;
        let code = pair(dir.path(), None, &endpoint, None, Some(&base))?.code.unwrap();
        assert!(!code.vpn_http);
        let identity = Identity::parse(&code.link)?;
        assert_eq!(identity.address, endpoint);

        let worker = std::thread::spawn(move || -> Result<()> {
            for expected in [false, false, true, true] {
                let (socket, _) = listener.accept()?;
                assert_eq!(daemon.connection_with_tls(socket, Some(tls.clone())).is_ok(), expected);
            }
            Ok(())
        });
        let tcp = || -> Result<TcpStream> {
            let socket = TcpStream::connect(address)?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            socket.set_write_timeout(Some(Duration::from_secs(5)))?;
            Ok(socket)
        };
        let get = |config, name| -> Result<String> {
            let session = ClientConnection::new(config, ServerName::try_from(name)?.to_owned())?;
            let mut stream = StreamOwned::new(session, tcp()?);
            stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
            let mut response = String::new();
            stream.read_to_string(&mut response)?;
            Ok(response)
        };
        let client =
            |roots| Arc::new(ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
        assert!(get(client(RootCertStore::empty()), "127.0.0.1").is_err());
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone())?;
        let trusted = client(roots);
        assert!(get(trusted.clone(), "127.0.0.2").is_err());
        let response = get(trusted.clone(), "127.0.0.1")?;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with(&body));

        let (mut ws, _) =
            tungstenite::client_tls_with_config(&endpoint, tcp()?, None, Some(Connector::Rustls(trusted)))?;
        let (state, hello) = wire::initiate(&identity)?;
        ws.send(Message::Binary(hello.into()))?;
        let mut state = wire::complete(state, &wire::binary(&mut ws)?)?;
        ws.send(Message::Binary(wire::request(&mut state, &Request::List)?.into()))?;
        assert!(matches!(wire::reply(&mut state, &wire::binary(&mut ws)?)?, Response::Overview(_)));
        worker.join().expect("HTTPS worker panicked")?;
        Ok(())
    }

    #[test]
    fn native_ui_keeps_its_key_in_the_daemon_store_and_rekeys_after_revocation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let address = "ws://127.0.0.1:7443/rpc";
        let first = local_identity(dir.path(), address)?;
        assert_eq!(first.credentials()?, local_identity(dir.path(), address)?.credentials()?);
        assert!(!dir.path().join("client.toml").exists());
        Store::open(dir.path())?.0.execute("DELETE FROM paired_devices WHERE name='local-desktop'", [])?;
        assert_ne!(first.credentials()?, local_identity(dir.path(), address)?.credentials()?);
        Ok(())
    }

    #[test]
    fn folder_listings_show_only_subfolders_sorted_and_end_with_a_separator() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for folder in ["beta", "Alpha", ".hidden"] {
            fs::create_dir(dir.path().join(folder))?;
        }
        fs::write(dir.path().join("notes.txt"), "not a folder")?;
        let listing = list_directory(dir.path().to_str().unwrap())?;
        assert_eq!(listing.folders, [".hidden", "Alpha", "beta"]);
        assert!(listing.path.ends_with(&listing.separator));
        assert!(list_directory(&format!("{}missing", listing.path)).is_err());
        assert!(!list_directory("")?.path.is_empty(), "a blank path lists the home folder");
        Ok(())
    }

    #[test]
    fn catalog_and_model_selection_preserve_history_and_reject_active_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        init(dir.path())?;
        let config = Config::load(dir.path())?;
        for name in [
            "sol",
            "astra",
            "fable",
            "opus",
            "carbon",
            "deepseek",
            "kimi",
            "glm",
            "mistral",
            "muse",
            "muse-spark",
            "muse-ember",
        ] {
            assert!(config.models.iter().any(|model| model.name == name), "Missing profile {name}");
        }
        let server = Server::new(dir.path().into(), config)?;
        let mut store = Store::open(dir.path())?;
        store.create_project("test", project.path().to_str().unwrap())?;
        let id = store.create_thread(1, "task", "sol")?;
        store.append(id, &Message::text("user", "Keep this history"))?;
        let Response::Thread(view) = server.handle(Request::SetModel { thread: id, model: "opus".into() })?
        else {
            bail!("Expected thread");
        };
        assert_eq!(view.thread.model, "opus");
        assert_eq!(view.messages[0].text, "Keep this history");
        assert!(server.handle(Request::SetModel { thread: id, model: "missing".into() }).is_err());
        let Response::Thread(view) =
            server.handle(Request::SetEffort { thread: id, effort: "high".into() })?
        else {
            bail!("Expected thread");
        };
        assert_eq!(view.thread.effort, "high");
        assert_eq!(store.thread(store.create_thread(1, "new", "sol")?)?.effort, DEFAULT_EFFORT);
        for effort in ["extreme", "xhigh", ""] {
            assert!(server.handle(Request::SetEffort { thread: id, effort: effort.into() }).is_err());
        }
        store.start(id, "Work")?;
        assert!(server.handle(Request::SetModel { thread: id, model: "astra".into() }).is_err());
        assert!(server.handle(Request::SetEffort { thread: id, effort: "low".into() }).is_err());
        store.finish(id, None)?;
        store.record_usage(
            id,
            "kimi",
            &Usage { input: 10, output: 5, unpriced_calls: 1, ..Usage::default() },
            &serde_json::Value::Null,
        )?;
        assert_eq!(store.thread(id)?.unpriced_calls, 1);
        assert_eq!(store.view(id)?.usage.unpriced_calls, 1);
        Ok(())
    }

    #[test]
    fn existing_configs_gain_new_providers_without_losing_custom_profiles_or_rewriting_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let mut config = Config::load(dir.path())?;
        config.models.retain(|m| m.key_env != "META_API_KEY");
        config.fallback.retain(|name| !name.starts_with("muse"));
        config.models[0].name = "muse".into();
        config.models[0].label = "My custom profile".into();
        config.fallback.retain(|name| name != "sol");
        let original = toml::to_string(&config)?;
        fs::write(dir.path().join("config.toml"), &original)?;
        let config = Config::load(dir.path())?;
        assert_eq!(fs::read_to_string(dir.path().join("config.toml"))?, original);
        assert_eq!(config.models.iter().filter(|m| m.name == "muse").count(), 1);
        assert_eq!(config.models[0].label, "My custom profile");
        assert_eq!(config.models.iter().filter(|m| m.key_env == "META_API_KEY").count(), 2);
        let store = Store::open(dir.path())?;
        store.set_api_key("META_API_KEY", "meta-fixture-key")?;
        let server = Server::new(dir.path().into(), config)?;
        let Response::Overview(overview) = server.handle(Request::List)? else {
            bail!("Expected overview");
        };
        assert!(overview.providers.iter().any(|p| p.name == "Meta" && p.source == "saved"));
        assert!(overview.models.iter().any(|m| m.name == "muse-spark"));
        assert!(overview.models.iter().any(|m| m.name == "muse-ember"));
        Ok(())
    }

    #[test]
    fn spawning_respects_cancellation_and_capacity_without_leaving_partial_threads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
        let mut store = Store::open(dir.path())?;
        store.create_project("test", dir.path().to_str().unwrap())?;
        let parent = store.create_thread(1, "parent", "sol")?;
        store.start(parent, "Start another thread")?;
        server.runs.lock().unwrap().insert(parent, Arc::new(AtomicBool::new(false)));

        assert!(server.spawn_thread(parent, "  ", None).is_err());
        assert!(server.spawn_thread(parent, &"x".repeat(257), None).is_err());
        assert!(server.spawn_thread(parent, "worker", Some("  ")).is_err());
        assert!(server.spawn_thread(parent, "worker", Some(&"x".repeat(16385))).is_err());
        assert_eq!(store.threads()?.len(), 1);
        for _ in 0..3 {
            let id = store.create_thread(1, "other", "sol")?;
            server.runs.lock().unwrap().insert(id, Arc::new(AtomicBool::new(false)));
        }
        let error = server.spawn_thread(parent, "worker", Some("Do work")).unwrap_err();
        assert_eq!(error.to_string(), "At most four runs may execute at once");
        assert_eq!(store.threads()?.len(), 4);
        let idle = server.spawn_thread(parent, "idle", None)?;
        assert_eq!(store.thread(idle)?.state, "idle");
        server.handle(Request::Cancel { thread: parent })?;
        assert_eq!(
            server.spawn_thread(parent, "cancelled", None).unwrap_err().to_string(),
            "Parent run cancelled"
        );
        assert_eq!(store.threads()?.len(), 5);
        Ok(())
    }

    #[test]
    fn restart_recovers_running_threads_without_starting_their_queue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let mut store = Store::open(dir.path())?;
        store.create_project("test", dir.path().to_str().unwrap())?;
        let thread = store.create_thread(1, "task", "sol")?;
        store.start(thread, "Interrupted task")?;
        store.enqueue(thread, "Pending task")?;
        let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
        assert!(server.runs.lock().unwrap().is_empty());
        let view = store.view(thread)?;
        assert_eq!(view.thread.state, "stopped");
        assert_eq!(view.messages.len(), 2);
        assert!(view.messages[1].text.contains("Daemon restarted"));
        assert_eq!(view.queued.len(), 1);
        assert_eq!(view.queued[0].text, "Pending task");
        Ok(())
    }

    #[test]
    fn fallback_takes_the_next_ranked_model_whose_provider_has_a_key_and_credit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
        for key in ["ANTHROPIC_API_KEY", "GEMINI_API_KEY"] {
            server.keys.lock().unwrap().insert(key.into(), "test".into());
        }
        let model =
            |name: &str| server.models.lock().unwrap().iter().find(|m| m.name == name).cloned().unwrap();
        let out = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<HashSet<_>>();
        let next = |name: &str, keys: &[&str]| server.fallback(&model(name), &out(keys)).map(|m| m.name);
        assert_eq!(next("opus", &["ANTHROPIC_API_KEY"]).as_deref(), Some("carbon"));
        assert_eq!(next("hydrogen", &["GEMINI_API_KEY"]).as_deref(), Some("haiku"));
        // After the last entry it wraps around to the best.
        assert_eq!(next("deepseek", &["DEEPSEEK_API_KEY"]).as_deref(), Some("fable"));
        assert_eq!(next("opus", &["ANTHROPIC_API_KEY", "GEMINI_API_KEY"]), None);
        // An order saved in settings replaces the config's, and survives a restart.
        server.handle(Request::SetFallback { order: vec!["haiku".into(), "carbon".into()] })?;
        assert_eq!(next("carbon", &[]).as_deref(), Some("haiku"));
        assert!(server.handle(Request::SetFallback { order: vec!["haiku".into(), "haiku".into()] }).is_err());
        assert!(server.handle(Request::SetFallback { order: vec!["missing".into()] }).is_err());
        let restarted = Server::new(dir.path().into(), Config::load(dir.path())?)?;
        let Response::Overview(overview) = restarted.handle(Request::List)? else {
            bail!("Expected overview")
        };
        let names: Vec<_> = overview.fallback.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["haiku", "carbon"]);
        Ok(())
    }

    #[test]
    fn websocket_authenticates_devices_and_rejects_revocation_and_wrong_keys() -> Result<()> {
        let dir = tempfile::tempdir()?;
        init(dir.path())?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = format!("ws://{}/rpc", listener.local_addr()?);
        let profile = dir.path().join("client.toml");
        pair(dir.path(), Some("test"), &address, Some(&profile), None)?;
        let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
        let worker = std::thread::spawn(move || {
            for _ in 0..3 {
                let (socket, _) = listener.accept().unwrap();
                let _ = server.connection(socket);
            }
        });
        let identity = Identity::load(&profile)?;
        let mut agent = RemoteAgent::new(identity.clone())?;
        assert!(matches!(agent.call(&Request::List)?, Response::Overview(_)));
        let (id, _) = identity.credentials()?;
        let wrong = Identity::new(&address, &id, &[0; 32])?;
        assert!(RemoteAgent::new(wrong)?.call(&Request::List).is_err());
        Store::open(dir.path())?.0.execute("DELETE FROM paired_devices WHERE name='test'", [])?;
        assert!(agent.call(&Request::List).is_err());
        worker.join().unwrap();
        Ok(())
    }
}
