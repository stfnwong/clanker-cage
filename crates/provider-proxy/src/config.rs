//! The proxy's configuration file (docs/proxy-sidecar.md §7.2).
//!
//! The CLI writes one per session. Unknown keys are an error and generate loud error
//! messages to prevent silent failure.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub session_id: String,
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    pub upstream: Upstream,
    pub trace: Trace,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// Provider name, e.g. "deepseek". Recorded in the trace.
    pub provider: String,
    /// e.g. "https://api.deepseek.com/v1". Requests go to `<base_url>/chat/completions`.
    pub base_url: String,
    /// Path of the API key file inside the proxy container.
    pub key_file: PathBuf,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default = "default_timeout")]
    pub timeout_s: u64,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Auth {
    /// `Authorization: Bearer <key>` (DeepSeek, OpenAI).
    #[default]
    Bearer,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    pub path: PathBuf,
    pub ready_file: PathBuf,
    #[serde(default)]
    pub bodies: Bodies,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Bodies {
    #[default]
    Off,
    Full,
}

fn default_listen() -> SocketAddr {
    "0.0.0.0:8080".parse().expect("valid default address")
}

fn default_timeout() -> u64 {
    120
}

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let mut cfg: Config = toml::from_str(text).context("invalid proxy configuration")?;
        cfg.upstream.base_url = cfg.upstream.base_url.trim_end_matches('/').to_string();
        if cfg.trace.bodies == Bodies::Full {
            bail!("trace.bodies = \"full\" is not implemented yet (docs/proxy-sidecar.md §8.4)");
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read proxy configuration {}", path.display()))?;
        Config::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.upstream.base_url)
    }
}

/// Read the API key. The key itself never appears in errors or logs.
pub fn read_key(path: &Path) -> Result<String> {
    let key = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read API key file {}", path.display()))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("API key file {} is empty", path.display());
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        session_id = "s1"
        [upstream]
        provider = "deepseek"
        base_url = "https://api.deepseek.com/v1/"
        key_file = "/run/secrets/provider.key"
        [trace]
        path = "/trace/trace.jsonl"
        ready_file = "/trace/ready"
    "#;

    #[test]
    fn defaults_are_applied() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.listen, "0.0.0.0:8080".parse().unwrap());
        assert_eq!(cfg.upstream.auth, Auth::Bearer);
        assert_eq!(cfg.upstream.timeout_s, 120);
        assert_eq!(cfg.trace.bodies, Bodies::Off);
        assert_eq!(cfg.chat_completions_url(), "https://api.deepseek.com/v1/chat/completions");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let text = MINIMAL.replace("[trace]", "[trace]\nbodys = \"off\"");
        let err = format!("{:#}", Config::parse(&text).unwrap_err());
        assert!(err.contains("bodys"), "{err}");
    }

    #[test]
    fn full_bodies_not_yet_supported() {
        let text = MINIMAL.replace("[trace]", "[trace]\nbodies = \"full\"");
        assert!(format!("{:#}", Config::parse(&text).unwrap_err()).contains("not implemented"));
    }
}
