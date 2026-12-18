//! Host settings and skill delivery for a shipped custom agent in named
//! projects (WI 0161 findings 2 and 3), through the production `chat`,
//! `exec prompt` and `exec workflow` commands and an owned fake `docker`.
//!
//! Every launch is held while its staged mounts are snapshotted, so the
//! assertions are on what the agent would actually read: the settings bytes,
//! their modes, which mounts are writable, and that every staged copy is
//! removed afterwards. Required refusals build nothing and start nothing.
use super::super::journeys::{shared, World};
use super::named_projects::*;
use super::CONTEXT_HEADING;
use awman::data::project::{ProjectRecord, SetupSource};
use std::path::{Path, PathBuf};

/// The shipped Pi definition with its `skills_dir` (and optionally
/// `host_paths`) replaced.
fn pi_with(skills_dir: Option<&str>, host_paths: Option<&str>) -> String {
    let mut text = PI.replace("skills_dir = \".pi/agent/skills\"\n", "");
    let mut extra = String::new();
    if let Some(dir) = skills_dir {
        extra.push_str(&format!("skills_dir = {dir:?}\n"));
    }
    if let Some(paths) = host_paths {
        extra.push_str(&format!("host_paths = {paths}\n"));
    }
    text = text.replace(
        "host_dir = \".pi/agent\"\n",
        &format!("host_dir = \".pi/agent\"\n{extra}"),
    );
    text
}

fn shipped_pi() -> Shipped {
    SHIPPED[0]
}

/// A token unique to this world, written into seeded host files and skills,
/// so a staged copy left anywhere in the shared temporary root is found.
fn token(w: &World) -> String {
    format!("TOKEN-{}", w.s.root().display())
}

/// Seed `~/.pi/agent` with the settings file, a native host skill and the
/// world token.
fn seed_pi_home(w: &World) {
    seed_host_settings(w, &shipped_pi());
    let native = w.s.home().join(".pi/agent/skills/native");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(
        native.join("SKILL.md"),
        format!("---\nname: native\ndescription: host\n---\n{}\n", token(w)),
    )
    .unwrap();
    std::fs::write(w.s.home().join(".pi/agent/token"), token(w)).unwrap();
}

/// The selected setup skill folder of a project.
fn setup_skills(w: &World, record: &ProjectRecord, source: SetupSource) -> PathBuf {
    match source {
        SetupSource::Project => record.dir.join(".awman/skills"),
        SetupSource::PrimaryRepo => w.api.join(".agents/skills"),
    }
}

fn put_skill(dir: &Path, name: &str, w: &World) {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    std::fs::write(
        dir.join(name).join("SKILL.md"),
        format!("---\nname: {name}\ndescription: setup\n---\n{}\n", token(w)),
    )
    .unwrap();
}

/// Staged copies holding this world's token, anywhere awman stages them.
fn leftovers(w: &World) -> Vec<PathBuf> {
    let token = token(w);
    let mut roots = vec![std::env::temp_dir(), w.s.tmp()];
    roots.dedup();
    let mut found = Vec::new();
    fn holds(dir: &Path, token: &str, depth: usize) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|e| {
            let path = e.path();
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() && depth > 0 => holds(&path, token, depth - 1),
                Ok(m) if m.is_file() && m.len() < 1 << 20 => {
                    std::fs::read_to_string(&path).is_ok_and(|text| text.contains(token))
                }
                _ => false,
            }
        })
    }
    for root in roots {
        for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.starts_with("awman-agent-settings-") || name.starts_with("awman-skills-"))
                && holds(&entry.path(), &token, 4)
            {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Mounts at or below `~/.pi` other than the settings directory itself.
fn skill_mounts(staged: &[Staged]) -> Vec<&Staged> {
    staged
        .iter()
        .filter(|s| s.guest.starts_with("/home/awman/.pi") && s.guest != "/home/awman/.pi/agent")
        .collect()
}

/// Rows 6 and 7: Pi with `skills_dir` equal to, above and inside its
/// settings directory, nothing to deliver (no skill folder, then existing
/// empty ones), under both setup sources: every route launches with one
/// private writable copy holding the seeded `settings.json`, and no skill
/// mount or carrier.
async fn settings_without_skills_reach_the_agent(id: &'static str, skills_dir: &str) {
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        let w = world(id);
        seed_pi_home(&w);
        let record = w.create(&format!("Pi {source:?}"), source);
        let setup = setup_of(&w, &record, source);
        define_as(
            &w,
            Scope::Setup,
            &setup,
            "pi",
            &pi_with(Some(skills_dir), None),
            None,
        );
        let session = shared(w.tab(record.metadata.id, None, None));
        let workflow = one_step_workflow(&w, "pi");
        for empty_folders in [false, true] {
            if empty_folders {
                std::fs::create_dir_all(w.api.join(".agents/skills")).unwrap();
                std::fs::create_dir_all(record.dir.join(".awman/skills")).unwrap();
            }
            // Every route without skill folders; the empty folders need
            // only the headless prompt to show that nothing is staged.
            let skip = if empty_folders { 2 } else { 1 };
            let take = if empty_folders { 1 } else { 3 };
            for (label, command, args) in routes("pi", &workflow).into_iter().skip(skip).take(take)
            {
                let what = format!("{skills_dir} {source:?} empty={empty_folders} {label}");
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let (out, staged) = run_inspecting(&w, &session, command, &args, "pi").await;
                assert!(
                    matches!(out.ran.result, Ok(0)),
                    "{what}: {:?}\n{}",
                    out.ran.result,
                    out.ran.output
                );
                assert_eq!(out.agents.len(), 1, "{what}");
                assert_eq!(out.agents[0].prompt.matches(CONTEXT_HEADING).count(), 1);
                assert_seeded_settings(&w, &what, &shipped_pi(), &staged);
                assert!(skill_mounts(&staged).is_empty(), "{what}: {staged:#?}");
                assert!(
                    !out.agents[0]
                        .launch
                        .mounts
                        .iter()
                        .any(|(g, (_, ro))| g.starts_with("/home/awman/.pi") && *ro),
                    "{what}: no read-only skill mount"
                );
                w.settle_images();
            }
        }
        assert!(leftovers(&w).is_empty(), "{:?}", leftovers(&w));
    }
}

/// Row 8: real setup skills with the nested destination: the settings stay
/// writable, the skills are mounted read-only inside them, and in a project
/// the host's native skills are not copied. The Default control still
/// delivers the host's native skills.
#[tokio::test(flavor = "multi_thread")]
async fn nested_real_skills_are_read_only_inside_writable_settings() {
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        let w = world("command::project::custom_agents::settings_and_skills::nested_real_skills_are_read_only_inside_writable_settings");
        seed_pi_home(&w);
        let record = w.create(&format!("Pi nested {source:?}"), source);
        let setup = setup_of(&w, &record, source);
        put_skill(&setup_skills(&w, &record, source), "guide", &w);
        define_as(
            &w,
            Scope::Setup,
            &setup,
            "pi",
            &pi_with(Some(".pi/agent/skills"), None),
            None,
        );
        let session = shared(w.tab(record.metadata.id, None, None));
        let workflow = one_step_workflow(&w, "pi");
        for (label, command, args) in routes("pi", &workflow).into_iter().skip(1) {
            let what = format!("{source:?} {label}");
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (out, staged) = run_inspecting(&w, &session, command, &args, "pi").await;
            assert!(
                matches!(out.ran.result, Ok(0)),
                "{what}: {}",
                out.ran.output
            );
            assert_seeded_settings(&w, &what, &shipped_pi(), &staged);
            let settings = staged
                .iter()
                .find(|s| s.guest == "/home/awman/.pi/agent")
                .unwrap();
            assert!(
                !settings.files.keys().any(|k| k.starts_with("skills")),
                "{what}: host native skills are not copied in a project: {:?}",
                settings.files.keys()
            );
            let skills = skill_mounts(&staged);
            assert_eq!(skills.len(), 1, "{what}: {staged:#?}");
            assert_eq!(skills[0].guest, "/home/awman/.pi/agent/skills", "{what}");
            assert!(skills[0].read_only, "{what}");
            assert!(
                skills[0].files.contains_key(Path::new("guide/SKILL.md")),
                "{what}: {:?}",
                skills[0].files.keys()
            );
            assert!(
                !skills[0].files.keys().any(|k| k.starts_with("native")),
                "{what}"
            );
            w.settle_images();
        }
        assert!(leftovers(&w).is_empty(), "{:?}", leftovers(&w));
    }
    // Default control: the host's own skills stay visible to the agent.
    let w = world("command::project::custom_agents::settings_and_skills::nested_real_skills_are_read_only_inside_writable_settings");
    seed_pi_home(&w);
    define_as(
        &w,
        Scope::Setup,
        &w.api.clone(),
        "pi",
        &pi_with(Some(".pi/agent/skills"), None),
        None,
    );
    let session = shared(w.default_session(&w.api));
    let (out, staged) =
        run_inspecting(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
    let native = staged
        .iter()
        .any(|s| s.files.keys().any(|k| k.ends_with("native/SKILL.md")));
    assert!(
        native,
        "Default keeps the host's native skills: {staged:#?}"
    );
}

/// Row 9: a real skill to deliver at a destination equal to or containing
/// the settings directory refuses before anything is built or staged.
#[tokio::test(flavor = "multi_thread")]
async fn an_impossible_skill_destination_refuses_before_preparation() {
    for (skills_dir, relation) in [(".pi/agent", "is"), (".pi", "contains")] {
        for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
            let w = world("command::project::custom_agents::settings_and_skills::an_impossible_skill_destination_refuses_before_preparation");
            seed_pi_home(&w);
            let record = w.create(&format!("Pi conflict {source:?}"), source);
            let setup = setup_of(&w, &record, source);
            put_skill(&setup_skills(&w, &record, source), "guide", &w);
            define_as(
                &w,
                Scope::Setup,
                &setup,
                "pi",
                &pi_with(Some(skills_dir), None),
                None,
            );
            let session = shared(w.tab(record.metadata.id, None, None));
            let workflow = one_step_workflow(&w, "pi");
            for (label, command, args) in routes("pi", &workflow).into_iter().skip(1) {
                let what = format!("{skills_dir} {source:?} {label}");
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = run_as(&w, &session, command, &args, "pi").await;
                let text = out.refused_before_preparation("skill_destination_conflict", &what);
                assert!(
                    text.contains(&format!(
                        "delivers skills to ~/{skills_dir} (settings.skills_dir), which {relation} its settings directory ~/.pi/agent (settings.host_dir)"
                    )),
                    "{what}: {text}"
                );
                assert!(text.contains("\".pi/agent/skills\""), "{what}: {text}");
            }
            assert!(leftovers(&w).is_empty(), "{:?}", leftovers(&w));
        }
    }
}

/// Row 10: an explicit `skill(...)` for an agent without `skills_dir`
/// refuses in a project (chat, prompt, workflow) and in a Default session,
/// before anything is built. Automatically selected setup skills stay a
/// warning, and the launch goes ahead.
#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_skill_without_a_destination_refuses_before_preparation() {
    let w = world("command::project::custom_agents::settings_and_skills::an_explicit_skill_without_a_destination_refuses_before_preparation");
    let record = w.create("Maki skills", SetupSource::Project);
    put_skill(&record.dir.join(".awman/skills"), "guide", &w);
    put_skill(&w.api.join(".agents/skills"), "guide", &w);
    define_shipped(&w, Scope::Global, &record.dir, &SHIPPED[2]);
    let session = shared(w.tab(record.metadata.id, None, None));
    let workflow = one_step_workflow(&w, "maki");
    let wf = workflow.to_str().unwrap();
    let cases: Vec<(&str, &str, Vec<&str>)> = vec![
        (
            "R2",
            "chat",
            vec!["--agent", "maki", "--headless", "--overlay", "skill(guide)"],
        ),
        (
            "R3",
            "exec prompt",
            vec!["--agent", "maki", "--overlay", "skill(guide)", "go"],
        ),
        ("R4", "exec workflow", vec!["--overlay", "skill(guide)", wf]),
    ];
    for (label, command, args) in &cases {
        let out = run_as(&w, &session, command, args, "maki").await;
        let text = out.refused_before_preparation("skill_delivery_unsupported", label);
        assert_eq!(
            text,
            "skill_delivery_unsupported: agent 'maki' cannot receive skill(guide): its definition sets no settings.skills_dir. Remove the overlay, or set settings.skills_dir in the agent definition.",
            "{label}"
        );
    }
    // A step-level overlay in the workflow file is checked the same way.
    let step = w.s.work().join("maki-step-overlay.toml");
    std::fs::write(
        &step,
        "agent = \"maki\"\n\n[[step]]\nname = \"s\"\nprompt = \"go\"\noverlays = [\"skill(guide)\"]\n",
    )
    .unwrap();
    let out = run_as(
        &w,
        &session,
        "exec workflow",
        &[step.to_str().unwrap()],
        "maki",
    )
    .await;
    out.refused_before_preparation("skill_delivery_unsupported", "step overlay");

    // Default session.
    let default = shared(w.default_session(&w.api));
    let out = run_as(
        &w,
        &default,
        "chat",
        &["--agent", "maki", "--headless", "--overlay", "skill(guide)"],
        "maki",
    )
    .await;
    out.refused_before_preparation("skill_delivery_unsupported", "Default R2");

    // Control: the same setup skills, selected automatically, only warn.
    let out = run_as(
        &w,
        &session,
        "exec prompt",
        &["--agent", "maki", "go"],
        "maki",
    )
    .await;
    assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
    assert_eq!(out.agents.len(), 1);
    assert!(!out.ran.output.contains("skill_delivery_unsupported"));
}

/// Row 11: `settings.host_paths` selects before traversal. A host settings
/// directory holding an oversized file, more entries than the copy allows,
/// a symlink, a hardlink and a socket launches when only `settings.json` is
/// selected; without a selection it refuses with the existing safeguard;
/// selecting the unsafe entry refuses naming it; `[]` gives empty storage.
#[tokio::test(flavor = "multi_thread")]
async fn host_paths_select_settings_before_the_copy_reads_anything() {
    let w = world("command::project::custom_agents::settings_and_skills::host_paths_select_settings_before_the_copy_reads_anything");
    seed_host_settings(&w, &shipped_pi());
    let host = w.s.home().join(".pi/agent");
    std::fs::write(host.join("token"), token(&w)).unwrap();
    let sessions = host.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let big = std::fs::File::create(sessions.join("history.jsonl")).unwrap();
    big.set_len(129 * 1024 * 1024).unwrap();
    let many = host.join("cache");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..5_001 {
        std::fs::write(many.join(format!("{i}")), b"").unwrap();
    }
    std::os::unix::fs::symlink("/etc/hostname", host.join("link")).unwrap();
    std::fs::write(host.join("original"), b"linked").unwrap();
    std::fs::hard_link(host.join("original"), host.join("hard")).unwrap();
    plant_socket(&w, &host.join("sock"));

    let record = w.create("Pi host paths", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    let workflow = one_step_workflow(&w, "pi");
    let define = |paths: Option<&str>| {
        define_as(
            &w,
            Scope::Setup,
            &record.dir,
            "pi",
            &pi_with(Some(".pi/agent/skills"), paths),
            None,
        )
    };

    define(Some("[\"settings.json\"]"));
    for (label, command, args) in routes("pi", &workflow).into_iter().skip(1) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (out, staged) = run_inspecting(&w, &session, command, &args, "pi").await;
        assert!(
            matches!(out.ran.result, Ok(0)),
            "{label}: {}",
            out.ran.output
        );
        assert_seeded_settings(&w, label, &shipped_pi(), &staged);
        let copy = staged
            .iter()
            .find(|s| s.guest == "/home/awman/.pi/agent")
            .unwrap();
        assert_eq!(
            copy.files.keys().collect::<Vec<_>>(),
            [Path::new("settings.json")],
            "{label}: only the selection is copied"
        );
        w.settle_images();
    }

    // No selection: the whole directory is over budget and refused.
    define(None);
    let out = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    let error = out
        .ran
        .result
        .as_ref()
        .expect_err("whole directory refused");
    let text = error.to_string();
    match error {
        awman::command::error::CommandError::HostSettingsBudget(failure) => {
            let report = &failure.report;
            assert_eq!(report.agent, "pi");
            assert_eq!(report.root, ".pi/agent");
            assert_eq!(error.code(), "host_settings_budget_exceeded");
            assert_eq!(error.exit_code(), 2);
            assert!(error.details().is_some());
        }
        awman::command::error::CommandError::Engine(
            awman::engine::error::EngineError::HostSettings {
                agent, relative, ..
            },
        ) => {
            assert_eq!(agent, "pi");
            assert_eq!(relative, ".pi/agent");
            assert!(text.contains("settings.host_paths"), "{text}");
        }
        _ => panic!("unexpected refusal: {text}"),
    }
    assert!(out.ran.launches.is_empty());

    // Selecting the oversized subtree, and each unsafe entry, refuses with
    // the entry named.
    for (selected, named) in [
        ("sessions", "history.jsonl"),
        ("link", "link"),
        ("hard", "hard"),
        ("sock", "sock"),
    ] {
        define(Some(&format!("[{selected:?}]")));
        let out = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
        let error = out
            .ran
            .result
            .as_ref()
            .expect_err(&format!("{selected} refused"));
        assert!(error.to_string().contains(named), "{selected}: {error}");
        assert!(out.ran.launches.is_empty(), "{selected}");
    }

    // An empty selection: empty private writable storage.
    define(Some("[]"));
    let (out, staged) =
        run_inspecting(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
    let copy = staged
        .iter()
        .find(|s| s.guest == "/home/awman/.pi/agent")
        .unwrap();
    assert!(copy.files.is_empty(), "{:?}", copy.files.keys());
    assert!(!copy.read_only);
    assert_eq!(copy.mode, 0o700);
    assert!(leftovers(&w).is_empty(), "{:?}", leftovers(&w));
}

#[tokio::test(flavor = "multi_thread")]
async fn pi_settings_reach_the_agent_when_skills_dir_is_the_settings_dir() {
    settings_without_skills_reach_the_agent(
        "command::project::custom_agents::settings_and_skills::pi_settings_reach_the_agent_when_skills_dir_is_the_settings_dir",
        ".pi/agent",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pi_settings_reach_the_agent_when_skills_dir_contains_the_settings_dir() {
    settings_without_skills_reach_the_agent(
        "command::project::custom_agents::settings_and_skills::pi_settings_reach_the_agent_when_skills_dir_contains_the_settings_dir",
        ".pi",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pi_settings_reach_the_agent_when_skills_dir_is_nested() {
    settings_without_skills_reach_the_agent(
        "command::project::custom_agents::settings_and_skills::pi_settings_reach_the_agent_when_skills_dir_is_nested",
        ".pi/agent/skills",
    )
    .await;
}

/// Cold images expose ordering bugs that warm-image refusal tests miss.
#[tokio::test(flavor = "multi_thread")]
async fn unsafe_selected_settings_refuse_before_any_build_on_every_route() {
    for source in [
        Some(SetupSource::Project),
        Some(SetupSource::PrimaryRepo),
        None,
    ] {
        let w = world("command::project::custom_agents::settings_and_skills::unsafe_selected_settings_refuse_before_any_build_on_every_route");
        seed_pi_home(&w);
        let host = w.s.home().join(".pi/agent");
        std::fs::File::create(host.join("large"))
            .unwrap()
            .set_len(129 * 1024 * 1024)
            .unwrap();
        std::fs::create_dir_all(host.join("many")).unwrap();
        for i in 0..5_001 {
            std::fs::write(host.join(format!("many/{i}")), b"").unwrap();
        }
        std::os::unix::fs::symlink(w.s.work(), host.join("link")).unwrap();
        std::fs::hard_link(host.join("settings.json"), host.join("hard")).unwrap();
        plant_socket(&w, &host.join("sock"));
        // This file is only an ancestor of the approved path; never read it.
        std::fs::write(host.join("extensions"), token(&w)).unwrap();
        let (setup, session) = if let Some(source) = source {
            let record = w.create("Cold unsafe settings", source);
            (
                setup_of(&w, &record, source),
                shared(w.tab(record.metadata.id, None, None)),
            )
        } else {
            (w.api.clone(), shared(w.default_session(&w.api)))
        };
        let workflow = one_step_workflow(&w, "pi");
        for selected in [
            "large",
            "many",
            "link/config.json",
            "hard",
            "sock",
            "extensions/config.json",
        ] {
            define_as(
                &w,
                Scope::Setup,
                &setup,
                "pi",
                &pi_with(Some(".pi/agent/skills"), Some(&format!("[{selected:?}]"))),
                None,
            );
            for (label, command, args) in routes("pi", &workflow).into_iter().skip(1) {
                let what = format!("{source:?} {selected} {label}");
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = run_as(&w, &session, command, &args, "pi").await;
                let error = out.ran.result.as_ref().expect_err(&what);
                assert!(
                    error
                        .to_string()
                        .contains(selected.split('/').next().unwrap()),
                    "{what}: {error}"
                );
                assert!(out.ran.builds.is_empty(), "{what}: {:?}", out.ran.builds);
                assert!(out.ran.launches.is_empty(), "{what}");
                for verb in ["build", "run", "create", "cp"] {
                    assert!(
                        !out.verbs.iter().any(|v| v == verb),
                        "{what}: {:?}",
                        out.verbs
                    );
                }
            }
        }
        assert!(leftovers(&w).is_empty(), "{:?}", leftovers(&w));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn default_bulk_skills_need_a_destination_before_preparation_only_when_nonempty() {
    for has_skill in [true, false] {
        let w = world("command::project::custom_agents::settings_and_skills::default_bulk_skills_need_a_destination_before_preparation_only_when_nonempty");
        define_shipped(&w, Scope::Global, &w.api, &SHIPPED[2]);
        if has_skill {
            put_skill(&w.s.awman_home().join("skills"), "guide", &w);
        }
        let session = shared(w.default_session(&w.api));
        let workflow = one_step_workflow(&w, "maki");
        for (label, command, mut args) in routes("maki", &workflow).into_iter().skip(1) {
            args.splice(0..0, ["--overlay".to_owned(), "skill(*)".to_owned()]);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = run_as(&w, &session, command, &args, "maki").await;
            if has_skill {
                let text = out.refused_before_preparation("skill_delivery_unsupported", label);
                assert!(text.contains("skill(*)") && text.contains("settings.skills_dir"));
            } else {
                assert!(
                    matches!(out.ran.result, Ok(0)),
                    "{label}: {:?}",
                    out.ran.result
                );
                assert_eq!(out.agents.len(), 1, "{label}");
                w.settle_images();
            }
        }
    }
}

/// hygiene-allow(H4): Ports owns the bind path and the listener closes before relocation into the private fixture tree.
fn plant_socket(w: &World, destination: &Path) {
    let socket = w.s.ports().unix_socket("settings.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(listener);
    std::fs::rename(socket, destination).unwrap();
}
