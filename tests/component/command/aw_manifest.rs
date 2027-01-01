//! Exercise the production inspection, review and launch builder with an
//! owned filesystem, real Git worktrees and a recording runtime.
use awman::{
    command::{
        commands::{
            agent_trust::{AgentTrustFrontend, TrustDecision},
            aw_manifest_trust::review,
        },
        error::CommandError,
    },
    data::{
        aw_manifest::digest,
        fs::{
            agent_trust::{AwManifestTrustStore, TrustKey, TrustStore},
            AuthPathResolver,
        },
        message::{UserMessage, UserMessageSink},
        prompt::Prompt,
        session::{AgentName, Session, SessionOpenOptions},
    },
    engine::{
        agent::{AgentEngine, AgentRunOptions},
        auth::AgentCredentials,
        container::options::OverlayPermission,
        overlay::OverlayEngine,
    },
};
use awman_test_support::{fixtures::RepoBuilder, TestSandbox};
use std::{fs, sync::Arc};

struct Reviewer(TrustDecision, String);
impl AgentTrustFrontend for Reviewer {
    fn confirm_aw_manifest(
        &mut self,
        prompt: &Prompt<TrustDecision>,
    ) -> Result<TrustDecision, CommandError> {
        assert_eq!(prompt.default_on_dismiss, Some(TrustDecision::Decline));
        self.1.push_str(&prompt.body);
        Ok(self.0)
    }
}
impl UserMessageSink for Reviewer {
    fn write_message(&mut self, m: UserMessage) {
        self.1.push_str(&m.text)
    }
    fn replay_queued(&mut self) {}
}
pub(crate) fn engine(s: &TestSandbox) -> AgentEngine {
    AgentEngine::new(
        Arc::new(OverlayEngine::with_auth_resolver(
            AuthPathResolver::at_home(s.home()),
        )),
        super::settings_profiles::Runtime::new(),
    )
}
fn agent() -> AgentName {
    AgentName::new("aw").unwrap()
}

pub(crate) fn approve(
    engine: &AgentEngine,
    session: &Session,
    run: &mut AgentRunOptions,
) -> String {
    let inspection = engine.inspect_aw(session, &agent(), run).unwrap();
    let mut frontend = Reviewer(TrustDecision::Approve, String::new());
    let unattended = std::mem::take(&mut run.non_interactive);
    review(inspection, session, run, &mut frontend).unwrap();
    run.non_interactive = unattended;
    frontend.1
}
pub(crate) fn seed(engine: &AgentEngine, session: &Session, run: &mut AgentRunOptions) {
    let root = run
        .workspace_plan
        .as_ref()
        .map_or(session.git_root(), |p| &p.primary().host_path);
    fs::write(root.join("aw.toml"), MINIMAL).unwrap();
    approve(engine, session, run);
}

const MINIMAL: &str = include_str!("../../fixtures/aw/manifests/init-minimal/aw.toml");

/// Inspecting aw's inputs needs no-follow file access, which awman has only
/// on Unix. Elsewhere aw is refused before anything is reviewed or launched.
#[cfg(not(unix))]
#[test]
fn aw_is_refused_where_its_inputs_cannot_be_inspected() {
    let s = crate::support::sandbox(
        "command::aw_manifest::aw_is_refused_where_its_inputs_cannot_be_inspected",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    fs::write(s.work().join("aw.toml"), MINIMAL).unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &AgentRunOptions::default())
            .err()
            .unwrap()
            .code(),
        "aw_manifest_uninspectable"
    );
    drop(session);
    s.finish();
}

#[cfg(unix)]
#[test]
fn delivery_passes_reviewed_path_across_replacements() {
    let s = crate::support::sandbox(
        "command::aw_manifest::delivery_passes_reviewed_path_across_replacements",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let root = s.work();
    let mut run = AgentRunOptions {
        agent_flags: Some(vec!["-m".into(), "other.toml".into()]),
        ..Default::default()
    };
    let path = root.join("other.toml");
    fs::write(root.join("aw.toml"), "decoy").unwrap();
    fs::write(root.join("aw.lock"), "bad lock").unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
        "aw_manifest_not_found"
    );
    fs::write(&path, MINIMAL).unwrap();
    let inspection = e.inspect_aw(&session, &agent(), &run).unwrap();
    fs::write(&path, "# swapped").unwrap();
    let mut frontend = Reviewer(TrustDecision::Approve, String::new());
    review(inspection, &session, &mut run, &mut frontend).unwrap();
    assert!(frontend.1.contains(&digest(MINIMAL.as_bytes())));
    assert!(!frontend.1.contains("swapped"));
    let resolve = |r: &AgentRunOptions| {
        e.resolve_agent_options(&session, &agent(), r, &AgentCredentials::default())
    };
    assert_eq!(resolve(&run).unwrap_err().code(), "aw_manifest_changed");
    fs::write(&path, MINIMAL).unwrap();
    run.env_passthrough = Some(vec!["AW_MANIFEST".into()]);
    let opts = resolve(&run).unwrap();
    let guest = "/workspace/other.toml";
    // The admitted path is the only selector aw receives: once, as `-m`,
    // with no AW_MANIFEST and no trust record or trust mount of awman's.
    let argv = opts.agent_argv().unwrap();
    let at = argv.iter().position(|v| v == "-m").unwrap();
    assert_eq!(argv[at + 1], guest);
    assert_eq!(
        argv.iter()
            .filter(|v| *v == "-m" || v.contains("--manifest") || v.contains("other.toml"))
            .count(),
        2
    );
    assert!(!opts.env_literal.iter().any(|v| v.key == "AW_MANIFEST"));
    assert!(!opts.env_passthrough.iter().any(|v| v.0 == "AW_MANIFEST"));
    assert!(!opts
        .overlays
        .iter()
        .any(|m| m.container_path.to_string_lossy().contains("trust")));
    let check = opts.aw_verification.as_ref().unwrap();
    check.verify().unwrap();
    let replacement = root.join("replacement");
    fs::write(&replacement, "# replacement").unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(check.verify().unwrap_err().code(), "aw_manifest_changed");
    s.finish();
}

#[cfg(unix)]
#[test]
fn sibling_lock_and_process_config_presence_are_bound() {
    let s = crate::support::sandbox(
        "command::aw_manifest::sibling_lock_and_process_config_presence_are_bound",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let root = s.work();
    fs::create_dir(root.join("tools")).unwrap();
    fs::write(
        root.join("other.toml"),
        include_str!("../../fixtures/aw/manifests/process-config/aw.toml"),
    )
    .unwrap();
    let mut run = AgentRunOptions {
        agent_flags: Some(vec!["--manifest=other.toml".into()]),
        ..Default::default()
    };
    approve(&e, &session, &mut run);
    fs::write(root.join(".mcp.json"), "decoy").unwrap();
    fs::write(root.join("aw.lock"), "decoy").unwrap();
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_none());
    for input in ["other.lock", "tools/.mcp.json"] {
        for change in [Some("version = 1"), Some("version=1"), None] {
            let opts = e
                .resolve_agent_options(&session, &agent(), &run, &Default::default())
                .unwrap();
            // A present process file is the reviewed one, read-only.
            let config = std::path::Path::new("/workspace/tools/.mcp.json");
            assert_eq!(
                opts.overlays
                    .iter()
                    .find(|m| m.container_path == config)
                    .map(|m| (m.permission, m.host_path.clone())),
                root.join("tools/.mcp.json")
                    .exists()
                    .then(|| (OverlayPermission::ReadOnly, root.join("tools/.mcp.json")))
            );
            let path = root.join(input);
            match change {
                Some(bytes) => fs::write(path, bytes).unwrap(),
                None => fs::remove_file(path).unwrap(),
            }
            assert_eq!(
                opts.aw_verification.unwrap().verify().unwrap_err().code(),
                "aw_manifest_changed"
            );
            assert!(e
                .inspect_aw(&session, &agent(), &run)
                .unwrap()
                .pending()
                .is_some());
            approve(&e, &session, &mut run);
        }
    }
    run.agent_flags_origin = Some(awman::data::config::effective::Layer::Repo);
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    s.finish();
}

#[cfg(unix)]
#[test]
fn actual_pr_worktree_and_cancellation_never_fall_back() {
    let s = crate::support::sandbox(
        "command::aw_manifest::actual_pr_worktree_and_cancellation_never_fall_back",
    );
    let e = engine(&s);
    let repo = RepoBuilder::new(&s, "main")
        .file("aw.toml", "# main")
        .init();
    let wt = repo.worktree("pr", "pr-123");
    fs::write(wt.join("aw.toml"), "# pr").unwrap();
    let invoker = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let session = Session::open_worktree_with_invoker_config(wt.clone(), wt, &invoker).unwrap();
    let home = s.home().join(".aw/manifests");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("default.toml"), MINIMAL).unwrap();
    let mut run = AgentRunOptions::default();
    let inspection = e.inspect_aw(&session, &agent(), &run).unwrap();
    let (_, key, _) = inspection.pending().unwrap();
    assert_eq!(
        key,
        &TrustKey::AwManifest {
            workspace: repo.path().canonicalize().unwrap(),
            manifest: "aw.toml".into()
        }
    );
    let mut frontend = Reviewer(TrustDecision::Decline, String::new());
    let err = review(inspection, &session, &mut run, &mut frontend).unwrap_err();
    assert_eq!((err.code(), err.exit_code()), ("aw_manifest_declined", 1));
    assert!(frontend.1.contains("# pr") && !frontend.1.contains("# main"));
    assert!(run.aw_manifest.is_none());
    approve(&e, &session, &mut run);
    assert!(e
        .inspect_aw(&invoker, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    s.finish();
}

#[cfg(unix)]
#[test]
fn host_setup_secrets_and_relocation() {
    let s = crate::support::sandbox("command::aw_manifest::host_setup_secrets_and_relocation");
    let session = super::settings_profiles::session(&s);
    let e = engine(&s);
    let mut run = AgentRunOptions::default();
    let xdg = s.home().join(".config/aw/manifests");
    fs::create_dir_all(&xdg).unwrap();
    fs::write(
        xdg.join("default.toml"),
        include_str!("../../fixtures/aw/manifests/secrets/aw.toml"),
    )
    .unwrap();
    let inspection = e.inspect_aw(&session, &agent(), &run).unwrap();
    assert!(inspection.pending().is_none());
    run.env_passthrough = Some(vec!["MCP_TOKEN".into()]);
    let warnings = inspection.warnings(&session, &run).join("\n");
    assert!(
        warnings.contains("selected variable is unset") && warnings.contains("no overlay names it")
    );
    fs::create_dir(s.home().join(".aw")).unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
        "aw_setup_missing"
    );
    fs::create_dir(s.home().join(".aw/manifests")).unwrap();
    fs::write(
        s.home().join(".aw/manifests/default.toml"),
        include_str!("../../fixtures/aw/manifests/process-config/aw.toml"),
    )
    .unwrap();
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    for key in [
        "AW_HOME",
        "AW_DEV_COMPONENTS",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
    ] {
        run.env_passthrough = Some(vec![key.into()]);
        assert_eq!(
            e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
            "agent_mode_conflict"
        );
    }
    s.finish();
}

/// Where each user has a group of their own, `aw init` leaves its files
/// writable by that group. Files that everyone may write are refused.
#[cfg(unix)]
#[test]
fn an_aw_home_may_be_writable_by_the_users_group_but_not_by_everyone() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::aw_manifest::an_aw_home_may_be_writable_by_the_users_group_but_not_by_everyone",
    );
    let session = super::settings_profiles::session(&s);
    let e = engine(&s);
    let run = AgentRunOptions::default();
    let home = s.home().join(".aw");
    let manifests = home.join("manifests");
    let manifest = manifests.join("default.toml");
    fs::create_dir_all(&manifests).unwrap();
    fs::write(&manifest, MINIMAL).unwrap();
    let set = |path: &std::path::Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
    };
    for path in [&home, &manifests] {
        set(path, 0o775);
    }
    set(&manifest, 0o664);
    let inspect = || e.inspect_aw(&session, &agent(), &run);
    assert!(inspect().unwrap().pending().is_none());
    for (path, open, closed) in [(&manifests, 0o777, 0o775), (&manifest, 0o666, 0o664)] {
        set(path, open);
        assert_eq!(
            inspect().err().unwrap().code(),
            "aw_manifest_uninspectable",
            "{path:?}"
        );
        set(path, closed);
    }
    s.finish();
}

#[cfg(unix)]
#[test]
fn unpinned_and_unsafe_inputs_are_refused() {
    let s = crate::support::sandbox("command::aw_manifest::unpinned_and_unsafe_inputs_are_refused");
    let session = super::settings_profiles::session(&s);
    let e = engine(&s);
    let run = AgentRunOptions::default();
    let root = s.work();
    let path = root.join("aw.toml");
    let error = || {
        e.inspect_aw(&session, &agent(), &run)
            .err()
            .unwrap()
            .code()
            .to_owned()
    };
    fs::write(
        &path,
        include_str!("../../fixtures/aw/manifests/local-component/aw.toml"),
    )
    .unwrap();
    assert_eq!(error(), "aw_manifest_unpinned_component");
    let lock = root.join("aw.lock");
    fs::write(
        &lock,
        include_str!("../../fixtures/aw/manifests/local-component/aw.lock"),
    )
    .unwrap();
    let mut approved = run.clone();
    approve(&e, &session, &mut approved);
    fs::create_dir(root.join("components")).unwrap();
    let component = root.join("components/lint.wasm");
    fs::write(&component, "component").unwrap();
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    fs::hard_link(&lock, root.join("second")).unwrap();
    assert_eq!(error(), "aw_manifest_uninspectable");
    fs::remove_file(root.join("second")).unwrap();
    fs::remove_file(&component).unwrap();
    std::os::unix::fs::symlink(&path, &component).unwrap();
    assert_eq!(error(), "aw_manifest_uninspectable");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&lock, &path).unwrap();
    assert_eq!(error(), "aw_manifest_uninspectable");
    for path in [
        "../outside.toml",
        "/workspace/../opt/custom.toml",
        "/opt/custom.toml",
    ] {
        let flags = AgentRunOptions {
            agent_flags: Some(vec!["--manifest".into(), path.into()]),
            ..Default::default()
        };
        assert_eq!(
            e.inspect_aw(&session, &agent(), &flags)
                .err()
                .unwrap()
                .code(),
            "aw_manifest_uninspectable"
        );
    }
    s.finish();
}

#[test]
fn trust_store_isolation_and_newer_records_are_preserved() {
    let s = crate::support::sandbox(
        "command::aw_manifest::trust_store_isolation_and_newer_records_are_preserved",
    );
    let root = s.awman_home();
    let sum = digest(b"aw");
    let key = TrustKey::AwManifest {
        workspace: s.work(),
        manifest: "aw.toml".into(),
    };
    let mut old = TrustStore::load(&root);
    old.approve(
        TrustKey::Repo {
            git_root: s.work(),
            name: "aw".into(),
        },
        "aw",
        &sum,
    )
    .unwrap();
    assert!(!AwManifestTrustStore::is_trusted(&root, &key, &sum));
    AwManifestTrustStore::approve(&root, &key, &sum).unwrap();
    assert!(AwManifestTrustStore::is_trusted(&root, &key, &sum));
    assert!(!old.is_trusted(&key, &sum));
    let path = AwManifestTrustStore::path_for(&root);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for bits in [0o644, 0o600] {
            fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
            assert_eq!(
                AwManifestTrustStore::is_trusted(&root, &key, &sum),
                bits == 0o600
            );
        }
        let extra = root.join("alias");
        fs::hard_link(&path, &extra).unwrap();
        assert!(!AwManifestTrustStore::is_trusted(&root, &key, &sum));
        fs::remove_file(extra).unwrap();
    }
    for bytes in [
        b"corrupt".as_slice(),
        br#"{"version":2,"entries":[]}"#,
        &vec![0; 1024 * 1024 + 1],
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(!AwManifestTrustStore::is_trusted(&root, &key, &sum));
        assert!(AwManifestTrustStore::approve(&root, &key, &sum).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    s.finish();
}

#[cfg(unix)]
#[test]
fn plugin_tree_binds_executable_bits_and_file_changes() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::aw_manifest::plugin_tree_binds_executable_bits_and_file_changes",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let mut run = AgentRunOptions::default();
    let base = s.work().join("plugins/devtools");
    macro_rules! entry {
        ($p:literal) => {{
            let dest = base.join($p);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(
                dest,
                include_bytes!(concat!(
                    "../../fixtures/aw/manifests/plugin/plugins/devtools/",
                    $p
                )),
            )
            .unwrap();
        }};
    }
    entry!("plugin.json");
    entry!("bin/validator");
    entry!("skills/review/SKILL.md");
    entry!("dev.prettysmart.aw/lint.wasm");
    entry!("mcp.json");
    fs::write(
        s.work().join("aw.toml"),
        include_str!("../../fixtures/aw/manifests/plugin/aw.toml"),
    )
    .unwrap();
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "../../fixtures/aw/manifests/plugin/tree-digest.json"
    ))
    .unwrap();
    for (mode, field) in [
        (0o755, "with_bin_validator_executable"),
        (0o644, "with_bin_validator_not_executable"),
    ] {
        fs::set_permissions(base.join("bin/validator"), fs::Permissions::from_mode(mode)).unwrap();
        let text = approve(&e, &session, &mut run);
        assert!(text.contains(golden[field].as_str().unwrap()), "{text}");
    }
    let opts = e
        .resolve_agent_options(&session, &agent(), &run, &Default::default())
        .unwrap();
    // The servers file a process grant reads is the reviewed file, mounted
    // read-only inside the writable workspace.
    let mount = opts
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with("plugins/devtools/mcp.json"))
        .unwrap();
    assert_eq!(mount.permission, OverlayPermission::ReadOnly);
    assert_eq!(mount.host_path, base.join("mcp.json"));
    fs::write(base.join("mcp.json"), "replacement").unwrap();
    assert_eq!(
        opts.aw_verification.unwrap().verify().unwrap_err().code(),
        "aw_manifest_changed"
    );
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    approve(&e, &session, &mut run);
    fs::write(base.join("another"), "").unwrap();
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .pending()
        .is_some());
    let large = fs::File::create(base.join("large")).unwrap();
    large.set_len(64 * 1024 * 1024 + 1).unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
        "aw_manifest_uninspectable"
    );
    s.finish();
}

#[cfg(unix)]
#[test]
fn overlay_masks_workspace_and_fifo_process_file_is_never_opened() {
    use awman::data::config::overlays::{DirectorySpec, OverlayPermission};
    let s = crate::support::sandbox(
        "command::aw_manifest::overlay_masks_workspace_and_fifo_process_file_is_never_opened",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    fs::create_dir_all(s.work().join("tools")).unwrap();
    fs::write(s.work().join("tools/other.toml"), "# decoy").unwrap();
    let root = s.work().join("selected");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("other.toml"), "# actual").unwrap();
    let mut run = AgentRunOptions {
        agent_flags: Some(vec!["--manifest=tools/other.toml".into()]),
        directory_overlays: vec![DirectorySpec {
            host: root.to_string_lossy().into_owned(),
            container: "/workspace/tools".into(),
            permission: OverlayPermission::ReadOnly,
        }],
        ..Default::default()
    };
    let body = approve(&e, &session, &mut run);
    assert!(body.contains("# actual") && !body.contains("# decoy"));
    run.directory_overlays.clear();
    assert_eq!(
        e.resolve_agent_options(&session, &agent(), &run, &Default::default())
            .unwrap_err()
            .code(),
        "aw_manifest_changed"
    );
    fs::write(
        s.work().join("aw.toml"),
        include_str!("../../fixtures/aw/manifests/process-config/aw.toml"),
    )
    .unwrap();
    nix::unistd::mkfifo(
        &s.work().join("tools/.mcp.json"),
        nix::sys::stat::Mode::S_IRUSR,
    )
    .unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &Default::default())
            .err()
            .unwrap()
            .code(),
        "aw_manifest_uninspectable"
    );
    s.finish();
}

#[cfg(unix)]
#[test]
fn only_delivered_selectors_and_secret_names_count() {
    let mut s = crate::support::sandbox(
        "command::aw_manifest::only_delivered_selectors_and_secret_names_count",
    );
    s.env_mut().set("AW_MANIFEST", "work");
    s.env_mut().set("ANTHROPIC_API_KEY", "synthetic-never-show");
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let root = s.home().join(".aw/manifests");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("work.toml"), MINIMAL).unwrap();
    fs::write(s.work().join("aw.toml"), "# cwd").unwrap();
    let mut run = AgentRunOptions::default();
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .body()
        .contains("# cwd"));
    run.env_passthrough = Some(vec!["AW_MANIFEST".into()]);
    let named = e.inspect_aw(&session, &agent(), &run).unwrap();
    assert!(named.body().contains("/root/.aw/manifests/work.toml"));
    assert!(!named.body().contains("synthetic-never-show"));
    let warnings = named.warnings(&session, &run);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("no overlay") && !warnings[0].contains("synthetic-never-show"));
    run.env_passthrough
        .as_mut()
        .unwrap()
        .push("ANTHROPIC_API_KEY".into());
    assert!(named.warnings(&session, &run).is_empty());
    fs::remove_file(root.join("work.toml")).unwrap();
    assert_eq!(
        e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
        "aw_manifest_not_found"
    );
    run.agent_flags = Some(vec!["--manifest=aw.toml".into()]);
    assert!(e
        .inspect_aw(&session, &agent(), &run)
        .unwrap()
        .body()
        .contains("# cwd"));
    run.agent_flags.as_mut().unwrap().push("-maw.toml".into());
    assert_eq!(
        e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
        "agent_mode_conflict"
    );
    s.finish();
}

fn literal<'a>(
    options: &'a awman::engine::container::options::ResolvedContainerOptions,
    key: &str,
) -> &'a str {
    let mut found = options.env_literal.iter().filter(|e| e.key == key);
    let value = &found.next().unwrap_or_else(|| panic!("no {key}")).value;
    assert!(found.next().is_none(), "{key} twice");
    value
}

/// The one manifest path aw is started with.
pub(crate) fn selected(
    options: &awman::engine::container::options::ResolvedContainerOptions,
) -> String {
    let argv = options.agent_argv().unwrap();
    let mut found = argv.iter().enumerate().filter(|(_, v)| *v == "-m");
    let (at, _) = found.next().expect("no -m");
    assert!(found.next().is_none(), "-m twice");
    argv[at + 1].clone()
}

/// Settings, state, cache and data follow the image's own HOME, and an image
/// whose HOME differs from the admitted one is never launched with the old
/// mapping.
#[cfg(unix)]
#[test]
fn settings_and_state_follow_the_image_home() {
    let s =
        crate::support::sandbox("command::aw_manifest::settings_and_state_follow_the_image_home");
    let runtime = super::settings_profiles::Runtime::new();
    *runtime.home.lock().unwrap() = "/srv/agent".into();
    let e = AgentEngine::new(
        Arc::new(OverlayEngine::with_auth_resolver(
            AuthPathResolver::at_home(s.home()),
        )),
        runtime.clone(),
    );
    let session = super::settings_profiles::session(&s);
    let manifests = s.home().join(".config/aw/manifests");
    fs::create_dir_all(&manifests).unwrap();
    fs::write(manifests.join("default.toml"), MINIMAL).unwrap();
    let mut run = AgentRunOptions::default();
    approve(&e, &session, &mut run);
    let resolve = |run: &AgentRunOptions| {
        e.resolve_agent_options(&session, &agent(), run, &Default::default())
    };
    let opts = resolve(&run).unwrap();
    assert_eq!(
        selected(&opts),
        "/srv/agent/.config/aw/manifests/default.toml"
    );
    for (key, path) in [
        ("AW_STATE_DIR", "/srv/agent/.local/state/aw"),
        ("AW_CACHE_DIR", "/srv/agent/.cache/aw"),
        ("AW_DATA_DIR", "/srv/agent/.local/share/aw"),
    ] {
        assert_eq!(literal(&opts, key), path);
    }
    assert!(opts
        .overlays
        .iter()
        .any(|m| m.container_path == std::path::Path::new("/srv/agent/.config/aw")));
    drop(opts);
    *runtime.home.lock().unwrap() = "/home/other".into();
    assert_eq!(resolve(&run).unwrap_err().code(), "aw_manifest_changed");
    approve(&e, &session, &mut run);
    assert_eq!(
        selected(&resolve(&run).unwrap()),
        "/home/other/.config/aw/manifests/default.toml"
    );
    s.finish();
}

/// `/awman` is named once, only when the finished launch mounts something
/// there that no other named directory covers.
#[cfg(unix)]
#[test]
fn awman_directory_is_named_once_from_the_final_mounts() {
    use awman::engine::overlay::ContextOverlay;
    let s = crate::support::sandbox(
        "command::aw_manifest::awman_directory_is_named_once_from_the_final_mounts",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let mut run = AgentRunOptions::default();
    seed(&e, &session, &mut run);
    let dirs = |run: &AgentRunOptions| {
        let argv = e
            .resolve_agent_options(&session, &agent(), run, &Default::default())
            .unwrap()
            .agent_argv()
            .unwrap();
        argv.iter()
            .enumerate()
            .filter_map(|(i, arg)| match arg.strip_prefix("--add-dir") {
                Some("") => Some(argv[i + 1].clone()),
                Some(rest) => rest.strip_prefix('=').map(str::to_owned),
                None => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(dirs(&run).is_empty(), "nothing below /awman is mounted");

    let context = s.work().join("context-store");
    fs::create_dir(&context).unwrap();
    run.context_overlays = ["repo", "workflow"]
        .map(|name| ContextOverlay {
            scope: awman::data::config::overlays::ContextScope::Repo,
            host_path: context.clone(),
            container_path: format!("/awman/context/{name}").into(),
            permission: OverlayPermission::ReadWrite,
        })
        .into();
    assert_eq!(dirs(&run), ["/awman"]);

    run.context_overlays.clear();
    run.initial_prompt = Some("x".repeat(80 * 1024));
    assert_eq!(
        dirs(&run),
        ["/awman"],
        "a spilled prompt is read from there"
    );

    // The user already named it.
    run.agent_flags = Some(vec!["--add-dir=/awman".into()]);
    approve(&e, &session, &mut run);
    assert_eq!(dirs(&run), ["/awman"]);
    run.agent_flags = Some(vec!["--add-dir".into(), "test".into()]);
    approve(&e, &session, &mut run);
    assert_eq!(dirs(&run), ["/awman", "test"]);
    run.agent_flags = Some(vec!["--log-file".into(), "check".into()]);
    assert!(e.inspect_aw(&session, &agent(), &run).is_ok());
    s.finish();
}

/// `..` is resolved before the mounts are asked, so a path may take a detour
/// and still has to end inside them.
#[test]
fn parent_directories_resolve_inside_the_mounts() {
    let s = crate::support::sandbox(
        "command::aw_manifest::parent_directories_resolve_inside_the_mounts",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    fs::create_dir(s.work().join("team")).unwrap();
    fs::create_dir(s.work().join("shared")).unwrap();
    fs::write(s.work().join("x.toml"), MINIMAL).unwrap();
    fs::write(s.work().join("shared/x.wasm"), "component").unwrap();
    let sum = "a".repeat(64);
    let hook = |path: &str| {
        format!("{MINIMAL}\n[[hook]]\nname = \"lint\"\npath = \"{path}\"\nsha256 = \"{sum}\"\n")
    };
    fs::write(s.work().join("team/aw.toml"), hook("../shared/x.wasm")).unwrap();
    fs::write(s.work().join("team/bad.toml"), hook("../../x.wasm")).unwrap();
    // `..` after a name: aw would follow a link there.
    fs::write(
        s.work().join("team/named.toml"),
        hook("sub/../../shared/x.wasm"),
    )
    .unwrap();
    let inspect = |manifest: &str| {
        let run = AgentRunOptions {
            agent_flags: Some(vec!["-m".into(), manifest.into()]),
            ..Default::default()
        };
        e.inspect_aw(&session, &agent(), &run)
    };
    assert!(inspect("team/../x.toml")
        .unwrap()
        .body()
        .contains("\"/workspace/x.toml\""));
    assert!(inspect("team/aw.toml")
        .unwrap()
        .body()
        .contains("\"/workspace/shared/x.wasm\" pinned"));
    for outside in [
        "../x.toml",
        "team/../../x.toml",
        "team/bad.toml",
        "team/named.toml",
    ] {
        let error = inspect(outside).err().unwrap();
        assert_eq!(error.code(), "aw_manifest_uninspectable", "{outside}");
    }
    s.finish();
}

/// A word after an option is its value, whatever it says. A word that is
/// left over could make aw run another manifest than the reviewed one.
#[test]
fn option_values_are_never_read_as_subcommands() {
    let s = crate::support::sandbox(
        "command::aw_manifest::option_values_are_never_read_as_subcommands",
    );
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    fs::write(s.work().join("aw.toml"), MINIMAL).unwrap();
    let inspect = |flags: &[&str]| {
        let run = AgentRunOptions {
            agent_flags: Some(flags.iter().map(|f| f.to_string()).collect()),
            ..Default::default()
        };
        e.inspect_aw(&session, &agent(), &run)
    };
    for flags in [
        &["--model", "run"][..],
        &["--model", "test", "--effort=check", "--fork"],
        &["--log-file", "trust", "-v"],
        &["--approval", "ask"],
        &["--append-system", "update"],
    ] {
        assert!(inspect(flags).is_ok(), "{flags:?}");
    }
    for flags in [
        &["run"][..],
        &["run", "other"],
        &["--fork", "run", "other"],
        &["--verbose", "trust"],
        &["--model=m", "test"],
        &["--model", "m", "run"],
        // Whether `--brief` takes a value or not, `other` is left over.
        &["--brief", "run", "other"],
        &["--model", "--", "run"],
        &["--home", "/workspace"],
        &["--home=/workspace"],
        &["--cache-dir", "/workspace"],
    ] {
        let error = inspect(flags).err().unwrap();
        assert_eq!(error.code(), "agent_mode_conflict", "{flags:?}");
    }
    s.finish();
}

/// A read-only launch keeps the user's settings copy writable, names its XDG
/// defaults without tripping the relocation refusal, and says beforehand that
/// aw cannot write a missing lock.
#[cfg(unix)]
#[test]
fn read_only_workspace_launches_and_warns_about_a_missing_lock() {
    let s = crate::support::sandbox(
        "command::aw_manifest::read_only_workspace_launches_and_warns_about_a_missing_lock",
    );
    let session = super::settings_profiles::session(&s);
    let e = engine(&s).with_read_only_workspace(true);
    fs::write(s.work().join("aw.toml"), MINIMAL).unwrap();
    let mut run = AgentRunOptions {
        system_prompt: Some("read only".into()),
        ..Default::default()
    };
    approve(&e, &session, &mut run);
    let warnings = |engine: &AgentEngine| {
        engine
            .inspect_aw(&session, &agent(), &run)
            .unwrap()
            .warnings(&session, &run)
            .join("\n")
    };
    assert!(warnings(&e).contains("aw update"), "{}", warnings(&e));
    assert!(!warnings(&engine(&s)).contains("aw update"));
    let opts = e
        .resolve_agent_options(&session, &agent(), &run, &Default::default())
        .unwrap();
    assert!(opts.read_only_workspace);
    let workspace = opts
        .overlays
        .iter()
        .find(|m| m.container_path == std::path::Path::new("/workspace"))
        .unwrap();
    assert_eq!(workspace.permission, OverlayPermission::ReadOnly);
    assert_eq!(literal(&opts, "AW_STATE_DIR"), "/root/.local/state/aw");
    drop(opts);
    fs::write(
        s.work().join("aw.lock"),
        "version = 1\n[[component]]\nhook = 'unrelated'\nsource = 'x'\nsha256 = \
         'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n",
    )
    .unwrap();
    assert!(warnings(&e).contains("aw update"), "an incomplete lock");
    s.finish();
}

#[cfg(unix)]
#[test]
fn fixed_locations_cannot_be_overridden_and_relocated_homes_are_reported() {
    use awman::data::config::overlays::DirectorySpec;
    let mut s = crate::support::sandbox(
        "command::aw_manifest::fixed_locations_cannot_be_overridden_and_relocated_homes_are_reported",
    );
    s.env_mut().set("AW_HOME", "/synthetic/never-show");
    s.env_mut().set("AW_STATE_DIR", "/srv/aw-state");
    s.env_mut().set("AW_DATA_DIR", "/srv/aw-data");
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let missing = e
        .inspect_aw(&session, &agent(), &Default::default())
        .err()
        .unwrap();
    assert_eq!(missing.code(), "aw_setup_missing");
    let text = missing.to_string();
    assert!(
        text.contains("AW_HOME") && !text.contains("never-show"),
        "{text}"
    );
    fs::write(s.work().join("aw.toml"), MINIMAL).unwrap();
    let review = e
        .inspect_aw(&session, &agent(), &Default::default())
        .unwrap();
    let warnings = review.warnings(&session, &Default::default()).join("\n");
    assert!(warnings.contains("AW_HOME") && !warnings.contains("never-show"));

    for (name, profiled, refused) in [
        ("AW_CACHE_DIR", false, true),
        ("AW_STATE_DIR", false, false),
        ("AW_DATA_DIR", false, false),
        ("AW_CACHE_DIR", true, true),
        ("AW_STATE_DIR", true, true),
        ("AW_DATA_DIR", true, true),
    ] {
        let mut run = AgentRunOptions {
            env_passthrough: Some(vec![name.into()]),
            settings_profile_name: profiled
                .then(|| awman::data::settings_profile::SettingsProfileName::parse("p").unwrap()),
            ..Default::default()
        };
        if refused {
            let error = e.inspect_aw(&session, &agent(), &run).err().unwrap();
            assert_eq!(error.code(), "agent_mode_conflict", "{name}");
            assert!(error.to_string().contains(name), "{error}");
            continue;
        }
        // The user's value reaches aw; awman's own default does not hide it.
        approve(&e, &session, &mut run);
        let options = e
            .resolve_agent_options(&session, &agent(), &run, &Default::default())
            .unwrap();
        assert!(options.env_passthrough.iter().any(|v| v.0 == name));
        assert!(!options.env_literal.iter().any(|v| v.key == name), "{name}");
    }
    let source = s.work().join("mounted");
    fs::create_dir(&source).unwrap();
    for container in ["/root/.local/state/aw", "/root/.config/aw/plugins", "/root"] {
        let run = AgentRunOptions {
            directory_overlays: vec![DirectorySpec {
                host: source.to_string_lossy().into_owned(),
                container: container.into(),
                permission: OverlayPermission::ReadWrite,
            }],
            ..Default::default()
        };
        assert_eq!(
            e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
            "aw_manifest_uninspectable",
            "{container}"
        );
    }
    s.finish();
}

/// aw runs native code from its compiled cache without a pin, and trusts the
/// record carrier. Neither may be reachable through another mount.
#[cfg(unix)]
#[test]
fn compiled_code_has_no_guest_alias() {
    use awman::data::config::overlays::DirectorySpec;
    let s = crate::support::sandbox("command::aw_manifest::compiled_code_has_no_guest_alias");
    let e = engine(&s);
    let session = super::settings_profiles::session(&s);
    let planted = s.work().join("planted");
    fs::create_dir(&planted).unwrap();
    fs::write(s.work().join("aw.toml"), MINIMAL).unwrap();
    let inspect = |container: &str| {
        let run = AgentRunOptions {
            directory_overlays: vec![DirectorySpec {
                host: planted.to_string_lossy().into_owned(),
                container: container.into(),
                permission: OverlayPermission::ReadWrite,
            }],
            ..Default::default()
        };
        e.inspect_aw(&session, &agent(), &run)
            .err()
            .map(|e| e.code().to_owned())
    };
    for target in ["~/.cache/aw", "~/.cache/aw/compiled", "~/.cache"] {
        assert_eq!(
            inspect(target).as_deref(),
            Some("aw_manifest_uninspectable"),
            "{target}"
        );
    }
    assert_eq!(inspect("~/.cache/other"), None);
    for flags in [
        vec!["--cache-dir", "/workspace/planted"],
        vec!["--cache-dir=/workspace/planted"],
    ] {
        let run = AgentRunOptions {
            agent_flags: Some(flags.into_iter().map(String::from).collect()),
            ..Default::default()
        };
        assert_eq!(
            e.inspect_aw(&session, &agent(), &run).err().unwrap().code(),
            "agent_mode_conflict"
        );
    }
    s.finish();
}

/// An agent that could write an approval store would approve its own setup,
/// so no launch mounts one, whether by name, link or parent directory.
#[cfg(unix)]
#[test]
fn approval_stores_cannot_be_mounted_into_an_agent() {
    use awman::data::config::overlays::DirectorySpec;
    let s = crate::support::sandbox(
        "command::aw_manifest::approval_stores_cannot_be_mounted_into_an_agent",
    );
    let session = super::settings_profiles::session(&s);
    let overlays = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()))
        .with_env(session.env().clone());
    let home = awman::data::fs::data_paths::data_home(session.env()).unwrap();
    fs::create_dir_all(home.join("library")).unwrap();
    let stores = [
        AwManifestTrustStore::path_for(&home),
        TrustStore::path_for(&home),
    ];
    let link = s.work().join("innocent");
    let mount = |host: &std::path::Path| {
        overlays
            .resolve_user_overlay(
                &DirectorySpec {
                    host: host.to_string_lossy().into_owned(),
                    container: "/mnt/x".into(),
                    permission: OverlayPermission::ReadWrite,
                },
                &s.work(),
                None,
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    for store in &stores {
        fs::write(store, "{}").unwrap();
        std::os::unix::fs::symlink(store, &link).unwrap();
        for host in [store, &link] {
            let error = mount(host).unwrap_err();
            assert!(error.contains("approval records"), "{error}");
        }
        fs::remove_file(&link).unwrap();
    }
    assert!(mount(&home).is_err());
    assert_eq!(mount(&home.join("library")), Ok(()));
    s.finish();
}
