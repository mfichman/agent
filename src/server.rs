use crate::{
    connected_clients::ConnectedClients,
    lock,
    model::{Model, PROVIDERS},
    protocol::*,
    store::Store,
    wire,
};
use anyhow::{bail, Context, Result};
use std::{
    collections::BTreeMap,
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

mod scheduler;
mod setup;
mod transport;
mod web;

pub use setup::{init, local_identity, local_window_identity, pair, secret, Config, Pairing};
pub use transport::tls_config;
use transport::Connection;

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

pub struct Server {
    pub directory: PathBuf,
    pub config: Config,
    // Settings/Scheduler own their locks; never hold them across model/network calls; store briefly.
    store: Arc<Mutex<Store>>,
    settings: Arc<Settings>,
    scheduler: Arc<scheduler::Scheduler>,
    pub clients: Arc<ConnectedClients>,
}

pub(super) struct Settings {
    inner: Mutex<SettingsInner>,
}

struct SettingsInner {
    models: Vec<Model>,
    /// Keys saved in Settings, by variable name.
    keys: BTreeMap<String, String>,
}

impl Settings {
    fn new(models: Vec<Model>, keys: BTreeMap<String, String>) -> Self {
        Self { inner: Mutex::new(SettingsInner { models, keys }) }
    }
    /// A saved key wins over the daemon's environment.
    fn key(&self, env: &str) -> Option<String> {
        lock(&self.inner).key(env)
    }
    fn model(&self, name: &str) -> Option<Model> {
        let inner = lock(&self.inner);
        inner.models.iter().find(|m| m.name == name && inner.key(m.provider().key_env).is_some()).cloned()
    }
    fn models(&self) -> Vec<Model> {
        lock(&self.inner).models.clone()
    }
    fn snapshot(&self) -> (Vec<Model>, Vec<ProviderStatus>) {
        let inner = lock(&self.inner);
        let providers = PROVIDERS.iter().map(|p| ProviderStatus {
            name: p.name.into(),
            key_env: p.key_env.into(),
            source: if inner.keys.contains_key(p.key_env) {
                ProviderSource::Saved
            } else if inner.key(p.key_env).is_some() {
                ProviderSource::Environment
            } else {
                ProviderSource::None
            },
        });
        let models =
            inner.models.iter().filter(|m| inner.key(m.provider().key_env).is_some()).cloned().collect();
        (models, providers.collect())
    }
    fn set_key_saved(&self, env: &str, key: &str) {
        let mut inner = lock(&self.inner);
        if key.trim().is_empty() {
            inner.keys.remove(env);
        } else {
            inner.keys.insert(env.into(), key.trim().into());
        }
    }
    fn replace_models(&self, models: Vec<Model>) {
        lock(&self.inner).models = models;
    }
    /// Refreshes the model list from providers that have keys.
    fn discover(&self, store: &Mutex<Store>) {
        if let Err(error) = (|| -> Result<()> {
            let models = crate::catalog::refresh(&self.models(), &|env| self.key(env))?;
            let bodies: Vec<String> =
                models.iter().map(serde_json::to_string).collect::<serde_json::Result<Vec<_>>>()?;
            lock(store).cache_model_bodies(&bodies)?;
            self.replace_models(models);
            Ok(())
        })() {
            eprintln!("Model discovery: {error:#}; keeping cached models");
        }
    }
}

impl SettingsInner {
    fn key(&self, env: &str) -> Option<String> {
        self.keys.get(env).cloned().or_else(|| std::env::var(env).ok()).filter(|key| !key.trim().is_empty())
    }
}

impl Server {
    pub fn new(directory: PathBuf, config: Config) -> Result<Arc<Self>> {
        let mut store = Store::open(&directory)?;
        let (changed_tx, changed_rx) = mpsc::channel();
        store.set_commit_notifier(changed_tx);
        let models = store
            .cached_model_bodies()?
            .iter()
            .filter_map(|b| serde_json::from_str::<Model>(b).ok())
            .filter(|m| PROVIDERS.iter().any(|p| p.id == m.provider))
            .collect();
        let settings = Arc::new(Settings::new(models, store.api_keys()?));
        let store = Arc::new(Mutex::new(store));
        let clients = Arc::new(ConnectedClients::default());
        // Change hub: every store commit lands here. Debounce a burst of commits
        // (one quiet window) into a single broadcast, which stream loops push to
        // clients; their List/Open refresh runs on that event, not on a timer.
        let hub_clients = Arc::downgrade(&clients);
        std::thread::spawn(move || {
            while let Some(clients) = hub_clients.upgrade() {
                if changed_rx.recv().is_err() {
                    return;
                }
                loop {
                    match changed_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(()) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            clients.broadcast_changed();
                            return;
                        }
                    }
                }
                clients.broadcast_changed();
            }
        });
        let scheduler = Arc::new(scheduler::Scheduler {
            runs: Mutex::default(),
            store: store.clone(),
            settings: settings.clone(),
            clients: clients.clone(),
            config: config.clone(),
            directory: directory.clone(),
        });
        let server = Arc::new(Self { directory, config, store, settings, scheduler, clients });
        // Threads the previous daemon left running resume in place instead of being
        // marked stopped; see Scheduler::resume_interrupted.
        server.scheduler.resume_interrupted();
        Ok(server)
    }

    pub fn handle(self: &Arc<Self>, request: Request) -> Result<Response> {
        match request {
            Request::Subscribe { .. } | Request::ReplyQuery { .. } => {
                bail!("Requires an authenticated stream connection")
            }
            Request::List => {
                let (models, providers) = self.settings.snapshot();
                let store = lock(&self.store);
                Ok(Response::Overview(Overview {
                    models: models.iter().map(Model::info).collect(),
                    projects: store.projects()?,
                    threads: store.threads()?,
                    providers,
                    app_version: crate::APP_VERSION.into(),
                    commit_sha: crate::COMMIT_SHA.into(),
                }))
            }
            Request::SetKey { key_env, key } => {
                if !PROVIDERS.iter().any(|p| p.key_env == key_env) {
                    bail!("Unknown provider key");
                }
                lock(&self.store).set_api_key(&key_env, &key)?;
                self.settings.set_key_saved(&key_env, &key);
                let server = self.clone();
                std::thread::spawn(move || server.settings.discover(&server.store));
                Ok(Response::Ok)
            }
            Request::CreateProject { name, path } => {
                lock(&self.store).create_project(&name, &path)?;
                Ok(Response::Ok)
            }
            Request::ListDirectory { path } => Ok(Response::Directory(list_directory(&path)?)),
            Request::DeleteProject { project } => {
                self.scheduler.delete_project(project).map(|()| Response::Ok)
            }
            Request::CreateThread { project, title, model } => {
                let store = lock(&self.store);
                if self.settings.model(&model).is_none() {
                    bail!("Unknown model, or its provider has no key");
                }
                let id = store.create_thread(project, &title, &model)?;
                Ok(Response::Thread(store.view(id)?))
            }
            Request::DeleteThread { thread } => self.scheduler.delete_thread(thread).map(|()| Response::Ok),
            Request::DeleteThreadsBelow { thread } => {
                self.scheduler.delete_threads_below(thread).map(|()| Response::Ok)
            }
            Request::Open { thread } => Ok(Response::Thread(lock(&self.store).view(thread)?)),
            Request::GetAttachment { thread, attachment } => {
                Ok(Response::Attachment(lock(&self.store).attachment(thread, attachment)?))
            }
            Request::SetModel { thread, model } => {
                self.scheduler.set_model(thread, &model).map(Response::Thread)
            }
            Request::SetEffort { thread, effort } => {
                self.scheduler.set_effort(thread, &effort).map(Response::Thread)
            }
            Request::Cancel { thread } => self.scheduler.cancel(thread).map(|()| Response::Ok),
            Request::Send { thread, text } => self.scheduler.send(thread, &text).map(|()| Response::Ok),
            Request::RemoveQueuedMessage { thread, message } => {
                self.scheduler.remove_queued(thread, message).map(|()| Response::Ok)
            }
            Request::ResumeQueue { thread } => self.scheduler.resume_queue(thread).map(|()| Response::Ok),
        }
    }

    pub fn connection(self: &Arc<Self>, socket: TcpStream, tls: Arc<rustls::ServerConfig>) -> Result<()> {
        let mut connection = Connection::new(socket, tls)?;
        self.serve_request(&mut connection)?;
        connection.finish()?;
        Ok(())
    }

    fn serve_request(self: &Arc<Self>, connection: &mut Connection) -> Result<()> {
        let dist = self.config.web_dist.as_ref().map(|dist| self.directory.join(dist));
        let Some(socket) = web::route(connection, dist.as_deref())? else { return Ok(()) };
        let mut ws = wire::accept(socket)?;
        let call: wire::Call<Request> = rmp_serde::from_slice(&wire::binary(&mut ws)?)
            .map_err(|_| anyhow::anyhow!("Invalid request; is the client up to date?"))?;
        let name = lock(&self.store).device(&call.device, &call.key)?.context("Unknown or revoked device")?;
        if call.version != VERSION {
            let reply = wire::encode(&Packet {
                version: VERSION,
                body: Response::Error(format!("Expected protocol version {VERSION}")),
            })?;
            ws.send(tungstenite::Message::Binary(reply.into()))?;
            let _ = ws.close(None);
            return Ok(());
        }
        let send_reply = |ws: &mut tungstenite::WebSocket<_>, reply: Response| -> Result<()> {
            let reply = wire::encode(&Packet { version: VERSION, body: reply })?;
            ws.send(tungstenite::Message::Binary(reply.into()))?;
            Ok(())
        };
        match call.body {
            Request::Subscribe { platform, capabilities } => {
                // Short socket reads let this loop notice a disconnect between
                // pushes; it turns a read timeout back into another event wait.
                ws.get_mut().set_read_timeout(Duration::from_millis(50))?;
                self.serve_stream(ws, call.device, name, platform, capabilities)
            }
            Request::ReplyQuery { reply } => {
                let response = self
                    .clients
                    .reply(&call.device, reply)
                    .map(|()| Response::Ok)
                    .unwrap_or_else(|e| Response::Error(format!("{e:#}")));
                send_reply(&mut ws, response)?;
                let _ = ws.close(None);
                Ok(())
            }
            request => {
                let reply = self.handle(request).unwrap_or_else(|e| Response::Error(format!("{e:#}")));
                send_reply(&mut ws, reply)?;
                let _ = ws.close(None);
                Ok(())
            }
        }
    }

    /// Serves one subscribed stream until the client goes away or is replaced:
    /// pushes snapshot, queries, and change events as the hub/clients produce
    /// them. Reads only detect close/ping between pushes (replies to queries
    /// arrive as their own authenticated requests).
    fn serve_stream<S: std::io::Read + std::io::Write>(
        self: &Arc<Self>,
        mut ws: tungstenite::WebSocket<S>,
        device: String,
        name: String,
        platform: String,
        capabilities: Vec<Capability>,
    ) -> Result<()> {
        let (queued, events) = mpsc::sync_channel(64);
        let (generation, snapshot) = self
            .clients
            .subscribe(ClientInfo { id: device.clone(), name, platform, capabilities }, queued)?;
        let result = (|| {
            // Send the initial snapshot before any pushes queued after registration.
            for event in [ServerEvent::Snapshot(snapshot), ServerEvent::Changed] {
                let packet = wire::encode(&Packet { version: VERSION, body: event })?;
                ws.send(tungstenite::Message::Binary(packet.into()))?;
            }
            'stream: loop {
                // Drain every pending push before waiting on the socket again.
                loop {
                    match events.try_recv() {
                        Ok(ServerEvent::Replaced) => {
                            let packet =
                                wire::encode(&Packet { version: VERSION, body: ServerEvent::Replaced })?;
                            let _ = ws.send(tungstenite::Message::Binary(packet.into()));
                            break 'stream;
                        }
                        Ok(event) => {
                            let packet = wire::encode(&Packet { version: VERSION, body: event })?;
                            ws.send(tungstenite::Message::Binary(packet.into()))?;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => break 'stream,
                    }
                }
                use std::io::ErrorKind;
                match ws.read() {
                    Ok(tungstenite::Message::Ping(_)) => ws.flush()?,
                    Ok(
                        tungstenite::Message::Pong(_)
                        | tungstenite::Message::Text(_)
                        | tungstenite::Message::Binary(_),
                    ) => {}
                    Ok(tungstenite::Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            Ok(())
        })();
        // Dropping the session fails its pending queries promptly.
        self.clients.disconnect(&device, generation);
        let _ = ws.close(None);
        result
    }

    /// Binds before opening the store and resuming work, so a failed bind has no side effects.
    pub fn start(directory: PathBuf, config: Config, ready: impl FnOnce() -> Result<()>) -> Result<()> {
        let (tls, listeners) = Self::bind(&directory, &config)?;
        Self::new(directory, config)?.serve_bound(tls, listeners, ready)
    }

    pub fn serve(self: Arc<Self>) -> Result<()> {
        self.serve_ready(|| {})
    }

    /// Like `serve`, but invokes `ready` once every listener is bound.
    pub fn serve_ready(self: Arc<Self>, ready: impl FnOnce()) -> Result<()> {
        let (tls, listeners) = Self::bind(&self.directory, &self.config)?;
        self.serve_bound(tls, listeners, || {
            ready();
            Ok(())
        })
    }

    fn bind(directory: &Path, config: &Config) -> Result<(Arc<rustls::ServerConfig>, Vec<TcpListener>)> {
        let tls = transport::tls_config(&directory.join(&config.cert), &directory.join(&config.key))?;
        let listeners = config
            .listen
            .iter()
            .map(|address| TcpListener::bind(address).with_context(|| format!("Cannot listen on {address}")))
            .collect::<Result<Vec<_>>>()?;
        Ok((tls, listeners))
    }

    fn serve_bound(
        self: Arc<Self>,
        tls: Arc<rustls::ServerConfig>,
        listeners: Vec<TcpListener>,
        ready: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        for listener in &listeners {
            println!("Listening on https://{}/ (RPC at /rpc)", listener.local_addr()?);
        }
        ready()?;
        // One discovery at startup (the cache loaded in `new` serves until it
        // lands); after that, discovery runs only when a key is saved.
        let server = self.clone();
        std::thread::spawn(move || server.settings.discover(&server.store));
        let active = Arc::new(AtomicUsize::new(0));
        let (done, results) = mpsc::channel();
        for listener in listeners {
            let (server, active, done, tls) = (self.clone(), active.clone(), done.clone(), tls.clone());
            std::thread::spawn(move || {
                for socket in listener.incoming() {
                    let socket = match socket {
                        Ok(socket) => socket,
                        Err(error) => {
                            let _ = done.send(error);
                            return;
                        }
                    };
                    if active.fetch_add(1, Ordering::Relaxed) >= 64 {
                        active.fetch_sub(1, Ordering::Relaxed);
                        continue;
                    }
                    let (server, active, tls) = (server.clone(), active.clone(), tls.clone());
                    std::thread::spawn(move || {
                        if let Err(error) = server.connection(socket, tls) {
                            eprintln!("Client: {error:#}");
                        }
                        active.fetch_sub(1, Ordering::Relaxed);
                    });
                }
            });
        }
        drop(done);
        Err(results.recv().map_or_else(|_| anyhow::anyhow!("All listeners stopped"), Into::into))
    }
}

#[cfg(test)]
mod tests;
