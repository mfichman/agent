/// The package version from `Cargo.toml`, shown in Settings as part of the build stamp.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The commit this build was made from (see `build.rs`), or `unknown` when it could
/// not be determined. Shown in Settings as part of the build stamp.
pub const COMMIT_SHA: &str = env!("AGENT_COMMIT_SHA");

pub mod protocol;
pub mod session;
pub mod wire;

#[cfg(feature = "host")]
pub mod connected_clients;

#[cfg(feature = "host")]
pub mod agent;
#[cfg(feature = "host")]
pub mod catalog;
#[cfg(feature = "host")]
pub mod model;
#[cfg(feature = "host")]
pub mod server;
#[cfg(feature = "host")]
pub mod store;
#[cfg(feature = "host")]
pub mod tools;
#[cfg(feature = "host")]
pub mod workspace;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "host")]
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Cancellation for one run, with subscribers notified on `cancel()` instead of
/// waiters polling a flag. `subscribe` returns a channel that receives `()` (or
/// closes when this token is dropped) as well as when cancelled.
#[cfg(feature = "host")]
pub struct CancelToken {
    state: std::sync::Mutex<CancelState>,
}

#[cfg(feature = "host")]
struct CancelState {
    cancelled: bool,
    next: u64,
    waiters: std::collections::HashMap<u64, std::sync::mpsc::Sender<()>>,
}

#[cfg(feature = "host")]
impl CancelToken {
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(CancelState {
                cancelled: false,
                next: 0,
                waiters: std::collections::HashMap::new(),
            }),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        lock(&self.state).cancelled
    }

    pub fn cancel(&self) {
        let waiters: Vec<_> = {
            let mut state = lock(&self.state);
            state.cancelled = true;
            state.waiters.drain().map(|(_, sender)| sender).collect()
        };
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }

    /// Registers for a cancellation notice; unsubscribe with the returned id when done.
    pub fn subscribe(&self) -> (u64, std::sync::mpsc::Receiver<()>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut state = lock(&self.state);
        let id = state.next;
        state.next += 1;
        if state.cancelled {
            let _ = sender.send(());
        } else {
            state.waiters.insert(id, sender);
        }
        (id, receiver)
    }

    pub fn unsubscribe(&self, id: u64) {
        lock(&self.state).waiters.remove(&id);
    }
}

#[cfg(feature = "host")]
impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}
