//! Proof, after a crash, that a redaction set is complete again.
//!
//! A run's saved history may only be published through the set of secret
//! values that the run was given, and that set lives in memory. So a run with
//! a settings profile also keeps a keyed hash (HMAC-SHA256) of every value in
//! it. Recovery resolves the credentials again and compares: only when every
//! stored hash is matched is the rebuilt set the run's own set.
//!
//! This is the one use of a stored credential hash that
//! `aspec/architecture/security.md` allows. The key is random, one for each
//! daemon data folder ([`RedactionKeyFile`]); the hashes also cover the
//! execution, so two runs with the same credential share no hash.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};

use super::constant_time_hex_eq;
use super::redaction::{LedgerLost, RedactionLedger, RedactionSet};
use crate::data::error::DataError;
use crate::data::fs::agent_profiles::{RedactionRecord, RedactionRecordValue};
use crate::data::fs::private_files::write_private_json_atomic;
use crate::data::fs::redaction_key::RedactionKeyFile;
use crate::data::ids::ExecutionId;
use crate::data::secret::SecretString;

/// Digests the redaction set of one execution.
#[derive(Clone)]
pub struct RunDigest {
    key: hmac::Key,
    execution: ExecutionId,
}

impl RunDigest {
    /// For a run that starts: the key is created when there is none yet.
    pub fn for_new_run(key: &RedactionKeyFile, execution: &ExecutionId) -> Result<Self, DataError> {
        let bytes = key.read_or_create(|bytes| {
            SystemRandom::new()
                .fill(bytes)
                .map_err(|_| DataError::Other("no randomness for the redaction key".into()))
        })?;
        Ok(Self::with(bytes.expose(), execution))
    }

    /// For a run that was lost: `None` when the key is gone, because a new
    /// one could never match.
    pub fn for_lost_run(
        key: &RedactionKeyFile,
        execution: &ExecutionId,
    ) -> Result<Option<Self>, DataError> {
        Ok(key
            .read()?
            .map(|bytes| Self::with(bytes.expose(), execution)))
    }

    fn with(key: &[u8], execution: &ExecutionId) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, key),
            execution: execution.clone(),
        }
    }

    fn digest(&self, purpose: &str, bytes: &[u8]) -> String {
        let mut context = hmac::Context::with_key(&self.key);
        for part in ["awman redaction set v1", purpose, self.execution.as_str()] {
            context.update(part.as_bytes());
            context.update(&[0]);
        }
        context.update(bytes);
        super::hex_encode(context.sign().as_ref())
    }

    fn value(&self, value: &[u8]) -> String {
        self.digest("value", value)
    }

    /// Tells a replaced key from a set that holds nothing.
    fn check(&self) -> String {
        self.digest("key", &[])
    }

    fn values(&self, set: &RedactionSet) -> Vec<(SecretString, String)> {
        set.digests(|bytes| self.value(bytes))
    }
}

/// A live run's record of its redaction set, kept current as the set grows.
pub struct RunLedger {
    path: PathBuf,
    digest: RunDigest,
    /// Hashes of what the caller sent with the command.
    caller: Vec<String>,
    /// `None` once the record is void.
    record: Mutex<Option<RedactionRecord>>,
}

impl RunLedger {
    /// Record `set` at `path` from now on. `caller` holds the values that
    /// came with the command, which nothing on this machine can read again.
    pub fn start(
        path: PathBuf,
        digest: RunDigest,
        set: &RedactionSet,
        caller: &RedactionSet,
    ) -> Result<(), LedgerLost> {
        let ledger = Self {
            path,
            caller: digest.values(caller).into_iter().map(|(_, h)| h).collect(),
            record: Mutex::new(Some(RedactionRecord {
                schema: 1,
                execution_id: digest.execution.clone(),
                check: digest.check(),
                values: vec![],
            })),
            digest,
        };
        // Written also for an empty set: its presence is what proves that the
        // run was given nothing.
        ledger.write(&mut ledger.lock(), true)?;
        set.track(Arc::new(ledger))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<RedactionRecord>> {
        self.record.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, record: &mut Option<RedactionRecord>, first: bool) -> Result<(), LedgerLost> {
        let Some(current) = record.as_ref() else {
            return Ok(());
        };
        // A record that was removed ended with its run; it never comes back.
        let written = if first || self.path.symlink_metadata().is_ok() {
            write_private_json_atomic(&self.path, current, || Ok(()))
        } else {
            Err(DataError::Other("the record has been removed".into()))
        };
        if let Err(error) = written {
            tracing::warn!(%error, "this run's history could not be proven after a crash");
            return self.remove(record);
        }
        Ok(())
    }

    fn remove(&self, record: &mut Option<RedactionRecord>) -> Result<(), LedgerLost> {
        *record = None;
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(LedgerLost),
        }
    }
}

impl RedactionLedger for RunLedger {
    fn record(&self, values: &[SecretString]) -> Result<(), LedgerLost> {
        let mut record = self.lock();
        let Some(current) = record.as_mut() else {
            return Ok(());
        };
        if values.is_empty() {
            return Ok(());
        }
        for value in values {
            let hash = self.digest.value(value.expose().as_bytes());
            if !current.values.iter().any(|held| held.hash == hash) {
                current.values.push(RedactionRecordValue {
                    caller: self.caller.contains(&hash),
                    hash,
                });
            }
        }
        // No order of registration is kept.
        current.values.sort_by(|a, b| a.hash.cmp(&b.hash));
        self.write(&mut record, false)
    }

    fn void(&self) -> Result<(), LedgerLost> {
        self.remove(&mut self.lock())
    }
}

/// What a stored record proves about the values that could be found again.
pub enum RedactionProof {
    /// Every value the run was given is known again: this is its set.
    Proven(RedactionSet),
    /// Only values that came with the command are missing.
    AwaitingCaller,
    /// Something changed or is missing, or the record proves nothing.
    Changed,
}

impl RedactionProof {
    /// Compare in constant time, over every pair.
    pub fn check(
        digest: Option<&RunDigest>,
        record: Option<&RedactionRecord>,
        candidates: &[&RedactionSet],
    ) -> Self {
        let (Some(digest), Some(record)) = (digest, record) else {
            return Self::Changed;
        };
        if !constant_time_hex_eq(&record.check, &digest.check()) {
            return Self::Changed;
        }
        let proven = RedactionSet::new();
        let mut matched = vec![false; record.values.len()];
        for (value, hash) in candidates.iter().flat_map(|set| digest.values(set)) {
            let mut used = false;
            for (stored, matched) in record.values.iter().zip(&mut matched) {
                let equal = constant_time_hex_eq(&stored.hash, &hash);
                *matched |= equal;
                used |= equal;
            }
            if used {
                proven.add(value);
            }
        }
        let mut missing = record
            .values
            .iter()
            .zip(&matched)
            .filter(|(_, matched)| !**matched)
            .peekable();
        if missing.peek().is_none() {
            // Absorbing also protects the encoded forms of encoded forms, as
            // it does for a run that absorbed its command's set.
            let set = RedactionSet::new();
            set.absorb(&proven);
            return if set.is_retired() {
                Self::Changed
            } else {
                Self::Proven(set)
            };
        }
        if missing.all(|(stored, _)| stored.caller) {
            Self::AwaitingCaller
        } else {
            Self::Changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::fs::daemon_paths::DaemonPaths;
    use crate::data::fs::private_files::read_private_json;

    struct World {
        dir: tempfile::TempDir,
        key: RedactionKeyFile,
        execution: ExecutionId,
    }
    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let key = RedactionKeyFile::new(DaemonPaths::new(dir.path().join("daemon")));
            Self {
                dir,
                key,
                execution: ExecutionId::new(),
            }
        }
        fn path(&self) -> PathBuf {
            self.dir.path().join("run.json")
        }
        fn start(&self, set: &RedactionSet, caller: &[&str]) {
            let digest = RunDigest::for_new_run(&self.key, &self.execution).unwrap();
            RunLedger::start(self.path(), digest, set, &set_of(caller)).unwrap();
        }
        fn proof(&self, candidates: &[&str]) -> RedactionProof {
            let digest = RunDigest::for_lost_run(&self.key, &self.execution).unwrap();
            let record = read_private_json(&self.path()).unwrap();
            RedactionProof::check(digest.as_ref(), record.as_ref(), &[&set_of(candidates)])
        }
        fn name(&self, candidates: &[&str]) -> &'static str {
            match self.proof(candidates) {
                RedactionProof::Proven(_) => "proven",
                RedactionProof::AwaitingCaller => "awaiting",
                RedactionProof::Changed => "changed",
            }
        }
    }
    fn set_of(values: &[&str]) -> RedactionSet {
        let set = RedactionSet::new();
        for value in values {
            set.add(SecretString::new(*value));
        }
        set
    }

    #[test]
    fn a_set_is_proven_only_when_every_value_is_found_again() {
        let world = World::new();
        let set = set_of(&["host-one"]);
        world.start(&set, &["sent-with-it"]);
        set.add(SecretString::new("sent-with-it"));
        set.try_add_many([SecretString::new("rotated-later")])
            .unwrap();
        let all = ["other", "rotated-later", "sent-with-it", "host-one"];
        let RedactionProof::Proven(proven) = world.proof(&all) else {
            panic!("every value was found");
        };
        assert_eq!(
            proven.redact("host-one sent-with-it rotated-later other"),
            "*** *** *** other"
        );
        assert_eq!(world.name(&all[..2]), "changed");
        assert_eq!(world.name(&["host-one", "rotated-later"]), "awaiting");
        assert_eq!(world.name(&["host-one", "sent-with-it"]), "changed");
        assert_eq!(world.name(&[]), "changed");
    }

    #[test]
    fn the_record_holds_no_value_and_no_encoded_form() {
        use base64::Engine as _;
        let world = World::new();
        let set = set_of(&["plain \"value\""]);
        world.start(&set, &[]);
        let text = std::fs::read_to_string(world.path()).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode("plain \"value\"");
        assert!(!text.contains("plain") && !text.contains(&encoded));
        // One hash for the one registered value: no form of it is recorded.
        let record: RedactionRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(record.values.len(), 1);
        // Another execution of the same credential shares no hash.
        let other = World {
            execution: ExecutionId::new(),
            dir: tempfile::tempdir().unwrap(),
            key: world.key.clone(),
        };
        other.start(&set_of(&["plain \"value\""]), &[]);
        let second: RedactionRecord = read_private_json(&other.path()).unwrap().unwrap();
        assert_ne!(record.values, second.values);
    }

    #[test]
    fn an_encoded_form_registered_as_a_value_of_its_own_must_be_found_too() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode("the-first");
        for order in [
            ["the-first", encoded.as_str()],
            [encoded.as_str(), "the-first"],
        ] {
            let world = World::new();
            let set = RedactionSet::new();
            world.start(&set, &[]);
            for value in order {
                set.add(SecretString::new(value));
            }
            assert_eq!(world.name(&["the-first"]), "changed");
            assert_eq!(world.name(&order), "proven");
        }
    }

    #[test]
    fn an_empty_set_is_proven_only_by_its_own_key() {
        let world = World::new();
        world.start(&RedactionSet::new(), &[]);
        assert_eq!(world.name(&["anything"]), "proven");
        std::fs::write(world.key.path(), [9u8; 32]).unwrap();
        assert_eq!(world.name(&["anything"]), "changed");
        std::fs::remove_file(world.key.path()).unwrap();
        assert_eq!(world.name(&["anything"]), "changed");
        // Looking for the key never creates one.
        assert!(!world.key.path().exists());
    }

    #[test]
    fn a_retired_or_removed_record_proves_nothing_and_never_returns() {
        let world = World::new();
        let set = set_of(&["the-value"]);
        world.start(&set, &[]);
        set.clone().clear();
        assert!(!world.path().exists());
        assert_eq!(world.name(&["the-value"]), "changed");

        let world = World::new();
        let set = set_of(&["the-value"]);
        world.start(&set, &[]);
        std::fs::remove_file(world.path()).unwrap();
        set.add(SecretString::new("later-on"));
        assert!(!world.path().exists());
        // The run itself keeps its protection.
        assert_eq!(set.redact("the-value later-on"), "*** ***");
    }

    #[test]
    fn a_value_that_can_neither_be_recorded_nor_voided_withholds_output() {
        let world = World::new();
        let set = set_of(&["the-value"]);
        world.start(&set, &[]);
        std::fs::remove_file(world.path()).unwrap();
        std::fs::create_dir_all(world.path().join("occupied")).unwrap();
        set.add(SecretString::new("later-on"));
        assert!(set.is_retired());
        assert_eq!(set.redact("anything at all"), "***");
    }
}
