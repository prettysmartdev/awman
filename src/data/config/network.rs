//! Value types for the daemon's network listener configuration.

use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ListenAddr {
    host: ListenHost,
    port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenHost {
    Ip(IpAddr),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid listen address {0:?}; expected host:port (IPv6 literals must be bracketed)")]
pub struct ListenAddrError(String);

impl ListenAddr {
    pub fn parse(input: &str) -> Result<Self, ListenAddrError> {
        let invalid = || ListenAddrError(input.to_string());
        let (host, port) = if let Some(rest) = input.strip_prefix('[') {
            let (host, suffix) = rest.split_once(']').ok_or_else(invalid)?;
            let port = suffix.strip_prefix(':').ok_or_else(invalid)?;
            let ip = host.parse::<IpAddr>().map_err(|_| invalid())?;
            if !ip.is_ipv6() {
                return Err(invalid());
            }
            (ListenHost::Ip(ip), port)
        } else {
            let (host, port) = input.rsplit_once(':').ok_or_else(invalid)?;
            if host.is_empty() || host.contains(':') {
                return Err(invalid());
            }
            let parsed = host
                .parse::<IpAddr>()
                .map(ListenHost::Ip)
                .unwrap_or_else(|_| ListenHost::Name(host.to_string()));
            (parsed, port)
        };
        let port = port.parse::<u16>().map_err(|_| invalid())?;
        if port == 0 {
            return Err(invalid());
        }
        if let ListenHost::Name(name) = &host {
            if !valid_dns_name(name) {
                return Err(invalid());
            }
        }
        Ok(Self { host, port })
    }

    pub fn ip(&self) -> Option<IpAddr> {
        match self.host {
            ListenHost::Ip(ip) => Some(ip),
            ListenHost::Name(_) => None,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_loopback(&self) -> bool {
        self.ip().is_some_and(|ip| ip.is_loopback())
    }

    pub fn is_unspecified(&self) -> bool {
        self.ip().is_some_and(|ip| ip.is_unspecified())
    }

    pub fn to_socket_addrs(&self) -> std::io::Result<Vec<SocketAddr>> {
        self.to_string().to_socket_addrs().map(Iterator::collect)
    }
}

impl fmt::Display for ListenAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.host {
            ListenHost::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]:{}", self.port),
            ListenHost::Ip(ip) => write!(f, "{ip}:{}", self.port),
            ListenHost::Name(ref name) => write!(f, "{name}:{}", self.port),
        }
    }
}

impl TryFrom<String> for ListenAddr {
    type Error = ListenAddrError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ListenAddr> for String {
    fn from(value: ListenAddr) -> Self {
        value.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TlsSan {
    Dns(String),
    Ip(IpAddr),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid TLS subject alternative name {0:?}; expected a DNS name or IP literal")]
pub struct TlsSanError(String);

impl TlsSan {
    pub fn parse(input: &str) -> Result<Self, TlsSanError> {
        if let Ok(ip) = input.parse::<IpAddr>() {
            return Ok(Self::Ip(ip));
        }
        if valid_dns_name(input) {
            return Ok(Self::Dns(input.to_ascii_lowercase()));
        }
        Err(TlsSanError(input.to_string()))
    }
}

impl TryFrom<String> for TlsSan {
    type Error = TlsSanError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<TlsSan> for String {
    fn from(value: TlsSan) -> Self {
        match value {
            TlsSan::Dns(name) => name,
            TlsSan::Ip(ip) => ip.to_string(),
        }
    }
}

fn valid_dns_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 253 || name.ends_with('.') {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

pub type ListenerName = String;
pub const DEFAULT_LISTENER: &str = "default";
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerTransport {
    #[default]
    Tls,
}
impl fmt::Display for ListenerTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tls => "tls",
        })
    }
}

use super::daemon::{DaemonNetworkConfig, ListenerSettings};
use crate::data::daemon_state::FeatureName;
use std::collections::BTreeMap;

pub fn builtin_listener(name: &str) -> Option<ListenerSettings> {
    (name == DEFAULT_LISTENER).then(|| ListenerSettings {
        name: name.into(),
        enabled: false,
        listen: ListenAddr::parse("127.0.0.1:9876").unwrap(),
        transport: ListenerTransport::Tls,
        features: vec![FeatureName::Worker],
        tls_sans: vec![],
        builtin: true,
    })
}
pub fn builtin_leaf(name: &str, leaf: &str) -> Option<serde_json::Value> {
    let l = builtin_listener(name)?;
    Some(match leaf {
        "enabled" => serde_json::json!(l.enabled),
        "listen" => serde_json::json!(l.listen),
        "transport" => serde_json::json!(l.transport),
        "features" => serde_json::json!(l.features),
        "tlsSans" => serde_json::json!(l.tls_sans),
        _ => return None,
    })
}
pub fn resolve_listeners(config: &DaemonNetworkConfig) -> BTreeMap<ListenerName, ListenerSettings> {
    let mut all: BTreeMap<_, _> = [DEFAULT_LISTENER]
        .into_iter()
        .map(|n| (n.into(), builtin_listener(n).unwrap()))
        .collect();
    for (name, config) in config.listeners.as_ref().into_iter().flatten() {
        let mut l = builtin_listener(name).unwrap_or_else(|| ListenerSettings {
            name: name.clone(),
            enabled: false,
            // A missing custom address is rejected before the resolved view is used.
            listen: ListenAddr::parse("127.0.0.1:9876").unwrap(),
            transport: ListenerTransport::Tls,
            features: vec![],
            tls_sans: vec![],
            builtin: false,
        });
        if let Some(v) = config.enabled {
            l.enabled = v;
        }
        if let Some(v) = &config.listen {
            l.listen = v.clone();
        }
        if let Some(v) = config.transport {
            l.transport = v;
        }
        if let Some(v) = &config.features {
            l.features = v.clone();
        }
        if let Some(v) = &config.tls_sans {
            l.tls_sans = v.clone();
        }
        all.insert(name.clone(), l);
    }
    all
}
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListenerValidationError {
    #[error("listener_listen_required: listener {name} needs a listen address")]
    ListenRequired { name: String },
    #[error("the web app has been removed; listener name {name} is reserved")]
    RetiredName { name: String },
    #[error("listener {name}: engine requires a loopback IP, got {listen}")]
    EngineRequiresLoopback { name: String, listen: ListenAddr },
    #[error("listeners {a} and {b} have overlapping binds on port {port}")]
    OverlappingBind { a: String, b: String, port: u16 },
    #[error("invalid or duplicate listener name {name}")]
    InvalidName { name: String },
}
pub fn validate_network_config(config: &DaemonNetworkConfig) -> Result<(), String> {
    for (name, l) in config.listeners.as_ref().into_iter().flatten() {
        if name == super::retired::RETIRED_LISTENER {
            return Err(ListenerValidationError::RetiredName { name: name.clone() }.to_string());
        }
        if builtin_listener(name).is_none() && l.listen.is_none() {
            return Err(ListenerValidationError::ListenRequired { name: name.clone() }.to_string());
        }
    }
    validate_listeners(&resolve_listeners(config)).map_err(|errors| {
        errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })
}
pub fn binds_overlap(a: &ListenAddr, b: &ListenAddr) -> bool {
    if a.port() != b.port() {
        return false;
    }
    match (a.ip(), b.ip()) {
        (Some(a), Some(b)) => {
            a == b
                || (a.is_unspecified() && (a.is_ipv6() || b.is_ipv4()))
                || (b.is_unspecified() && (b.is_ipv6() || a.is_ipv4()))
        }
        _ => true,
    }
}
pub fn validate_listeners(
    all: &BTreeMap<ListenerName, ListenerSettings>,
) -> Result<(), Vec<ListenerValidationError>> {
    let mut errors = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for (name, l) in all {
        if !super::fields::is_valid_map_name(name) || !names.insert(name.replace('-', "_")) {
            errors.push(ListenerValidationError::InvalidName { name: name.clone() });
        }
        if !l.enabled {
            continue;
        }
        if l.features.contains(&FeatureName::Engine) && !l.listen.is_loopback() {
            errors.push(ListenerValidationError::EngineRequiresLoopback {
                name: name.clone(),
                listen: l.listen.clone(),
            });
        }
        for (other_name, other) in all.range(..name.clone()).filter(|(_, o)| o.enabled) {
            if binds_overlap(&l.listen, &other.listen) {
                errors.push(ListenerValidationError::OverlappingBind {
                    a: other_name.clone(),
                    b: name.clone(),
                    port: l.listen.port(),
                });
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}
