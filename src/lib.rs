pub mod client;
pub mod protocol;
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
pub mod secrets;
#[cfg(feature = "ui")]
pub mod ui;
