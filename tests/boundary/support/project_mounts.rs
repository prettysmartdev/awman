#![allow(dead_code)]
//! WI 0045 backend acceptance, shared by every runtime that can mount a named
//! project: two sibling repositories plus the project-owned setup folder,
//! proved from inside a real container or guest.
//!
//! The launch is the production chain: project creation and approval, session
//! pinning, the resolved multi-repository plan, the validated launch view and
//! the runtime's own `build` with the options the engine emits for that view.
//! Nothing about the mounts is arranged by the test itself.

use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
use awman::command::project::ops::{ProjectDraft, ProjectOperations, RepoDraft, RepoDraftSource};
use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use awman::data::config::env::EnvSnapshot;
use awman::data::project::{ProjectId, ProjectLaunchView, ProjectStore, RepoCheckout, SetupSource};
use awman::data::session::{Session, SessionOpenOptions};
use awman::data::workspace::WorkspaceAccess;
use awman::engine::agent_runtime::{AgentRuntimeEngine, ResolvedAgentOptions};
use awman::engine::container::options::{
    project_workspace_options, ContainerOption, Entrypoint, ImageRef, ResolvedContainerOptions,
};
use awman::engine::git::GitEngine;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Planted in the global config; no project container may be able to read it.
const GLOBAL_MARKER: &str = "awman-global-marker-3f1c";
/// Planted in another project's folder.
const OTHER_PROJECT_MARKER: &str = "awman-other-project-marker-77aa";
/// Planted beside the two repositories, in their common host parent.
const SIBLING_MARKER: &str = "awman-sibling-marker-90bd";

pub struct Proof<'a> {
    pub runtime: Arc<dyn AgentRuntimeEngine>,
    /// The private environment awman resolves its homes from.
    pub env: EnvSnapshot,
    pub image: &'a str,
    /// Two Git repositories under one private parent, each with a committed
    /// `marker.txt` (`api-marker` / `web-marker`) and a `src/` directory in
    /// the first.
    pub api: &'a Path,
    pub web: &'a Path,
    /// A linked worktree of each repository, in the same order.
    pub worktrees: [&'a Path; 2],
    /// Whether the image has `git`; the worktree proof then also commits from
    /// inside the container.
    pub git_in_image: bool,
    /// Builtin launches need launch settings.
    pub builtin: bool,
}

/// Run the writable, read-only and worktree launches; panics with the violated
/// guarantee.
pub fn prove(proof: &Proof<'_>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(prove_async(proof));
}

struct World {
    session: Session,
    git: GitEngine,
    setup: PathBuf,
    config_home: PathBuf,
}

fn world(proof: &Proof<'_>) -> World {
    let env = proof.env.clone();
    let config_home = awman::data::fs::data_paths::config_home(&env).expect("private config home");
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::write(config_home.join("config.json"), "{}\n").unwrap();
    std::fs::write(config_home.join("global-marker.txt"), GLOBAL_MARKER).unwrap();
    std::fs::write(
        proof.api.parent().unwrap().join("sibling-marker.txt"),
        SIBLING_MARKER,
    )
    .unwrap();

    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let create = |name: &str, source: SetupSource| -> (ProjectId, PathBuf) {
        let ops = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner);
        let view = ops
            .create(&ProjectDraft {
                name: name.into(),
                repos: [("api", proof.api), ("web", proof.web)]
                    .into_iter()
                    .map(|(slug, path)| RepoDraft {
                        slug: Some(slug.into()),
                        source: RepoDraftSource::Local {
                            path: path.to_path_buf(),
                        },
                        mount_scope: None,
                    })
                    .collect(),
                primary: 0,
                setup_source: source,
                default_agent: None,
            })
            .unwrap_or_else(|e| panic!("project creation failed: {} {}", e.code, e.message));
        (view.record.metadata.id, view.record.dir.clone())
    };
    let (id, setup) = create("Acceptance", SetupSource::Project);
    let (_, other) = create("Unrelated", SetupSource::Project);
    std::fs::write(other.join("other-marker.txt"), OTHER_PROJECT_MARKER).unwrap();
    std::fs::write(
        setup.join(".awman/Dockerfile.codex"),
        "FROM scratch\n# original agent Dockerfile\n",
    )
    .unwrap();

    let (membership, _) = ProjectSessionBinder::new(&store, &git)
        .with_env(&env)
        .membership_for_tab(id, None, Some("src".into()), &BindingAuthorizer::LocalOwner)
        .unwrap();
    let root = proof.api.canonicalize().unwrap();
    let mut session = Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_project_membership(membership).unwrap();
    ProjectSessionBinder::new(&store, &git)
        .with_env(&env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    World {
        session,
        git,
        setup,
        config_home,
    }
}

fn options(
    proof: &Proof<'_>,
    world: &World,
    access: WorkspaceAccess,
    checkouts: &[RepoCheckout],
    script: &str,
) -> ResolvedContainerOptions {
    let plan = resolve_launch_plan(
        &world.session,
        proof.runtime.as_ref(),
        &world.git,
        LaunchPlanRequest {
            access,
            agent: None,
            other_guest_paths: vec![],
            checkouts,
        },
    )
    .unwrap_or_else(|e| panic!("the runtime refused the project plan: {e}"))
    .expect("a named session resolves a plan");
    let view = ProjectLaunchView::new(plan.clone(), "codex", plan.primary_cwd(), access).unwrap();
    let mut list = vec![
        ContainerOption::Image(ImageRef::new(proof.image)),
        ContainerOption::Entrypoint(Entrypoint::new(["/bin/sh", "-c", script])),
        ContainerOption::Interactive(false),
    ];
    list.extend(project_workspace_options(&view));
    let mut options = ResolvedContainerOptions::resolve_in(list, &proof.env).unwrap();
    if proof.builtin {
        options.builtin_launch = Some(Box::new(
            awman::data::config::builtin_launch::BuiltinLaunchSettings::default(),
        ));
    }
    options
}

async fn run(proof: &Proof<'_>, options: ResolvedContainerOptions) -> i32 {
    let instance = proof
        .runtime
        .build(ResolvedAgentOptions::Container(Box::new(options)))
        .unwrap_or_else(|e| panic!("the runtime refused the launch: {e}"));
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new(
        "exec prompt",
        &["--headless".into(), "probe".into()],
        bus.sender(),
    );
    let mut execution = instance.run_with_frontend(Box::new(frontend)).unwrap();
    let output = execution.output_tail();
    let code = tokio::time::timeout(Duration::from_secs(90), execution.wait())
        .await
        .expect("the launch deadline")
        .unwrap()
        .exit_code;
    if code != 0 {
        eprintln!(
            "project mount probe exited {code}: {}",
            output.map(|tail| tail.snapshot_text()).unwrap_or_default()
        );
    }
    code
}

/// Nothing outside the two bindings and the one setup folder is reachable.
fn absence_checks(proof: &Proof<'_>, world: &World) -> String {
    let parent = proof.api.parent().unwrap().display();
    let config_home = world.config_home.display();
    format!(
        r#"
[ "$(ls -A /workspace)" = repos ] || exit 80
[ "$(ls -A /workspace/repos | tr '\n' ' ')" = "api web " ] || exit 81
test ! -e '{parent}/sibling-marker.txt' || exit 82
test ! -e '{config_home}/global-marker.txt' || exit 83
test ! -e /awman/projects || exit 84
if grep -rqs -e '{GLOBAL_MARKER}' -e '{OTHER_PROJECT_MARKER}' -e '{SIBLING_MARKER}' /workspace /awman; then exit 85; fi
test ! -e /awman/project/../other-marker.txt || exit 86
"#
    )
}

const READ_CHECKS: &str = r#"
[ "$(pwd)" = /workspace/repos/api/src ] || exit 70
grep -q api-marker /workspace/repos/api/marker.txt || exit 71
grep -q web-marker /workspace/repos/web/marker.txt || exit 72
test -f /awman/project/config.json || exit 73
test -f /awman/project/Dockerfile.dev || exit 74
grep -q 'original agent Dockerfile' /awman/project/.awman/Dockerfile.codex || exit 75
"#;

const WRITE_CHECKS: &str = r#"
echo guest > /workspace/repos/api/written || exit 90
echo guest > /workspace/repos/web/written || exit 91
echo '# edited-in-container' >> /awman/project/Dockerfile.dev || exit 92
echo '# edited-in-container' >> /awman/project/.awman/Dockerfile.codex || exit 93
sed '1s/^{/{ "agents": {"stuckTimeout": "77s"},/' /awman/project/config.json > /tmp/config.json || exit 94
cat /tmp/config.json > /awman/project/config.json || exit 95
"#;

const REFUSED_WRITES: &str = r#"
if touch /workspace/repos/api/forbidden 2>/dev/null; then exit 100; fi
if touch /workspace/repos/web/forbidden 2>/dev/null; then exit 101; fi
if sh -c 'echo changed >> /workspace/repos/web/marker.txt' 2>/dev/null; then exit 102; fi
if sh -c 'echo changed >> /awman/project/Dockerfile.dev' 2>/dev/null; then exit 103; fi
if sh -c 'echo changed >> /awman/project/.awman/Dockerfile.codex' 2>/dev/null; then exit 104; fi
if sh -c 'echo changed >> /awman/project/config.json' 2>/dev/null; then exit 105; fi
if touch /awman/project/forbidden 2>/dev/null; then exit 106; fi
if rm /awman/project/Dockerfile.dev 2>/dev/null; then exit 107; fi
echo scratch > /tmp/scratch || exit 108
"#;

fn reason(code: i32) -> &'static str {
    match code {
        70 => "the container did not start in the primary subdirectory",
        71 | 72 => "a sibling repository is not readable at its slug path",
        73..=75 => "the project setup mount is missing a setup file",
        80 | 81 => "/workspace holds more than the bound repositories",
        82 => "the repositories' common host parent is visible",
        83 => "the awman config home is visible",
        84..=86 => "another project or global state is reachable",
        90 | 91 => "a repository refused a write in a normal run",
        92..=95 => "the project setup mount refused a write in a normal run",
        100..=102 => "a read-only run changed a repository",
        103..=107 => "a read-only run changed the project setup",
        108 => "/tmp is not writable in a read-only run",
        120..=123 => "the linked worktree is not usable inside the container",
        _ => "unexpected probe exit",
    }
}

/// A writable plan of the two Git repositories is refused by a runtime
/// without the protected Git view, naming the runtimes that have it.
fn assert_writable_project_refused(proof: &Proof<'_>, world: &World) {
    let refused = resolve_launch_plan(
        &world.session,
        proof.runtime.as_ref(),
        &world.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &[],
        },
    );
    let message = match refused {
        Err(error) => error.to_string(),
        Ok(_) => panic!(
            "{} resolved a writable Git project plan it cannot protect",
            proof.runtime.display_name()
        ),
    };
    assert!(
        message.contains("read-only workspace"),
        "the refusal does not explain read-only access: {message}"
    );
    for root in [proof.api, proof.web] {
        assert!(!root.join("written").exists());
    }
}

/// [`prove`] for callers already inside a Tokio runtime.
pub async fn prove_async(proof: &Proof<'_>) {
    let mut world = world(proof);
    let absent = absence_checks(proof, &world);
    let metadata_before = ProjectStore::from_env(&proof.env)
        .unwrap()
        .find(world.session.project().unwrap().project_id)
        .unwrap()
        .metadata;

    // Read-only first, so the writable run cannot mask an earlier write.
    let script = format!("{READ_CHECKS}{absent}{REFUSED_WRITES}");
    let code = run(
        proof,
        options(proof, &world, WorkspaceAccess::ReadOnly, &[], &script),
    )
    .await;
    assert_eq!(code, 0, "read-only launch: {} ({code})", reason(code));
    for root in [proof.api, proof.web] {
        assert!(!root.join("forbidden").exists() && !root.join("written").exists());
    }
    assert!(!world.setup.join("forbidden").exists());
    assert_eq!(
        std::fs::read_to_string(world.setup.join(".awman/Dockerfile.codex")).unwrap(),
        "FROM scratch\n# original agent Dockerfile\n"
    );

    // WI 0148: a runtime that cannot enforce the protected Git view (Apple
    // Containers, builtin) refuses every writable launch of these Git
    // repositories while the plan is resolved, before any container.
    if !proof.runtime.protected_git_view() {
        assert_writable_project_refused(proof, &world);
        return;
    }

    // Normal run: writes land in both repositories and persist in the setup.
    let script = format!("{READ_CHECKS}{absent}{WRITE_CHECKS}");
    let code = run(
        proof,
        options(proof, &world, WorkspaceAccess::ReadWrite, &[], &script),
    )
    .await;
    assert_eq!(code, 0, "writable launch: {} ({code})", reason(code));
    for root in [proof.api, proof.web] {
        assert_eq!(
            std::fs::read_to_string(root.join("written")).unwrap(),
            "guest\n"
        );
    }
    for file in ["Dockerfile.dev", ".awman/Dockerfile.codex"] {
        assert!(
            std::fs::read_to_string(world.setup.join(file))
                .unwrap()
                .contains("# edited-in-container"),
            "{file} did not persist after the container exited"
        );
    }
    // The edited config is valid for the next load, keeps its metadata, and
    // does not change the settings this session already resolved.
    let store = ProjectStore::from_env(&proof.env).unwrap();
    let after = store
        .find(world.session.project().unwrap().project_id)
        .unwrap();
    assert_eq!(after.metadata, metadata_before);
    assert_ne!(
        world.session.effective_config().agent_stuck_timeout(),
        Duration::from_secs(77),
        "an in-container edit changed the active invocation's settings"
    );
    let mut next = world.session.clone();
    ProjectSessionBinder::new(&store, &world.git)
        .with_env(&proof.env)
        .pin_for_invocation(&mut next, &BindingAuthorizer::LocalOwner)
        .unwrap_or_else(|e| panic!("the next invocation rejected an ordinary edit: {e}"));
    assert_eq!(
        next.effective_config().agent_stuck_timeout(),
        Duration::from_secs(77),
        "the next invocation did not load the in-container edit"
    );

    // Linked worktrees: external Git metadata is mounted so Git works.
    let pin = next.project().unwrap().clone();
    let checkouts: Vec<RepoCheckout> = pin
        .bindings
        .iter()
        .zip(proof.worktrees)
        .map(|(binding, worktree)| {
            let run_checkout = worktree.canonicalize().unwrap();
            RepoCheckout {
                binding: binding.id,
                original_root: binding.host_root.clone(),
                git_common_dir: world
                    .git
                    .validate_worktree_owner(&binding.host_root, &run_checkout)
                    .unwrap(),
                run_checkout,
                branch: "HEAD".into(),
                base: None,
                created_by_run: true,
            }
        })
        .collect();
    let mut script = String::from(
        r#"
[ "$(pwd)" = /workspace/repos/api/src ] || exit 70
for repo in api web; do
  gitdir=$(sed -n 's/^gitdir: //p' /workspace/repos/$repo/.git)
  test -f "$gitdir/HEAD" || exit 120
  echo "$repo" > /workspace/repos/$repo/in-worktree || exit 121
done
"#,
    );
    if proof.git_in_image {
        // Objects created by the container user are handed back to the host
        // owner so the private sandbox can be removed.
        script.push_str(
            r#"
for repo in api web; do
  cd /workspace/repos/$repo || exit 122
  git -c safe.directory='*' status --porcelain >/dev/null || exit 122
  git -c safe.directory='*' add in-worktree || exit 123
  git -c safe.directory='*' -c user.name=awman -c user.email=awman@example.invalid commit -qm in-container || exit 123
  common=$(git -c safe.directory='*' rev-parse --git-common-dir) || exit 123
  chown -R "$(stat -c %u:%g .)" "$common" 2>/dev/null || true
done
"#,
        );
    }
    // The worktree launch is a later invocation, so it uses the re-pinned
    // session.
    world.session = next;
    let code = run(
        proof,
        options(
            proof,
            &world,
            WorkspaceAccess::ReadWrite,
            &checkouts,
            &script,
        ),
    )
    .await;
    assert_eq!(code, 0, "worktree launch: {} ({code})", reason(code));
    for (worktree, root) in proof.worktrees.into_iter().zip([proof.api, proof.web]) {
        assert!(worktree.join("in-worktree").is_file());
        assert!(
            !root.join("in-worktree").exists(),
            "the worktree run wrote the original checkout"
        );
    }
    prove_omitted_repository_in_world(proof, &world).await;
}

/// WI 0119: a per-entry `repos` view that omits a binding. The launch is the
/// production chain again (pinned plan with linked worktrees, the validated
/// `step_view`, the runtime's own `build`); from inside the container the
/// omitted repository, its run checkout and its Git metadata do not exist,
/// while the selected worktree's Git metadata is usable.
pub fn prove_omitted_repository(proof: &Proof<'_>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(prove_omitted_repository_async(proof));
}

/// [`prove_omitted_repository`] for callers already inside a Tokio runtime.
pub async fn prove_omitted_repository_async(proof: &Proof<'_>) {
    let world = world(proof);
    prove_omitted_repository_in_world(proof, &world).await;
}

async fn prove_omitted_repository_in_world(proof: &Proof<'_>, world: &World) {
    let pin = world.session.project().unwrap().clone();
    let checkouts: Vec<RepoCheckout> = pin
        .bindings
        .iter()
        .zip(proof.worktrees)
        .map(|(binding, worktree)| {
            let run_checkout = worktree.canonicalize().unwrap();
            RepoCheckout {
                binding: binding.id,
                original_root: binding.host_root.clone(),
                git_common_dir: world
                    .git
                    .validate_worktree_owner(&binding.host_root, &run_checkout)
                    .unwrap(),
                run_checkout,
                branch: "HEAD".into(),
                base: None,
                created_by_run: true,
            }
        })
        .collect();
    let plan = resolve_launch_plan(
        &world.session,
        proof.runtime.as_ref(),
        &world.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &checkouts,
        },
    )
    .unwrap_or_else(|e| panic!("the runtime refused the project plan: {e}"))
    .expect("a named session resolves a plan");
    let (narrow, cwd) = plan
        .step_view(
            Some("web"),
            Some(&["web".to_string()]),
            WorkspaceAccess::ReadWrite,
        )
        .unwrap();
    let cwd = cwd.expect("the selected repository is the working directory");
    let api = &checkouts[0];
    assert_eq!(narrow.omitted().len(), 1, "the view omits the primary");
    let view = ProjectLaunchView::new(Arc::new(narrow), "codex", &cwd, WorkspaceAccess::ReadWrite)
        .unwrap();
    let script = format!(
        r#"
[ "$(pwd)" = /workspace/repos/web ] || exit 130
[ "$(ls -A /workspace/repos | tr '\n' ' ')" = "web " ] || exit 131
test ! -e '{api_root}' || exit 132
test ! -e '{api_checkout}' || exit 132
test ! -e '{api_git}' || exit 133
if grep -rqs api-marker /workspace /awman; then exit 133; fi
gitdir=$(sed -n 's/^gitdir: //p' /workspace/repos/web/.git)
test -f "$gitdir/HEAD" || exit 134
echo web > /workspace/repos/web/in-subset || exit 134
"#,
        api_root = api.original_root.display(),
        api_checkout = api.run_checkout.display(),
        api_git = api.git_common_dir.display(),
    );
    let mut list = vec![
        ContainerOption::Image(ImageRef::new(proof.image)),
        ContainerOption::Entrypoint(Entrypoint::new(["/bin/sh", "-c", &script])),
        ContainerOption::Interactive(false),
    ];
    list.extend(project_workspace_options(&view));
    let mut options = ResolvedContainerOptions::resolve_in(list, &proof.env).unwrap();
    if proof.builtin {
        options.builtin_launch = Some(Box::new(
            awman::data::config::builtin_launch::BuiltinLaunchSettings::default(),
        ));
    }
    let code = run(proof, options).await;
    let why = match code {
        130 => "the step did not start in the selected repository",
        131 | 132 => "an omitted repository is visible under /workspace or at its host path",
        133 => "the omitted repository's Git metadata or content is reachable",
        134 => "the selected worktree is not usable",
        _ => reason(code),
    };
    assert_eq!(code, 0, "narrowed launch: {why} ({code})");
    assert!(proof.worktrees[1].join("in-subset").is_file());
    assert!(!proof.worktrees[0].join("in-subset").exists());
}

/// The owned synthetic custom CLI (WI 0142 §3a). It is a POSIX shell program
/// that runs **inside** the container or guest as a custom definition's
/// `[run] command`; it is never executed on the host. It reads its task from
/// stdin as a headless custom CLI does, then reports what it was given: the
/// arguments awman passed (no directory flag may have been guessed), the
/// working directory, the marker file of the primary and of the secondary
/// repository, and the project context in front of the task.
const SYNTHETIC_AGENT: &str = concat!(
    "prompt=$(cat); ",
    "[ \"$#\" -eq 1 ] && [ \"$1\" = --print ] || exit 60; ",
    "[ \"$(pwd)\" = /workspace/repos/api/src ] || exit 61; ",
    "grep -q api-marker /workspace/repos/api/marker.txt || exit 62; ",
    "grep -q web-marker /workspace/repos/web/marker.txt || exit 63; ",
    "[ \"$(printf '%s\\n' \"$prompt\" | grep -c '^## Project workspace')\" = 1 ] || exit 64; ",
    "printf '%s\\n' \"$prompt\" | grep -q '\"path\":\"/workspace/repos/web\"' || exit 65; ",
    "printf '%s\\n' \"$prompt\" | tail -n 1 | grep -qx 'report the markers' || exit 66; ",
    "echo 'synthetic-agent: project context and repository markers ok'",
);

/// A named-project launch of a custom definition that declares nothing
/// about projects (no `[workspace]` table, no `[system_prompt]`), built by
/// the production option builder from its admitted definition and run by
/// the real runtime with the synthetic CLI above. Panics with the violated
/// guarantee. `workspace.projects = false` then refuses before any launch.
pub fn prove_custom_agent(proof: &Proof<'_>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(prove_custom_agent_async(proof));
}

/// [`prove_custom_agent`] for callers already inside a Tokio runtime.
pub async fn prove_custom_agent_async(proof: &Proof<'_>) {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;
    use awman::engine::agent::{AgentEngine, AgentRunOptions};
    use awman::engine::error::EngineError;
    use awman::engine::overlay::OverlayEngine;

    let world = world(proof);
    if !proof.runtime.protected_git_view() {
        // WI 0148: no writable Git launch on a runtime without the view.
        assert_writable_project_refused(proof, &world);
        return;
    }
    let agent = AgentName::new("synthetic").unwrap();
    let path = world.setup.join(".awman/agents/synthetic.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let define = |workspace: &str| {
        std::fs::write(
            &path,
            // `{SYNTHETIC_AGENT:?}` quotes this fixed ASCII script as a valid
            // TOML basic string; the guest driver cannot use dev-dependencies.
            format!(
                "schema = 1\ndisplay_name = \"Synthetic\"\n[run]\n\
                 command = [\"/bin/sh\", \"-c\", {SYNTHETIC_AGENT:?}, \"synthetic-agent\"]\n\
                 non_interactive = \"--print\"\n{workspace}[image]\ninstall = [\"true\"]\n"
            ),
        )
        .unwrap();
        let untrusted =
            AgentRegistry::load_untrusted(&proof.env, &agent, Some(&world.setup)).unwrap();
        AgentRegistry::record_approval(&proof.env, untrusted.definition(), Some(&world.setup))
            .unwrap();
    };
    define("");
    let plan = resolve_launch_plan(
        &world.session,
        proof.runtime.as_ref(),
        &world.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &[],
        },
    )
    .unwrap_or_else(|e| panic!("the runtime refused the project plan: {e}"))
    .expect("a named session resolves a plan");
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::new(&world.session).unwrap()),
        proof.runtime.clone(),
    );
    let run_options = AgentRunOptions {
        workspace_plan: Some(plan),
        non_interactive: true,
        initial_prompt: Some("report the markers".into()),
        image_tag_override: Some(proof.image.into()),
        ..Default::default()
    };
    let definition = AgentRegistry::resolve_for_session(&world.session, &agent).unwrap();
    assert!(definition.projects, "projects default on");
    let resolved = engine
        .resolve_agent_options_for(
            &world.session,
            &agent,
            &definition,
            &run_options,
            &Default::default(),
        )
        .unwrap_or_else(|e| panic!("the custom project launch was refused: {e}"));
    let ResolvedAgentOptions::Container(mut options) = resolved else {
        panic!("a container-class runtime resolves container options");
    };
    assert!(options.agent_add_dirs.is_empty(), "no directory flag");
    if proof.builtin && options.builtin_launch.is_none() {
        options.builtin_launch = Some(Box::new(
            awman::data::config::builtin_launch::BuiltinLaunchSettings::default(),
        ));
    }
    let code = run(proof, *options).await;
    let why = match code {
        60 => "awman passed the custom CLI an argument its definition never declared",
        61 => "the custom agent did not start in the admitted working directory",
        62 => "the custom agent cannot read the primary repository",
        63 => "the custom agent cannot read the selected secondary repository",
        64 => "the project context was not delivered exactly once in the first prompt",
        65 => "the project context does not describe the secondary repository",
        66 => "the task was not preserved after the project context",
        _ => reason(code),
    };
    assert_eq!(code, 0, "custom agent project launch: {why} ({code})");

    // The explicit opt-out refuses the same launch before any container.
    define("[workspace]\nprojects = false\n");
    let refused =
        engine.resolve_agent_options(&world.session, &agent, &run_options, &Default::default());
    assert!(
        matches!(refused, Err(EngineError::AgentProjectsDisabled { .. })),
        "workspace.projects = false must refuse a named-project launch"
    );
}
