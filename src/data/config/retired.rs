//! Retired global settings accepted and discarded when loading older configs.
//!
//! Older browser listener and Squad interaction settings are dropped before
//! key-table validation so they cannot stop startup. The next write of the
//! global file leaves them out.

use serde_json::Value;

/// The browser's built-in listener. The name stays reserved: a block under it
/// is ignored on load and cannot be configured again.
pub const RETIRED_LISTENER: &str = "loopback";

/// The browser's plain-HTTP transport.
const RETIRED_TRANSPORT: &str = "loopback_http";

pub const SQUAD_INTERACTION: &str = "daemon.features.squad.interaction";
pub const SQUAD_ALLOW_OVERRIDE: &str = "daemon.features.squad.allowOverride";

pub fn is_retired_squad_setting(path: &str) -> bool {
    matches!(path, SQUAD_INTERACTION | SQUAD_ALLOW_OVERRIDE)
}

pub fn retired_squad_env(var: &str) -> Option<&'static str> {
    match var {
        "AWMAN_DAEMON_FEATURES_SQUAD_INTERACTION" => Some(SQUAD_INTERACTION),
        "AWMAN_DAEMON_FEATURES_SQUAD_ALLOW_OVERRIDE" => Some(SQUAD_ALLOW_OVERRIDE),
        _ => None,
    }
}

pub fn strip_squad_settings(document: &mut Value) -> Vec<String> {
    let Some(squad) = document
        .pointer_mut("/daemon/features/squad")
        .and_then(Value::as_object_mut)
    else {
        return Vec::new();
    };
    [
        ("interaction", SQUAD_INTERACTION),
        ("allowOverride", SQUAD_ALLOW_OVERRIDE),
    ]
    .into_iter()
    .filter_map(|(name, path)| squad.remove(name).map(|_| path.to_string()))
    .collect()
}

pub fn warn_squad_ignored(paths: &[String]) {
    tracing::warn!(
        "Squad runs are always interactive; ignoring {}",
        paths.join(", ")
    );
}

/// Remove the retired listener settings from a global config document and
/// return the dotted paths that were removed.
pub fn strip_listener_settings(document: &mut Value) -> Vec<String> {
    let Some(listeners) = document
        .pointer_mut("/daemon/network/listeners")
        .and_then(Value::as_object_mut)
    else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    listeners.retain(|name, listener| {
        let retired = name == RETIRED_LISTENER
            || listener.get("transport").and_then(Value::as_str) == Some(RETIRED_TRANSPORT);
        if retired {
            removed.push(format!("daemon.network.listeners.{name}"));
        } else if listener
            .as_object_mut()
            .is_some_and(|fields| fields.remove("allowedOrigins").is_some())
        {
            removed.push(format!("daemon.network.listeners.{name}.allowedOrigins"));
        }
        !retired
    });
    removed
}

/// Whether an environment or `--set` override addresses the retired listener.
pub fn is_retired_override(path: &str) -> bool {
    path.strip_prefix("daemon.network.listeners.")
        .and_then(|rest| rest.split('.').next())
        == Some(RETIRED_LISTENER)
}

/// Say once per process that retired settings were ignored. Config is loaded
/// many times by one command, so later loads stay quiet.
pub fn warn_ignored(paths: &[String]) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "the web app has been removed; ignoring {}",
            paths.join(", ")
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::daemon::DaemonSettings;
    use crate::data::config::file::{ConfigFile, FileKind};
    use serde_json::json;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct WarningWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for WarningWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_warnings(f: impl FnOnce()) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = WarningWriter(output.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = output.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn old_squad_settings_load_warn_and_are_omitted_on_save_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            json!({"daemon": {"features": {"squad": {
                "enabled": true, "interaction": "headless", "allowOverride": false
            }}}})
            .to_string(),
        )
        .unwrap();
        let warnings = capture_warnings(|| {
            // Reload uses the same load path.
            for _ in 0..2 {
                let file = ConfigFile::load(&path, FileKind::Global).unwrap();
                assert!(
                    DaemonSettings::from_merged(file.daemon.as_ref().unwrap())
                        .squad
                        .enabled
                );
                let squad = &file.to_value()["daemon"]["features"]["squad"];
                assert!(squad.get("interaction").is_none());
                assert!(squad.get("allowOverride").is_none());
            }
            ConfigFile::load(&path, FileKind::Global)
                .unwrap()
                .save(&path, FileKind::Global)
                .unwrap();
        });
        for key in [SQUAD_INTERACTION, SQUAD_ALLOW_OVERRIDE] {
            assert!(warnings.contains(key), "{warnings}");
        }
        let saved = std::fs::read_to_string(path).unwrap();
        assert!(!saved.contains("interaction"));
        assert!(!saved.contains("allowOverride"));
    }

    #[test]
    fn retired_squad_overrides_are_ignored_and_warn() {
        use crate::data::config::env::EnvSnapshot;
        use crate::data::config::{ConfigOverrides, EffectiveConfig};
        let warnings = capture_warnings(|| {
            let set = ConfigOverrides::parse_set_args(&[
                format!("{SQUAD_INTERACTION}=headless"),
                format!("{SQUAD_ALLOW_OVERRIDE}=invalid"),
            ])
            .unwrap();
            let env = EnvSnapshot::with_overrides([
                ("AWMAN_DAEMON_FEATURES_SQUAD_INTERACTION", "headless"),
                ("AWMAN_DAEMON_FEATURES_SQUAD_ALLOW_OVERRIDE", "invalid"),
            ]);
            let env = ConfigOverrides::from_env(&env, |_| Vec::new()).unwrap();
            assert!(set.is_empty());
            assert!(env.is_empty());
            // Also cover overrides already deserialized by a running daemon.
            let layers = crate::data::config::effective::ConfigLayers {
                set: ConfigOverrides::new(vec![
                    (SQUAD_INTERACTION.into(), json!("headless")),
                    (SQUAD_ALLOW_OVERRIDE.into(), json!(false)),
                ]),
                env,
                ..Default::default()
            };
            EffectiveConfig::resolve(layers, Default::default(), Default::default()).unwrap();
        });
        for key in [SQUAD_INTERACTION, SQUAD_ALLOW_OVERRIDE] {
            assert!(warnings.matches(key).count() >= 3, "{warnings}");
        }
    }

    #[test]
    fn retired_squad_settings_are_refused_for_typed_writes() {
        for key in [SQUAD_INTERACTION, SQUAD_ALLOW_OVERRIDE] {
            let error = crate::data::config::fields::resolve(key)
                .unwrap_err()
                .to_string();
            assert!(error.contains(key));
            assert!(error.contains("Squad runs are always interactive"));
        }
    }

    fn old_config() -> Value {
        json!({"daemon": {"network": {"listeners": {
            "loopback": {
                "enabled": true,
                "listen": "127.0.0.1:9877",
                "transport": "loopback_http",
                "features": ["engine"],
                "allowedOrigins": ["https://awman.prettysmart.dev"],
            },
            "dev-server": {
                "enabled": true,
                "listen": "127.0.0.1:3999",
                "transport": "loopback_http",
            },
            "work": {
                "enabled": true,
                "listen": "0.0.0.0:9443",
                "features": ["worker"],
                "allowedOrigins": ["https://example.org"],
            },
        }}}})
    }

    #[test]
    fn an_old_listener_config_loads_without_the_browser_settings() {
        let file = ConfigFile::parse(
            &old_config().to_string(),
            FileKind::Global,
            Path::new("config.json"),
        )
        .unwrap();
        let network = DaemonSettings::from_merged(&file.daemon.clone().unwrap())
            .network
            .listeners;
        assert_eq!(network.keys().collect::<Vec<_>>(), ["default", "work"]);
        assert!(network["work"].enabled);
        assert_eq!(network["work"].listen.to_string(), "0.0.0.0:9443");
        // What the next write of the file contains.
        let saved = file.to_value().to_string();
        for gone in ["loopback", "allowedOrigins", "dev-server"] {
            assert!(!saved.contains(gone), "{gone}: {saved}");
        }
    }

    #[test]
    fn every_removed_setting_is_named_and_a_current_config_names_none() {
        let mut document = old_config();
        assert_eq!(
            strip_listener_settings(&mut document),
            [
                "daemon.network.listeners.dev-server",
                "daemon.network.listeners.loopback",
                "daemon.network.listeners.work.allowedOrigins",
            ]
        );
        assert!(strip_listener_settings(&mut document).is_empty());
        assert!(strip_listener_settings(&mut json!({})).is_empty());
    }

    /// `config set` and other typed writes go through `from_value`, which
    /// ignores nothing.
    #[test]
    fn the_retired_settings_cannot_be_written_again() {
        for listener in [
            json!({"loopback": {"enabled": true}}),
            json!({"loopback": {"listen": "127.0.0.1:9877"}}),
            json!({"work": {"listen": "127.0.0.1:9443", "transport": "loopback_http"}}),
            json!({"work": {"listen": "127.0.0.1:9443", "allowedOrigins": []}}),
        ] {
            let document = json!({"daemon": {"network": {"listeners": listener}}});
            assert!(
                ConfigFile::from_value(document.clone(), FileKind::Global).is_err(),
                "{document}"
            );
        }
    }

    /// A service unit may still pass the old key with `--set` or the
    /// environment; that must not invent a listener without an address.
    #[test]
    fn an_override_for_the_retired_listener_is_ignored() {
        use crate::data::config::{ConfigOverrides, EffectiveConfig};
        let layers = crate::data::config::effective::ConfigLayers {
            set: ConfigOverrides::new(vec![(
                "daemon.network.listeners.loopback.enabled".into(),
                json!(true),
            )]),
            ..Default::default()
        };
        let config =
            EffectiveConfig::resolve(layers, Default::default(), Default::default()).unwrap();
        assert!(!config.daemon().network.listeners.contains_key("loopback"));
    }

    #[test]
    fn only_the_retired_listener_name_is_dropped_from_overrides() {
        assert!(is_retired_override(
            "daemon.network.listeners.loopback.enabled"
        ));
        assert!(is_retired_override("daemon.network.listeners.loopback"));
        assert!(!is_retired_override(
            "daemon.network.listeners.loopback2.enabled"
        ));
        assert!(!is_retired_override(
            "daemon.network.listeners.default.enabled"
        ));
    }
}
