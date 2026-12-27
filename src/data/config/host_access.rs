//! Reaching a service on the host from an agent: the one name an agent dials
//! ([`HOST_NAME`]) and the ports it may use (`network.hostPorts`).
//!
//! The list has the same meaning on every runtime, but only the builtin
//! runtime enforces it: awman applies no egress policy on Docker and Apple
//! Containers. There a non-empty list only decides whether awman makes the
//! name resolve (Docker) and whether it reports an address.
//!
//! Layering: the trusted layers (global file, environment, `--set`) hold the
//! list; a repository or project file may only narrow it.
//!
//! `runtime.builtin.network.hostPorts` is the older spelling of the same
//! setting. It keeps working. Within one layer the new key wins; between
//! layers the usual precedence applies whichever spelling each layer uses.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::builtin_network::MAX_NETWORK_ENTRIES;
use super::effective::{ConfigLayers, Layer};
use super::file::ConfigFile;
use super::overrides::ConfigOverrides;

/// The name an agent dials to reach the machine awman runs on.
pub const HOST_NAME: &str = "host.awman.internal";

/// The key that lists the host ports an agent may use.
pub const HOST_PORTS_KEY: &str = "network.hostPorts";

/// The older spelling of [`HOST_PORTS_KEY`].
pub const DEPRECATED_HOST_PORTS_KEY: &str = "runtime.builtin.network.hostPorts";

/// What each runtime does with the list, for `config show` and errors.
pub const HOST_PORTS_ENFORCEMENT: &str =
    "network.hostPorts: enforced on the builtin runtime only. Docker and Apple Containers do not \
     enforce it, because awman applies no egress policy there: an agent can reach any host port \
     that its container network can reach.";

/// The top-level `network` block.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkConfig {
    /// Host TCP ports an agent may use as `HOST_NAME:<port>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ports: Option<Vec<u16>>,
}

/// Check one layer's list on its own.
pub fn parse_host_ports(ports: &[u16]) -> Result<BTreeSet<u16>, String> {
    if ports.len() > MAX_NETWORK_ENTRIES {
        return Err(format!(
            "hostPorts has {} entries; at most {MAX_NETWORK_ENTRIES} are supported",
            ports.len()
        ));
    }
    if ports.contains(&0) {
        return Err("hostPorts: port 0 is not a valid TCP port".into());
    }
    if ports.contains(&53) {
        return Err(
            "hostPorts: port 53 is reserved for the guest's DNS, which the host-side \
                         forwarder answers"
                .into(),
        );
    }
    Ok(ports.iter().copied().collect())
}

/// Whether one layer sets the deprecated key, and the new one beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeprecatedHostPorts {
    pub overridden: bool,
}

impl DeprecatedHostPorts {
    fn of(new: bool, old: bool) -> Option<Self> {
        old.then_some(Self { overridden: new })
    }

    /// The report for `place` (a file or a layer).
    pub fn message(self, place: &str) -> String {
        if self.overridden {
            format!(
                "{place} sets both {HOST_PORTS_KEY} and {DEPRECATED_HOST_PORTS_KEY}: \
                 {HOST_PORTS_KEY} is used; remove {DEPRECATED_HOST_PORTS_KEY}, which is deprecated"
            )
        } else {
            format!(
                "{place} sets {DEPRECATED_HOST_PORTS_KEY}, which is deprecated but still works; \
                 use {HOST_PORTS_KEY}"
            )
        }
    }

    /// Warn once per place: config is loaded many times by one command.
    pub(crate) fn warn(self, place: &str) {
        static WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
        let message = self.message(place);
        let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
        if warned
            .get_or_insert_with(HashSet::new)
            .insert(message.clone())
        {
            tracing::warn!("{message}");
        }
    }
}

impl ConfigFile {
    fn deprecated_host_ports_value(&self) -> Option<&Vec<u16>> {
        self.runtime
            .as_ref()?
            .builtin
            .as_ref()?
            .network
            .as_ref()?
            .host_ports
            .as_ref()
    }

    /// This file's list from the new key only.
    pub(crate) fn new_host_ports(&self) -> Option<&Vec<u16>> {
        self.network.as_ref()?.host_ports.as_ref()
    }

    /// This file's list, whichever key sets it.
    pub fn host_ports(&self) -> Option<&Vec<u16>> {
        self.new_host_ports()
            .or_else(|| self.deprecated_host_ports_value())
    }

    /// The deprecated key's state in this file; `None` when it is not set.
    pub fn deprecated_host_ports(&self) -> Option<DeprecatedHostPorts> {
        DeprecatedHostPorts::of(
            self.new_host_ports().is_some(),
            self.deprecated_host_ports_value().is_some(),
        )
    }

    pub(crate) fn warn_deprecated_host_ports(&self, path: &Path) {
        if let Some(found) = self.deprecated_host_ports() {
            found.warn(&path.display().to_string());
        }
    }
}

impl ConfigOverrides {
    fn last(&self, key: &str) -> Option<&Value> {
        self.iter()
            .filter(|(path, _)| path == key)
            .map(|(_, value)| value)
            .last()
    }

    /// This layer's list, whichever key sets it. `Some(Value::Null)` resets
    /// the lower layers.
    pub fn host_ports(&self) -> Option<&Value> {
        self.last(HOST_PORTS_KEY)
            .or_else(|| self.last(DEPRECATED_HOST_PORTS_KEY))
    }

    pub fn deprecated_host_ports(&self) -> Option<DeprecatedHostPorts> {
        DeprecatedHostPorts::of(
            self.last(HOST_PORTS_KEY).is_some(),
            self.last(DEPRECATED_HOST_PORTS_KEY).is_some(),
        )
    }
}

impl ConfigLayers {
    /// The trusted layers' list: what a repository may only narrow.
    pub(super) fn host_ports_ceiling(&self) -> Option<Value> {
        let mut value = self
            .global
            .host_ports()
            .map(|ports| serde_json::json!(ports));
        for layer in [&self.env, &self.set] {
            if let Some(set) = layer.host_ports() {
                value = (!set.is_null()).then(|| set.clone());
            }
        }
        value
    }

    /// One line for every layer that still uses the deprecated key.
    pub fn deprecated_host_ports(&self) -> Vec<String> {
        let mut found = vec![(Layer::Global.as_str(), self.global.deprecated_host_ports())];
        if let Some(project) = &self.project {
            found.push((
                Layer::Project.as_str(),
                project.file.deprecated_host_ports(),
            ));
        }
        found.push((Layer::Repo.as_str(), self.repo.deprecated_host_ports()));
        found.push((Layer::Env.as_str(), self.env.deprecated_host_ports()));
        found.push((Layer::Set.as_str(), self.set.deprecated_host_ports()));
        found
            .into_iter()
            .filter_map(|(layer, state)| {
                Some(state?.message(&format!("the {layer} configuration")))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::effective::EffectiveConfig;
    use crate::data::config::env::EnvSnapshot;
    use crate::data::config::file::FileKind;
    use serde_json::json;

    fn new_key(ports: Value) -> Value {
        json!({"network": {"hostPorts": ports}})
    }
    fn old_key(ports: Value) -> Value {
        json!({"runtime": {"builtin": {"network": {"hostPorts": ports}}}})
    }
    fn both(new: Value, old: Value) -> Value {
        json!({
            "network": {"hostPorts": new},
            "runtime": {"builtin": {"network": {"hostPorts": old}}}
        })
    }
    fn layers(global: Value, repo: Value) -> ConfigLayers {
        ConfigLayers {
            global: ConfigFile::from_value(global, FileKind::Global).unwrap(),
            repo: ConfigFile::from_value(repo, FileKind::Repo).unwrap(),
            ..Default::default()
        }
    }
    fn resolve(layers: ConfigLayers) -> EffectiveConfig {
        EffectiveConfig::resolve(layers, Default::default(), Default::default()).unwrap()
    }

    #[test]
    fn a_repository_inherits_or_narrows_the_global_list_in_either_spelling() {
        for global in [new_key(json!([443, 8765])), old_key(json!([443, 8765]))] {
            for (repo, expected) in [
                (json!({}), vec![443, 8765]),
                (new_key(json!([8765])), vec![8765]),
                (old_key(json!([8765])), vec![8765]),
                (new_key(json!([])), vec![]),
            ] {
                let config = resolve(layers(global.clone(), repo));
                assert_eq!(config.host_ports().unwrap(), expected);
                assert_eq!(config.builtin_network().unwrap().host_ports, expected);
            }
        }
        assert!(resolve(ConfigLayers::default())
            .host_ports()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_repository_cannot_add_a_port() {
        let config = resolve(layers(new_key(json!([443])), new_key(json!([443, 22]))));
        for error in [
            config.host_ports().unwrap_err(),
            config.builtin_network().unwrap_err(),
        ] {
            assert!(error.contains("network.hostPorts port 22"), "{error}");
        }
        // No global list grants nothing.
        assert!(resolve(layers(json!({}), new_key(json!([22]))))
            .host_ports()
            .is_err());
        // Outside builtin the old key was never read, so an entry it may not
        // add is dropped there rather than failing the launch.
        let config = resolve(layers(json!({}), old_key(json!([22]))));
        assert!(config.host_ports().unwrap().is_empty());
        assert!(config.builtin_network().is_err());
    }

    #[test]
    fn the_new_key_wins_within_one_layer_and_precedence_decides_between_layers() {
        let config = resolve(layers(both(json!([1000]), json!([2000])), json!({})));
        assert_eq!(config.host_ports().unwrap(), [1000]);
        assert_eq!(config.value()["network"]["hostPorts"], json!([1000]));
        assert!(config
            .value()
            .pointer("/runtime/builtin/network/hostPorts")
            .is_none_or(Value::is_null));

        // The environment is above the global file, whichever key it uses.
        let mut stack = layers(new_key(json!([1000])), json!({}));
        stack.env = ConfigOverrides::from_env(
            &EnvSnapshot::with_overrides([(
                "AWMAN_RUNTIME_BUILTIN_NETWORK_HOST_PORTS",
                "2000,2001",
            )]),
            |_| Vec::new(),
        )
        .unwrap();
        let config = resolve(stack.clone());
        assert_eq!(config.host_ports().unwrap(), [2000, 2001]);
        assert_eq!(config.value()["network"]["hostPorts"], json!([2000, 2001]));
        assert_eq!(config.source_of("network.hostPorts"), Layer::Env);

        stack.env = ConfigOverrides::from_env(
            &EnvSnapshot::with_overrides([
                ("AWMAN_RUNTIME_BUILTIN_NETWORK_HOST_PORTS", "2000"),
                ("AWMAN_NETWORK_HOST_PORTS", "3000"),
            ]),
            |_| Vec::new(),
        )
        .unwrap();
        assert_eq!(resolve(stack.clone()).host_ports().unwrap(), [3000]);

        stack.set = ConfigOverrides::new(vec![(HOST_PORTS_KEY.into(), Value::Null)]);
        assert!(resolve(stack).host_ports().unwrap().is_empty());
    }

    #[test]
    fn both_keys_have_the_same_limits() {
        for bad in [
            json!([0]),
            json!([53]),
            json!([70000]),
            json!(vec![80; 257]),
        ] {
            for document in [new_key(bad.clone()), old_key(bad.clone())] {
                assert!(
                    ConfigFile::from_value(document.clone(), FileKind::Global).is_err(),
                    "{document}"
                );
            }
        }
    }

    #[test]
    fn the_deprecated_key_is_reported_per_layer_and_says_which_key_is_used() {
        let config = resolve(layers(
            both(json!([1000]), json!([2000])),
            old_key(json!([1000])),
        ));
        let report = config.layers().deprecated_host_ports();
        assert_eq!(report.len(), 2, "{report:?}");
        assert!(report[0].contains("global") && report[0].contains("sets both"));
        assert!(report[0].contains("network.hostPorts is used"));
        assert!(report[1].contains("repo") && report[1].contains("still works"));
        assert!(resolve(layers(new_key(json!([1000])), json!({})))
            .layers()
            .deprecated_host_ports()
            .is_empty());
    }

    /// `none` is the builtin guest's own mode; other runtimes never read it.
    #[test]
    fn builtin_mode_none_does_not_take_the_list_away_from_other_runtimes() {
        let mut global = new_key(json!([1000]));
        global["runtime"] = json!({"builtin": {"network": {"mode": "none"}}});
        let config = resolve(layers(global, json!({})));
        assert_eq!(config.host_ports().unwrap(), [1000]);
        assert!(config
            .builtin_network()
            .unwrap_err()
            .contains("cannot be reached in mode"));
    }
}
