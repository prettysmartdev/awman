//! aw's real journeys, driven through the real `awman` binary: the released
//! aw in the shipped image, in a real container or microVM. The same steps run
//! on Docker, Apple Containers and the builtin runtime.
//!
//! The model is `tests/fixtures/aw/journey/model.pl`, on loopback inside the
//! agent's own container, so no key, provider or registry is involved and the
//! container needs no network. Everything else is what a user has: a manifest
//! in the (private) host home, the shipped template and awman's own mounts.
//!
//! The reviewed release pins in `templates/Dockerfile.aw` are the only source
//! of aw's version and component digests. Without them there is nothing to
//! test, and the journey is `BLOCKED[aw-release-pins]`.
#![allow(dead_code)]

use awman_test_support::{
    fixtures::RepoBuilder, process::Output, pty::PtyChild, Exit, OwnedCommand, TestSandbox,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

const JOURNEY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/aw/journey"
);
const COMPONENTS: [&str; 13] = [
    "driver-default",
    "input-stdin",
    "context-basic",
    "gate-ask",
    "output-cli",
    "model-anthropic",
    "model-openai",
    "tools-fs",
    "context-system",
    "tools-manifest",
    "tools-shell",
    "skills",
    "journal",
];
/// The first turn compiles nothing (the image's cache is warm) but may boot.
const TURN: Duration = Duration::from_secs(60);
/// Building the images: the project base, aw's archive and its components.
pub const BUILD: Duration = Duration::from_secs(600);
/// aw's line prompt when it reads the next message, and when a question asked
/// during a turn reads keys.
const PROMPT: &str = "\x1b[K› ";
const ASKING: &str = "\x1b[?25h";

/// The reviewed archive and component digests of the shipped template.
pub fn release_pins() -> BTreeMap<String, String> {
    let template = awman::data::templates::agent_dockerfile_for("aw").expect("aw template");
    let values = |key: &str| {
        let prefix = format!("{key}=");
        template
            .split(|c: char| c.is_whitespace() || c == ';')
            .filter_map(|part| part.strip_prefix(&prefix))
            .collect::<Vec<_>>()
    };
    let digest = |value: &&str| {
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let archives = values("AW_SHA");
    assert!(
        archives.len() == 2 && archives.iter().all(digest),
        "BLOCKED[aw-release-pins]: templates/Dockerfile.aw has no reviewed aw archive digests"
    );
    COMPONENTS
        .iter()
        .map(|name| {
            let key = format!("PIN_{}", name.replace('-', "_"));
            let found = values(&key);
            assert!(
                found.len() == 1 && found.iter().all(digest),
                "BLOCKED[aw-release-pins]: templates/Dockerfile.aw has no reviewed {key}"
            );
            (name.to_string(), found[0].to_string())
        })
        .collect()
}

/// The agent recipe of the journey repository: the shipped template on
/// `base`, with aw renamed so that `/journey/aw` can start the model first.
/// The script is mounted without the execute bit, so a shell reads it.
pub fn recipe(base: &str) -> String {
    let shipped = awman::data::templates::agent_dockerfile_for("aw").expect("aw template");
    format!(
        "{}\nUSER root\nRUN mv /usr/local/bin/aw /usr/local/bin/aw-released \\\n && printf '#!/bin/sh\\nexec /bin/sh /journey/aw \"$@\"\\n' > /usr/local/bin/aw \\\n && chmod 0755 /usr/local/bin/aw\nUSER awman\n",
        shipped.replace("{{AWMAN_BASE_IMAGE}}", base)
    )
}

/// A manifest a user could have written, with the reviewed digests, and its
/// lock. It names no secret.
pub fn manifest(pins: &BTreeMap<String, String>) -> (String, String) {
    let hooks = [
        ("driver-default", ""),
        ("input-stdin", "permissions = { terminal = true }\n"),
        ("context-basic", ""),
        ("gate-ask", ""),
        ("output-cli", "permissions = { terminal = true }\n"),
        (
            "model-openai",
            "config = { base_url = \"http://127.0.0.1:18791/v1\", model = \"journey\" }\n\
             permissions = { http = [\"127.0.0.1:18791\"], schemes = [\"http\"] }\n",
        ),
        (
            "tools-fs",
            "permissions = { fs = [{ host = \"{cwd}\", mode = \"rw\" }, { host = \"{add-dir}\", mode = \"rw\" }] }\n",
        ),
        (
            "tools-shell",
            "permissions = { process = [\"sh\"], env = [\"PATH\", \"HOME\"], fs = [{ host = \"{cwd}\", mode = \"rw\" }] }\n",
        ),
        ("tools-manifest", "permissions = { manifest = true }\n"),
        (
            "context-system",
            "config = { file = \"AGENTS.md\", required = false }\n\
             permissions = { fs = [{ host = \"{cwd}\", mode = \"ro\" }] }\n",
        ),
    ];
    let mut text = String::from("[aw]\nmanifest = 1\ndefaults = false\n");
    let mut lock = String::from("version = 1\n");
    for (name, extra) in hooks {
        let (source, digest) = (format!("aw:{name}@0.3.0"), &pins[name]);
        text.push_str(&format!(
            "\n[[hook]]\nname = \"{name}\"\nsource = \"{source}\"\nsha256 = \"{digest}\"\n{extra}"
        ));
        lock.push_str(&format!(
            "\n[[component]]\nhook = \"{name}\"\nsource = \"{source}\"\nsha256 = \"{digest}\"\n"
        ));
    }
    (text, lock)
}

/// Where the images are built and, except for microVMs, run.
#[derive(Clone, Copy)]
pub enum Store {
    Docker,
    Apple,
}

/// Removes the journey's images and any container it left, also on a panic.
/// Both are named after a repository that only this test has.
pub struct Owned<'a> {
    pub sandbox: &'a TestSandbox,
    pub cli: PathBuf,
    pub store: Store,
    pub tags: [String; 2],
}

impl Owned<'_> {
    fn run(&self, args: &[&str]) -> awman_test_support::process::Output {
        self.sandbox
            .command(&self.cli)
            .label("container cli")
            .args(args.iter().copied())
            .run()
    }
    /// Containers started from the journey's own agent image.
    fn containers(&self) -> Vec<String> {
        match self.store {
            Store::Docker => self
                .run(&[
                    "ps",
                    "--all",
                    "--quiet",
                    "--filter",
                    &format!("ancestor={}", self.tags[0]),
                ])
                .stdout_text()
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            Store::Apple => {
                let listed = self.run(&["list", "--all", "--format", "json"]);
                let rows: Vec<serde_json::Value> =
                    serde_json::from_slice(&listed.stdout).unwrap_or_default();
                rows.iter()
                    .filter(|row| row.to_string().contains(&self.tags[0]))
                    .filter_map(|row| row["configuration"]["id"].as_str().map(str::to_string))
                    .collect()
            }
        }
    }
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        let left = self.containers();
        for id in &left {
            match self.store {
                Store::Docker => self.run(&["rm", "--force", id]),
                Store::Apple => self.run(&["delete", "--force", id]),
            };
        }
        for tag in &self.tags {
            match self.store {
                Store::Docker => {
                    self.run(&["image", "rm", tag]);
                }
                Store::Apple => {
                    awman_test_support::apple_image::delete_and_verify(self.sandbox, &self.cli, tag)
                }
            }
        }
        if !std::thread::panicking() {
            assert!(left.is_empty(), "awman left containers behind: {left:?}");
        }
    }
}

/// One repository with aw set up, on the runtime `sandbox` was granted.
pub struct World<'a> {
    sandbox: &'a TestSandbox,
    exe: &'a Path,
    pub repo: PathBuf,
    log: PathBuf,
    /// Mounted read-only at `/journey`.
    scripts: PathBuf,
}

/// Files the container's user may write, whatever its uid.
fn open_to_guest(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777)).unwrap();
    }
}

impl<'a> World<'a> {
    /// Write the host setup and the repository. `runtime` is the
    /// `runtime` object of the global configuration.
    pub fn new(
        sandbox: &'a TestSandbox,
        exe: &'a Path,
        project_recipe: &str,
        runtime: Value,
    ) -> Self {
        let pins = release_pins();
        let scripts = sandbox.root().join("journey");
        std::fs::create_dir_all(&scripts).unwrap();
        for name in ["aw", "model.pl"] {
            std::fs::copy(Path::new(JOURNEY).join(name), scripts.join(name)).unwrap();
        }
        let log = sandbox.root().join("journey-log");
        open_to_guest(&log);
        let manifests = sandbox.home().join(".aw/manifests");
        std::fs::create_dir_all(&manifests).unwrap();
        let (text, lock) = manifest(&pins);
        std::fs::write(manifests.join("default.toml"), text).unwrap();
        std::fs::write(manifests.join("default.lock"), lock).unwrap();
        std::fs::write(
            sandbox.awman_home().join("config.json"),
            json!({"runtime": runtime,
                "agents": {"default": "aw", "auth": {"refresh": {"enabled": false}}}})
            .to_string(),
        )
        .unwrap();
        // A name of its own, so that image tags never meet a developer's.
        let name = format!(
            "aw-journey-{}",
            sandbox
                .root()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_lowercase()
        );
        let repo = RepoBuilder::new(sandbox, &name)
            .file("notes.txt", "sentinel-from-the-workspace\n")
            .file("Dockerfile.dev", project_recipe)
            .init()
            .path()
            .to_path_buf();
        open_to_guest(&repo);
        std::fs::create_dir_all(repo.join(".awman")).unwrap();
        std::fs::write(
            repo.join(".awman/Dockerfile.aw"),
            recipe(&awman::data::image_tags::project_image_tag(&repo)),
        )
        .unwrap();
        std::fs::write(
            repo.join(".awman/config.json"),
            json!({"overlays": [
                format!("dir({}:/journey:ro)", scripts.display()),
                format!("dir({}:/journey-log:rw)", log.display()),
                "context(repo:rw)",
            ]})
            .to_string(),
        )
        .unwrap();
        Self {
            sandbox,
            exe,
            repo,
            log,
            scripts,
        }
    }

    /// The image tags `ready` builds for this repository, agent first.
    pub fn tags(&self) -> [String; 2] {
        [
            awman::data::image_tags::agent_image_tag(&self.repo, "aw"),
            awman::data::image_tags::project_image_tag(&self.repo),
        ]
    }

    pub fn awman(&self, args: &[&str]) -> OwnedCommand {
        self.sandbox
            .command(self.exe)
            .label("awman")
            .current_dir(&self.repo)
            .env("NO_COLOR", "1")
            .args(args.iter().copied())
    }

    /// Prepare the images as a user does, without the host check.
    pub fn ready(&self, limit: Duration) {
        self.awman(&["ready", "--prepare-only", "--agent", "aw", "--json"])
            .deadline(limit)
            .run()
            .assert_success();
    }

    fn one_shot(&self, extra: &[&str], prompt: &str) -> Output {
        let mut args = vec!["exec", "prompt", "-n", "--agent", "aw"];
        args.extend(extra);
        args.push(prompt);
        self.awman(&args).run()
    }

    fn terminal(&self, args: &[&str]) -> PtyChild {
        self.sandbox
            .pty_command(self.exe)
            .label("awman aw")
            .current_dir(&self.repo)
            .env("NO_COLOR", "1")
            .env("TERM", "xterm")
            .size(50, 200)
            .args(args.iter().copied())
            .spawn()
    }

    /// Every request aw sent to the model, oldest first.
    fn requests(&self) -> Vec<String> {
        let mut files: Vec<_> = std::fs::read_dir(&self.log)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        files
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    /// Text, tools, awman's own directory and a workspace that is read-only,
    /// each in a fresh container.
    pub fn one_shot_journey(&self) {
        let out = self.one_shot(&[], "JOURNEY SAY one-shot");
        out.assert_success();
        assert_eq!(out.stdout_text().trim(), "JOURNEY-SAID-one-shot", "{out:?}");

        let out = self.one_shot(&["--yolo"], "JOURNEY READ notes.txt");
        out.assert_success();
        let sent = self.requests().pop().unwrap();
        assert!(sent.contains("sentinel-from-the-workspace"), "{sent}");

        self.one_shot(&["--yolo"], "JOURNEY WRITE written.txt by-the-file-tool")
            .assert_success();
        self.one_shot(&["--yolo"], "JOURNEY SHELL printf by-the-shell > shell.txt")
            .assert_success();
        let read = |name: &str| std::fs::read_to_string(self.repo.join(name)).unwrap();
        assert_eq!(read("written.txt"), "by-the-file-tool");
        assert_eq!(read("shell.txt"), "by-the-shell");

        // Outside the workspace, aw may write only where --add-dir points.
        for (path, allowed) in [
            ("/awman/context/repo/extra.txt", true),
            ("/journey-log/extra.txt", false),
        ] {
            self.one_shot(
                &["--yolo"],
                &format!("JOURNEY WRITE {path} additional-directory"),
            )
            .assert_success();
            let out = self.one_shot(&["--yolo"], &format!("JOURNEY READ {path}"));
            out.assert_success();
            let sent = self.requests().pop().unwrap();
            let result = sent.rsplit("\"tool\"").next().unwrap();
            assert_eq!(result.contains("additional-directory"), allowed, "{sent}");
        }
        assert!(!self.log.join("extra.txt").exists());

        // Without approval a one-shot run has nobody to ask, so no tool runs.
        let _ = self.one_shot(&[], "JOURNEY WRITE unasked.txt no");
        assert!(!self.repo.join("unasked.txt").exists());

        // The mount decides, whatever the manifest and --yolo allow.
        for prompt in [
            "JOURNEY WRITE blocked.txt no",
            "JOURNEY SHELL printf no > blocked.txt",
        ] {
            let before = self.requests().len();
            self.one_shot(&["--yolo", "--read-only-workspace"], prompt);
            assert!(!self.repo.join("blocked.txt").exists(), "{prompt}");
            assert!(
                self.requests().len() >= before + 2,
                "{prompt}: the refusal must reach the model as the tool's result"
            );
        }

        // aw's own usage error, unmodified, with its exit code.
        let config = self.repo.join(".awman/config.json");
        let saved = std::fs::read_to_string(&config).unwrap();
        let mut flagged: Value = serde_json::from_str(&saved).unwrap();
        flagged["agents"] = json!({"flags": {"aw": ["--no-such-flag"]}});
        std::fs::write(&config, flagged.to_string()).unwrap();
        let out = self.one_shot(&[], "JOURNEY SAY never");
        assert_eq!(out.exit, Exit::Code(2), "{out:?}");
        assert!(out.stderr_text().contains("AW0500"), "{out:?}");
        std::fs::write(&config, saved).unwrap();
    }

    /// A seeded chat: follow-up, refused and allowed tools, a cancelled turn.
    pub fn interactive_journey(&self) {
        let mut chat = Dialogue {
            aw: self.terminal(&["exec", "prompt", "--agent", "aw", "JOURNEY SAY seeded"]),
            at: 0,
        };
        chat.expect("JOURNEY-SAID-seeded");
        chat.say("JOURNEY SAY follow-up");
        chat.expect("JOURNEY-SAID-follow-up");

        chat.say("JOURNEY SHELL printf refused > refused.txt");
        chat.answer("Allow shell", "n");
        chat.expect("JOURNEY-TOOL-DONE");
        assert!(!self.repo.join("refused.txt").exists());
        chat.say("JOURNEY SHELL printf allowed > allowed.txt");
        chat.answer("Allow shell", "y");
        chat.expect("JOURNEY-TOOL-DONE");
        chat.say("JOURNEY WRITE edited.txt approved-edit");
        chat.answer("Allow write_file", "y");
        chat.expect("JOURNEY-TOOL-DONE");
        for (name, text) in [("allowed.txt", "allowed"), ("edited.txt", "approved-edit")] {
            assert_eq!(std::fs::read_to_string(self.repo.join(name)).unwrap(), text);
        }

        chat.say("JOURNEY SLOW unfinished");
        chat.expect("JOURNEY-SAID-unfinished");
        chat.aw.write_all(b"\x03");
        chat.expect("interrupted");
        // Cancelling the turn ends neither aw nor its container.
        chat.say("JOURNEY SAY still-here");
        chat.expect("JOURNEY-SAID-still-here");
        chat.leave();
    }

    /// A settings profile carries a conversation into a new container, and
    /// only the conversation named by its exact ID, without the
    /// approvals given in it.
    pub fn resume_journey(&self) {
        let profile = ["--settings-profile", "journey"];
        // Options come before the prompt.
        let mut args = vec!["exec", "prompt", "--agent", "aw"];
        args.extend(profile);
        args.push("JOURNEY SAY remembered");
        let mut chat = Dialogue {
            aw: self.terminal(&args),
            at: 0,
        };
        chat.expect("JOURNEY-SAID-remembered");
        // The broadest approval a user can give, for this conversation only.
        chat.say("JOURNEY SHELL printf always > first.txt");
        chat.answer("Allow shell", "a");
        chat.expect("press Enter to confirm");
        chat.aw.write_all(b"\r");
        chat.expect("JOURNEY-TOOL-DONE");
        assert!(self.repo.join("first.txt").exists());
        // aw names the session it leaves; that line is where a user has it from.
        let last = chat.leave();
        let id = last_uuid(&last).unwrap_or_else(|| panic!("aw named no session: {last}"));
        self.one_kept_session();
        let before = self.requests().len();
        let mut args = vec!["chat", "--agent", "aw", "--agent-session", &id];
        args.extend(profile);
        let mut chat = Dialogue {
            aw: self.terminal(&args),
            at: 0,
        };
        chat.expect(&format!("resumed session {id}"));
        chat.say("JOURNEY SAY again");
        chat.expect("JOURNEY-SAID-again");
        chat.say("JOURNEY SHELL printf always > second.txt");
        chat.answer("Allow shell", "n");
        chat.expect("JOURNEY-TOOL-DONE");
        assert!(!self.repo.join("second.txt").exists());
        chat.leave();
        let sent = self.requests().split_off(before);
        // One request for the text, two around the refused command.
        assert_eq!(sent.len(), 3, "resuming must not repeat the first task");
        assert!(sent[0].contains("JOURNEY-SAID-remembered"), "{}", sent[0]);
        self.one_kept_session();
    }

    /// Setup that the repository brings is used only as its owner read it:
    /// aw accepts awman's approval record without a second question, an edit by
    /// anyone needs a new review, and `--yolo` never widens a manifest.
    pub fn reviewed_workspace_journey(&self) {
        for name in ["aw.toml", "aw.lock"] {
            let host = name.replace("aw.", "default.");
            std::fs::copy(
                self.sandbox.home().join(".aw/manifests").join(host),
                self.repo.join(name),
            )
            .unwrap();
        }
        let refused = || {
            let before = self.requests().len();
            let out = self.one_shot(&["--yolo"], "JOURNEY SAY never");
            assert_eq!(out.exit, Exit::Code(2), "{out:?}");
            assert!(
                out.stderr_text().contains("awman ready --agent aw"),
                "{out:?}"
            );
            assert_eq!(self.requests().len(), before, "aw ran unreviewed setup");
        };
        refused();
        let mut chat = Dialogue {
            aw: self.terminal(&["exec", "prompt", "--agent", "aw", "JOURNEY SAY reviewed"]),
            at: 0,
        };
        chat.expect("Approve aw manifest");
        chat.expect("Approve these inputs");
        chat.aw.write_all(b"y\r");
        chat.expect("JOURNEY-SAID-reviewed");
        chat.leave();

        let manifest = self.repo.join("aw.toml");
        let approved = std::fs::read(&manifest).unwrap();

        // The manifest is replaced after awman's last check, while the
        // container starts (`/journey/aw` does it, just before aw). The
        // approval record no longer matches, so aw refuses on its own and
        // never calls the model.
        let swap = self.scripts.join("replace-manifest");
        // aw compares what a manifest grants, not its bytes, so the
        // replacement widens the model hook's network access.
        let granted = "\"127.0.0.1:18791\"";
        let text = String::from_utf8(approved.clone()).unwrap();
        assert_eq!(text.matches(granted).count(), 1, "{text}");
        let replaced = text
            .replace(granted, "\"127.0.0.1:18791\", \"replaced.invalid:443\"")
            .into_bytes();
        assert_ne!(replaced, approved);
        std::fs::write(&swap, &replaced).unwrap();
        let before = self.requests().len();
        let out = self.one_shot(&["--yolo"], "JOURNEY SAY never");
        std::fs::remove_file(&swap).unwrap();
        assert_eq!(out.exit, Exit::Code(2), "{out:?}");
        assert!(out.stderr_text().contains("AW0152"), "{out:?}");
        assert_eq!(std::fs::read(&manifest).unwrap(), replaced, "{out:?}");
        assert_eq!(
            self.requests().len(),
            before,
            "aw called the model with a manifest nobody approved"
        );
        std::fs::write(&manifest, &approved).unwrap();

        self.one_shot(&["--yolo"], "JOURNEY WIDEN tools-fs")
            .assert_success();
        assert!(
            self.requests()
                .pop()
                .unwrap()
                .contains("Nobody is at the terminal"),
            "aw must say why it did not widen the manifest"
        );
        assert_eq!(std::fs::read(&manifest).unwrap(), approved);

        // The agent may edit the file; that is not a review.
        self.one_shot(&["--yolo"], "JOURNEY SHELL echo '# edited' >> aw.toml")
            .assert_success();
        assert_ne!(std::fs::read(&manifest).unwrap(), approved);
        refused();
    }

    /// The profile holds one conversation: resuming did not fork it.
    fn one_kept_session(&self) {
        let out = self
            .awman(&["agents", "profile", "list", "--agent", "aw", "--json"])
            .run();
        out.assert_success();
        let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(listed["profiles"][0]["native_session_count"], 1, "{listed}");
    }
}

/// The last session ID aw printed, whatever surrounds it.
fn last_uuid(text: &str) -> Option<String> {
    let id = |w: &&[u8]| {
        w.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
        })
    };
    let found = text.as_bytes().windows(36).rev().find(id)?;
    String::from_utf8(found.to_vec()).ok()
}

/// aw at a terminal, read in order.
struct Dialogue {
    aw: PtyChild,
    at: usize,
}

impl Dialogue {
    fn expect(&mut self, text: &str) {
        self.at = self
            .aw
            .wait_after(self.at, text, TURN)
            .unwrap_or_else(|e| panic!("{e}"));
    }
    /// Type a message once aw reads one.
    fn say(&mut self, text: &str) {
        self.expect(PROMPT);
        self.aw.write_all(format!("{text}\r").as_bytes());
    }
    /// Answer a question once it reads keys. aw writes nothing more when its
    /// input row was not open yet, and then the key is safe at once.
    fn answer(&mut self, question: &str, key: &str) {
        self.expect(question);
        if let Ok(at) = self.aw.wait_after(self.at, ASKING, Duration::from_secs(2)) {
            self.at = at;
        }
        self.aw.write_all(key.as_bytes());
    }
    fn leave(mut self) -> String {
        self.expect(PROMPT);
        self.aw.write_all(b"\x04");
        let exit = self.aw.wait(TURN);
        assert_eq!(exit, Exit::Code(0), "{}", self.aw.output_so_far());
        self.aw.output_so_far()
    }
}
