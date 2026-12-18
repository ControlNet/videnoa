//! Core crate for shared videnoa types.

pub mod compile;
pub mod config;
pub mod debug_event;
pub mod descriptor;
pub mod executor;
mod file_lock;
pub mod frame_pool;
pub mod graph;
pub mod jellyfin;
pub mod logging;
pub mod model_inspect;
pub mod model_registry;
pub mod node;
pub mod nodes;
pub mod registry;
pub mod runtime;
pub mod server;
pub mod streaming_executor;
pub mod subprocess;
pub mod types;
