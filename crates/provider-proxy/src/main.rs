//! clanker-provider-proxy
//!
//!   clanker-provider-proxy --config /trace/config.toml   sidecar proxy (docs/proxy-sidecar.md)
//!   CLANKER_PROXY_CONFIG=... clanker-provider-proxy       same, configured by environment
//!   clanker-provider-proxy [--tcp [--port N]]            LEGACY host-service proxy

mod legacy;

use std::path::PathBuf;

use anyhow::Result;
use clanker_provider_proxy::{config::Config, server};

fn config_path(args: &[String]) -> Option<PathBuf> {
    args.iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CLANKER_PROXY_CONFIG").map(PathBuf::from))
}

async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => "sigterm",
            _ = tokio::signal::ctrl_c() => "sigint",
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "sigint"
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match config_path(&args) {
        Some(path) => {
            let cfg = Config::load(&path)?;
            server::run(cfg, shutdown_signal()).await
        }
        None => legacy::run(&args).await,
    }
}
