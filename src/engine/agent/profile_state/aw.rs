//! A session is history only after both its record and its state keys qualify.
use super::{canonical_uuid, EngineError, NativeSessionId, Selection, TrustedBase};
use crate::data::fs::{aw_inputs, safe_tree::TreeTrust};
use crate::engine::auth::redaction::RedactionSet;
use serde::{Deserialize, Serialize};

/// Consume even extension fields through a duplicate-key check. Serde's
/// derived struct reader already rejects duplicate known fields but skips
/// unknown ones. Extensions are thrown away when writing the approved shape.
struct Unique;
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Check;
        impl<'de> serde::de::Visitor<'de> for Check {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Unique, A::Error> {
                let mut keys = std::collections::BTreeSet::new();
                while let Some(k) = map.next_key::<String>()? {
                    if !keys.insert(k) {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                    map.next_value::<Unique>()?;
                }
                Ok(Unique)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Unique, A::Error> {
                while seq.next_element::<Unique>()?.is_some() {}
                Ok(Unique)
            }
            fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_unit<E>(self) -> Result<Unique, E> {
                Ok(Unique)
            }
        }
        de.deserialize_any(Check)
    }
}
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const SESSIONS: &str = ".local/state/aw/sessions";
const LIMIT: u64 = 16 * 1024;
/// Most bytes one conversation or blob may hold.
const PAYLOAD_LIMIT: u64 = 512 * 1024 * 1024;
/// Most hook-state and blob entries inspected in one session.
#[cfg(unix)]
const ENTRY_LIMIT: usize = 16 * 1024;
/// A manifest's `env()` values all join the run's redaction set, and most are
/// ordinary settings such as `1` or `default`. Only a value long enough to be
/// a credential refuses a session whose record holds it.
const RECORD_SECRET_MIN: usize = 16;
/// Shorter values are left alone in the conversation and blobs: masking `1`
/// or `true` there corrupts the history without protecting anything.
const PAYLOAD_SECRET_MIN: usize = 8;

fn invalid(field: &str) -> EngineError {
    EngineError::NativeResumeUnsupported {
        agent: "aw".into(),
        reason: format!("unsafe or unsupported aw session {field}. Start a new session or restore a valid profile"),
    }
}

#[cfg(unix)]
pub(super) fn discover(tree: &Path) -> Result<Vec<NativeSessionId>, EngineError> {
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};
    use nix::{
        fcntl::AtFlags,
        sys::stat::{fstatat, SFlag},
    };
    use std::os::unix::ffi::OsStrExt;
    let mut dir = context_root(tree, false).map_err(|e| EngineError::io(tree, e))?;
    for part in Path::new(SESSIONS).iter() {
        dir = match open_dir_at(&dir, part) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(EngineError::io(tree, e)),
        };
    }
    let entries = nix::dir::Dir::from_fd(
        nix::unistd::dup(&dir).map_err(|e| EngineError::io(tree, e.into()))?,
    )
    .map_err(|e| EngineError::io(tree, e.into()))?;
    let mut ids = Vec::new();
    for (count, entry) in entries.into_iter().enumerate() {
        if count >= crate::data::fs::agent_profiles::MAX_NATIVE_SESSIONS + 2 {
            return Err(invalid("entry budget"));
        }
        let entry = entry.map_err(|e| EngineError::io(tree, e.into()))?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        let Some(id) = name.to_str().filter(|s| canonical_uuid(s)) else {
            continue;
        };
        let Ok(child) = open_dir_at(&dir, name) else {
            continue;
        };
        if fstatat(&child, "session.json", AtFlags::AT_SYMLINK_NOFOLLOW).is_ok_and(|s| {
            s.st_nlink == 1
                && SFlag::from_bits_truncate(s.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
        }) {
            ids.push(NativeSessionId::parse(id).map_err(|_| invalid("id"))?);
        }
    }
    ids.sort();
    Ok(ids)
}
#[cfg(not(unix))]
pub(super) fn discover(_: &Path) -> Result<Vec<NativeSessionId>, EngineError> {
    Err(invalid("platform"))
}

#[derive(Deserialize, Serialize)]
struct Record {
    version: u32,
    id: String,
    created: String,
    cwd: String,
    manifest: Manifest,
    driver: Driver,
}
#[derive(Deserialize, Serialize)]
struct Manifest {
    path: String,
    name: String,
    chosen: bool,
}
#[derive(Deserialize, Serialize)]
struct Driver {
    hook: String,
    digest: String,
}

fn hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn guest(s: &str) -> bool {
    s.len() <= 4096
        && s.starts_with('/')
        && s[1..]
            .split('/')
            .all(|c| !matches!(c, "" | "." | "..") && !c.ends_with([' ', '.']))
        && s.bytes().all(|b| matches!(b, b' '..=b'~') && b != b'\\')
}
fn record(id: &str, b: &[u8]) -> Result<Record, EngineError> {
    if b.len() > LIMIT as usize || !canonical_uuid(id) {
        return Err(invalid("size or id"));
    }
    serde_json::from_slice::<Unique>(b).map_err(|_| invalid("schema"))?;
    let mut r: Record = serde_json::from_slice(b).map_err(|_| invalid("schema"))?;
    if r.version != 1 || r.id != id {
        return Err(invalid("version or id"));
    }
    if r.created.is_empty()
        || r.created.len() > 64
        || !r.created.bytes().all(|c| matches!(c, b' '..=b'~'))
    {
        return Err(invalid("created"));
    }
    if !guest(&r.cwd)
        || !Path::new(&r.cwd).starts_with(crate::data::workspace::WORKSPACE_GUEST_PATH)
    {
        return Err(invalid("cwd"));
    }
    let m = &mut r.manifest;
    if !guest(&m.path)
        || !m.path.ends_with(".toml")
        || ![
            crate::data::workspace::WORKSPACE_GUEST_PATH,
            "/home/awman/.aw",
            "/home/awman/.config/aw",
        ]
        .iter()
        .any(|root| Path::new(&m.path).starts_with(root))
    {
        return Err(invalid("manifest.path"));
    }
    if m.name.is_empty()
        || m.name.len() > 64
        || !m
            .name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid("manifest.name"));
    }
    m.chosen = false;
    if r.driver.hook.is_empty()
        || r.driver.hook.len() > 64
        || !r
            .driver
            .hook
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
        || !hex(&r.driver.digest)
    {
        return Err(invalid("driver"));
    }
    Ok(r)
}

pub fn resume_manifest(run: &Path, id: &NativeSessionId) -> Result<PathBuf, EngineError> {
    resume_selection(run, id).map(|(path, _)| path)
}

pub(crate) fn resume_selection(
    run: &Path,
    id: &NativeSessionId,
) -> Result<(PathBuf, PathBuf), EngineError> {
    if !canonical_uuid(id.as_str()) {
        return Err(invalid("id (use an exact lowercase UUID)"));
    }
    let path = Path::new(SESSIONS).join(id.as_str()).join("session.json");
    let bytes = aw_inputs::file(run, &path, &TreeTrust::HostOwned, LIMIT)
        .map_err(|_| invalid("record"))?
        .ok_or_else(|| invalid("record"))?;
    let record = record(id.as_str(), &bytes)?;
    if record.manifest.chosen {
        return Err(invalid("unverified manifest choice"));
    }
    Ok((record.manifest.path.into(), record.cwd.into()))
}

fn selected(path: &Path) -> Selection {
    if Path::new(SESSIONS).starts_with(path) {
        return Selection::Directory;
    }
    let Ok(rel) = path.strip_prefix(SESSIONS) else {
        return Selection::Skip;
    };
    let Some(rel) = rel.to_str() else {
        return Selection::Skip;
    };
    let mut parts = rel.split('/');
    if !parts.next().is_some_and(canonical_uuid) {
        return Selection::Skip;
    }
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (None, None, None, None) | (Some("blobs"), None, None, None) => Selection::Directory,
        (Some("session.json"), None, None, None) => Selection::BoundedFile(LIMIT),
        (Some("conversation.jsonl"), None, None, None) => Selection::StreamFile,
        (Some("blobs"), Some(name), None, None) if hex(name) => Selection::StreamFile,
        _ => Selection::Skip,
    }
}

fn sanitize(p: &Path, bytes: Vec<u8>) -> Result<Vec<u8>, EngineError> {
    if p.ends_with("session.json") {
        let id = p
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .ok_or_else(|| invalid("id"))?;
        return serde_json::to_vec(&record(id, &bytes)?).map_err(|_| invalid("metadata"));
    }
    Ok(bytes)
}

pub(super) fn import(source: &TrustedBase, dest: &Path) -> Result<(), EngineError> {
    let excluded = std::cell::Cell::new(false);
    let seen = RefCell::new(std::collections::BTreeSet::new());
    super::copy_profile_tree(
        source,
        dest,
        &|p| {
            let sel = selected(p);
            if sel == Selection::Skip {
                excluded.set(true)
            }
            if let Ok(rel) = p.strip_prefix(SESSIONS) {
                if rel.components().count() == 1 {
                    seen.borrow_mut().insert(rel.to_owned());
                }
            }
            sel
        },
        &sanitize,
    )?;
    check_payloads(dest, None)?;
    if excluded.get() {
        return Err(invalid("generation"));
    }
    if discover(dest)?
        .into_iter()
        .map(|id| PathBuf::from(id.as_str()))
        .collect::<std::collections::BTreeSet<_>>()
        != seen.into_inner()
    {
        return Err(invalid("incomplete generation"));
    }
    Ok(())
}

// Input has already been copied by the descriptor-relative reader into a
// private, unpublished tree. Stream only those stable private files here.
fn check_payloads(tree: &Path, redaction: Option<&RedactionSet>) -> Result<(), EngineError> {
    use std::io::{BufRead, BufReader, Read};
    let mut files = Vec::new();
    super::list_files(tree, tree, &mut files)?;
    for (rel, _) in files {
        let path = tree.join(rel);
        if path.ends_with("session.json") {
            continue;
        }
        let mut reader =
            BufReader::new(std::fs::File::open(&path).map_err(|e| EngineError::io(&path, e))?);
        if path.ends_with("conversation.jsonl") {
            let mut line = Vec::new();
            reader
                .by_ref()
                .take(129)
                .read_until(b'\n', &mut line)
                .map_err(|e| EngineError::io(&path, e))?;
            if !header(&line) {
                return Err(invalid("conversation header"));
            }
            std::io::Seek::rewind(&mut reader).map_err(|e| EngineError::io(&path, e))?;
        }
        let Some(set) = redaction.filter(|r| !r.is_empty()) else {
            continue;
        };
        let mut stream = crate::engine::auth::redaction::RedactedReader::new(reader, set.clone());
        let mut tmp =
            tempfile::NamedTempFile::new_in(tree).map_err(|e| EngineError::io(tree, e))?;
        let written =
            std::io::copy(&mut stream, &mut tmp).map_err(|e| EngineError::io(&path, e))?;
        if written > PAYLOAD_LIMIT {
            return Err(invalid("redacted file budget"));
        }
        tmp.persist(&path)
            .map_err(|e| EngineError::io(&path, e.error))?;
    }
    Ok(())
}

#[cfg(unix)]
fn qualified(hooks: &BTreeMap<String, String>, hook: &str, key: &str) -> bool {
    let name = hook.replace("%3A", ":");
    if name.replace(':', "%3A") != hook {
        return false;
    }
    matches!(
        (hooks.get(&name).map(String::as_str), key),
        (Some("gate-ask"), "always-by-origin")
            | (Some("skills"), "active" | "allowed" | "pending")
            | (Some("context-system"), "warned")
    )
}

fn header(line: &[u8]) -> bool {
    line.len() <= 128
        && serde_json::from_slice::<Unique>(line).is_ok()
        && serde_json::from_slice::<serde_json::Value>(line).ok()
            == Some(serde_json::json!({"version":1}))
}

/// The sessions a stopped run may keep, and why the others may not be. Every
/// session is judged alone, so a bad one never costs the good ones.
#[derive(Default)]
struct Verdict {
    kept: BTreeSet<String>,
    refused: BTreeMap<String, String>,
}

#[cfg(unix)]
fn judge(
    run: &Path,
    redaction: Option<&RedactionSet>,
    hooks: &BTreeMap<String, String>,
) -> Result<Verdict, EngineError> {
    let mut verdict = Verdict::default();
    for id in discover(run)? {
        let id = id.as_str();
        match inspect::session(run, id, redaction, hooks) {
            Ok(()) => {
                verdict.kept.insert(id.to_owned());
            }
            Err(reason) => {
                verdict.refused.insert(id.to_owned(), reason);
            }
        }
    }
    Ok(verdict)
}
#[cfg(not(unix))]
fn judge(
    _: &Path,
    _: Option<&RedactionSet>,
    _: &BTreeMap<String, String>,
) -> Result<Verdict, EngineError> {
    Err(invalid("platform"))
}

/// Descriptor-relative checks of one session in a stopped, guest-written run.
/// Refusals name a field, or a hook and key; never a value.
#[cfg(unix)]
mod inspect {
    use super::*;
    use crate::data::fs::safe_tree::{
        platform::{context_root, open_dir_at},
        read_stable_at,
    };
    use nix::{
        fcntl::{openat, AtFlags, OFlag},
        sys::stat::{fstatat, FileStat, Mode, SFlag},
    };
    use std::{ffi::OsStr, io::Read, os::fd::OwnedFd};

    fn unsafe_part(field: &str) -> String {
        match invalid(field) {
            EngineError::NativeResumeUnsupported { reason, .. } => reason,
            other => other.to_string(),
        }
    }
    fn kind(stat: &FileStat) -> SFlag {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
    }
    fn stat(dir: &OwnedFd, name: &OsStr) -> Result<Option<FileStat>, nix::errno::Errno> {
        match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(nix::errno::Errno::ENOENT) => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn plain_file(stat: &FileStat) -> bool {
        kind(stat) == SFlag::S_IFREG
            && stat.st_nlink == 1
            && u64::try_from(stat.st_size).is_ok_and(|size| size <= PAYLOAD_LIMIT)
    }
    /// The names in directory `name`, or none when it is absent.
    fn children(
        dir: &OwnedFd,
        name: &OsStr,
        budget: &mut usize,
    ) -> std::io::Result<Option<(OwnedFd, Vec<std::ffi::OsString>)>> {
        use std::os::unix::ffi::OsStrExt;
        if stat(dir, name)?.is_none() {
            return Ok(None);
        }
        let child = open_dir_at(dir, name)?;
        let mut names = Vec::new();
        for entry in nix::dir::Dir::from_fd(nix::unistd::dup(&child)?)?.iter() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            *budget = budget
                .checked_sub(1)
                .ok_or(std::io::ErrorKind::InvalidData)?;
            names.push(OsStr::from_bytes(name).to_owned());
        }
        Ok(Some((child, names)))
    }

    pub(super) fn session(
        run: &Path,
        id: &str,
        redaction: Option<&RedactionSet>,
        hooks: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let dir = context_root(&run.join(SESSIONS).join(id), false)
            .map_err(|_| unsafe_part("directory"))?;
        metadata(run, &dir, id, redaction)?;
        payloads(&dir)?;
        hook_state(&dir, redaction, hooks)
    }

    fn metadata(
        run: &Path,
        dir: &OwnedFd,
        id: &str,
        redaction: Option<&RedactionSet>,
    ) -> Result<(), String> {
        let trust = TreeTrust::GuestWritable {
            staging: run.parent().unwrap_or(run).to_path_buf(),
        };
        let bytes = read_stable_at(dir, "session.json".as_ref(), &trust, LIMIT)
            .map_err(|_| unsafe_part("record file"))?
            .bytes;
        if redaction.is_some_and(|r| r.at_least(RECORD_SECRET_MIN).redact_bytes(&bytes) != bytes) {
            return Err(unsafe_part("redacted metadata"));
        }
        match record(id, &bytes) {
            Ok(_) => Ok(()),
            Err(EngineError::NativeResumeUnsupported { reason, .. }) => Err(reason),
            Err(_) => Err(unsafe_part("record")),
        }
    }

    fn payloads(dir: &OwnedFd) -> Result<(), String> {
        let name: &OsStr = "conversation.jsonl".as_ref();
        let bad = |_| unsafe_part("conversation file");
        if let Some(found) = stat(dir, name).map_err(bad)? {
            if !plain_file(&found) {
                return Err(unsafe_part("conversation file"));
            }
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            let file = openat(dir, name, flags, Mode::empty()).map_err(bad)?;
            let mut line = Vec::new();
            std::fs::File::from(file)
                .take(129)
                .read_to_end(&mut line)
                .map_err(|_| unsafe_part("conversation file"))?;
            let end = line.iter().position(|b| *b == b'\n');
            if !header(&line[..end.unwrap_or(line.len())]) {
                return Err(unsafe_part("conversation header"));
            }
        }
        let bad = || unsafe_part("blobs");
        let mut budget = ENTRY_LIMIT;
        if let Some((blobs, names)) =
            children(dir, "blobs".as_ref(), &mut budget).map_err(|_| bad())?
        {
            for name in names.iter().filter(|n| n.to_str().is_some_and(hex)) {
                if !stat(&blobs, name)
                    .is_ok_and(|found| found.is_some_and(|found| plain_file(&found)))
                {
                    return Err(bad());
                }
            }
        }
        Ok(())
    }

    fn hook_state(
        dir: &OwnedFd,
        redaction: Option<&RedactionSet>,
        qualified_hooks: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        // A name, unlike a value, can explain the refusal. Cap, redact and
        // escape even these untrusted segments.
        let display = |name: &OsStr| {
            let name = name.to_string_lossy();
            let clean = redaction.map_or_else(|| name.to_string(), |r| r.redact(&name));
            clean.escape_debug().take(96).collect::<String>()
        };
        let refuse = |what: String| {
            format!(
                "aw_hook_state_unqualified '{what}'. Start a new session with supported \
                 first-party hooks"
            )
        };
        let layout = |_| refuse("hooks".into());
        let mut budget = ENTRY_LIMIT;
        let Some((root, names)) = children(dir, "hooks".as_ref(), &mut budget).map_err(layout)?
        else {
            return Ok(());
        };
        for hook in names {
            let Some((state, keys)) =
                children(&root, &hook, &mut budget).map_err(|_| refuse(display(&hook)))?
            else {
                return Err(refuse(display(&hook)));
            };
            for key in keys {
                let known = hook
                    .to_str()
                    .zip(key.to_str())
                    .is_some_and(|(hook, key)| qualified(qualified_hooks, hook, key));
                if !known
                    || !stat(&state, &key)
                        .is_ok_and(|found| found.is_some_and(|found| plain_file(&found)))
                {
                    return Err(refuse(format!("{}/{}", display(&hook), display(&key))));
                }
            }
        }
        Ok(())
    }
}

/// Reduce a stopped run to the history it may publish, before a closing
/// profile can persist with trust records, logs or approvals in it.
pub(super) fn purge(
    run: &Path,
    redaction: Option<&RedactionSet>,
    hooks: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, EngineError> {
    use crate::data::fs::agent_profiles::remove_tree;
    // The guest wrote these names. Never list or delete through a link.
    fn prune(dir: &Path, keep: &dyn Fn(&str) -> bool) -> Result<(), EngineError> {
        match std::fs::symlink_metadata(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(EngineError::io(dir, e)),
            Ok(m) if !m.is_dir() => return Ok(remove_tree(dir)?),
            Ok(_) => {}
        }
        for entry in std::fs::read_dir(dir).map_err(|e| EngineError::io(dir, e))? {
            let entry = entry.map_err(|e| EngineError::io(dir, e))?;
            if !entry.file_name().to_str().is_some_and(keep) {
                remove_tree(&entry.path())?;
            }
        }
        Ok(())
    }
    let verdict = judge(run, redaction, hooks)?;
    let mut dir = run.to_path_buf();
    for part in Path::new(SESSIONS).iter() {
        prune(&dir, &|name| part == name)?;
        dir.push(part);
    }
    // Without its record a session cannot be kept, so an interrupted removal
    // never leaves one that has only lost the state it was refused for.
    for id in verdict.refused.keys() {
        remove_tree(&dir.join(id).join("session.json"))?;
    }
    prune(&dir, &|id| verdict.kept.contains(id))?;
    for id in &verdict.kept {
        prune(&dir.join(id), &|name| {
            matches!(name, "session.json" | "conversation.jsonl" | "blobs")
        })?;
    }
    Ok(verdict.refused)
}

pub(super) fn export(
    run: &Path,
    tree: &Path,
    redaction: Option<&RedactionSet>,
    hooks: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, EngineError> {
    let verdict = judge(run, redaction, hooks)?;
    let record_set = redaction.map(|r| r.at_least(RECORD_SECRET_MIN));
    let payload_set = redaction.map(|r| r.at_least(PAYLOAD_SECRET_MIN));
    super::super::session_seed::copy_run_tree(
        run,
        tree,
        &|p| match p
            .strip_prefix(SESSIONS)
            .ok()
            .and_then(|rel| rel.iter().next())
        {
            Some(id) if !id.to_str().is_some_and(|id| verdict.kept.contains(id)) => Selection::Skip,
            _ => selected(p),
        },
        &|p, b| {
            let (Some(record), Some(payload)) = (&record_set, &payload_set) else {
                return sanitize(p, b);
            };
            if p.ends_with("session.json") {
                if record.redact_bytes(&b) != b {
                    return Err(invalid("redacted metadata"));
                }
                return sanitize(p, b);
            }
            sanitize(p, payload.redact_bytes(&b))
        },
    )?;
    check_payloads(tree, payload_set.as_ref())?;
    if redaction.is_some_and(|r| r.is_retired()) {
        return Err(EngineError::Config("output_incomplete".into()));
    }
    // Checked on the result, independently of the selection above.
    let mut files = Vec::new();
    super::list_files(tree, tree, &mut files)?;
    if files.iter().any(|(path, _)| {
        !matches!(
            selected(Path::new(path)),
            Selection::BoundedFile(_) | Selection::StreamFile
        )
    }) {
        return Err(invalid("generation"));
    }
    Ok(verdict.refused)
}
