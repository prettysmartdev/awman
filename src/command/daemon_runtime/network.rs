//! Listener state shared with the frontend; no listener is bound in Layer 2.
use crate::command::error::CommandError;
use crate::data::config::{
    daemon::NetworkSettings,
    network::{ListenAddr, ListenerName, ListenerTransport},
};
use crate::engine::auth::{tls::TlsIdentity, AuthEngine};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerDesired {
    pub name: ListenerName,
    pub enabled: bool,
    pub listen: ListenAddr,
    pub transport: ListenerTransport,
    pub tls: Option<TlsIdentity>,
    pub bind_generation: u64,
}
impl ListenerDesired {
    pub fn tls_server_config(&self) -> Result<std::sync::Arc<rustls::ServerConfig>, CommandError> {
        self.tls
            .as_ref()
            .ok_or_else(|| CommandError::Other("network listener requires TLS".into()))?
            .material
            .rustls_server_config()
            .map_err(Into::into)
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListenersDesired {
    pub generation: u64,
    pub listeners: BTreeMap<ListenerName, ListenerDesired>,
}
impl ListenersDesired {
    pub fn new(
        settings: &NetworkSettings,
        tls: Option<TlsIdentity>,
        previous: Option<&Self>,
    ) -> Self {
        let generation = previous.map_or(0, |p| p.generation + 1);
        let listeners = settings
            .listeners
            .iter()
            .map(|(name, l)| {
                let old = previous.and_then(|p| p.listeners.get(name));
                let bind_generation = old.map_or(generation, |p| {
                    // A new address or a new enablement replaces the bind.
                    if (&p.listen, p.transport, p.enabled) != (&l.listen, l.transport, l.enabled) {
                        generation
                    } else {
                        p.bind_generation
                    }
                });
                (
                    name.clone(),
                    ListenerDesired {
                        name: name.clone(),
                        enabled: l.enabled,
                        listen: l.listen.clone(),
                        transport: l.transport,
                        tls: tls.clone(),
                        bind_generation,
                    },
                )
            })
            .collect();
        Self {
            generation,
            listeners,
        }
    }
}
pub fn prepare_tls(
    auth: &AuthEngine,
    paths: &crate::data::fs::daemon_paths::DaemonPaths,
    settings: &NetworkSettings,
) -> Result<Option<TlsIdentity>, CommandError> {
    let tls: Vec<_> = settings.listeners.values().filter(|l| l.enabled).collect();
    if tls.is_empty() {
        return Ok(None);
    }
    let ips = tls.iter().filter_map(|l| l.listen.ip()).collect::<Vec<_>>();
    let mut extra = tls
        .iter()
        .flat_map(|l| l.tls_sans.clone())
        .collect::<Vec<_>>();
    for l in tls {
        if l.listen.ip().is_none() {
            extra.push(
                crate::data::config::network::TlsSan::parse(
                    l.listen.to_string().rsplit_once(':').unwrap().0,
                )
                .map_err(|e| CommandError::Other(e.to_string()))?,
            );
        }
    }
    Ok(Some(auth.ensure_network_tls(paths, &ips, &extra)?.0))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalTransport {
    UnixSocket,
    NamedPipe,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalListenerRecord {
    pub transport: LocalTransport,
    pub address: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerRecord {
    pub name: ListenerName,
    pub enabled: bool,
    pub listen: String,
    pub bound: Option<std::net::SocketAddr>,
    /// The transport's name. A string so a client can read the status of a
    /// daemon that serves a transport this build does not know.
    pub transport: String,
    pub tls: Option<TlsStatus>,
    pub error: Option<String>,
    pub features: Vec<crate::data::daemon_state::FeatureName>,
    pub api_keys: usize,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerStatus {
    pub local: Option<LocalListenerRecord>,
    pub network: BTreeMap<ListenerName, ListenerRecord>,
}
pub struct NetworkControl {
    pub(crate) hosting: std::sync::atomic::AtomicBool,
    pub(crate) applied:
        tokio::sync::watch::Sender<(u64, Vec<crate::command::daemon_api::core::ReloadEffect>)>,
    pub(crate) tx: tokio::sync::watch::Sender<ListenersDesired>,
}

impl NetworkControl {
    pub fn new(desired: ListenersDesired) -> Self {
        let (tx, _) = tokio::sync::watch::channel(desired);
        Self {
            tx,
            hosting: std::sync::atomic::AtomicBool::new(false),
            applied: tokio::sync::watch::channel((0, Vec::new())).0,
        }
    }
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<ListenersDesired> {
        self.tx.subscribe()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsStatus {
    pub fingerprint_sha256: String,
    pub sans: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::network::builtin_listener;

    /// SR-07: the same listener name on a new address is a new bind
    /// generation.
    #[test]
    fn a_rebind_to_a_new_address_is_a_new_generation() {
        let mut listener = builtin_listener("default").unwrap();
        listener.enabled = true;
        let before = NetworkSettings {
            listeners: BTreeMap::from([("default".into(), listener)]),
        };
        let mut after = before.clone();
        after.listeners.get_mut("default").unwrap().listen =
            ListenAddr::parse("127.0.0.1:9878").unwrap();
        let old = ListenersDesired::new(&before, None, None);
        let new = ListenersDesired::new(&after, None, Some(&old));
        assert_ne!(
            old.listeners["default"].bind_generation,
            new.listeners["default"].bind_generation
        );
        // An unchanged bind keeps its generation.
        let same = ListenersDesired::new(&after, None, Some(&new));
        assert_eq!(
            same.listeners["default"].bind_generation,
            new.listeners["default"].bind_generation
        );
    }
}
