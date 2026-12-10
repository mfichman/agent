use crate::{
    agent::{self, RunContext, RunLimits},
    connected_clients::ConnectedClients,
    lock,
    model::{HttpModel, Model, PROVIDERS},
    protocol::*,
    store::{SqliteMemory, Store},
    wire,
};
use anyhow::{bail, Context, Result};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

mod scheduler;
mod setup;
mod transport;
mod web;

use scheduler::{ensure_run_capacity, ActiveRuns};
pub use setup::{init, local_identity, pair, secret, Config, Pairing};
pub use transport::tls_config;
use transport::Connection;

const MAX_SPAWNED_THREADS_PER_TURN: usize = 3;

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
    // When holding multiple locks, acquire runs, then store, then settings.
    store: Mutex<Store>,
    runs: Mutex<ActiveRuns>,
    settings: Mutex<ModelSettings>,
    pub clients: ConnectedClients,
}

struct ModelSettings {
    models: Vec<Model>,
    /// Keys saved in Settings, by variable name.
    keys: BTreeMap<String, String>,
}

impl ModelSettings {
    /// A saved key wins over the daemon's environment.
    fn key(&self, env: &str) -> Option<String> {
        self.keys.get(env).cloned().or_else(|| std::env::var(env).ok()).filter(|key| !key.trim().is_empty())
    }

    fn model(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.name == name && self.key(m.provider().key_env).is_some())
    }
}

impl Server {
    pub fn new(directory: PathBuf, config: Config) -> Result<Arc<Self>> {
        let store = Store::open(&directory)?;
        for thread in store.threads()?.iter().filter(|t| t.state == ThreadState::Running) {
            store.finish(
                thread.id,
                Some("Daemon restarted during this run. Check the workspace before continuing."),
            )?;
        }
        let models =
            store.cached_model_bodies()?.iter().filter_map(|b| serde_json::from_str::<Model>(b).ok()).filter(|m| PROVIDERS.iter().any(|p| p.id == m.provider)).collect();
        let settings = ModelSettings { models, keys: store.api_keys()? };
        Ok(Arc::new(Self {
            directory,
            config,
            store: Mutex::new(store),
            runs: Mutex::default(),
            settings: Mutex::new(settings),
            clients: ConnectedClients::default(),
        }))
    }

    pub fn handle(self: &Arc<Self>, request: Request) -> Result<Response> {
        match request {
            Request::PollClient { .. } => bail!("Client polling requires an authenticated connection"),
            Request::List => {
                let store = lock(&self.store);
                let settings = lock(&self.settings);
                let models = settings.models.iter().filter(|m| settings.model(&m.name).is_some());
                let providers = PROVIDERS.iter().map(|p| ProviderStatus {
                    name: p.name.into(),
                    key_env: p.key_env.into(),
                    source: if settings.keys.contains_key(p.key_env) {
                        ProviderSource::Saved
                    } else if settings.key(p.key_env).is_some() {
                        ProviderSource::Environment
                    } else {
                        ProviderSource::None
                    },
                });
                Ok(Response::Overview(Overview {
                    models: models.map(Model::info).collect(),
                    projects: store.projects()?,
                    threads: store.threads()?,
                    providers: providers.collect(),
                }))
            }
            Request::SetKey { key_env, key } => {
                if !PROVIDERS.iter().any(|p| p.key_env == key_env) {
                    bail!("Unknown provider key");
                }
                {
                    let store = lock(&self.store);
                    store.set_api_key(&key_env, &key)?;
                    lock(&self.settings).keys = store.api_keys()?;
                }
                // Look up the new provider's models without waiting for the hourly refresh.
                let server = self.clone();
                std::thread::spawn(move || server.discover());
                Ok(Response::Ok)
            }
            Request::CreateProject { name, path } => {
                lock(&self.store).create_project(&name, &path)?;
                Ok(Response::Ok)
            }
            Request::ListDirectory { path } => Ok(Response::Directory(list_directory(&path)?)),
            Request::DeleteProject { project } => {
                // Holding the run lock keeps a chat in this project from starting meanwhile.
                let _runs = lock(&self.runs);
                let mut store = lock(&self.store);
                store.delete_project(project)?;
                Ok(Response::Ok)
            }
            Request::CreateThread { project, title, model } => {
                let store = lock(&self.store);
                if lock(&self.settings).model(&model).is_none() {
                    bail!("Unknown model, or its provider has no key");
                }
                let id = store.create_thread(project, &title, &model)?;
                Ok(Response::Thread(store.view(id)?))
            }
            Request::DeleteThread { thread } => {
                let runs = lock(&self.runs);
                if runs.contains_key(&thread) {
                    bail!("Stop the thread before deleting it");
                }
                let mut store = lock(&self.store);
                store.delete_thread(thread)?;
                Ok(Response::Ok)
            }
            Request::DeleteThreadsBelow { thread } => {
                // Starting and finishing runs both take this lock, so the store's running-state
                // check remains valid through deletion.
                let _runs = lock(&self.runs);
                let mut store = lock(&self.store);
                store.delete_threads_below(thread)?;
                Ok(Response::Ok)
            }
            Request::Open { thread } => Ok(Response::Thread(lock(&self.store).view(thread)?)),
            Request::GetAttachment { thread, attachment } => {
                Ok(Response::Attachment(lock(&self.store).attachment(thread, attachment)?))
            }
            Request::SetModel { thread, model } => {
                let _runs = lock(&self.runs);
                let store = lock(&self.store);
                if lock(&self.settings).model(&model).is_none() {
                    bail!("Unknown model, or its provider has no key");
                }
                store.set_model(thread, &model)?;
                Ok(Response::Thread(store.view(thread)?))
            }
            Request::SetEffort { thread, effort } => {
                let _runs = lock(&self.runs);
                let store = lock(&self.store);
                store.set_effort(thread, effort)?;
                Ok(Response::Thread(store.view(thread)?))
            }
            Request::Cancel { thread } => {
                if let Some(cancel) = lock(&self.runs).get(&thread) {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(Response::Ok)
            }
            Request::Send { thread, text } => {
                let mut runs = lock(&self.runs);
                let mut store = lock(&self.store);
                // A paused queue also takes new messages, but only ResumeQueue can restart it.
                if runs.contains_key(&thread) || store.has_queued(thread)? {
                    store.enqueue(thread, &text)?;
                } else {
                    ensure_run_capacity(&runs)?;
                    let (info, model) = self.thread_model(&store, thread)?;
                    store.start(thread, &text)?;
                    self.launch_turns(&mut runs, info, model);
                }
                Ok(Response::Ok)
            }
            Request::RemoveQueuedMessage { thread, message } => {
                let _runs = lock(&self.runs);
                let store = lock(&self.store);
                store.remove_queued(thread, message)?;
                Ok(Response::Ok)
            }
            Request::ResumeQueue { thread } => {
                let mut runs = lock(&self.runs);
                let mut store = lock(&self.store);
                if !runs.contains_key(&thread) && store.has_queued(thread)? {
                    ensure_run_capacity(&runs)?;
                    let (info, model) = self.thread_model(&store, thread)?;
                    store.start_next(thread)?;
                    self.launch_turns(&mut runs, info, model);
                }
                Ok(Response::Ok)
            }
        }
    }

    fn thread_model(&self, store: &Store, thread: i64) -> Result<(Thread, Model)> {
        let info = store.thread(thread)?;
        let model = lock(&self.settings)
            .model(&info.model)
            .context("This chat's model is unavailable; choose another")?
            .clone();
        Ok((info, model))
    }

    fn run_turn(self: &Arc<Self>, info: &Thread, model: &Model, cancelled: &AtomicBool) -> Result<()> {
        let provider = HttpModel {
            model: model.clone(),
            key: lock(&self.settings).key(model.provider().key_env),
            max_output: self.config.max_output_tokens,
            effort: info.effort,
            cache_key: format!("thread-{}", info.id),
            tools: crate::tools::schema::definitions().into(),
        };
        let limits =
            RunLimits { steps: self.config.max_steps, budget_nanousd: self.config.run_budget_nanousd };
        let mut memory = SqliteMemory::open(&self.directory.join("memory.sqlite"))?;
        let spawned = Cell::new(0);
        let spawn_thread = |title: &str, task: Option<&str>| {
            if spawned.get() >= MAX_SPAWNED_THREADS_PER_TURN {
                bail!("At most {MAX_SPAWNED_THREADS_PER_TURN} threads may be spawned per user turn");
            }
            let spawned_thread = self.spawn_thread(info.id, title, task)?;
            spawned.set(spawned.get() + 1);
            Ok(spawned_thread)
        };
        agent::run(
            info.id,
            model,
            &provider,
            &limits,
            RunContext {
                cancelled,
                memory: &mut memory,
                clients: &self.clients,
                spawn_thread: Some(&spawn_thread),
                store: &self.store,
            },
        )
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
        let reply = if call.version != VERSION {
            Response::Error(format!("Expected protocol version {VERSION}"))
        } else {
            let result = match call.body {
                Request::PollClient { platform, capabilities, replies } => self
                    .clients
                    .poll(ClientInfo { id: call.device, name, platform, capabilities }, replies)
                    .map(Response::ClientQueries),
                request => self.handle(request),
            };
            result.unwrap_or_else(|e| Response::Error(format!("{e:#}")))
        };
        let reply = wire::encode(&Packet { version: VERSION, body: reply })?;
        ws.send(tungstenite::Message::Binary(reply.into()))?;
        let _ = ws.close(None);
        Ok(())
    }

    /// Refreshes the model list from providers that have keys.
    fn discover(&self) {
        let result = (|| -> Result<()> {
            let previous = lock(&self.settings).models.clone();
            let models = crate::catalog::refresh(&previous, &|env| lock(&self.settings).key(env))?;
            let bodies: Vec<String> =
                models.iter().map(serde_json::to_string).collect::<serde_json::Result<Vec<_>>>()?;
            lock(&self.store).cache_model_bodies(&bodies)?;
            lock(&self.settings).models = models;
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("Model discovery: {error:#}; keeping cached models");
        }
    }

    pub fn serve(self: Arc<Self>) -> Result<()> {
        let tls = transport::tls_config(
            &self.directory.join(&self.config.cert),
            &self.directory.join(&self.config.key),
        )?;
        // Bind every listener before announcing that the daemon is ready.
        let listeners = self
            .config
            .listen
            .iter()
            .map(|address| TcpListener::bind(address).with_context(|| format!("Cannot listen on {address}")))
            .collect::<Result<Vec<_>>>()?;
        for listener in &listeners {
            println!("Listening on https://{}/ (RPC at /rpc)", listener.local_addr()?);
        }
        let weak = Arc::downgrade(&self);
        std::thread::spawn(move || {
            while let Some(server) = weak.upgrade() {
                server.discover();
                drop(server);
                std::thread::sleep(Duration::from_secs(3600));
            }
        });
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
