//! Names of workspace snapshots: the opaque ID an owner keeps, and the hidden
//! ref that the `git-refs` method stores it under.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::data::fs::hash::sha256_hex;

/// How the IDs of `git-refs` begin.
pub const GIT_REFS: &str = "git-refs.1";
const REF_ROOT: &str = "refs/awman/snapshots";

/// `daemon.features.worker.snapshotMethod`: how new snapshots are stored. An ID
/// names its own method, so a change never affects a snapshot that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotMethodName {
    #[default]
    GitRefs,
}

impl SnapshotMethodName {
    /// What the IDs of its snapshots begin with: the method and its version.
    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::GitRefs => GIT_REFS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotIdError {
    #[error("the snapshot ID is not valid")]
    Invalid,
    /// An ID of a method, or a version of one, that this awman doesn't have.
    #[error("snapshot method '{method}' is not available in this awman")]
    UnknownMethod { method: String },
}

/// The hash of the key naming a line of work. The key itself is never stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapshotKey(String);

impl SnapshotKey {
    pub fn new(key: &str) -> Self {
        Self(sha256_hex(key))
    }
    /// The `ls-remote` pattern matching every ref of this key.
    pub fn ref_pattern(&self) -> String {
        format!("{REF_ROOT}/{}/*", self.0)
    }
}

/// `<method>.<version>.<hash of key>.<epoch>-<number>-<commit>`: all that
/// another machine needs to find the snapshot and to verify it. Whether this
/// awman has the method is for the owner of the methods to say.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapshotId {
    method: String,
    key: SnapshotKey,
    epoch: u64,
    number: u64,
    commit: String,
}

impl SnapshotId {
    /// An ID of `git-refs`.
    pub fn new(
        key: SnapshotKey,
        epoch: u64,
        number: u64,
        commit: &str,
    ) -> Result<Self, SnapshotIdError> {
        if !is_hex(commit, &[40, 64]) {
            return Err(SnapshotIdError::Invalid);
        }
        Ok(Self {
            method: GIT_REFS.into(),
            key,
            epoch,
            number,
            commit: commit.into(),
        })
    }

    fn from_parts(key: &str, name: &str) -> Result<Self, SnapshotIdError> {
        let mut parts = name.splitn(3, '-');
        let mut part = || parts.next().ok_or(SnapshotIdError::Invalid);
        let (epoch, number, commit) = (part()?, part()?, part()?);
        let integer = |text: &str| text.parse().map_err(|_| SnapshotIdError::Invalid);
        let id = Self::new(
            SnapshotKey(key.into()),
            integer(epoch)?,
            integer(number)?,
            commit,
        )?;
        // One spelling for each snapshot: no sign and no leading zeros.
        if !is_hex(key, &[64]) || id.name() != name {
            return Err(SnapshotIdError::Invalid);
        }
        Ok(id)
    }

    /// The same snapshot, as `method` names it: `<method>.<version>`.
    pub fn of_method(self, method: &str) -> Self {
        let method = method.into();
        Self { method, ..self }
    }

    /// The snapshot that a ref of the remote holds, if awman named that ref.
    pub fn from_ref(reference: &str) -> Option<Self> {
        let (key, name) = reference
            .strip_prefix(REF_ROOT)?
            .strip_prefix('/')?
            .split_once('/')?;
        Self::from_parts(key, name).ok()
    }

    pub fn ref_name(&self) -> String {
        format!("{REF_ROOT}/{}/{}", self.key.0, self.name())
    }

    fn name(&self) -> String {
        format!("{}-{}-{}", self.epoch, self.number, self.commit)
    }

    /// The method that made it, with its version.
    pub fn method(&self) -> &str {
        &self.method
    }
    pub fn key(&self) -> &SnapshotKey {
        &self.key
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn number(&self) -> u64 {
        self.number
    }
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// The clean-up rule: an owner of `epoch` that has kept `keep` (or needs
    /// none) may remove this snapshot of the same key.
    pub fn may_remove(&self, epoch: u64, keep: Option<&Self>) -> bool {
        self.epoch <= epoch
            && keep.is_none_or(|keep| (self.epoch, self.number) < (keep.epoch, keep.number))
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.method, self.key.0, self.name())
    }
}

impl FromStr for SnapshotId {
    type Err = SnapshotIdError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.splitn(3, '.');
        let (Some(method), Some(version), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(SnapshotIdError::Invalid);
        };
        let named = (1..=32).contains(&method.len())
            && method
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        let versioned =
            (1..=9).contains(&version.len()) && version.bytes().all(|b| b.is_ascii_digit());
        if !named || !versioned || rest.is_empty() {
            return Err(SnapshotIdError::Invalid);
        }
        let method = format!("{method}.{version}");
        let id = rest
            .split_once('.')
            .ok_or(SnapshotIdError::Invalid)
            .and_then(|(key, name)| Self::from_parts(key, name));
        match id {
            Ok(id) => Ok(id.of_method(&method)),
            Err(error) if method == GIT_REFS => Err(error),
            // Its IDs may look different.
            Err(_) => Err(SnapshotIdError::UnknownMethod { method }),
        }
    }
}

fn is_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A snapshot, with what tells whether a workspace has changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub id: SnapshotId,
    pub tree: String,
    /// The commit that the agent was on.
    pub head: String,
}

/// `snapshots` of a session, as its creator sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshots {
    /// Names the line of work that the snapshots belong to.
    pub key: String,
    /// The snapshot to start from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Why a snapshot would leave out files of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotGap {
    /// The index has a file that a sparse checkout keeps off the disk.
    SparseCheckout,
    /// A submodule isn't exactly at the commit that the index records.
    SubmoduleChanges,
    /// A repository that is no submodule, or a submodule entry over files.
    NestedRepository,
}

impl std::fmt::Display for SnapshotGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SparseCheckout => "a sparse checkout keeps them off the disk",
            Self::SubmoduleChanges => {
                "the submodule has changes, or awman can't tell that it has none"
            }
            Self::NestedRepository => {
                "Git treats it as a repository of its own; remove it, or have Git ignore it"
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(epoch: u64, number: u64) -> SnapshotId {
        SnapshotId::new(
            SnapshotKey::new("thread-42"),
            epoch,
            number,
            &"a".repeat(40),
        )
        .unwrap()
    }

    #[test]
    fn an_id_and_its_ref_round_trip_and_hold_only_the_hash_of_the_key() {
        for commit in ["a".repeat(40), "b".repeat(64)] {
            let id = SnapshotId::new(SnapshotKey::new("thread-42"), 12, 3, &commit).unwrap();
            let hash = sha256_hex("thread-42");
            assert_eq!(id.to_string(), format!("git-refs.1.{hash}.12-3-{commit}"));
            assert_eq!(
                id.ref_name(),
                format!("refs/awman/snapshots/{hash}/12-3-{commit}")
            );
            assert_eq!(id.to_string().parse(), Ok(id.clone()));
            assert_eq!(SnapshotId::from_ref(&id.ref_name()), Some(id));
        }
    }

    #[test]
    fn malformed_ids_are_invalid() {
        let good = id(12, 3).to_string();
        let hash = sha256_hex("thread-42");
        for bad in [
            String::new(),
            "git-refs".into(),
            "git-refs.1".into(),
            "git-refs.1.".into(),
            "../x.1.y".into(),
            "git-refs.one.y".into(),
            good.to_uppercase(),
            good.replace("12-3", "012-3"),
            good.replace("12-3", "+12-3"),
            good.replace("12-3", "12"),
            good.replace(&hash, "thread-42"),
            format!("{good}a"),
            format!("{good}/../x"),
            format!("{good}\n"),
        ] {
            assert_eq!(
                bad.parse::<SnapshotId>(),
                Err(SnapshotIdError::Invalid),
                "{bad:?}"
            );
        }
        assert!(SnapshotId::new(SnapshotKey::new("k"), 1, 1, "HEAD").is_err());
    }

    #[test]
    fn an_unknown_method_or_version_is_named() {
        for (text, method) in [("s3.1.bucket/x", "s3.1"), ("git-refs.2.x", "git-refs.2")] {
            assert_eq!(
                text.parse::<SnapshotId>(),
                Err(SnapshotIdError::UnknownMethod {
                    method: method.into()
                })
            );
        }
    }

    /// Also one that this awman doesn't have: its sessions may name it.
    #[test]
    fn an_id_keeps_the_method_that_made_it() {
        let made = id(12, 3).of_method("s3.1");
        let text = id(12, 3).to_string().replace("git-refs.1", "s3.1");
        assert_eq!((made.to_string(), text.parse()), (text, Ok(made.clone())));
        assert_eq!(made.method(), "s3.1");
        assert_ne!(made, id(12, 3));
        assert!(id(12, 2).may_remove(12, Some(&made)));
    }

    #[test]
    fn only_what_is_older_than_keep_and_not_of_a_later_epoch_may_go() {
        let keep = id(5, 2);
        for (epoch, number, with_keep, without) in [
            (4, 9, true, true),
            (5, 1, true, true),
            (5, 2, false, true),
            (5, 3, false, true),
            (6, 1, false, true),
            (7, 1, false, false),
        ] {
            let candidate = id(epoch, number);
            assert_eq!(candidate.may_remove(6, Some(&keep)), with_keep);
            assert_eq!(candidate.may_remove(6, None), without);
        }
        assert!(!id(4, 1).may_remove(3, Some(&keep)));
    }
}
