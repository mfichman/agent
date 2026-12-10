//! Async browser transport for the same GPUI workbench; never blocks the JS event loop.
use super::{run_workbench, Action, Event, Incoming};
use crate::{
    protocol::*,
    session::{apply_reply, overview, refresh_requests, ClientTracker},
    wire::{self, Identity, MAX_MESSAGE},
};
use anyhow::{anyhow, bail, Context, Result};
use futures::{
    channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender},
    future::{select, Either},
    StreamExt,
};
use gloo_timers::future::TimeoutFuture;
use gpui_web::{WebBackendPreference, WebPlatform};
use js_sys::{ArrayBuffer, Uint8Array};
use std::rc::Rc;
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
        let (tx, events) = futures::channel::mpsc::channel(64);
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
        socket.send(&wire::request(&self.identity, request)?)?;
        wire::reply(&socket.receive().await?)
    }
}

fn event(inbox: &UnboundedSender<Incoming>, value: Event) {
    let _ = inbox.unbounded_send(Incoming::Event(value));
}

enum StreamMessage {
    Event(ServerEvent),
    Closed,
}

/// Owns the subscribed socket and forwards pushes to the worker. Transient drops
/// reconnect with backoff and the daemon re-snapshots pending queries on
/// resubscribe; `Replaced` (a newer stream for this device) ends the pump.
#[allow(clippy::too_many_arguments)]
async fn stream_pump(
    identity: Identity,
    endpoint: url::Url,
    generation: u64,
    current: Rc<std::cell::Cell<u64>>,
    events: UnboundedSender<(u64, StreamMessage)>,
    mut ready: Option<futures::channel::oneshot::Sender<()>>,
) {
    let mut backoff: u32 = 250;
    loop {
        if current.get() != generation {
            return;
        }
        let mut socket = match Socket::new(&endpoint) {
            Ok(socket) => socket,
            Err(_) => {
                TimeoutFuture::new(backoff).await;
                backoff = (backoff * 2).min(5000);
                continue;
            }
        };
        let subscribed = async {
            socket.receive().await?;
            let hello =
                Request::Subscribe { platform: "web".into(), capabilities: super::workbench_capabilities() };
            socket.send(&wire::request(&identity, &hello)?)
        }
        .await;
        if subscribed.is_err() {
            TimeoutFuture::new(backoff).await;
            backoff = (backoff * 2).min(5000);
            continue;
        }
        backoff = 250;
        let mut replaced = false;
        loop {
            if current.get() != generation {
                return;
            }
            match socket.receive().await {
                Ok(bytes) => {
                    let packet = match rmp_serde::from_slice::<Packet<ServerEvent>>(&bytes) {
                        Ok(packet) if packet.version == VERSION => packet,
                        _ => break,
                    };
                    if matches!(packet.body, ServerEvent::Replaced) {
                        replaced = true;
                        break;
                    }
                    let snapshot = matches!(packet.body, ServerEvent::Snapshot(_));
                    if events.unbounded_send((generation, StreamMessage::Event(packet.body))).is_err() {
                        return;
                    }
                    if snapshot {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(());
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if replaced {
            let _ = events.unbounded_send((generation, StreamMessage::Closed));
            return;
        }
        TimeoutFuture::new(backoff).await;
        backoff = (backoff * 2).min(5000);
    }
}

async fn connect(
    profile: &str,
    inbox: &UnboundedSender<Incoming>,
    generation: u64,
    current: &Rc<std::cell::Cell<u64>>,
    events: UnboundedSender<(u64, StreamMessage)>,
    replies: UnboundedSender<ClientReply>,
) -> Result<(BrowserAgent, ClientTracker)> {
    let agent = BrowserAgent::new(profile)?;
    let overview = overview(agent.call(&Request::List).await?)?;
    // Persist only after the daemon proves it knows this device's key. A bad QR
    // or failed connection must not replace an existing working pairing.
    let saved = storage().and_then(|storage| {
        storage
            .set_item(SAVED_IDENTITY, &toml::to_string(&agent.identity)?)
            .map_err(|_| anyhow!("Cannot save the device key in browser website data"))
    });
    let replies = std::sync::Mutex::new(replies);
    let tracker = ClientTracker::new(std::sync::Arc::new(move |reply: ClientReply| {
        let _ = replies.lock().unwrap().unbounded_send(reply);
    }));
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<()>();
    wasm_bindgen_futures::spawn_local(stream_pump(
        agent.identity.clone(),
        agent.endpoint.clone(),
        generation,
        current.clone(),
        events,
        Some(ready_tx),
    ));
    // Report connected only once the daemon has registered this stream (its
    // first push is the pending-query snapshot), matching the native client.
    match select(Box::pin(ready_rx), TimeoutFuture::new(15_000)).await {
        Either::Left((Ok(()), _)) => {}
        Either::Left((Err(_), _)) => bail!("Event stream closed while subscribing"),
        Either::Right(_) => bail!("Timed out subscribing to daemon events"),
    }
    event(inbox, Event::Connected);
    event(inbox, Event::Reply(Response::Overview(overview)));
    if let Err(error) = saved {
        event(
            inbox,
            Event::Error(format!("Connected, but {error}. Allow website storage to remember this device.")),
        );
    }
    Ok((agent, tracker))
}

async fn worker(mut actions: UnboundedReceiver<Action>, inbox: UnboundedSender<Incoming>) {
    let (events_tx, events_rx) = unbounded::<(u64, StreamMessage)>();
    let (replies_tx, replies_rx) = unbounded::<ClientReply>();
    // Keep senders alive for the worker's life so these branches never close.
    let _keep_events = events_tx.clone();
    let _keep_replies = replies_tx.clone();
    let mut events = events_rx.fuse();
    let mut replies = replies_rx.fuse();
    let mut connected: Option<BrowserAgent> = None;
    let mut tracker: Option<ClientTracker> = None;
    let mut selected = None;
    let mut generation: u64 = 0;
    let current = Rc::new(std::cell::Cell::new(0u64));
    loop {
        futures::select! {
            action = actions.next() => {
                let Some(action) = action else { break };
                match action {
                    Action::Connect(profile) => {
                        generation += 1;
                        current.set(generation);
                        match connect(&profile, &inbox, generation, &current, events_tx.clone(), replies_tx.clone()).await {
                            Ok((agent, new_tracker)) => {
                                startup_event("agent-paired", "");
                                connected = Some(agent);
                                tracker = Some(new_tracker);
                                selected = None;
                            }
                            Err(error) => {
                                // Invalidate any pump still retrying in the background.
                                generation += 1;
                                current.set(generation);
                                startup_event("agent-pairing", &format!("{error:#}"));
                                event(&inbox, Event::Error(format!("{error:#}")));
                            }
                        }
                    }
                    Action::ClearThread => selected = None,
                    Action::Request(request) => {
                        if let Some(agent) = &connected {
                            let (requests, direct) = refresh_requests(Some(request), selected);
                            for request in requests {
                                let reply = agent.call(&request).await;
                                if !apply_reply(&mut selected, request, direct, reply, |reply| event(&inbox, reply)) {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            message = events.next() => {
                let Some((gen, message)) = message else { continue };
                if gen != generation {
                    continue;
                }
                match message {
                    StreamMessage::Closed => {
                        if let Some(tracker) = &mut tracker {
                            tracker.forget_all(&|message| {
                                let _ = inbox.unbounded_send(message);
                            });
                        }
                        event(&inbox, Event::Error("Event stream closed; reconnect to receive live updates".into()));
                    }
                    StreamMessage::Event(ServerEvent::Changed) => {
                        if let Some(agent) = &connected {
                            let (requests, direct) = refresh_requests(None, selected);
                            for request in requests {
                                let reply = agent.call(&request).await;
                                if !apply_reply(&mut selected, request, direct, reply, |reply| event(&inbox, reply)) {
                                    break;
                                }
                            }
                        }
                    }
                    StreamMessage::Event(ServerEvent::Query(query)) => {
                        if let Some(tracker) = &mut tracker {
                            tracker.query(query, &|message| {
                                let _ = inbox.unbounded_send(message);
                            });
                        }
                    }
                    StreamMessage::Event(ServerEvent::Snapshot(queries)) => {
                        if let Some(tracker) = &mut tracker {
                            tracker.snapshot(queries, &|message| {
                                let _ = inbox.unbounded_send(message);
                            });
                        }
                    }
                    StreamMessage::Event(ServerEvent::Replaced) => {}
                }
            }
            reply = replies.next() => {
                let Some(reply) = reply else { continue };
                if let Some(agent) = &connected {
                    match agent.call(&Request::ReplyQuery { reply }).await {
                        Ok(Response::Ok) => {}
                        Ok(Response::Error(error)) => event(&inbox, Event::Error(error)),
                        Ok(_) => event(&inbox, Event::Error("Expected acknowledgement".into())),
                        Err(error) => event(&inbox, Event::Error(format!("{error:#}"))),
                    }
                }
            }
        }
    }
}
