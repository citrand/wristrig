//! Widget Host: shared State Store, unified local IPC (WS / HTTP / OSC),
//! outbound HTTP state polling, and Managed Widget supervisor.

pub mod manager;
pub mod poller;
pub mod protocol;
pub mod store;
