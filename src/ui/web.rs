//! Async browser transport for the same GPUI workbench; never blocks the JS event loop.
use super::{run_workbench, Action, Event, Incoming};
use crate::{
    protocol::*,
    wire::{self, Identity, MAX_MESSAGE},
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures::{
    channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender},
    future::{select, Either},
    StreamExt,
};
use gloo_timers::future::TimeoutFuture;
use gpui_web::{WebBackendPreference, WebPlatform};
use js_sys::{ArrayBuffer, Uint8Array};
use std::{collections::HashMap, rc::Rc, sync::mpsc};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{BinaryType, MessageEvent, WebSocket};

const SAVED_IDENTITY: &str = "agent.device";

pub(super) fn startup_event(name: &str, message: &str) {
    let options = web_sys::CustomEventInit::new();
    options.set_detail(&wasm_bindgen::JsValue::from_str(message));
    if let (Some(window), Ok(event)) =
        (web_sys::window(), web_sys::CustomEvent::new_with_event_init_dict(name, &options))
    {
        let _ = window.dispatch_event(&event);
    }
}

pub(super) fn load_fonts(cx: &gpui::App) -> Result<()> {
    use std::borrow::Cow::Borrowed;
    cx.text_system().add_fonts(vec![
        Borrowed(include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf")),
        Borrowed(include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf")),
        Borrowed(include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-Italic.ttf")),
        Borrowed(include_bytes!("../../assets/fonts/lilex/Lilex-Regular.ttf")),
    ])
}

pub fn run() {
    gpui_platform::web_init();
    let (actions, requests) = unbounded();
    let (inbox, incoming) = unbounded();
    let profile = match pairing_fragment().and_then(|pairing| match pairing {
        Some(profile) => Ok(Some(profile)),
        None => storage()?.get_item(SAVED_IDENTITY).map_err(|_| anyhow!("Cannot read saved device key")),
    }) {
        Ok(profile) => profile.unwrap_or_default(),
        Err(error) => {
            event(&inbox, Event::Error(error.to_string()));
            String::new()
        }
    };
    if profile.is_empty() {
        startup_event("agent-pairing", "");
    } else {
        let _ = actions.unbounded_send(Action::Connect(profile.clone()));
    }
    wasm_bindgen_futures::spawn_local(worker(requests, inbox));
    wasm_bindgen_futures::spawn_local(async move {
        // Plain HTTP and some browser/GPU combinations cannot provide an adapter.
        // Start with WebGL2 in that case; keep Auto's fallback for later WebGPU initialization failures.
        let backend = if wgpu::util::is_browser_webgpu_supported().await {
            WebBackendPreference::Auto
        } else {
            WebBackendPreference::WebGl
        };
        let platform = WebPlatform::new_with_backend(false, backend);
        run_workbench(
            gpui::Application::with_platform(Rc::new(platform)),
            profile,
            Box::new(move |action| {
                let _ = actions.unbounded_send(action);
            }),
            incoming,
        );
    });
}

/// How far GPUI overstates the bottom safe area. It measures that inset against
/// `documentElement.clientHeight`, which iOS home-screen apps report one status bar
/// shorter than the full-screen page.
pub(super) fn bottom_inset_overcount(window_height: f32) -> f32 {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.document_element())
        .map_or(0., |root| (window_height - root.client_height() as f32).max(0.))
}

fn storage() -> Result<web_sys::Storage> {
    web_sys::window()
        .context("No browser window")?
        .local_storage()
        .map_err(|_| anyhow!("Safari website storage is unavailable"))?
        .context("Browser website storage is unavailable")
}

fn page_url() -> Result<url::Url> {
    let window = web_sys::window().context("No browser window")?;
    let href = window.location().href().map_err(|_| anyhow!("Cannot read browser location"))?;
    url::Url::parse(&href).map_err(|_| anyhow!("Invalid web app location"))
}

fn pairing_fragment() -> Result<Option<String>> {
    let window = web_sys::window().context("No browser window")?;
    let hash = window.location().hash().map_err(|_| anyhow!("Cannot read pairing link"))?;
    if !hash.starts_with("#pair=") {
        return Ok(None);
    }
    let url = window.location();
    let path = url.pathname().map_err(|_| anyhow!("Cannot read web app location"))?;
    let search = url.search().map_err(|_| anyhow!("Cannot read web app location"))?;
    window
        .history()
        .and_then(|history| {
            history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&(path + &search)))
        })
        .map_err(|_| anyhow!("Cannot clear pairing link from the address bar"))?;
    Ok(Some(hash))
}

// JS callbacks are detached before they're dropped, including when a request times out.
struct Socket {
    ws: WebSocket,
    events: futures::channel::mpsc::Receiver<Result<Vec<u8>>>,
    _open: Closure<dyn FnMut()>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _closed: Closure<dyn FnMut()>,
}

impl Socket {
    fn new(endpoint: &url::Url) -> Result<Self> {
        let ws = WebSocket::new(endpoint.as_str()).map_err(|_| anyhow!("Cannot open WebSocket"))?;
        ws.set_binary_type(BinaryType::Arraybuffer);
        let (tx, events) = futures::channel::mpsc::channel(4);
        let mut opened = tx.clone();
        let on_open = Closure::new(move || {
            let _ = opened.try_send(Ok(Vec::new()));
        });
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        let mut message = tx.clone();
        let on_message = Closure::new(move |event: MessageEvent| {
            let result = event
                .data()
                .dyn_into::<ArrayBuffer>()
                .ok()
                .filter(|data| data.byte_length() as usize <= MAX_MESSAGE)
                .map(|data| Uint8Array::new(&data).to_vec())
                .context("Expected a bounded binary WebSocket message");
            let _ = message.try_send(result);
        });
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        let mut closed = tx;
        let on_closed = Closure::new(move || {
            let _ = closed.try_send(Err(anyhow!(
                "WebSocket closed or failed; check the daemon, URL, and device pairing"
            )));
        });
        ws.set_onerror(Some(on_closed.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_closed.as_ref().unchecked_ref()));
        Ok(Self { ws, events, _open: on_open, _message: on_message, _closed: on_closed })
    }

    async fn receive(&mut self) -> Result<Vec<u8>> {
        self.events.next().await.context("WebSocket closed")?
    }

    fn send(&self, bytes: &[u8]) -> Result<()> {
        self.ws.send_with_u8_array(bytes).map_err(|_| anyhow!("WebSocket send failed"))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        self.ws.set_onerror(None);
        let _ = self.ws.close();
    }
}

struct BrowserAgent {
    identity: Identity,
    endpoint: url::Url,
}

impl BrowserAgent {
    fn new(profile: &str) -> Result<Self> {
        let identity = Identity::parse(profile)?;
        let endpoint = identity.endpoint()?;
        identity.check_browser_transport(&page_url()?, &endpoint)?;
        Ok(Self { identity, endpoint })
    }

    async fn call(&self, request: &Request) -> Result<Response> {
        match select(Box::pin(self.exchange(request)), TimeoutFuture::new(15_000)).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => bail!("WebSocket request timed out"),
        }
    }

    async fn exchange(&self, request: &Request) -> Result<Response> {
        let mut socket = Socket::new(&self.endpoint)?;
        socket.receive().await?;
        let (state, hello) = wire::initiate(&self.identity)?;
        socket.send(&hello)?;
        let mut state = wire::complete(state, &socket.receive().await?)?;
        socket.send(&wire::request(&mut state, request)?)?;
        wire::reply(&mut state, &socket.receive().await?)
    }
}

fn event(inbox: &UnboundedSender<Incoming>, value: Event) {
    let _ = inbox.unbounded_send(Incoming::Event(value));
}

#[derive(Default)]
struct Queries {
    pending: HashMap<u64, mpsc::Receiver<ClientResponse>>,
    replies: Vec<ClientReply>,
}

impl Queries {
    async fn poll(&mut self, agent: &BrowserAgent, inbox: &UnboundedSender<Incoming>) -> Result<()> {
        for (&id, receiver) in &self.pending {
            if let Ok(response) = receiver.try_recv() {
                self.replies.push(ClientReply { id, response });
            }
        }
        let queries = match agent
            .call(&Request::PollClient {
                platform: "web".into(),
                capabilities: vec!["state".into(), "ask".into()],
                replies: self.replies.clone(),
            })
            .await?
        {
            Response::ClientQueries(queries) => queries,
            Response::Error(error) => bail!(error),
            _ => bail!("Expected client queries"),
        };
        self.replies.clear();
        ensure!(queries.len() <= 16, "Too many client queries");
        self.pending.retain(|id, _| {
            let active = queries.iter().any(|query| query.id == *id);
            if !active {
                let _ = inbox.unbounded_send(Incoming::Forget(*id));
            }
            active
        });
        for query in queries {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.pending.entry(query.id) {
                let (reply, receiver) = mpsc::channel();
                inbox.unbounded_send(Incoming::Query { id: query.id, request: query.request, reply })?;
                entry.insert(receiver);
            }
        }
        Ok(())
    }
}

async fn connect(profile: &str, inbox: &UnboundedSender<Incoming>) -> Result<(BrowserAgent, Queries)> {
    let agent = BrowserAgent::new(profile)?;
    let overview = match agent.call(&Request::List).await? {
        Response::Overview(overview) => overview,
        Response::Error(error) => bail!(error),
        _ => bail!("Expected project list"),
    };
    let mut queries = Queries::default();
    queries.poll(&agent, inbox).await?;
    // Persist only after the daemon proves it knows this device's key. A bad QR
    // or failed connection must not replace an existing working pairing.
    let saved = storage().and_then(|storage| {
        storage
            .set_item(SAVED_IDENTITY, &toml::to_string(&agent.identity)?)
            .map_err(|_| anyhow!("Cannot save the device key in browser website data"))
    });
    event(inbox, Event::Connected);
    event(inbox, Event::Reply(Response::Overview(overview)));
    if let Err(error) = saved {
        event(
            inbox,
            Event::Error(format!("Connected, but {error}. Allow website storage to remember this device.")),
        );
    }
    Ok((agent, queries))
}

async fn worker(mut actions: UnboundedReceiver<Action>, inbox: UnboundedSender<Incoming>) {
    let mut connected = None;
    let mut selected = None;
    loop {
        let action = if connected.is_some() {
            match select(actions.next(), TimeoutFuture::new(1000)).await {
                Either::Left((Some(action), _)) => Some(action),
                Either::Left((None, _)) => break,
                Either::Right(_) => None,
            }
        } else if let Some(action) = actions.next().await {
            Some(action)
        } else {
            break;
        };
        let direct = action.is_some();
        let requests = match action {
            Some(Action::Connect(profile)) => {
                match connect(&profile, &inbox).await {
                    Ok(session) => {
                        startup_event("agent-paired", "");
                        connected = Some(session);
                        selected = None;
                    }
                    Err(error) => {
                        startup_event("agent-pairing", &format!("{error:#}"));
                        event(&inbox, Event::Error(format!("{error:#}")));
                    }
                }
                continue;
            }
            Some(Action::ClearThread) => {
                selected = None;
                continue;
            }
            Some(Action::Request(request @ Request::GetAttachment { .. })) => vec![request],
            Some(Action::Request(request)) => vec![request, Request::List],
            None => {
                let mut requests = vec![Request::List];
                if let Some(thread) = selected {
                    requests.push(Request::Open { thread });
                }
                requests
            }
        };
        let Some((agent, queries)) = &mut connected else {
            continue;
        };
        for request in requests {
            let reply = agent.call(&request).await;
            if !crate::client::apply_reply(&mut selected, request, direct, reply, |reply| {
                event(&inbox, reply)
            }) {
                break;
            }
        }
        if let Err(error) = queries.poll(agent, &inbox).await {
            event(&inbox, Event::Error(format!("{error:#}")));
        }
    }
}
