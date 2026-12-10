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
