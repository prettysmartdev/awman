//! Repository checkout naming and paths — Layer 0.
//!
//! Resolves `~/.awman/worktrees/<dirname>-<hash8>/...` paths and the
//! deterministic branch names that go with them. Pure path computation — no
//! git invocation and no canonicalization (that's `GitEngine`): the caller
//! passes the canonical git root.

use std::path::{Path, PathBuf};

use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;

mod naming;
pub mod teardown;
pub use naming::*;

fn ascii_component(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// A generated filename/ref component. Preserve ordinary names; escape unsafe
/// input and bound its length, retaining an identity hash whenever it changes.
/// Explicit user-selected branches and paths must be validated, not rewritten.
fn generated_component(name: &str) -> String {
    let mut safe = ascii_component(name);
    if safe.len() > 200 {
        safe.truncate(180);
    }
    while safe.contains("..") {
        safe = safe.replace("..", "--");
    }
    safe = safe.trim_matches('.').to_string();
    if safe.ends_with(".lock") {
        safe.push('-');
    }
    // Windows device names are invalid even with an extension.
    let stem = safe.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
    {
        safe.insert_str(0, "repo-");
    }
    if safe.is_empty() {
        safe.push_str("repo");
    }
    if safe != name {
        safe.truncate(180);
        safe.push('-');
        safe.push_str(&sha256_hex(name.as_bytes())[..8]);
    }
    safe
}

/// A workflow's logical name, before the shared branch/path encoding.
pub fn workflow_name_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("workflow")
        .to_string()
}

/// Private cache ref for a PR head; `remote` has passed Git remote validation.
pub fn pull_request_cache_ref(remote: &str, number: u32) -> String {
    format!("refs/awman/pull-heads/{remote}/{number}")
}

/// Default clone directory for URL, SCP-style and local repository sources.
/// Transport overrides do not change the logical source's directory name.
pub fn repo_folder_from_url(url: &str) -> String {
    let source = url.trim().trim_end_matches(['/', '\\']);
    let leaf = source.rsplit(['/', '\\', ':']).next().unwrap_or("");
    let name = leaf.strip_suffix(".git").unwrap_or(leaf);
    if name.is_empty() || name == "." || name == ".." {
        "repo".into()
    } else {
        generated_component(name)
    }
}

/// An explicit workflow `into` is a path, not a generated name: preserve it.
pub fn clone_target_dir(url: &str, into: Option<&str>) -> String {
    into.map(str::to_string)
        .unwrap_or_else(|| repo_folder_from_url(url))
}

/// A remote session's clone under its private session directory.
pub fn clone_path(base: &Path, url: &str) -> PathBuf {
    base.join(repo_folder_from_url(url))
}

/// Pulled leases have their own lifetime and namespace, not URL-based names.
pub fn leases_dir(work_root: &Path) -> PathBuf {
    work_root.join("leases")
}

/// `<work_root>/leases/<lease_id>/`.
pub fn lease_dir(work_root: &Path, lease: &crate::data::ids::LeaseId) -> PathBuf {
    leases_dir(work_root).join(lease.as_str())
}

/// Persistent squad workspace under an already-validated task directory.
pub fn squad_workspace_path(task_dir: &Path) -> PathBuf {
    task_dir.join(SQUAD_WORKSPACE_LEAF)
}

/// Shared with image identity recognition of squad workspace paths.
pub const SQUAD_WORKSPACE_LEAF: &str = "workspace";

/// `<dirname>-<hash8>`: dirname = last component of `git_root` (or `repo`),
/// hash8 = first 8 lowercase hex digits of SHA-256 over the path's
/// `to_string_lossy()` bytes. Two checkouts that share a directory name get
/// different keys. `git_root` must already be canonical.
pub fn repo_key(git_root: &Path) -> String {
    let hash = sha256_hex(git_root.to_string_lossy().as_bytes());
    format!("{}-{}", repo_dirname(git_root), &hash[..8])
}

/// Last path component of `git_root`, or `repo` when there is none.
fn repo_dirname(git_root: &Path) -> &str {
    git_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo")
}

/// Resolves worktree paths beneath `<HOME>/.awman/worktrees/<dirname>-<hash8>/`.
#[derive(Debug, Clone)]
pub struct WorktreePaths {
    home: PathBuf,
}

impl WorktreePaths {
    /// The existing ID-bearing storage parent; names never change its identity.
    pub fn repository_parent(&self, git_root: &Path) -> PathBuf {
        self.repo_dir(git_root)
    }

    /// Join one validated leaf. Layer 1 still checks the actual filesystem and
    /// full-path limits before creation (including symlinks/reparse points).
    pub fn leaf_path(&self, git_root: &Path, leaf: &WorktreeLeaf) -> PathBuf {
        self.repository_parent(git_root).join(leaf.as_str())
    }

    /// Resolve against the invoking instance, including when a daemon's
    /// own process has a different HOME.
    pub fn from_env(env: &crate::data::config::env::EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self::with_home(
            env.home_dir().ok_or(DataError::HomeNotFound)?,
        ))
    }
    /// Construct using the OS home dir. Returns `HomeNotFound` when no home is
    /// resolvable.
    pub fn from_home() -> Result<Self, DataError> {
        let home = dirs::home_dir().ok_or(DataError::HomeNotFound)?;
        Ok(Self { home })
    }

    /// Construct with an explicit home directory (mostly for tests).
    pub fn with_home(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// `~/.awman/worktrees/<dirname>-<hash8>/<name>/`, with `name` joined
    /// verbatim (no `wf-` prefix). The caller must pass one validated, normal
    /// path component; this layer does no validation.
    pub fn named(&self, git_root: &Path, name: &str) -> PathBuf {
        self.repo_dir(git_root).join(name)
    }

    /// `~/.awman/worktrees`: every repository's worktree parent.
    pub fn root(&self) -> PathBuf {
        self.home.join(".awman").join("worktrees")
    }

    /// `~/.awman/worktrees/<dirname>-<hash8>/`.
    fn repo_dir(&self, git_root: &Path) -> PathBuf {
        self.root().join(repo_key(git_root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn generated(
        policy: &NamingPolicy,
        purpose: NamingPurpose,
        identifier: Option<&str>,
        title: Option<&str>,
        label: Option<&str>,
        ordinal: Option<NameOrdinal>,
    ) -> GeneratedCheckoutName {
        generate_checkout_name(&NamingRequest {
            policy,
            purpose,
            identifier,
            title,
            label,
            ordinal,
        })
    }

    #[test]
    fn generated_names_follow_the_shared_examples() {
        use PartSeparator::{Dash as D, Underscore as U};
        use PrefixSeparator::{Dot, Slash};
        for (prefix, prefix_sep, part_sep, identifier, title, ordinal, branch, leaf) in [
            (
                "awman",
                Slash,
                D,
                "ENV-123",
                "Some issue name",
                None,
                "awman/ENV-123-some-issue-name",
                "awman-ENV-123-some-issue-name",
            ),
            (
                "awman",
                Slash,
                D,
                "ENV-123",
                "Some issue name",
                Some(2),
                "awman/ENV-123-some-issue-name-2",
                "awman-ENV-123-some-issue-name-2",
            ),
            (
                "connor",
                Dot,
                D,
                "ENG-123",
                "Some issue name",
                None,
                "connor.ENG-123-some-issue-name",
                "connor.ENG-123-some-issue-name",
            ),
            (
                "connor",
                Slash,
                U,
                "ENG-123",
                "Some issue name",
                None,
                "connor/ENG-123_some_issue_name",
                "connor_ENG-123_some_issue_name",
            ),
            (
                "",
                Slash,
                D,
                "ENV-123",
                "Some issue name",
                None,
                "ENV-123-some-issue-name",
                "ENV-123-some-issue-name",
            ),
            (
                "awman",
                Slash,
                D,
                "84",
                "Fix login timeout",
                None,
                "awman/84-fix-login-timeout",
                "awman-84-fix-login-timeout",
            ),
            (
                "awman",
                Slash,
                D,
                "0042",
                "💥",
                None,
                "awman/0042",
                "awman-0042",
            ),
            (
                "awman",
                Slash,
                D,
                "1c920b65-827f-4906-afca-a670f098a066",
                "",
                None,
                "awman/work-item",
                "awman-work-item",
            ),
        ] {
            let policy = NamingPolicy::new(prefix, prefix_sep, part_sep).unwrap();
            let name = generated(
                &policy,
                NamingPurpose::WorkItem,
                Some(identifier),
                Some(title),
                None,
                ordinal.and_then(NameOrdinal::new),
            );
            assert_eq!(name.branch.as_str(), branch);
            assert_eq!(name.leaf.as_str(), leaf);
        }
        let policy = NamingPolicy::default();
        for (purpose, title, label, ordinal, expected) in [
            (
                NamingPurpose::Workflow,
                None,
                Some("build-v2"),
                None,
                "awman/build-v2",
            ),
            (
                NamingPurpose::PullRequest { number: 12 },
                Some("Fix login"),
                None,
                None,
                "awman/pr-12-fix-login",
            ),
            (
                NamingPurpose::Session,
                None,
                None,
                NameOrdinal::new(3),
                "awman/session-3",
            ),
        ] {
            assert_eq!(
                generated(&policy, purpose, None, title, label, ordinal)
                    .branch
                    .as_str(),
                expected
            );
        }
    }

    #[test]
    fn metadata_selection_and_portable_fallbacks() {
        let policy = NamingPolicy::new("", PrefixSeparator::Slash, PartSeparator::Dash).unwrap();
        for (purpose, id, title, label, expected) in [
            (
                NamingPurpose::WorkItem,
                None,
                None,
                Some("ignored-workflow"),
                "work-item",
            ),
            (
                NamingPurpose::WorkItem,
                None,
                Some("  HTTP title!  "),
                None,
                "http-title",
            ),
            (
                NamingPurpose::WorkItem,
                Some(" #ENG-123 "),
                Some("  SOME... issue__name!! "),
                None,
                "ENG-123-some-issue-name",
            ),
            (
                NamingPurpose::WorkItem,
                Some("ABC_42.x"),
                Some("Café 🐱 中文 OK"),
                None,
                "ABC_42.x-caf-ok",
            ),
            (
                NamingPurpose::WorkItem,
                Some("remote-0123456789abcdef"),
                Some("💥 中文"),
                None,
                "work-item",
            ),
            (
                NamingPurpose::WorkItem,
                None,
                Some("  \n\t "),
                None,
                "work-item",
            ),
            (
                NamingPurpose::Workflow,
                Some("ignored"),
                Some("ignored"),
                None,
                "workflow",
            ),
            (
                NamingPurpose::Workflow,
                None,
                None,
                Some("../Build_v2.workflow"),
                "build-v2-workflow",
            ),
            (
                NamingPurpose::Session,
                None,
                None,
                Some("feature/fix-login"),
                "feature-fix-login",
            ),
            (
                NamingPurpose::WorkerRun,
                None,
                None,
                Some("Run build tests"),
                "run-build-tests",
            ),
            (NamingPurpose::WorkerRun, None, None, None, "work-item"),
            (
                NamingPurpose::WorkerRun,
                Some("42"),
                None,
                Some("ignored"),
                "42",
            ),
            (
                NamingPurpose::Workflow,
                None,
                None,
                Some("abcdef12-abcd-abcd-abcd-abcdefabcdef"),
                "workflow",
            ),
            (
                NamingPurpose::WorkItem,
                None,
                Some("Fix 0123456789abcdef bug"),
                None,
                "fix-bug",
            ),
            (
                NamingPurpose::WorkItem,
                Some("HEAD"),
                None,
                None,
                "work-item-HEAD",
            ),
            (
                NamingPurpose::WorkItem,
                None,
                Some("CON"),
                None,
                "work-item-con",
            ),
            (
                NamingPurpose::WorkItem,
                Some("NUL.txt"),
                None,
                None,
                "work-item-NUL.txt",
            ),
            (
                NamingPurpose::WorkItem,
                Some("thing.LOCK"),
                None,
                None,
                "thing",
            ),
        ] {
            let name = generated(&policy, purpose, id, title, label, None);
            assert_eq!(
                name.branch.as_str(),
                expected,
                "{purpose:?} {id:?} {title:?} {label:?}"
            );
            assert_eq!(name.leaf.as_str(), expected);
        }
        let dotted = NamingPolicy::new("", PrefixSeparator::Dot, PartSeparator::Dot).unwrap();
        for (title, expected) in [
            ("lock", "work.item"),
            ("file lock lock", "file"),
            ("con txt", "work.item.con.txt"),
            ("file...name", "file.name"),
        ] {
            assert_eq!(
                generated(
                    &dotted,
                    NamingPurpose::WorkItem,
                    None,
                    Some(title),
                    None,
                    None
                )
                .branch
                .as_str(),
                expected
            );
        }
        let label = workflow_name_from_path(Path::new("/workflow/build-v2.toml"));
        assert_eq!(
            generated(
                &policy,
                NamingPurpose::Workflow,
                None,
                None,
                Some(&label),
                None
            )
            .base,
            "build-v2"
        );
    }

    #[test]
    fn adversarial_metadata_composes_with_each_separator() {
        for prefix in ["", "awman", "team-/Owner", "A.b"] {
            for prefix_separator in PrefixSeparator::ALL {
                for part_separator in PartSeparator::ALL {
                    let policy = NamingPolicy::new(
                        prefix,
                        prefix_separator.parse().unwrap(),
                        part_separator.parse().unwrap(),
                    )
                    .unwrap();
                    for value in [
                        "HEAD",
                        "CON",
                        "CON.txt",
                        "COM1.txt",
                        "x.LOCK",
                        "x.lock.lock",
                        "../escape",
                        "@{bad}",
                        "💥",
                        "",
                        "a/b\\c",
                        "ENG_123.x",
                    ] {
                        let name = generated(
                            &policy,
                            NamingPurpose::WorkItem,
                            Some(value),
                            None,
                            None,
                            Some(NameOrdinal::FIRST),
                        );
                        assert!(BranchCandidate::parse(name.branch.as_str()).is_ok());
                        assert!(WorktreeLeaf::parse(name.leaf.as_str()).is_ok());
                        assert_eq!(leaf_for_branch(name.branch.as_str(), &policy), name.leaf);
                    }
                }
            }
        }
    }

    #[test]
    fn human_identifier_recognition() {
        for id in [
            "ENG-123",
            "84",
            "0042",
            " #84 ",
            "Ab_c.D-42",
            "abcdefABCDEF",
            "1234567890",
        ] {
            assert!(is_human_identifier(id), "{id}");
        }
        for id in [
            "",
            " ",
            "#",
            "##84",
            "ENG/123",
            "-123",
            "123-",
            "x..y",
            "x@{y",
            "💥",
            "12345678901",
            "remote-0123456789abcdef",
            "abcdefab-abcd-abcd-abcd-abcdefabcdef",
            "ABCDEFAB-ABCD-ABCD-ABCD-ABCDEFABCDEF",
            &"G".repeat(33),
        ] {
            assert!(!is_human_identifier(id), "{id}");
        }
    }

    #[test]
    fn policy_validation_and_serialization_preserve_admission() {
        for sep in PrefixSeparator::ALL {
            let parsed: PrefixSeparator = sep.parse().unwrap();
            assert_eq!(parsed.as_str(), sep);
            assert_eq!(serde_json::to_value(parsed).unwrap(), sep);
        }
        for sep in PartSeparator::ALL {
            let parsed: PartSeparator = sep.parse().unwrap();
            assert_eq!(parsed.as_str(), sep);
            assert_eq!(serde_json::to_value(parsed).unwrap(), sep);
        }
        assert!("/".parse::<PartSeparator>().is_err());
        assert!("!".parse::<PrefixSeparator>().is_err());
        for prefix in ["connor/", "connor.", "connor-", "connor_", "connor/._-"] {
            let err =
                NamingPolicy::new(prefix, PrefixSeparator::Slash, PartSeparator::Dash).unwrap_err();
            assert!(
                matches!(err, NamingPolicyError::PrefixEndsWithSeparator { ref trimmed, .. } if trimmed == "connor")
            );
            assert!(err
                .to_string()
                .contains("set the prefix separator separately"));
        }
        for prefix in [
            "..bad",
            "-bad",
            "/bad",
            "a//b",
            "a..b",
            "a/.b",
            "a/X.LOCK/b",
            "a b",
            "a\\b",
            "a@{b",
            "a\n",
            "é",
            "CON",
            "NUL.txt",
            "refs",
            "refs/team",
            &"a".repeat(41),
        ] {
            assert!(
                NamingPolicy::new(prefix, PrefixSeparator::Slash, PartSeparator::Dash).is_err(),
                "{prefix}"
            );
        }
        for prefix in ["", "team/Connor", "A_b.c-d", &"a".repeat(40)] {
            let policy =
                NamingPolicy::new(prefix, PrefixSeparator::Slash, PartSeparator::Dash).unwrap();
            let json = serde_json::to_value(&policy).unwrap();
            assert_eq!(json["prefix"], prefix);
            assert_eq!(json["prefixSeparator"], "/");
            assert_eq!(
                serde_json::from_value::<NamingPolicy>(json).unwrap(),
                policy
            );
        }
        assert_eq!(
            NamingPolicy::new("", PrefixSeparator::Dot, PartSeparator::Dot)
                .unwrap()
                .branch_prefix(),
            ""
        );
        assert!(serde_json::from_value::<NamingPolicy>(
            serde_json::json!({"prefix": "../escape", "prefixSeparator": "/", "partSeparator": "-"})
        )
        .is_err());
        assert!(serde_json::from_value::<BranchCandidate>(serde_json::json!("../escape")).is_err());
        assert!(serde_json::from_value::<WorktreeLeaf>(serde_json::json!("../escape")).is_err());
        assert_eq!(
            serde_json::to_value(BranchCandidate::parse("team/fix").unwrap()).unwrap(),
            "team/fix"
        );
        assert_eq!(
            serde_json::to_value(WorktreeLeaf::parse("team-fix").unwrap()).unwrap(),
            "team-fix"
        );
    }

    #[test]
    fn explicit_names_validate_without_rewriting() {
        for value in [
            "",
            "@",
            "HEAD",
            "-x",
            "/x",
            "x/",
            "x.",
            ".x",
            "x/.y",
            "x..y",
            "x//y",
            "x@{y",
            "x.lock",
            "x.LOCK/y",
            "refs/heads/x",
            "x y",
            "x\n",
            "x\u{85}",
            "x~y",
            "x^y",
            "x:y",
            "x?y",
            "x*y",
            "x[y",
            "x\\y",
            &"x".repeat(245),
        ] {
            assert!(BranchCandidate::parse(value).is_err(), "{value:?}");
        }
        for value in [
            "team/Fix-42",
            "foo_bar.x",
            "x/@",
            "head",
            "feature/a-b",
            &"x".repeat(244),
        ] {
            assert_eq!(BranchCandidate::parse(value).unwrap().as_str(), value);
        }
        for value in [
            "",
            ".",
            "..",
            "-x",
            ".x",
            "x.",
            "x ",
            "a/b",
            "a\\b",
            "a:b",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "x\0",
            "x\u{85}",
            "file.LOCK",
            "con",
            "NUL.txt",
            "COM1",
            "lpt9.ext",
            &"x".repeat(256),
        ] {
            assert!(WorktreeLeaf::parse(value).is_err(), "{value:?}");
        }
        for value in [
            "Team-ENG_42",
            "x y",
            "COM0",
            "LPT10",
            "my..file",
            &"x".repeat(255),
        ] {
            assert_eq!(WorktreeLeaf::parse(value).unwrap().as_str(), value);
        }
    }

    #[test]
    fn ordinal_budget_preserves_the_semantic_base_and_identifier() {
        assert!(NameOrdinal::new(0).is_none());
        assert!(NameOrdinal::new(1).is_none());
        assert!(NameOrdinal::new(1000).is_none());
        assert_eq!(NameOrdinal::FIRST.next().unwrap().get(), 3);
        assert!(NameOrdinal::new(999).unwrap().next().is_none());
        assert!(serde_json::from_str::<NameOrdinal>("1").is_err());
        assert_eq!(serde_json::to_value(NameOrdinal::FIRST).unwrap(), 2);
        let prefix = "p".repeat(40);
        let id = "G".repeat(32);
        let title = "whole words after the public identifier must be dropped first";
        let policy =
            NamingPolicy::new(&prefix, PrefixSeparator::Slash, PartSeparator::Dash).unwrap();
        let original = generated(
            &policy,
            NamingPurpose::WorkItem,
            Some(&id),
            Some(title),
            None,
            None,
        );
        assert_eq!(original.base, format!("{id}-whole-words-after-the"));
        for n in [2, 3, 99, 999] {
            let name = generated(
                &policy,
                NamingPurpose::WorkItem,
                Some(&id),
                Some(title),
                None,
                NameOrdinal::new(n),
            );
            assert_eq!(name.base, original.base);
            assert_eq!(
                name.branch.as_str(),
                format!("{}-{n}", original.branch.as_str())
            );
            assert!(name.branch.as_str().len() <= GENERATED_NAME_MAX_BYTES);
            assert!(name.leaf.as_str().len() <= GENERATED_NAME_MAX_BYTES);
            assert_eq!(leaf_for_branch(name.branch.as_str(), &policy), name.leaf);
        }
        let long_title = "w".repeat(10000);
        let full = generated(
            &policy,
            NamingPurpose::WorkItem,
            Some(&id),
            Some("abcdefghijklmnopqrstuv"),
            None,
            NameOrdinal::new(999),
        );
        assert_eq!(full.branch.as_str().len(), GENERATED_NAME_MAX_BYTES);
        assert_eq!(full.leaf.as_str().len(), GENERATED_NAME_MAX_BYTES);
        assert_eq!(leaf_for_branch(full.branch.as_str(), &policy), full.leaf);
        let default = NamingPolicy::default();
        let name = generated(
            &default,
            NamingPurpose::WorkItem,
            None,
            Some(&long_title),
            None,
            None,
        );
        assert_eq!(name.base, "w".repeat(TITLE_MAX_BYTES));
        let suffix = suffixed_name(&"é".repeat(200), NameOrdinal::new(999).unwrap(), &policy);
        assert_eq!(suffix.len(), GENERATED_NAME_MAX_BYTES);
        assert!(suffix.ends_with("-999"));
        assert_eq!(
            suffixed_name(&original.base, NameOrdinal::FIRST, &policy),
            format!("{}-2", original.base)
        );
    }

    #[test]
    fn explicit_branch_encoding_stays_inside_the_repository_parent() {
        let policy = NamingPolicy::default();
        for (input, expected) in [
            ("feature/fix", "feature-fix"),
            ("../a\\b", "a-b"),
            ("💥", "session"),
            ("CON.txt", "branch-CON.txt"),
            ("foo.LOCK", "foo"),
            (".lock", "lock"),
            ("a\n\t b", "a-b"),
            ("---", "session"),
        ] {
            assert_eq!(leaf_for_branch(input, &policy).as_str(), expected);
        }
        // These are collisions for the allocator, never a hash/identity fallback.
        assert_eq!(
            leaf_for_branch("a/b", &policy),
            leaf_for_branch("a-b", &policy)
        );
        let root = Path::new("/repos/app");
        let paths = WorktreePaths::with_home("/private-test-home");
        let leaf = leaf_for_branch("../../escape", &policy);
        let parent = paths.repository_parent(root);
        let path = paths.leaf_path(root, &leaf);
        assert_eq!(parent, paths.repo_dir(root));
        assert_eq!(path.parent(), Some(parent.as_path()));
        assert_eq!(path.file_name().unwrap(), leaf.as_str());
    }

    #[test]
    fn repeated_lock_tails_never_panic_or_escape() {
        for sep in [
            PartSeparator::Dash,
            PartSeparator::Underscore,
            PartSeparator::Dot,
        ] {
            let policy = NamingPolicy::new("awman", PrefixSeparator::Slash, sep).unwrap();
            let empty = NamingPolicy::new("", PrefixSeparator::Slash, sep).unwrap();
            for branch in [
                "a.lock-.lock-.lock-.lock",
                "a.lock-.lock-.lock-.lock\u{e9}",
                "con-.lock-.lock",
                "con-.lock-.lock\u{e9}",
                "x/a.lock_.lock_.lock_.lock\u{e9}",
            ] {
                for p in [&policy, &empty] {
                    let leaf = leaf_for_branch(branch, p);
                    assert!(
                        WorktreeLeaf::parse(leaf.as_str()).is_ok(),
                        "{branch:?} -> {leaf:?}"
                    );
                }
            }
            for identifier in [
                "a.lock-.lock",
                "a.lock-.lock-.lock",
                "a.lock_.lock",
                "CON-.lock",
            ] {
                for p in [&policy, &empty] {
                    for purpose in [NamingPurpose::WorkItem, NamingPurpose::WorkerRun] {
                        let name = generate_checkout_name(&NamingRequest {
                            purpose,
                            identifier: Some(identifier),
                            title: None,
                            label: None,
                            policy: p,
                            ordinal: None,
                        });
                        assert!(!name.branch.as_str().ends_with(".lock"), "{name:?}");
                        assert_eq!(leaf_for_branch(name.branch.as_str(), p), name.leaf);
                    }
                }
            }
        }
    }
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]
        #[test]
        fn shared_generator_is_deterministic_and_never_traverses(
            id in ".{0,90}", title in ".{0,220}", label in ".{0,120}",
            prefix in prop::sample::select(vec!["", "awman", "Connor", "team/connor", "team-/owner", "a.b", "COM1/team"]),
            prefix_sep in prop::sample::select(vec![PrefixSeparator::Slash, PrefixSeparator::Dot, PrefixSeparator::Dash, PrefixSeparator::Underscore]),
            part_sep in prop::sample::select(vec![PartSeparator::Dash, PartSeparator::Underscore, PartSeparator::Dot]),
            purpose in prop::sample::select(vec![NamingPurpose::WorkItem, NamingPurpose::Workflow, NamingPurpose::Session, NamingPurpose::WorkerRun, NamingPurpose::PullRequest { number: 42 }]),
            ordinal in 2u16..=999,
        ) {
            if let Ok(policy) = NamingPolicy::new(prefix, prefix_sep, part_sep) {
                let request = NamingRequest { purpose, identifier: Some(&id), title: Some(&title), label: Some(&label), policy: &policy, ordinal: NameOrdinal::new(ordinal) };
                let name = generate_checkout_name(&request);
                prop_assert_eq!(generate_checkout_name(&request), name.clone());
                prop_assert!(BranchCandidate::parse(name.branch.as_str()).is_ok());
                prop_assert!(WorktreeLeaf::parse(name.leaf.as_str()).is_ok());
                prop_assert_eq!(Path::new(name.leaf.as_str()).components().count(), 1);
                prop_assert!(!name.leaf.as_str().contains('/'));
                prop_assert!(!name.leaf.as_str().contains('\\'));
                prop_assert!(name.branch.as_str().len() <= GENERATED_NAME_MAX_BYTES);
                prop_assert!(name.leaf.as_str().len() <= GENERATED_NAME_MAX_BYTES);
                prop_assert_eq!(leaf_for_branch(name.branch.as_str(), &policy), name.leaf);
                let unsuffixed = generate_checkout_name(&NamingRequest { ordinal: None, ..request });
                prop_assert_eq!(name.base, unsuffixed.base);
            }
        }

        #[test]
        fn arbitrary_branches_have_a_bounded_portable_leaf(branch in ".{0,400}", separator in prop::sample::select(vec![PartSeparator::Dash, PartSeparator::Underscore, PartSeparator::Dot])) {
            let policy = NamingPolicy::new("", PrefixSeparator::Slash, separator).unwrap();
            let leaf = leaf_for_branch(&branch, &policy);
            prop_assert_eq!(leaf_for_branch(&branch, &policy), leaf.clone());
            prop_assert!(WorktreeLeaf::parse(leaf.as_str()).is_ok());
            prop_assert_eq!(Path::new(leaf.as_str()).components().count(), 1);
            prop_assert!(leaf.as_str().len() <= GENERATED_NAME_MAX_BYTES);
        }
    }

    #[test]
    fn existing_names_and_storage_namespaces_remain_stable() {
        let root = Path::new("/repos/app");
        let paths = WorktreePaths::with_home("/home/test");
        let base = Path::new("/home/test/.awman/worktrees").join(repo_key(root));
        assert_eq!(paths.repository_parent(root), base);
        assert_ne!(repo_key(root), repo_key(Path::new("/other/app")));
        let lease = crate::data::ids::LeaseId::parse("lease_00000000000000000000000000000000");
        // The typed ID's prefix is part of the worker protocol, not a URL slug.
        let lease = lease.unwrap();
        assert_eq!(
            lease_dir(Path::new("/worker"), &lease),
            Path::new("/worker/leases").join(lease.as_str())
        );
    }

    #[test]
    fn clone_destinations_share_one_policy_and_preserve_explicit_paths() {
        for url in [
            "https://host/team/Repo.git/",
            "git@host:team/Repo.git",
            "ssh://git@host/team/Repo.git",
            "/local/Repo.git",
            r"C:\local\Repo.git",
        ] {
            assert_eq!(repo_folder_from_url(url), "Repo");
            assert_eq!(clone_target_dir(url, None), "Repo");
            assert_eq!(
                clone_path(Path::new("/session"), url),
                Path::new("/session/Repo")
            );
            assert_eq!(
                clone_target_dir(url, Some("../chosen checkout")),
                "../chosen checkout"
            );
        }
        assert_eq!(repo_folder_from_url("https://host/.git"), "repo");
        assert_ne!(
            repo_folder_from_url("https://host/a b.git"),
            repo_folder_from_url("https://host/a-b.git")
        );
        for name in [
            "../escape",
            "a..b",
            "foo.lock",
            "a/b",
            "a\\b",
            "💥",
            "CON",
            "",
        ] {
            let component = generated_component(name);
            assert_eq!(Path::new(&component).components().count(), 1);
            assert!(!component.contains(".."));
            assert!(!component.ends_with(".lock"));
            assert!(!component.starts_with('.'));
            assert!(!component.ends_with('.'));
        }
    }
}
