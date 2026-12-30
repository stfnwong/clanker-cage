//! clanker's provider proxy: holds the API key, forwards the agent's model
//! calls to the provider, and records every call. See docs/proxy-sidecar.md.

pub mod config;
pub mod pipeline;
pub mod server;
pub mod trace;
pub mod usage;
