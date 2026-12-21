//! WI 0157: both spellings of the removed Docker Sandboxes runtime are
//! refused from every config source before any runtime exists, and the
//! global `runtime.kind` repair works with that value still on disk and no
//! runtime constructed.

use awman::command::commands::config::{ConfigOutcome, LiveApply};
use awman::command::dispatch::catalogue::CommandCatalogue;
use awman::command::startup::{
    RuntimeKindEdit, RuntimeKindRepair, RuntimeStartupFailure, Startup, StartupFailure,
    RUNTIME_KIND,
};
use awman::data::config::effective::env_overrides;
use awman::data::config::env::EnvSnapshot;
use awman::data::config::fields::{self, KeyError};
use awman::data::config::file::{global_config_path, ConfigFile};
use awman::data::config::runtime::{sbx_removal_hint, RuntimeSelection};
use awman::data::config::{ConfigLayers, ConfigOverrides, EffectiveConfig, FileKind, FlagConfig};
use awman::data::error::DataError;
use awman::frontend::cli::{command_path_from_matches, CliFrontend};
use awman_test_support::{Exit, TestSandbox};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const RETIRED: [&str; 2] = ["sbx", "docker-sbx-experimental"];
const ENV_VAR: &str = "AWMAN_RUNTIME_KIND";

/// `base` plus `extra` variables, same invocation.
fn env_with(base: &EnvSnapshot, extra: &[(&str, &str)]) -> EnvSnapshot {
    let mut pairs: Vec<(String, String)> = base
        .var_names()
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                base.get(name).unwrap_or_default().to_string(),
            )
        })
        .collect();
    pairs.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    EnvSnapshot::with_overrides(pairs)
        .with_invocation(base.cwd().to_path_buf(), vec!["awman".into()])
}

fn write_global(env: &EnvSnapshot, text: &str) -> PathBuf {
    let path = global_config_path(env).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The effective `runtime.kind` from the files and environment alone: a
/// valid config loads; no runtime is detected or constructed.
fn effective_runtime(env: &EnvSnapshot) -> RuntimeSelection {
    let layers = ConfigLayers::load(env, None, ConfigOverrides::default()).unwrap();
    EffectiveConfig::resolve(layers, FlagConfig::default(), env.clone())
        .unwrap()
        .runtime_selection()
        .unwrap()
}

/// One-shot startup refuses with the typed removal (never after runtime
/// detection: that would be an `Engine` failure).
fn refusal(env: &EnvSnapshot, work: &Path) -> RuntimeStartupFailure {
    let error = Startup::new(vec!["exec".into(), "prompt".into()])
        .run(work.to_path_buf(), env.clone())
        .err()
        .expect("a retired runtime is refused at startup");
    match StartupFailure::classify(error) {
        StartupFailure::RuntimeRemoved(failure) => failure,
        StartupFailure::Engine(e) => panic!("refused only after runtime detection: {e}"),
        StartupFailure::Config(e) | StartupFailure::Other(e) => {
            panic!("not classified as a removed runtime: {e:#}")
        }
    }
}

/// What the CLI's parsed argv makes of the configuration-only path.
fn cli_repair(
    argv: &[&str],
    env: &EnvSnapshot,
) -> Option<Result<awman::command::startup::RuntimeKindRepairOutcome, awman::command::CommandError>>
{
    let matches = CommandCatalogue::get()
        .build_clap_command()
        .try_get_matches_from(argv)
        .unwrap();
    Startup::new(command_path_from_matches(&matches)).config_repair(&CliFrontend::new(matches), env)
}

/// The awman home's entries: a repair must create no runtime, daemon or
/// state artefact there.
fn home_entries(s: &TestSandbox) -> BTreeSet<String> {
    std::fs::read_dir(s.awman_home())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Both spellings fail through the file, environment, `--set` and
/// `config set` parses with the same removal hint; neither is selectable,
/// serialisable or an engine name. Unknown values keep the generic refusal.
#[test]
fn retired_runtime_spellings_share_one_removal_hint_from_every_source() {
    let hint = sbx_removal_hint();
    assert!(
        hint.starts_with(
            "The Docker Sandboxes runtime (sbx) was removed in v0.16.0. For microVM isolation \
             on a supported host, select builtin: `awman config set runtime.kind builtin --global`."
        ),
        "{hint}"
    );
    assert!(hint.contains("docs/11-runtimes.md"), "{hint}");
    assert!(hint.contains("Linux x86_64 GNU with KVM"), "{hint}");
    let key = fields::resolve(RUNTIME_KIND).unwrap().key;
    assert_eq!(key.env_pattern(), ENV_VAR);
    for retired in RETIRED {
        // File: typed; names the file, the key and the value.
        let text = format!(r#"{{"runtime":{{"kind":"{retired}"}}}}"#);
        let error =
            ConfigFile::parse(&text, FileKind::Global, Path::new("/cfg/config.json")).unwrap_err();
        assert!(
            matches!(error, DataError::RetiredRuntime { .. }),
            "{error:?}"
        );
        assert_eq!(error.exit_code(), 2);
        let message = error.to_string();
        assert!(message.starts_with("/cfg/config.json: "), "{message}");
        assert!(message.contains("`runtime.kind`"), "{message}");
        assert!(message.contains(&format!("\"{retired}\"")), "{message}");
        assert!(message.contains(&hint), "{message}");

        // Environment: typed; names the variable and that it must be cleared.
        let env = EnvSnapshot::with_overrides([(ENV_VAR, retired)]);
        let error = env_overrides(&env, &[]).unwrap_err();
        assert!(
            matches!(error, DataError::RetiredRuntime { file: None, .. }),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(&format!("(from {ENV_VAR})")), "{message}");
        assert!(message.contains(&hint), "{message}");
        assert!(message.contains(&format!("Clear {ENV_VAR}")), "{message}");

        // --set: refused while the arguments are parsed.
        let error =
            ConfigOverrides::parse_set_args(&[format!("runtime.kind={retired}")]).unwrap_err();
        assert!(
            matches!(error, KeyError::RetiredRuntime { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains(&hint), "{error}");

        // `config set` parses with the same key-table rule.
        assert!(matches!(
            fields::parse_input(key, retired),
            Err(KeyError::RetiredRuntime { .. })
        ));

        assert_eq!(RuntimeSelection::hint_for(retired), Some(hint.clone()));
        assert!(RuntimeSelection::parse(Some(retired)).is_err());
        assert_eq!(RuntimeSelection::from_engine_name(retired), None);
        assert!(RuntimeSelection::ALL
            .iter()
            .all(|r| r.as_str() != retired && r.engine_name() != retired));
        assert!(serde_json::from_value::<RuntimeSelection>(serde_json::json!(retired)).is_err());
    }
    assert!(!RuntimeSelection::valid_values().contains("sbx"));
    // Unknown values stay fatal, with the generic message and no removal hint.
    let error = ConfigFile::parse(
        r#"{"runtime":{"kind":"podman"}}"#,
        FileKind::Global,
        Path::new("/cfg/config.json"),
    )
    .unwrap_err();
    assert!(
        !matches!(error, DataError::RetiredRuntime { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("expected one of docker, apple, builtin"),
        "{message}"
    );
    assert!(!message.contains("was removed"), "{message}");
}

/// The three remaining choices round-trip through every config source.
#[test]
fn the_three_valid_runtime_choices_round_trip() {
    let key = fields::resolve(RUNTIME_KIND).unwrap().key;
    let spellings: Vec<&str> = RuntimeSelection::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(spellings, ["docker", "apple", "builtin"]);
    for runtime in RuntimeSelection::ALL.iter().copied() {
        let spelling = runtime.as_str();
        assert_eq!(RuntimeSelection::parse(Some(spelling)), Ok(runtime));
        assert_eq!(
            RuntimeSelection::from_engine_name(runtime.engine_name()),
            Some(runtime)
        );
        assert_eq!(
            serde_json::to_value(runtime).unwrap(),
            serde_json::json!(spelling)
        );
        let text = format!(r#"{{"runtime":{{"kind":"{spelling}"}}}}"#);
        let file = ConfigFile::parse(&text, FileKind::Global, Path::new("c.json")).unwrap();
        assert_eq!(file.runtime.as_ref().and_then(|r| r.kind), Some(runtime));
        assert_eq!(
            file.to_value(),
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        );
        assert_eq!(
            fields::parse_input(key, spelling).unwrap(),
            serde_json::json!(spelling)
        );
        let set = ConfigOverrides::parse_set_args(&[format!("runtime.kind={spelling}")]).unwrap();
        assert_eq!(
            set.0,
            vec![(RUNTIME_KIND.to_string(), serde_json::json!(spelling))]
        );
        let env = EnvSnapshot::with_overrides([(ENV_VAR, spelling)]);
        assert_eq!(
            env_overrides(&env, &[]).unwrap().0,
            vec![(RUNTIME_KIND.to_string(), serde_json::json!(spelling))]
        );
    }
}

/// An existing SBX file: startup refuses it before any runtime exists; the
/// CLI's own `config set runtime.kind builtin --global` (recognised from
/// parsed argv) repairs it through the configuration-only path, keeping
/// every other setting and creating nothing else in the awman home; the
/// result loads as a valid config without booting builtin. `unset` from the
/// retired file restores the documented Docker default. Only a global
/// `runtime.kind` edit takes this path.
#[test]
fn retired_runtime_file_is_refused_then_repaired_globally_without_a_runtime() {
    let s = crate::support::sandbox(
        "command::config::retired_runtime::retired_runtime_file_is_refused_then_repaired_globally_without_a_runtime",
    );
    let env = crate::support::env_snapshot(&s);
    for retired in RETIRED {
        let original = format!(
            "{{\n  \"runtime\": {{ \"kind\": \"{retired}\", \"baseImage\": \"example/base:1\" }},\n  \
             \"agents\": {{ \"stuckTimeout\": \"45s\" }}\n}}\n"
        );
        let path = write_global(&env, &original);

        let failure = refusal(&env, &s.work());
        assert_eq!(failure.title(), "Runtime Removed");
        assert_eq!(failure.error.exit_code(), 2);
        let message = failure.error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains(&sbx_removal_hint()), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let before = home_entries(&s);
        let repaired = cli_repair(
            &[
                "awman",
                "config",
                "set",
                "runtime.kind",
                "builtin",
                "--global",
            ],
            &env,
        )
        .expect("recognised as the configuration-only repair")
        .unwrap();
        assert!(repaired.warnings.is_empty(), "{:?}", repaired.warnings);
        let ConfigOutcome::Set(written) = &repaired.outcome else {
            panic!("set reports a set: {:?}", repaired.outcome)
        };
        assert_eq!(written.field, RUNTIME_KIND);
        assert_eq!(written.value.as_deref(), Some("builtin"));
        assert_eq!(written.scope, "global");
        assert_eq!(written.path, path.display().to_string());
        assert_eq!(written.live, LiveApply::NextStart);
        assert_eq!(
            home_entries(&s),
            before,
            "repair created runtime or daemon state"
        );
        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "runtime": {"kind": "builtin", "baseImage": "example/base:1"},
                "agents": {"stuckTimeout": "45s"}
            })
        );
        // Saved, not booted: the next launch decides whether builtin runs here.
        assert_eq!(
            effective_runtime(&env),
            RuntimeSelection::BuiltinExperimental
        );

        write_global(&env, &original);
        let unset = cli_repair(&["awman", "config", "unset", "runtime.kind"], &env)
            .expect("unset is the configuration-only repair too")
            .unwrap();
        assert!(
            matches!(unset.outcome, ConfigOutcome::Unset(_)),
            "{:?}",
            unset.outcome
        );
        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "runtime": {"baseImage": "example/base:1"},
                "agents": {"stuckTimeout": "45s"}
            })
        );
        assert_eq!(effective_runtime(&env), RuntimeSelection::Docker);
        assert_eq!(
            home_entries(&s),
            before,
            "unset created runtime or daemon state"
        );
    }
    for argv in [
        &["awman", "config", "set", "agents.stuckTimeout", "30s"][..],
        &["awman", "config", "get", "runtime.kind"][..],
        &[
            "awman",
            "config",
            "set",
            "runtime.kind",
            "builtin",
            "--repo",
        ][..],
        &["awman", "exec", "prompt", "hi"][..],
    ] {
        assert!(cli_repair(argv, &env).is_none(), "{argv:?}");
    }
    // The TUI's command path is empty: never the configuration-only path.
    let matches = CommandCatalogue::get()
        .build_clap_command()
        .try_get_matches_from(["awman"])
        .unwrap();
    assert!(Startup::new(Vec::new())
        .config_repair(&CliFrontend::new(matches), &env)
        .is_none());
    s.finish();
}

/// Every refused repair leaves the file byte for byte: a retired or unknown
/// value, malformed JSON, and an unrelated invalid setting (refused, never
/// reset or dropped), for `set` and `unset`.
#[test]
fn refused_runtime_repairs_leave_the_file_byte_for_byte() {
    let s = crate::support::sandbox(
        "command::config::retired_runtime::refused_runtime_repairs_leave_the_file_byte_for_byte",
    );
    let env = crate::support::env_snapshot(&s);
    let retired_file = "{ \"runtime\" : { \"kind\" : \"sbx\" } }\n";
    let unrelated_invalid =
        "{\"runtime\":{\"kind\":\"sbx\"},\"agents\":{\"stuckTimeout\":\"soon\"}}";
    let cases: [(&str, RuntimeKindEdit, &str); 6] = [
        (
            retired_file,
            RuntimeKindEdit::Set("sbx".into()),
            "was removed in",
        ),
        (
            retired_file,
            RuntimeKindEdit::Set("docker-sbx-experimental".into()),
            "was removed in",
        ),
        (
            retired_file,
            RuntimeKindEdit::Set("podman".into()),
            "expected one of docker, apple, builtin",
        ),
        (
            "{ \"runtime\": { \"kind\": \"sbx\" ",
            RuntimeKindEdit::Set("builtin".into()),
            "config parse error",
        ),
        (
            unrelated_invalid,
            RuntimeKindEdit::Set("builtin".into()),
            "agents.stuckTimeout",
        ),
        (
            unrelated_invalid,
            RuntimeKindEdit::Unset,
            "agents.stuckTimeout",
        ),
    ];
    for (original, edit, expected) in cases {
        let path = write_global(&env, original);
        let error = RuntimeKindRepair::new(edit.clone()).run(&env).unwrap_err();
        let message = error.to_string();
        assert!(message.contains(expected), "{edit:?}: {message}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "{edit:?} wrote the file"
        );
        if expected == "was removed in" {
            assert_eq!(error.exit_code(), 2, "{message}");
        }
    }
    // Valid JSON with the wrong shape is still an invalid config. The
    // repair must neither panic nor replace an invalid branch with defaults.
    for original in [
        "null",
        "[]",
        "42",
        r#""invalid""#,
        r#"{"runtime":"invalid","agents":{"stuckTimeout":"45s"}}"#,
        r#"{"runtime":["invalid"],"agents":{"stuckTimeout":"45s"}}"#,
        r#"{"runtime":false}"#,
        r#"{"runtime":42}"#,
    ] {
        for edit in [
            RuntimeKindEdit::Set("builtin".into()),
            RuntimeKindEdit::Unset,
        ] {
            let path = write_global(&env, original);
            let error = RuntimeKindRepair::new(edit.clone()).run(&env).unwrap_err();
            assert!(error.to_string().contains("JSON object"), "{error}");
            assert!(error.to_string().contains(&path.display().to_string()));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original,
                "{edit:?}"
            );
        }
    }
    s.finish();
}

/// A retired environment value outlives a corrected file: startup names the
/// variable; the repair writes the file but warns that launches stay
/// refused until the variable is cleared; startup still refuses. A valid
/// environment value is reported as overriding the file.
#[test]
fn environment_runtime_override_is_named_and_never_overridden_by_repair() {
    let s = crate::support::sandbox(
        "command::config::retired_runtime::environment_runtime_override_is_named_and_never_overridden_by_repair",
    );
    let base = crate::support::env_snapshot(&s);
    let path = write_global(&base, r#"{"runtime":{"kind":"docker"}}"#);
    for retired in RETIRED {
        let env = env_with(&base, &[(ENV_VAR, retired)]);
        let message = refusal(&env, &s.work()).error.to_string();
        assert!(message.contains(&format!("(from {ENV_VAR})")), "{message}");
        assert!(message.contains(&format!("Clear {ENV_VAR}")), "{message}");

        let repaired = RuntimeKindRepair::new(RuntimeKindEdit::Set("builtin".into()))
            .run(&env)
            .unwrap();
        assert_eq!(repaired.warnings.len(), 1, "{:?}", repaired.warnings);
        let warning = &repaired.warnings[0];
        assert!(
            warning.contains(&format!("{ENV_VAR}={retired}")),
            "{warning}"
        );
        assert!(warning.contains("launches stay refused"), "{warning}");
        assert!(warning.contains(&format!("clear {ENV_VAR}")), "{warning}");
        assert_eq!(read_json(&path)["runtime"]["kind"], "builtin");
        // The file is valid now; the environment still refuses.
        let _ = refusal(&env, &s.work());
    }
    let env = env_with(&base, &[(ENV_VAR, "docker")]);
    let repaired = RuntimeKindRepair::new(RuntimeKindEdit::Set("apple".into()))
        .run(&env)
        .unwrap();
    assert_eq!(repaired.warnings.len(), 1, "{:?}", repaired.warnings);
    assert!(
        repaired.warnings[0].contains("overrides runtime.kind from the config file"),
        "{:?}",
        repaired.warnings
    );
    assert_eq!(read_json(&path)["runtime"]["kind"], "apple");
    assert_eq!(effective_runtime(&env), RuntimeSelection::Docker);
    s.finish();
}

/// The shipped entrypoint: a command, `config get`, `config set` and
/// `--set` with a retired value are nonzero config errors with the removal
/// hint and write nothing; the global repair and unset succeed and keep the
/// unrelated setting; a retired environment value is named and survives a
/// file repair.
#[test]
fn retired_runtime_cli_journey_refuses_then_repairs() {
    let s = crate::support::sandbox(
        "command::config::retired_runtime::retired_runtime_cli_journey_refuses_then_repairs",
    );
    let env = crate::support::env_snapshot(&s);
    let original = "{\"runtime\":{\"kind\":\"sbx\"},\"agents\":{\"stuckTimeout\":\"45s\"}}";
    let path = write_global(&env, original);
    let hint = sbx_removal_hint();

    for args in [
        &["exec", "prompt", "hello"][..],
        &["config", "get", "runtime.kind"][..],
        &["config", "set", "runtime.kind", "sbx", "--global"][..],
        &["config", "set", "runtime.kind", "docker-sbx-experimental"][..],
        &[
            "--set",
            "runtime.kind=docker-sbx-experimental",
            "config",
            "show",
        ][..],
    ] {
        let out = crate::support::awman(&s).args(args).run();
        assert_eq!(out.exit, Exit::Code(2), "{args:?}: {out:?}");
        let stderr = out
            .stderr_text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(stderr.contains(&hint), "{args:?}: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "{args:?} wrote the file"
        );
    }

    crate::support::awman(&s)
        .args(["config", "set", "runtime.kind", "docker", "--global"])
        .run()
        .assert_success();
    assert_eq!(
        read_json(&path),
        serde_json::json!({"runtime": {"kind": "docker"}, "agents": {"stuckTimeout": "45s"}})
    );

    write_global(&env, original);
    crate::support::awman(&s)
        .args(["config", "unset", "runtime.kind"])
        .run()
        .assert_success();
    let value = read_json(&path);
    assert!(value.pointer("/runtime/kind").is_none(), "{value}");
    assert_eq!(value["agents"]["stuckTimeout"], "45s", "{value}");

    let out = crate::support::awman(&s)
        .env(ENV_VAR, "sbx")
        .args(["config", "set", "runtime.kind", "docker", "--global"])
        .run();
    out.assert_success();
    assert!(
        out.stderr_text().contains("launches stay refused"),
        "{out:?}"
    );
    let out = crate::support::awman(&s)
        .env(ENV_VAR, "sbx")
        .args(["config", "get", "runtime.kind"])
        .run();
    assert_eq!(out.exit, Exit::Code(2), "{out:?}");
    assert!(out.stderr_text().contains(ENV_VAR), "{out:?}");
    s.finish();
}
