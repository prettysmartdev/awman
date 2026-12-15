//! Image tag and repo-hash helpers — Layer 0.
//!
//! Pure functions used by `AgentEngine` and `ContainerRuntime` to derive
//! deterministic image tags from a git-root path. Layer 0 owns this so both
//! engines can share the same algorithm without one calling the other.

use std::path::Path;

use crate::data::fs::hash::sha256_hex;
use crate::data::image_inputs::{InputsHash, RepoKey};

/// 8-hex-char SHA-256 prefix of the canonicalized git-root path. Used as a
/// stable identifier for per-repo image tags and per-repo state filenames.
pub fn repo_hash(git_root: &Path) -> String {
    let canon = std::fs::canonicalize(git_root)
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| git_root.to_string_lossy().to_string());
    sha256_hex(&canon).chars().take(8).collect()
}

/// Project (base) image tag: `awman-<stem>:latest` where `<stem>` is the
/// repo folder name, or `squad-<task-slug>` for a squad task workspace (see
/// [`image_stem`]).
///
/// Falls back to `awman-repo:latest` when the git-root has no file_name() (root `/`).
pub fn project_image_tag(git_root: &Path) -> String {
    format!("awman-{}:latest", image_stem(git_root))
}

/// Per-agent image tag: `awman-<stem>-<component>:latest` (same stem rules as
/// [`project_image_tag`], component from [`agent_image_component`]).
pub fn agent_image_tag(git_root: &Path, agent: &str) -> String {
    format!(
        "awman-{}-{}:latest",
        image_stem(git_root),
        agent_image_component(agent)
    )
}

/// Longest agent component of any image reference.
pub const AGENT_IMAGE_COMPONENT_MAX: usize = 64;

/// Hex digits of the name hash in a hashed agent component.
const AGENT_IMAGE_HASH_HEX: usize = 12;

/// The part of an image reference that names `agent`. Every reference awman
/// derives for an agent (local, project-owned and leased) uses it.
///
/// A name that is already a valid repository-name component, has no `.` and
/// is at most [`AGENT_IMAGE_COMPONENT_MAX`] characters is used unchanged.
/// Any other name becomes `<stem>.<hash>`: the sanitized name, shortened,
/// and the first 12 hex digits of the SHA-256 of the original name. So names
/// that sanitize alike (`pi`, `pi-`, `pi_`) stay distinct. A validated agent
/// name has no `.`, so a hashed component never equals an unchanged one.
pub fn agent_image_component(agent: &str) -> String {
    let mut stem = sanitize_image_name(agent);
    let exact = !agent.is_empty()
        && agent.len() <= AGENT_IMAGE_COMPONENT_MAX
        && !agent.contains('.')
        && stem == agent;
    if exact {
        return stem;
    }
    // `sanitize_image_name` returns ASCII, so bytes are characters.
    stem.truncate(AGENT_IMAGE_COMPONENT_MAX - 1 - AGENT_IMAGE_HASH_HEX);
    while stem.ends_with(['.', '_', '-']) {
        stem.pop();
    }
    if stem.is_empty() {
        stem.push_str("agent");
    }
    let hash = &sha256_hex(agent)[..AGENT_IMAGE_HASH_HEX];
    format!("{stem}.{hash}")
}

/// Content-keyed project image tag for leases (WI 0163):
/// `awman-<repo key>-<inputs hash>:latest`, where `<repo key>` is
/// [`RepoKey::tag_component`] (at most 49 characters) and `<inputs hash>` is
/// [`InputsHash::short`] (16 hex digits). Independent of the lease clone's
/// folder, so every lease of one repository and Dockerfile shares the tag.
pub fn lease_project_image_tag(repo: &RepoKey, inputs: &InputsHash) -> String {
    format!("{}:latest", lease_name(repo, inputs))
}

/// Content-keyed agent image tag for leases:
/// `awman-<repo key>-<agent inputs hash>-<component>:latest`. `inputs` is the
/// agent image's own hash ([`crate::data::image_inputs::agent_inputs_hash`]),
/// which covers the project image id, so a new project image gives a new
/// agent tag. The component is [`agent_image_component`], so a leased and a
/// local image name an agent the same way; the whole name stays far below the
/// 255-character reference limit.
pub fn lease_agent_image_tag(repo: &RepoKey, inputs: &InputsHash, agent: &str) -> String {
    format!(
        "{}-{}:latest",
        lease_name(repo, inputs),
        agent_image_component(agent)
    )
}

fn lease_name(repo: &RepoKey, inputs: &InputsHash) -> String {
    let mut hash = inputs.short();
    if hash.is_empty() {
        // A label value with no hex digits; still give a stable name.
        hash = sha256_hex(inputs.as_str()).chars().take(16).collect();
    }
    format!("awman-{}-{hash}", repo.tag_component())
}

/// The naming stem images for `git_root` are tagged with.
///
/// Ordinarily the root's folder name. A squad default task workspace is the
/// exception: every task's durable workspace is a directory literally named
/// `workspace` (`…/tasks/<slug>/workspace`), so folder-derived tags would
/// collapse every task onto one `awman-workspace:latest` family and the
/// tasks would clobber each other's images. Those roots use
/// `squad-<task-slug>` instead, so the task's unique slug is part of every
/// image name squad builds.
fn image_stem(git_root: &Path) -> String {
    if let Some(slug) = squad_task_slug(git_root) {
        return format!("squad-{slug}");
    }
    let folder = git_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let stem = sanitize_image_name(folder);
    if stem.is_empty() {
        "repo".to_string()
    } else {
        stem
    }
}

/// Coerce a folder name into a valid OCI repository name component
/// (`[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`). Docker and Apple containers both
/// reject anything else — e.g. `MeshCore` must become `meshcore`.
///
/// Uppercase is lowered; any other disallowed character becomes `-`. A run
/// of separators is kept when it is already valid (`.`, `_`, `__`, or only
/// hyphens) and collapsed to a single `-` otherwise. Leading and trailing
/// separators are dropped, so the result may be empty.
pub(crate) fn sanitize_image_name(name: &str) -> String {
    let is_sep = |c: char| matches!(c, '.' | '_' | '-');
    let mapped: String = name
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || is_sep(c) {
                c
            } else {
                '-'
            }
        })
        .collect();

    let mut out = String::with_capacity(mapped.len());
    let mut sep_run = String::new();
    for c in mapped.chars() {
        if is_sep(c) {
            sep_run.push(c);
            continue;
        }
        if !sep_run.is_empty() && !out.is_empty() {
            let valid =
                matches!(sep_run.as_str(), "." | "_" | "__") || sep_run.chars().all(|s| s == '-');
            out.push_str(if valid { &sep_run } else { "-" });
        }
        sep_run.clear();
        out.push(c);
    }
    out
}

/// The task slug when `git_root` is a squad task workspace — a path ending in
/// `tasks/<slug>/workspace` whose `<slug>` is a valid task slug (lowercase
/// alphanumerics and interior hyphens, the charset task creation enforces).
/// Structural, not env-dependent: the squad root itself is relocatable via
/// `AWMAN_SQUAD_ROOT`, so only the fixed trailing layout identifies it.
fn squad_task_slug(git_root: &Path) -> Option<String> {
    let mut components = git_root.components().rev();
    let leaf = components.next()?.as_os_str().to_str()?;
    let slug = components.next()?.as_os_str().to_str()?;
    let tasks = components.next()?.as_os_str().to_str()?;
    if leaf != crate::data::checkout_paths::SQUAD_WORKSPACE_LEAF || tasks != "tasks" {
        return None;
    }
    let is_lower_alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let valid = !slug.is_empty()
        && slug.chars().all(|c| is_lower_alnum(c) || c == '-')
        && is_lower_alnum(slug.chars().next()?)
        && is_lower_alnum(slug.chars().next_back()?);
    valid.then(|| slug.to_string())
}

/// Project-owned resource families use the pinned identity, never editable file inference.
pub fn setup_project_image_tag(root: &crate::data::project::SetupRoot) -> String {
    match root {
        crate::data::project::SetupRoot::Repo { root } => project_image_tag(root),
        crate::data::project::SetupRoot::Project {
            project_id,
            dir_name,
            ..
        } => format!("awman-project-{}-{}:latest", dir_name, project_id.short()),
    }
}
pub fn setup_agent_image_tag(root: &crate::data::project::SetupRoot, agent: &str) -> String {
    match root {
        crate::data::project::SetupRoot::Repo { root } => agent_image_tag(root, agent),
        crate::data::project::SetupRoot::Project {
            project_id,
            dir_name,
            ..
        } => format!(
            "awman-project-{}-{}-{}:latest",
            dir_name,
            project_id.short(),
            agent_image_component(agent)
        ),
    }
}

#[cfg(test)]
mod lease_tag_tests {
    use super::*;
    use crate::data::image_inputs::{agent_inputs_hash, imported_inputs_hash};

    fn valid_name(name: &str) -> bool {
        let repo = name.strip_suffix(":latest").expect("latest tag");
        repo.len() <= 255
            && repo
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
    }

    #[test]
    fn lease_tags_key_on_repository_and_inputs_not_the_clone_folder() {
        let repo = RepoKey::from_remote_url("https://tok@github.com/Org/Repo.git").unwrap();
        let inputs = agent_inputs_hash(b"FROM x", "sha256:1");
        let project = lease_project_image_tag(&repo, &inputs);
        assert!(
            project.starts_with("awman-github.com-org-repo-"),
            "{project}"
        );
        assert!(project.ends_with(&format!("-{}:latest", inputs.short())));
        assert!(!project.contains("tok"));
        let agent = lease_agent_image_tag(&repo, &inputs, "Claude Code");
        assert!(
            agent.ends_with("-claude-code.246ef8c1130d:latest"),
            "{agent}"
        );
        assert!(valid_name(&project) && valid_name(&agent));
        let other = agent_inputs_hash(b"FROM y", "sha256:1");
        assert_ne!(project, lease_project_image_tag(&repo, &other));
    }

    #[test]
    fn lease_tags_stay_valid_for_long_names_and_digest_hashes() {
        let repo = RepoKey::from_remote_url(&format!("https://h/{}", "x".repeat(300))).unwrap();
        let inputs = imported_inputs_hash("sha256:0123456789abcdef0123");
        let tag = lease_agent_image_tag(&repo, &inputs, &"a".repeat(200));
        assert!(valid_name(&tag), "{tag}");
        assert!(tag.contains("-0123456789abcdef-"));
        assert!(lease_agent_image_tag(&repo, &inputs, "!!").ends_with("-agent.233d26e97f64:latest"));
    }
}

#[cfg(test)]
mod agent_reference_tests {
    use super::*;
    use crate::data::project::{ProjectDirName, ProjectId, SetupRoot};
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`, the OCI repository-name component.
    fn is_oci_component(value: &str) -> bool {
        let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        value.starts_with(alnum)
            && value.ends_with(alnum)
            && value
                .split(alnum)
                .filter(|run| !run.is_empty())
                .all(|run| matches!(run, "." | "_" | "__") || run.chars().all(|c| c == '-'))
    }

    fn assert_oci_reference(reference: &str) {
        let name = reference.strip_suffix(":latest").expect("latest tag");
        assert!(name.len() <= 255, "{reference}");
        assert!(is_oci_component(name), "{reference}");
    }

    fn project_root(id: &ProjectId, dir_name: &str) -> SetupRoot {
        SetupRoot::Project {
            project_id: *id,
            dir_name: ProjectDirName::parse(dir_name).unwrap(),
            root: PathBuf::from("/nonexistent/project"),
        }
    }

    /// The primary-repository and project-owned references for `agent`.
    fn references(agent: &str) -> [String; 2] {
        let repo = SetupRoot::Repo {
            root: PathBuf::from("/nonexistent/api"),
        };
        [
            setup_agent_image_tag(&repo, agent),
            setup_agent_image_tag(&project_root(&ProjectId::new(), &"p".repeat(63)), agent),
        ]
    }

    #[test]
    fn components_follow_the_naming_rule() {
        let long = "a".repeat(70);
        let long_component = format!("{}.6bd5e5034855", "a".repeat(51));
        let triple = format!("a-b.{}", &sha256_hex("a___b")[..12]);
        let max = "a".repeat(64);
        for (agent, expected) in [
            ("pi", "pi"),
            ("claude", "claude"),
            ("opencode-v2", "opencode-v2"),
            ("my_agent", "my_agent"),
            ("a__b", "a__b"),
            ("a--b", "a--b"),
            (max.as_str(), max.as_str()),
            ("pi-", "pi.c5ad6cc121a4"),
            ("pi_", "pi.506de54180f4"),
            ("pi-_x", "pi-x.3e80caa3a27d"),
            ("Claude Code", "claude-code.246ef8c1130d"),
            ("!!", "agent.233d26e97f64"),
            (long.as_str(), long_component.as_str()),
            ("a___b", triple.as_str()),
        ] {
            let component = agent_image_component(agent);
            assert_eq!(component, expected, "{agent:?}");
            assert!(is_oci_component(&component), "{component}");
            for reference in references(agent) {
                assert_oci_reference(&reference);
            }
        }
        // A `.` never passes through unchanged: it marks a hashed component.
        assert_ne!(agent_image_component("pi.c5ad6cc121a4"), "pi.c5ad6cc121a4");
    }

    #[test]
    fn trailing_separator_names_get_distinct_references_in_both_columns() {
        let root = Path::new("/nonexistent/api");
        let id = ProjectId::new();
        let project = project_root(&id, "shop");
        for (agent, component) in [
            ("pi", "pi"),
            ("pi-", "pi.c5ad6cc121a4"),
            ("pi_", "pi.506de54180f4"),
        ] {
            assert_eq!(
                agent_image_tag(root, agent),
                format!("awman-api-{component}:latest")
            );
            assert_eq!(
                setup_agent_image_tag(&project, agent),
                format!("awman-project-shop-{}-{component}:latest", id.short())
            );
        }
    }

    #[test]
    fn long_names_keep_the_identity_of_the_whole_name() {
        let first = format!("{}x", "a".repeat(80));
        let second = format!("{}y", "a".repeat(80));
        assert_ne!(
            agent_image_component(&first),
            agent_image_component(&second)
        );
        // Truncation lands on a separator: it is trimmed, not doubled.
        let cut_on_separator = format!("{}-{}", "a".repeat(50), "b".repeat(30));
        let component = agent_image_component(&cut_on_separator);
        assert!(component.starts_with(&format!("{}.", "a".repeat(50))));
        assert!(is_oci_component(&component), "{component}");
    }

    #[test]
    fn lease_and_local_references_share_the_component() {
        let repo = RepoKey::from_remote_url(&format!("https://h/{}", "x".repeat(300))).unwrap();
        let inputs = crate::data::image_inputs::agent_inputs_hash(b"FROM x", "sha256:1");
        for agent in ["pi", "pi-", "pi_", &"a".repeat(64), &"A".repeat(64)] {
            let tag = lease_agent_image_tag(&repo, &inputs, agent);
            assert!(
                tag.ends_with(&format!("-{}:latest", agent_image_component(agent))),
                "{tag}"
            );
            assert_oci_reference(&tag);
        }
    }

    proptest! {
        #[test]
        fn validated_names_give_valid_distinct_components(
            // A small alphabet, so separator-only differences are generated often.
            names in proptest::collection::btree_set("[a-z0-9][ab0_-]{0,63}", 1..40),
        ) {
            let mut seen = BTreeMap::new();
            for name in names {
                let component = agent_image_component(&name);
                prop_assert!(component.len() <= AGENT_IMAGE_COMPONENT_MAX);
                prop_assert!(is_oci_component(&component), "{}", component);
                for reference in references(&name) {
                    assert_oci_reference(&reference);
                }
                prop_assert_eq!(seen.insert(component, name), None);
            }
        }

        #[test]
        fn any_name_gives_a_valid_component(name in any::<String>()) {
            let component = agent_image_component(&name);
            prop_assert!(component.len() <= AGENT_IMAGE_COMPONENT_MAX);
            prop_assert!(is_oci_component(&component), "{}", component);
        }
    }
}
