//! The one redaction implementation (WI 0149 §6).
//!
//! A per-run [`RedactionSet`] collects every secret value that enters a grant
//! (env token, pasted token, `gh auth token`, `acquire` output). Layer 1 runs
//! all text that leaves a container step through [`RedactionSet::redact`]
//! before any frontend, log or failure file sees it. Clones share one set, so
//! a token registered late (a pre-teardown refresh) reaches every holder.

use std::sync::{Arc, Mutex, RwLock, Weak};

use super::credential::SecretString;

/// A live stream's held-back bytes, as registered with its set.
type StreamBuffer = Weak<Mutex<Vec<u8>>>;

/// A string in a login file is hidden when it has at least this many
/// characters. Ordinary words, and the short names such files hold beside
/// their tokens (`oauth`, `bearer`, a plan), are shorter and stay readable;
/// tokens, keys and account identifiers are at least this long.
pub const LOGIN_VALUE_MIN_CHARS: usize = 20;

/// A larger login file is not read: it is no token store awman knows.
const LOGIN_FILE_MAX_BYTES: u64 = 1024 * 1024;

/// The values to hide in output for one login file: every string value of
/// its JSON of at least [`LOGIN_VALUE_MIN_CHARS`] characters, whatever its
/// key. Comments are allowed, as Copilot writes them. A string that itself
/// holds JSON is searched as well. In a file that is not JSON each word is a
/// value (a bare token). An email address is not hidden: it
/// is the one long value in these files that can be told from a secret by
/// its form alone.
pub fn login_values(contents: &[u8]) -> Vec<SecretString> {
    fn strings(value: &serde_json::Value, found: &mut Vec<String>) {
        use serde_json::Value;
        match value {
            Value::String(text) => {
                if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text)
                {
                    strings(&inner, found);
                }
                found.push(text.clone());
            }
            Value::Array(items) => items.iter().for_each(|item| strings(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| strings(field, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    let text = std::str::from_utf8(contents).unwrap_or_default();
    match crate::data::jsonc::parse_tolerant(text) {
        Ok(value) => strings(&value, &mut found),
        Err(_) => found.extend(
            text.split(|c: char| c.is_whitespace() || "\"',".contains(c))
                .map(str::to_owned),
        ),
    }
    found
        .into_iter()
        .filter(|text| text.chars().count() >= LOGIN_VALUE_MIN_CHARS && !is_email(text))
        .map(SecretString::new)
        .collect()
}

/// `name@host.tld`, with only the characters that addresses commonly use.
fn is_email(text: &str) -> bool {
    let Some((name, host)) = text.split_once('@') else {
        return false;
    };
    let plain = |part: &str, more: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
    };
    let tld = host.rsplit_once('.').map_or("", |(_, tld)| tld);
    plain(name, "._%+-")
        && plain(host, ".-")
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// [`login_values`] of the login file at `path`, or of every file below a
/// login folder, as it is now. Links are not followed. What is absent or
/// cannot be read holds no value.
pub fn login_values_at(path: &std::path::Path) -> Vec<SecretString> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if metadata.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        return entries
            .flatten()
            .flat_map(|entry| login_values_at(&entry.path()))
            .collect();
    }
    if !metadata.is_file() || metadata.len() > LOGIN_FILE_MAX_BYTES {
        return Vec::new();
    }
    std::fs::read(path)
        .map(|contents| login_values(&contents))
        .unwrap_or_default()
}

/// What must outlive this process about a run's set: a durable record of
/// which values it holds, without the values (see
/// [`redaction_proof`](super::redaction_proof)).
pub trait RedactionLedger: Send + Sync {
    /// Record `values` durably before the set protects any output with them.
    /// A ledger that cannot do so voids itself, so that nothing can be proven
    /// from it. `Err` means that it could do neither.
    fn record(&self, values: &[SecretString]) -> Result<(), LedgerLost>;
    /// The set no longer holds its values: nothing may be proven from now on.
    fn void(&self) -> Result<(), LedgerLost>;
}

/// The ledger on disk may still claim to be complete although it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerLost;

/// The values as they were registered, without their encoded forms.
#[derive(Default)]
struct Originals {
    values: Vec<SecretString>,
    ledger: Option<Arc<dyn RedactionLedger>>,
}

#[derive(Clone, Default)]
pub struct RedactionSet {
    inner: Arc<RwLock<Vec<SecretString>>>,
    /// Locked after `inner` where both are needed, never the other way round.
    originals: Arc<Mutex<Originals>>,
    retired: Arc<std::sync::atomic::AtomicBool>,
    /// Held-back plaintext of every live [`RedactionStream`] on this set, so
    /// retirement scrubs it at once rather than on the stream's next use.
    streams: Arc<Mutex<Vec<StreamBuffer>>>,
    /// The last bytes that a person typed into the run's terminal, and when
    /// the last of them was typed.
    typed: Arc<Mutex<(Vec<u8>, Option<std::time::Instant>)>>,
}

impl RedactionSet {
    pub const MAX_BYTES: usize = 16 * 1024 * 1024;
    pub const MARK: &'static str = "***";
    /// A value, a line of it or an encoded form with fewer characters, spaces
    /// around it not counted, is not hidden, whatever its source. `1`, `{` or
    /// `error` is everywhere in ordinary output, and masking it would damage
    /// the agent's own records.
    pub const MIN_LEN: usize = 8;

    /// How much typed input is remembered for [`RedactionStream::for_terminal`].
    const TYPED_KEPT: usize = 256;
    /// A terminal echoes at once. Output that comes later than this after
    /// the last typed byte is no echo.
    const ECHO_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

    pub fn new() -> Self {
        Self::default()
    }

    /// Remember what a person typed into the run's terminal. What they type
    /// is theirs to show: see [`RedactionStream::for_terminal`].
    pub fn typed(&self, bytes: &[u8]) {
        let mut typed = self.typed.lock().unwrap_or_else(|e| e.into_inner());
        typed.0.extend_from_slice(bytes);
        let excess = typed.0.len().saturating_sub(Self::TYPED_KEPT);
        typed.0.drain(..excess);
        typed.1 = Some(std::time::Instant::now());
    }

    fn long_enough(text: &str) -> bool {
        text.trim().chars().count() >= Self::MIN_LEN
    }

    /// Register `secret`. Duplicates and values shorter than [`Self::MIN_LEN`]
    /// are ignored. Kept sorted longest-first so a secret that contains
    /// another is replaced whole.
    pub fn add(&self, secret: SecretString) {
        if !Self::long_enough(secret.expose()) || self.is_retired() {
            return;
        }
        if self.enroll(std::slice::from_ref(&secret)).is_err() {
            self.clear();
            return;
        }
        // A JSON object is also read like a login file. Its strings are hidden
        // as they are and as written inside another JSON string.
        let text = secret.expose();
        if let Ok(serde_json::Value::Object(_)) = serde_json::from_str(text) {
            for value in login_values(text.as_bytes()) {
                let json = serde_json::to_string(value.expose()).expect("string serialization");
                self.protect(SecretString::new(&json[1..json.len() - 1]));
                self.protect(value);
            }
        }
        self.protect(secret);
    }

    /// Protect output with `secret` and its encoded forms.
    fn protect(&self, secret: SecretString) {
        // Output events are line-oriented. Also protect complete lines of a
        // multiline value; arbitrary fragments across separate events are not
        // buffered, since doing so would delay publication indefinitely.
        use base64::Engine as _;
        let text = secret.expose();
        let mut forms: Vec<String> = text.lines().map(str::to_string).collect();
        let json = serde_json::to_string(text).expect("string serialization");
        forms.push(json[1..json.len() - 1].into());
        forms.push(text.chars().filter(|c| !c.is_control()).collect());
        let encoded: String = text
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        forms.push(encoded);
        forms.push(base64::engine::general_purpose::STANDARD.encode(text));
        forms.push(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text));
        let mut secrets = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if secrets.iter().any(|s| s.expose() == secret.expose()) {
            return;
        }
        let mut incoming = vec![secret];
        for value in forms
            .into_iter()
            .filter(|s| Self::long_enough(s))
            .map(SecretString::new)
        {
            if !secrets
                .iter()
                .chain(incoming.iter())
                .any(|s| s.expose() == value.expose())
            {
                incoming.push(value);
            }
        }
        let retained = secrets.iter().map(|s| s.expose().len()).sum::<usize>();
        let additional = incoming.iter().map(|s| s.expose().len()).sum::<usize>();
        if retained.saturating_add(additional) > Self::MAX_BYTES {
            self.retired
                .store(true, std::sync::atomic::Ordering::SeqCst);
            secrets.clear();
            drop(secrets);
            self.forget_originals();
            self.scrub_streams();
            return;
        }
        secrets.extend(incoming);
        secrets.sort_by_key(|s| std::cmp::Reverse(s.expose().len()));
    }

    /// Transactional enrollment for an accepted update. A refused bundle leaves
    /// existing output and its budget intact, including encoded forms.
    pub fn try_add_many(
        &self,
        values: impl IntoIterator<Item = SecretString>,
    ) -> Result<(), &'static str> {
        let values: Vec<SecretString> = values
            .into_iter()
            .filter(|value| Self::long_enough(value.expose()))
            .collect();
        let incoming = Self::new();
        for value in &values {
            incoming.add(value.clone());
        }
        if incoming.is_retired() || self.is_retired() {
            return Err("output_incomplete");
        }
        let incoming = incoming.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut retained = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if self.is_retired() {
            return Err("output_incomplete");
        }
        let additions: Vec<_> = incoming
            .iter()
            .filter(|value| !retained.iter().any(|v| v.expose() == value.expose()))
            .cloned()
            .collect();
        let size = retained
            .iter()
            .chain(additions.iter())
            .map(|s| s.expose().len())
            .sum::<usize>();
        if size > Self::MAX_BYTES {
            return Err("output_incomplete");
        }
        if self.enroll(&values).is_err() {
            drop(retained);
            self.clear();
            return Err("output_incomplete");
        }
        retained.extend(additions);
        retained.sort_by_key(|s| std::cmp::Reverse(s.expose().len()));
        Ok(())
    }

    /// An independent copy without the values shorter than `min` characters.
    /// A retired set stays retired, so the copy withholds everything too.
    /// Later registrations on `self` are not followed.
    pub fn at_least(&self, min: usize) -> Self {
        let secrets = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let kept = secrets
            .iter()
            .filter(|s| s.expose().chars().count() >= min)
            .cloned()
            .collect();
        Self {
            inner: Arc::new(RwLock::new(kept)),
            retired: Arc::new(std::sync::atomic::AtomicBool::new(self.is_retired())),
            // A copy for comparison only: it proves nothing and has no ledger.
            ..Self::default()
        }
    }

    /// Replace every exact occurrence of a registered secret with [`Self::MARK`].
    pub fn redact(&self, text: &str) -> String {
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return Self::MARK.into();
        }
        let secrets = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if self.is_retired() {
            return Self::MARK.into();
        }
        let mut ranges = Vec::new();
        for secret in secrets.iter() {
            let needle = secret.expose();
            let mut at = 0;
            while let Some(offset) = text[at..].find(needle) {
                let start = at + offset;
                ranges.push((start, start + needle.len()));
                at = start
                    + text[start..]
                        .chars()
                        .next()
                        .expect("nonempty match")
                        .len_utf8();
            }
            // Text framers may have cut a credential at their byte bound.
            let end = text
                .strip_suffix('…')
                .or_else(|| text.strip_suffix(" [line truncated]"));
            if let Some(end) = end {
                for (index, _) in needle.char_indices().skip(1) {
                    if index >= 4 && end.ends_with(&needle[..index]) {
                        ranges.push((end.len() - index, text.len()));
                    }
                }
            }
        }
        String::from_utf8(replace_ranges(text.as_bytes(), ranges)).expect("UTF-8 match boundaries")
    }

    /// Byte-level variant for raw process output that may not be UTF-8.
    pub fn redact_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return Self::MARK.as_bytes().to_vec();
        }
        let secrets = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut ranges = Vec::new();
        for secret in secrets.iter() {
            let needle = secret.expose().as_bytes();
            ranges.extend(
                bytes
                    .windows(needle.len())
                    .enumerate()
                    .filter(|(_, part)| *part == needle)
                    .map(|(at, _)| (at, at + needle.len())),
            );
        }
        replace_ranges(bytes, ranges)
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn is_empty(&self) -> bool {
        !self.retired.load(std::sync::atomic::Ordering::SeqCst)
            && self
                .inner
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    /// Register every secret `other` holds now (its later registrations are
    /// not followed). Absorbing a set into itself is a no-op.
    pub fn absorb(&self, other: &RedactionSet) {
        if other.is_retired() {
            self.clear();
            return;
        }
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return;
        }
        let values: Vec<SecretString> = other
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let originals = other.originals().values.clone();
        for value in originals {
            self.add(value);
        }
        for value in values {
            if !self.is_retired() {
                self.protect(value);
            }
        }
    }

    fn originals(&self) -> std::sync::MutexGuard<'_, Originals> {
        self.originals.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remember `values` as registered, in the ledger first. A value that is
    /// already protected as another one's encoded form is still recorded:
    /// what is proven must not depend on the order of registration.
    fn enroll(&self, values: &[SecretString]) -> Result<(), LedgerLost> {
        let mut originals = self.originals();
        let mut new: Vec<SecretString> = Vec::new();
        for value in values {
            let known = |held: &SecretString| held.expose() == value.expose();
            if !originals.values.iter().any(known) && !new.iter().any(known) {
                new.push(value.clone());
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        if let Some(ledger) = &originals.ledger {
            ledger.record(&new)?;
        }
        originals.values.extend(new);
        Ok(())
    }

    /// Record every value this set holds, and from now on every value it is
    /// given before it takes effect. Replaces an earlier ledger.
    pub fn track(&self, ledger: Arc<dyn RedactionLedger>) -> Result<(), LedgerLost> {
        let mut originals = self.originals();
        if self.is_retired() {
            return ledger.void();
        }
        ledger.record(&originals.values)?;
        originals.ledger = Some(ledger);
        Ok(())
    }

    /// Digest every value as it was registered. The values stay in the set.
    pub(super) fn digests(&self, digest: impl Fn(&[u8]) -> String) -> Vec<(SecretString, String)> {
        self.originals()
            .values
            .iter()
            .map(|value| (value.clone(), digest(value.expose().as_bytes())))
            .collect()
    }

    fn forget_originals(&self) {
        let mut originals = self.originals();
        originals.values.clear();
        if let Some(ledger) = originals.ledger.take() {
            if ledger.void().is_err() {
                tracing::error!("the record of a retired redaction set could not be removed");
            }
        }
    }

    /// Retire values once publication has permanently closed for the command.
    pub fn clear(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.forget_originals();
        self.scrub_streams();
    }

    /// Zero and drop the plaintext every live stream holds back. Called only
    /// after `retired` is set and without the `inner` lock held (a stream
    /// takes its buffer lock before `inner`).
    fn scrub_streams(&self) {
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        for pending in streams.iter().filter_map(Weak::upgrade) {
            scrub_buffer(&mut pending.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    fn register_stream(&self, pending: &Arc<Mutex<Vec<u8>>>) {
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams.retain(|weak| weak.strong_count() > 0);
        streams.push(Arc::downgrade(pending));
    }

    /// Walk text and data keys, including future fields and agent-authored maps.
    pub fn redact_json(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.redact(text),
            serde_json::Value::Array(values) => {
                for value in values {
                    self.redact_json(value);
                }
            }
            serde_json::Value::Object(values) => {
                let original = std::mem::take(values);
                for (key, mut value) in original {
                    self.redact_json(&mut value);
                    values.insert(self.redact(&key), value);
                }
            }
            _ => {}
        }
    }

    /// No event variant can opt out of redaction. Protect the outer enum tag
    /// only; if a structural string elsewhere changes, withhold the event.
    pub fn redact_event(
        &self,
        payload: crate::data::execution_event::EventPayload,
    ) -> crate::data::execution_event::EventPayload {
        use crate::data::execution_event::EventPayload;
        if self.is_empty() {
            return payload;
        }
        // Terminal status and exit code are protocol facts, not agent text.
        // Keep them usable even for a secret such as "done" or "0".
        if let EventPayload::CommandStatus {
            status,
            exit_code,
            error,
            mut result,
        } = payload
        {
            if let Some(result) = &mut result {
                self.redact_result(result);
            }
            return EventPayload::CommandStatus {
                status,
                exit_code,
                error: error.map(|e| self.redact(&e)),
                result,
            };
        }
        if matches!(payload, EventPayload::Done) {
            return payload;
        }
        let converted = serde_json::to_value(&payload).ok().and_then(|mut value| {
            let tag = value.get("type").cloned();
            // Preserve envelope schema; data-keyed maps are still walked.
            if let Some(data) = value.get_mut("data") {
                self.redact_json(data);
            }
            if let Some(tag) = tag {
                value["type"] = tag;
            }
            serde_json::from_value(value).ok()
        });
        converted.unwrap_or_else(|| EventPayload::StatusMessage {
            phase: "redaction".into(),
            message: "*** event withheld: redaction".into(),
        })
    }

    /// Attribution can include an agent-authored step name too. If redacting
    /// structural metadata makes it invalid, omit the attribution safely.
    pub fn redact_source(
        &self,
        source: crate::data::execution_event::EventSource,
    ) -> Option<crate::data::execution_event::EventSource> {
        if self.is_empty() {
            return Some(source);
        }
        let mut value = serde_json::to_value(source).ok()?;
        self.redact_json(&mut value);
        serde_json::from_value(value).ok()
    }

    /// The same walk before result sidecars and database rows are written.
    pub fn redact_result(&self, result: &mut crate::data::fs::api_db::CommandResult) {
        if self.is_empty() {
            return;
        }
        if let Ok(original) = serde_json::to_value(&*result) {
            let mut value = original.clone();
            self.redact_fields(&mut value);
            // Preserve only these established protocol fields, by full path.
            // A future arbitrary map named `code` still receives redaction.
            for path in ["/outcome", "/stage", "/failure/stage", "/failure/code"] {
                if let (Some(original), Some(redacted)) =
                    (original.pointer(path), value.pointer_mut(path))
                {
                    *redacted = original.clone();
                }
            }
            if let (Some(original), Some(redacted)) = (
                original.get("failed_steps").and_then(|v| v.as_array()),
                value.get_mut("failed_steps").and_then(|v| v.as_array_mut()),
            ) {
                for (original, redacted) in original.iter().zip(redacted) {
                    redacted["phase"] = original["phase"].clone();
                }
            }
            for field in ["data", "setup_error"] {
                if let Some(original) = original.get(field).cloned() {
                    let mut original = original;
                    self.redact_json(&mut original);
                    value[field] = original;
                }
            }
            if let Ok(redacted) = serde_json::from_value(value) {
                *result = redacted;
                return;
            }
        }
        // Never retain an unredacted result on a conversion failure.
        *result = crate::data::fs::api_db::CommandResult {
            exit_code: result.exit_code,
            outcome: result.outcome,
            error: Some("*** result withheld: redaction".into()),
            ..Default::default()
        };
    }
    fn redact_fields(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.redact(text),
            serde_json::Value::Array(array) => {
                for value in array {
                    self.redact_fields(value);
                }
            }
            serde_json::Value::Object(map) => {
                for value in map.values_mut() {
                    self.redact_fields(value);
                }
            }
            _ => {}
        }
    }
}

impl std::fmt::Debug for RedactionSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.inner.read().unwrap_or_else(|e| e.into_inner()).len();
        write!(f, "RedactionSet(<{n} secrets>)")
    }
}

/// Union overlapping and adjacent ranges, sorted by start.
fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn replace_ranges(haystack: &[u8], ranges: Vec<(usize, usize)>) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let merged = merge_ranges(ranges);
    let mut at = 0;
    for (start, end) in merged {
        out.extend_from_slice(&haystack[at..start]);
        out.extend_from_slice(RedactionSet::MARK.as_bytes());
        at = end;
    }
    out.extend_from_slice(&haystack[at..]);
    out
}

/// Incremental redaction whose concatenated output equals
/// [`RedactionSet::redact_bytes`] over the whole input for a fixed secret set.
///
/// Matches are unioned exactly as in the whole-buffer form (overlapping and
/// adjacent matches become one mark), including unions that span feeds. Only
/// a suffix that is a proper prefix of some secret is held back, so pending
/// plaintext never exceeds the longest secret minus one byte. A union that
/// still touches the held region is announced with its mark at once and then
/// only remembered (`open`, `masked`) so later bytes can extend it.
pub struct RedactionStream {
    set: RedactionSet,
    /// Held-back plaintext. Shared with the set's registry so retirement
    /// scrubs it immediately, even while this stream sits idle.
    pending: Arc<Mutex<Vec<u8>>>,
    /// Leading bytes of `pending` already covered by an emitted mark.
    masked: usize,
    /// The last emitted mark may still be extended by the next bytes.
    open: bool,
    /// See [`Self::for_terminal`].
    terminal: bool,
    /// Leading bytes of `pending` already emitted as a typed echo.
    shown: usize,
}
impl RedactionStream {
    pub fn new(set: RedactionSet) -> Self {
        let pending = Arc::new(Mutex::new(Vec::new()));
        set.register_stream(&pending);
        Self {
            set,
            pending,
            masked: 0,
            open: false,
            terminal: false,
            shown: 0,
        }
    }
    /// For the output of a terminal that a person types into. A terminal
    /// echoes each typed character, and one that could begin a hidden value
    /// would otherwise be held back until more output arrives. Held-back
    /// bytes that are exactly what the person typed ([`RedactionSet::typed`])
    /// are emitted at once and remembered: if the value goes on with bytes
    /// that were not typed, the rest of it is still hidden. So a value that
    /// someone types in full is shown, and a value that a program prints is
    /// hidden, except for what the person typed just before
    /// ([`RedactionSet::ECHO_WITHIN`]).
    pub fn for_terminal(mut self) -> Self {
        self.terminal = true;
        self
    }
    fn release_typed(&mut self, pending: &[u8]) -> Vec<u8> {
        if !self.terminal || self.masked > 0 || self.shown >= pending.len() {
            return Vec::new();
        }
        let typed = self.set.typed.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = typed
            .1
            .is_some_and(|at| at.elapsed() <= RedactionSet::ECHO_WITHIN);
        if !fresh || !typed.0.windows(pending.len()).any(|part| part == pending) {
            return Vec::new();
        }
        let echo = pending[self.shown..].to_vec();
        self.shown = pending.len();
        echo
    }
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.drain(bytes, false)
    }
    pub fn finish(&mut self) -> Vec<u8> {
        self.drain(&[], true)
    }
    /// Plaintext bytes currently held back (bounded by the longest secret).
    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
    fn scrub(&mut self) {
        scrub_buffer(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        self.masked = 0;
        self.open = false;
        self.shown = 0;
    }
    fn drain(&mut self, bytes: &[u8], finished: bool) -> Vec<u8> {
        let shared = Arc::clone(&self.pending);
        let mut pending = shared.lock().unwrap_or_else(|e| e.into_inner());
        if self.set.is_retired() {
            scrub_buffer(&mut pending);
            self.masked = 0;
            self.open = false;
            self.shown = 0;
            return RedactionSet::MARK.as_bytes().to_vec();
        }
        pending.extend_from_slice(bytes);
        // A value that is typed whole is shown whole, its last byte included.
        let echo = self.release_typed(&pending);
        let secrets = self.set.inner.read().unwrap_or_else(|e| e.into_inner());
        if self.set.is_retired() {
            drop(secrets);
            scrub_buffer(&mut pending);
            self.masked = 0;
            self.open = false;
            self.shown = 0;
            return RedactionSet::MARK.as_bytes().to_vec();
        }
        let len = pending.len();
        let mut ranges = Vec::new();
        if self.masked > 0 {
            ranges.push((0, self.masked));
        }
        for secret in secrets.iter() {
            let needle = secret.expose().as_bytes();
            if needle.is_empty() || needle.len() > len {
                continue;
            }
            ranges.extend(
                pending
                    .windows(needle.len())
                    .enumerate()
                    .filter(|(_, part)| *part == needle)
                    .map(|(at, _)| (at, at + needle.len())),
            );
        }
        let merged = merge_ranges(ranges);
        // Earliest suffix that could still grow into a registered secret.
        let mut hold = len;
        if !finished {
            for secret in secrets.iter() {
                let needle = secret.expose().as_bytes();
                let longest = needle.len().saturating_sub(1).min(len);
                if let Some(k) = (1..=longest)
                    .rev()
                    .find(|k| pending.ends_with(&needle[..*k]))
                {
                    hold = hold.min(len - k);
                }
            }
        }
        drop(secrets);
        if hold == 0 && !finished {
            // Nothing else can be released yet; keep the open-mark state as is.
            return echo;
        }
        let mut output = echo;
        let mut at = 0;
        let mut open_after = false;
        let mut masked_after = 0;
        // What was emitted as a typed echo is not emitted again.
        let shown = self.shown;
        let unshown = |from: usize, to: usize| from.max(shown).min(to)..to;
        for &(start, end) in merged.iter().take_while(|(start, _)| *start < hold) {
            output.extend_from_slice(&pending[unshown(at, start)]);
            if end <= shown {
                // Typed whole and shown whole: there is nothing to mark.
                at = end;
                continue;
            }
            if !(start == 0 && self.open) {
                output.extend_from_slice(RedactionSet::MARK.as_bytes());
            }
            at = end;
            if end >= hold {
                // The union reaches the held region: it may still grow.
                open_after = true;
                masked_after = end - hold;
                at = hold;
                break;
            }
        }
        output.extend_from_slice(&pending[unshown(at, hold)]);
        if finished {
            scrub_buffer(&mut pending);
            self.masked = 0;
            self.open = false;
            self.shown = 0;
            return output;
        }
        pending[..hold].fill(0);
        pending.drain(..hold);
        zero_spare(&mut pending);
        self.masked = masked_after;
        self.open = open_after;
        self.shown = shown.saturating_sub(hold);
        output.extend(self.release_typed(&pending));
        output
    }
}
/// Zero `buffer`'s bytes and spare capacity (which may hold copies left by
/// an earlier shift), then empty it.
fn scrub_buffer(buffer: &mut Vec<u8>) {
    buffer.fill(0);
    buffer.clear();
    zero_spare(buffer);
}

fn zero_spare(buffer: &mut Vec<u8>) {
    buffer
        .spare_capacity_mut()
        .fill(std::mem::MaybeUninit::new(0));
}
impl Drop for RedactionStream {
    fn drop(&mut self) {
        self.scrub();
    }
}

/// A bounded streaming redactor for transcript publication. Decoding is left to
/// consumers; secret matches may cross arbitrary read boundaries.
pub struct RedactedReader<R> {
    input: R,
    stream: RedactionStream,
    ready: std::io::Cursor<Vec<u8>>,
    ended: bool,
}
impl<R: std::io::Read> RedactedReader<R> {
    pub fn new(input: R, set: RedactionSet) -> Self {
        Self {
            input,
            stream: RedactionStream::new(set),
            ready: std::io::Cursor::new(Vec::new()),
            ended: false,
        }
    }
}
impl<R: std::io::Read> std::io::Read for RedactedReader<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.ready.read(output)?;
            if n != 0 || self.ended {
                return Ok(n);
            }
            let mut chunk = [0u8; 64 * 1024];
            let n = self.input.read(&mut chunk)?;
            let bytes = if n == 0 {
                self.ended = true;
                self.stream.finish()
            } else {
                self.stream.feed(&chunk[..n])
            };
            self.ready = std::io::Cursor::new(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::execution_event::EventPayload;
    use serde_json::json;

    fn found(contents: &str) -> Vec<String> {
        let values = login_values(contents.as_bytes());
        values.iter().map(|v| v.expose().to_owned()).collect()
    }

    #[test]
    fn a_login_file_gives_its_long_strings_whatever_their_keys() {
        let (at, below) = ("a".repeat(20), "b".repeat(19));
        let inner = json!({"deep": [format!("inner-{at}")]}).to_string();
        let file = json!({
            "auth_mode": "chatgpt", "type": "oauth", "token_type": "bearer",
            "access": format!("access-{at}"), "some new key": [{"x": at}],
            "short": below, "expires": 4102444800000u64, "none": null,
            "wrapped": inner,
        });
        let mut values = found(&file.to_string());
        values.sort();
        let mut expected = [
            format!("access-{at}"),
            at,
            format!("inner-{}", "a".repeat(20)),
            inner,
        ];
        expected.sort();
        assert_eq!(values, expected);
        // Characters are counted, not bytes.
        assert!(found(&json!(["é".repeat(19)]).to_string()).is_empty());
        assert_eq!(found(&json!(["é".repeat(20)]).to_string()).len(), 1);
    }

    /// One minimum for the value, each line of it and each encoded form.
    #[test]
    fn a_value_is_hidden_from_eight_characters_on() {
        for shown in [
            "1",
            "error",
            "1234567",
            "  1234567  ",
            "        ",
            "a b/c%d",
        ] {
            let set = RedactionSet::new();
            set.add(SecretString::new(shown));
            set.try_add_many([SecretString::new(shown)]).unwrap();
            assert!(set.is_empty(), "{shown:?}");
        }
        for hidden in ["12345678", "éééééééé", "a b/c%de"] {
            let set = RedactionSet::new();
            set.add(SecretString::new(hidden));
            assert_eq!(set.redact(hidden), "***");
        }
        let set = RedactionSet::new();
        set.add(SecretString::new("{\n      }\nlong enough\n"));
        assert_eq!(set.redact("{ a\n      } long enough"), "{ a\n      } ***");
    }

    #[test]
    fn a_json_object_hides_its_long_strings_in_every_form() {
        let (long, short) = ("synthetic \"key\"\nsecond line of it", "service_account");
        let value = json!({"type": short, "deep": [{"key": long}]}).to_string();
        let set = RedactionSet::new();
        set.add(SecretString::new(value));
        let escaped = |text: &str| {
            let json = serde_json::to_string(text).unwrap();
            json[1..json.len() - 1].to_owned()
        };
        let once = escaped(long);
        for form in [long, &once, &escaped(&once), "second line of it"] {
            assert_eq!(set.redact(&format!("<{form}>")), "<***>");
        }
        assert_eq!(set.redact(short), short);
        // Only an object is read like this, not any JSON.
        let set = RedactionSet::new();
        set.add(SecretString::new(json!([long]).to_string()));
        assert_eq!(set.redact("second line of it"), "second line of it");
    }

    #[test]
    fn a_login_file_with_comments_gives_its_values_and_no_punctuation() {
        let file = "// This file is managed automatically.\n{\n  \"tokens\": {\n    \"host\": \"synthetic-token-0123456789\"\n  }\n}\n";
        assert_eq!(found(file), ["synthetic-token-0123456789"]);
        // Also while it is only half written.
        let set = RedactionSet::new();
        for value in login_values(&file.as_bytes()[..file.len() - 4]) {
            set.add(value);
        }
        assert_eq!(set.redact("fn main() {\n}\n"), "fn main() {\n}\n");
        assert_eq!(set.redact("synthetic-token-0123456789"), "***");
    }

    #[test]
    fn a_login_file_that_is_not_json_gives_its_long_words() {
        assert_eq!(
            found("  bare-token-0123456789\n"),
            ["bare-token-0123456789"]
        );
        for ordinary in ["bearer\n", ""] {
            assert!(found(ordinary).is_empty());
        }
        assert!(login_values(&[0xff; 40]).is_empty());
    }

    #[test]
    fn a_login_path_is_a_file_or_every_file_below_a_folder() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("logins");
        std::fs::create_dir_all(folder.join("server")).unwrap();
        std::fs::write(folder.join("one"), "first-token-0123456789").unwrap();
        let second = json!({"kind": "oauth", "token": "second-token-0123456789"});
        std::fs::write(folder.join("server/two.json"), second.to_string()).unwrap();
        let at = |path: &std::path::Path| {
            let values = login_values_at(path);
            let mut values: Vec<_> = values.iter().map(|v| v.expose().to_owned()).collect();
            values.sort();
            values
        };
        assert_eq!(
            at(&folder),
            ["first-token-0123456789", "second-token-0123456789"]
        );
        assert_eq!(at(&folder.join("one")), ["first-token-0123456789"]);
        assert!(at(&root.path().join("absent")).is_empty());
    }

    #[test]
    fn all_event_payloads_and_nested_results_use_the_generic_string_walk() {
        let set = RedactionSet::new();
        let secret = "test-secret-events";
        set.add(SecretString::new(secret));
        let terminal = crate::data::ids::TerminalId::new();
        // Serde fixtures deliberately avoid an exhaustive Rust match: adding a
        // variant elsewhere must compile without editing this redactor.
        let fixtures = [
            json!({"type":"stdout_line","data":format!("{secret} {secret}")}),
            json!({"type":"stderr_line","data":secret}),
            json!({"type":"status_message","data":{"phase":"main","message":secret}}),
            json!({"type":"step_activity","data":{"kind":"message","summary":secret}}),
            json!({"type":"workflow_step_transition","data":{"step_name":secret,"step_index":0,"from_status":"pending","to_status":"running"}}),
            json!({"type":"workflow_phase_transition","data":{"phase":"setup","step_desc":secret,"status":"running"}}),
            json!({"type":"workflow_parallel_step_launched","data":{"step_name":secret,"step_index":0,"agent":"claude","model":null}}),
            json!({"type":"workflow_parallel_step_exited","data":{"step_name":secret,"step_index":0,"exit_code":0}}),
            json!({"type":"workflow_parallel_group_finished"}),
            json!({"type":"command_status","data":{"status":"error","exit_code":1,"error":secret,"result":{"exit_code":1,"final_message":secret,"failure":{"stage":"step","code":"step_failed","message":secret},"data":{"nested":[secret]}}}}),
            json!({"type":"program_status","data":{"state":"working","msg":secret}}),
            json!({"type":"terminal_opened","data":{"terminal_id":terminal,"agent":secret,"cols":80,"rows":24}}),
            json!({"type":"terminal_closed","data":{"terminal_id":terminal,"exit_code":0}}),
            json!({"type":"terminal_control","data":{"terminal_id":terminal,"holder":secret}}),
            json!({"type":"terminal_viewer_detached","data":{"terminal_id":terminal,"reason":"user"}}),
            json!({"type":"workflow_state","data":{"agent_text":secret}}),
            json!({"type":"workflow_prerequisites","data":{"phase":"start","report":{"phase":"start","origin":"static","checks":[],"advisories":[],"notes":[secret]}}}),
            json!({"type":"done"}),
        ];
        for fixture in fixtures {
            let event: EventPayload = serde_json::from_value(fixture.clone())
                .unwrap_or_else(|e| panic!("invalid event fixture: {fixture}: {e}"));
            let empty = RedactionSet::new();
            assert_eq!(
                serde_json::to_value(empty.redact_event(event.clone())).unwrap(),
                serde_json::to_value(&event).unwrap()
            );
            let redacted = serde_json::to_value(set.redact_event(event)).unwrap();
            assert!(!redacted.to_string().contains(secret), "{redacted}");
        }
    }

    /// WI 0145 F8: the typed `push_retry` event passes a non-empty redaction
    /// set unchanged (it carries no secret by construction) and is still
    /// walked, so a secret that did reach a field would be removed.
    #[test]
    fn push_retry_events_pass_a_non_empty_set_unchanged_and_are_walked() {
        let set = RedactionSet::new();
        set.add(SecretString::new("test-secret-retry"));
        let fixture = json!({"type":"push_retry","data":{"attempt":2,"max_attempts":4,"operation":"push","delay_ms":2000,"remote":"git.example/o/r.git"}});
        let event: EventPayload = serde_json::from_value(fixture.clone()).unwrap();
        let redacted = set.redact_event(event.clone());
        assert_eq!(
            serde_json::to_value(&redacted).unwrap(),
            serde_json::to_value(&event).unwrap()
        );
        let leaked = json!({"type":"push_retry","data":{"attempt":2,"max_attempts":4,"operation":"push","delay_ms":2000,"remote":"test-secret-retry"}});
        let event: EventPayload = serde_json::from_value(leaked).unwrap();
        let redacted = serde_json::to_value(set.redact_event(event)).unwrap();
        assert!(!redacted.to_string().contains("test-secret"), "{redacted}");
    }

    #[test]
    fn multiline_values_protect_whole_values_and_complete_output_lines() {
        let set = RedactionSet::new();
        set.add(SecretString::new(
            "test-secret-first\ntest-secret-second\nnot-short",
        ));
        assert_eq!(set.redact("test-secret-first test-secret-first"), "*** ***");
        assert_eq!(set.redact("test-secret-second"), "***");
        assert_eq!(
            set.redact("test-secret-first\ntest-secret-second\nnot-short"),
            "***"
        );
        assert_eq!(set.redact("not-short"), "***");
        set.add(SecretString::new("test-secret"));
        assert_eq!(set.redact("test-secret-first"), "***");
    }

    #[test]
    fn structural_string_redaction_withholds_instead_of_leaking() {
        let set = RedactionSet::new();
        set.add(SecretString::new("tool_result"));
        let event: EventPayload = serde_json::from_value(
            json!({"type":"step_activity","data":{"kind":"tool_result","summary":"safe"}}),
        )
        .unwrap();
        assert!(
            matches!(set.redact_event(event), EventPayload::StatusMessage { message, .. } if message == "*** event withheld: redaction")
        );
        // An enum tag itself never gets changed.
        set.add(SecretString::new("StdoutLine"));
        assert!(matches!(
            set.redact_event(EventPayload::StdoutLine("safe".into())),
            EventPayload::StdoutLine(_)
        ));
    }

    #[test]
    fn data_keys_overlaps_encodings_truncation_and_retirement_are_redacted() {
        let set = RedactionSet::new();
        set.add(SecretString::new("abcdef12"));
        set.add(SecretString::new("ef12ghij"));
        assert_eq!(set.redact("abcdef12ghij"), "***");
        assert_eq!(set.redact_bytes(b"abcdef12ghij"), b"***");
        let mut data = json!({"deploy-abcdef12": {"ef12ghij": "safe"}});
        set.redact_json(&mut data);
        assert_eq!(data, json!({"deploy-***":{"***":"safe"}}));
        set.add(SecretString::new("test-secret-p/ss\"word"));
        for encoded in [
            "test-secret-p%2Fss%22word",
            "test-secret-p/ss\\\"word",
            "dGVzdC1zZWNyZXQtcC9zcyJ3b3Jk",
        ] {
            assert_eq!(set.redact(encoded), "***");
        }
        assert_eq!(set.redact("prefix test-secret-p/ss…"), "prefix ***");
        set.clear();
        assert_eq!(set.redact("abcdef12ghij"), "***");
        assert!(!set.is_empty());
    }

    #[test]
    fn common_secrets_preserve_terminal_status_and_result_protocol_fields() {
        use crate::data::{
            execution_event::CommandStatusKind,
            fs::api_db::{CommandFailure, CommandResult},
        };
        for secret in ["preflight", "secrets_lost", "some message"] {
            let set = RedactionSet::new();
            set.add(SecretString::new(secret));
            let mut result = CommandResult {
                exit_code: Some(0),
                outcome: Some(CommandStatusKind::Done),
                failure: Some(CommandFailure {
                    stage: "preflight".into(),
                    code: "secrets_lost".into(),
                    message: secret.into(),
                    step: None,
                    details: None,
                }),
                data: Some(json!({secret:secret})),
                ..Default::default()
            };
            set.redact_result(&mut result);
            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.outcome, Some(CommandStatusKind::Done));
            assert_eq!(result.failure.as_ref().unwrap().stage, "preflight");
            assert_eq!(result.failure.as_ref().unwrap().code, "secrets_lost");
            assert_eq!(result.failure.as_ref().unwrap().message, "***");
            assert_eq!(result.data, Some(json!({"***":"***"})));
            let event = set.redact_event(EventPayload::CommandStatus {
                status: CommandStatusKind::Done,
                exit_code: Some(0),
                error: None,
                result: Some(Box::new(result)),
            });
            assert!(matches!(
                event,
                EventPayload::CommandStatus {
                    status: CommandStatusKind::Done,
                    exit_code: Some(0),
                    ..
                }
            ));
        }
    }
}

#[cfg(test)]
mod credential_retention_tests {
    use super::*;
    #[test]
    fn accumulated_generations_retire_without_evicting_old_secrets() {
        let set = RedactionSet::new();
        set.add(SecretString::new("x".repeat(4 * 1024 * 1024)));
        assert!(!set.is_retired());
        set.add(SecretString::new("y".repeat(4 * 1024 * 1024)));
        assert!(set.is_retired());
        assert_eq!(set.redact("any later output"), "***");
        set.add(SecretString::new("test-secret-later"));
        assert!(set.is_retired());
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use proptest::prelude::*;

    fn set_of(secrets: &[&str]) -> RedactionSet {
        let set = RedactionSet::new();
        for s in secrets {
            set.add(SecretString::new(*s));
        }
        set
    }

    /// Feed `input` split at `cuts` and return the concatenated output; also
    /// checks the pending bound after every feed.
    fn stream(set: &RedactionSet, input: &[u8], cuts: &[usize]) -> Vec<u8> {
        let longest = set
            .inner
            .read()
            .unwrap()
            .iter()
            .map(|s| s.expose().len())
            .max()
            .unwrap_or(0);
        let mut stream = RedactionStream::new(set.clone());
        let mut out = Vec::new();
        let mut at = 0;
        let mut points: Vec<usize> = cuts
            .iter()
            .map(|c| c.min(&input.len()).to_owned())
            .collect();
        points.sort_unstable();
        points.push(input.len());
        for point in points {
            out.extend(stream.feed(&input[at..point]));
            assert!(stream.pending_len() < longest.max(1), "unbounded pending");
            at = point;
        }
        out.extend(stream.finish());
        assert_eq!(stream.pending_len(), 0);
        out
    }

    fn whole(set: &RedactionSet, input: &[u8]) -> Vec<u8> {
        set.redact_bytes(input)
    }

    fn every_partition_equals(secrets: &[&str], input: &str) {
        let set = set_of(secrets);
        let expected = whole(&set, input.as_bytes());
        let n = input.len();
        // Byte-at-a-time, whole, and every single and double cut.
        let all: Vec<usize> = (1..n).collect();
        assert_eq!(stream(&set, input.as_bytes(), &all), expected, "{input:?}");
        assert_eq!(stream(&set, input.as_bytes(), &[]), expected, "{input:?}");
        for a in 0..=n {
            assert_eq!(
                stream(&set, input.as_bytes(), &[a]),
                expected,
                "{input:?} {a}"
            );
            for b in a..=n {
                assert_eq!(
                    stream(&set, input.as_bytes(), &[a, b]),
                    expected,
                    "{input:?} {a} {b}"
                );
            }
        }
    }

    #[test]
    fn audit_example_unions_overlapping_secrets() {
        let set = set_of(&["abcdefghi", "ghijklmno"]);
        assert_eq!(stream(&set, b"abcdefghijklmno", &[]), b"***");
        assert_eq!(stream(&set, b"abcdefghijklmno", &[7]), b"***");
        assert_eq!(stream(&set, b"xabcdefghijklmnoy", &[1, 8, 10]), b"x***y");
    }

    #[test]
    fn table_of_overlaps_nesting_duplicates_and_adjacency() {
        let table: &[(&[&str], &str)] = &[
            (
                &["abcdefghi", "ghijklmno"],
                "abcdefghijklmno abcdefghi ghijklmno",
            ),
            (
                &["abcdefghi", "ghijklmno", "mnopqrstu"],
                "..abcdefghijklmnopqrstu..",
            ),
            (
                &["abcdefghijkl", "cdefghij"],
                "abcdefghijkl cdefghij abcdefghij",
            ),
            (
                &["abcdefgh", "abcdefgh", "abcdefghi"],
                "abcdefghabcdefghiabcdefgh",
            ),
            (&["aaaaaaaa"], "aaaaaaaaaaaaaaaaaaaa"),
            (&["aaaaaaab"], "aaaaaaaab b aaaaaaab"),
            (&["abababab", "babababc"], "abababababcbababababc"),
            (&["token-01", "token-02"], "token-01token-02 token-token-01"),
            (
                &["aaaaXbbbb", "bbbbYcccc", "ccccZdddd"],
                "aaaaXbbbbYccccZdddd aaaaXbbbb bbbbYcccc",
            ),
        ];
        for (secrets, input) in table {
            every_partition_equals(secrets, input);
        }
    }

    #[test]
    fn multibyte_utf8_secrets_split_inside_characters() {
        every_partition_equals(
            &["héllo-hé🔑", "🔑wörld-wö"],
            "a héllo-hé🔑wörld-wö é 🔑wörld-wö",
        );
        let set = set_of(&["héllo-hé🔑"]);
        let out = stream(
            &set,
            "xhéllo-hé🔑y".as_bytes(),
            &(1..16).collect::<Vec<_>>(),
        );
        assert_eq!(String::from_utf8(out).unwrap(), "x***y");
    }

    #[test]
    fn non_utf8_input_matches_whole_buffer_masking() {
        let set = set_of(&["secret-value"]);
        let input = b"\xff\xfesecret-value\x80se\xc3secret-value";
        let all: Vec<usize> = (1..input.len()).collect();
        assert_eq!(stream(&set, input, &all), whole(&set, input));
    }

    #[test]
    fn overlap_chains_stay_bounded_and_equal() {
        // A long chain of overlapping secrets must not accumulate plaintext.
        let secrets: Vec<String> = (0..40)
            .map(|i| {
                (i..i + 10)
                    .map(|n| char::from(b'a' + (n % 26) as u8))
                    .collect()
            })
            .collect();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let set = set_of(&refs);
        let input: String = (0..49).map(|n| char::from(b'a' + (n % 26) as u8)).collect();
        let all: Vec<usize> = (1..input.len()).collect();
        let expected = whole(&set, input.as_bytes());
        assert_eq!(stream(&set, input.as_bytes(), &all), expected);
        assert_eq!(stream(&set, input.as_bytes(), &[7, 20]), expected);
    }

    #[test]
    fn partial_prefix_is_held_then_released_when_it_does_not_match() {
        let set = set_of(&["abcdefgh"]);
        let mut s = RedactionStream::new(set);
        assert_eq!(s.feed(b"xxabc"), b"xx");
        assert_eq!(s.pending_len(), 3);
        assert_eq!(s.feed(b"zz"), b"abczz");
        assert_eq!(s.feed(b"abcd"), b"");
        assert_eq!(s.finish(), b"abcd");
        assert_eq!(s.pending_len(), 0);
    }

    #[test]
    fn late_registration_applies_to_later_feeds() {
        let set = set_of(&["first-secret"]);
        let mut s = RedactionStream::new(set.clone());
        assert_eq!(s.feed(b"a first-secret b "), b"a *** b ");
        set.add(SecretString::new("later-secret"));
        let mut out = s.feed(b"later-sec");
        out.extend(s.feed(b"ret!"));
        out.extend(s.finish());
        assert_eq!(out, b"***!");
    }

    /// An idle stream (no further feed, finish or drop) holds no plaintext
    /// once any holder retires the shared set, directly or by absorbing a
    /// retired set; streams on other sets keep theirs.
    #[test]
    fn retirement_scrubs_idle_streams_on_every_clone_immediately() {
        let set = set_of(&["held-plaintext-cred"]);
        let other = set_of(&["held-plaintext-cred"]);
        let mut first = RedactionStream::new(set.clone());
        let mut second = RedactionStream::new(set.clone());
        let mut unrelated = RedactionStream::new(other.clone());
        assert!(first.feed(b"x held-plaintext-cre").starts_with(b"x "));
        assert!(second.feed(b"held-plain").is_empty());
        assert!(unrelated.feed(b"held-plain").is_empty());
        assert_eq!(first.pending_len(), 18);
        let retired = RedactionSet::new();
        retired.clear();
        set.clone().absorb(&retired);
        assert_eq!(first.pending_len(), 0);
        assert_eq!(second.pending_len(), 0);
        assert_eq!(unrelated.pending_len(), 10);
        assert_eq!(first.finish(), b"***");
        drop(second);
        // Dropped streams leave no registration behind to scrub.
        let _third = RedactionStream::new(set.clone());
        assert_eq!(set.streams.lock().unwrap().len(), 2);
    }

    #[test]
    fn retirement_clears_pending_and_fails_closed() {
        let set = set_of(&["abcdefgh"]);
        let mut s = RedactionStream::new(set.clone());
        assert_eq!(s.feed(b"ok abc"), b"ok ");
        assert_eq!(s.pending_len(), 3);
        set.clear();
        // Scrubbed by the retirement itself, before the stream is used again.
        assert_eq!(s.pending_len(), 0);
        assert_eq!(s.feed(b"def and more"), b"***");
        assert_eq!(s.pending_len(), 0);
        assert_eq!(s.feed(b"anything"), b"***");
        assert_eq!(s.finish(), b"***");
        assert_eq!(s.pending_len(), 0);
    }

    #[test]
    fn finish_flushes_held_text_and_a_closing_union_once() {
        let set = set_of(&["abcdefghi", "ghijklmno"]);
        let mut s = RedactionStream::new(set);
        assert_eq!(s.feed(b"abcdefghijk"), b"***");
        // Whole-buffer masking is "***jk": `ghijklmno` never completes.
        assert_eq!(s.finish(), b"jk");
        // A trailing partial prefix is plain text once the stream ends.
        let set = set_of(&["abcdefgh"]);
        let mut s = RedactionStream::new(set);
        assert_eq!(s.feed(b"zabc"), b"z");
        assert_eq!(s.finish(), b"abc");
    }

    fn arb_secret() -> impl Strategy<Value = String> {
        // A tiny alphabet makes overlaps, nesting and duplicates common.
        proptest::collection::vec(
            prop_oneof![12 => Just('a'), 2 => Just('b'), 1 => Just('é')],
            8..12,
        )
        .prop_map(|c| c.into_iter().collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn streaming_equals_whole_buffer_for_arbitrary_partitions(
            secrets in proptest::collection::vec(arb_secret(), 1..5),
            input in proptest::collection::vec(
                prop_oneof![24 => Just(b'a'), 4 => Just(b'b'), 1 => Just(0xC3u8), 1 => Just(0xA9u8), 1 => Just(b'x')],
                0..60,
            ),
            cuts in proptest::collection::vec(0usize..64, 0..12),
        ) {
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let set = set_of(&refs);
            prop_assert_eq!(stream(&set, &input, &cuts), whole(&set, &input));
        }
    }
}

#[cfg(test)]
mod typed_echo_tests {
    use super::*;

    const VALUE: &str = "sk-synthetic-typed-echo-canary";

    fn terminal() -> (RedactionSet, RedactionStream) {
        let set = RedactionSet::new();
        set.add(SecretString::new(VALUE));
        let stream = RedactionStream::new(set.clone()).for_terminal();
        (set, stream)
    }

    fn text(bytes: Vec<u8>) -> String {
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn an_echoed_character_that_begins_a_hidden_value_waits_unless_it_was_typed() {
        let (set, mut stream) = terminal();
        assert_eq!(text(stream.feed(b"$ s")), "$ ");
        assert_eq!(text(stream.feed(b"x")), "sx");
        set.typed(b"s");
        assert_eq!(text(stream.feed(b"s")), "s");
        // Other streams of the run keep holding it back.
        let mut log = RedactionStream::new(set);
        assert_eq!(text(log.feed(b"s")), "");
    }

    #[test]
    fn a_typed_value_shows_at_once_character_by_character() {
        let (set, mut stream) = terminal();
        for byte in VALUE.bytes() {
            set.typed(&[byte]);
            assert_eq!(stream.feed(&[byte]), [byte]);
        }
        assert_eq!(text(stream.feed(b"\r\n")), "\r\n");
        assert_eq!(text(stream.finish()), "");
    }

    #[test]
    fn a_printed_value_is_hidden_also_byte_by_byte_and_after_a_typed_beginning() {
        let (set, mut stream) = terminal();
        // Printed in pieces, nothing typed.
        let mut seen = String::new();
        for byte in format!("{VALUE}\n").bytes() {
            seen += &text(stream.feed(&[byte]));
        }
        assert_eq!(seen, "***\n");
        // The person typed its first three characters; the program goes on.
        set.typed(b"sk-");
        let mut seen = text(stream.feed(b"sk-"));
        assert_eq!(seen, "sk-");
        for byte in format!("{}\n", &VALUE[3..]).bytes() {
            seen += &text(stream.feed(&[byte]));
        }
        assert_eq!(seen, "sk-***\n");
        // Printed whole right after: typed text elsewhere changes nothing.
        assert_eq!(text(stream.feed(format!("{VALUE}\n").as_bytes())), "***\n");
    }

    #[test]
    fn what_was_typed_earlier_is_no_echo_when_a_program_prints_it_later() {
        let (set, mut stream) = terminal();
        set.typed(VALUE.as_bytes());
        set.typed.lock().unwrap().1 =
            std::time::Instant::now().checked_sub(RedactionSet::ECHO_WITHIN * 2);
        assert_eq!(text(stream.feed(format!("{VALUE}\n").as_bytes())), "***\n");
    }
}

#[cfg(test)]
mod login_email_tests {
    use super::*;

    #[test]
    fn an_email_address_in_a_login_file_stays_readable_and_other_long_values_do_not() {
        let file = br#"{"email":"synthetic.person+tag@example-mail.org",
            "account":"11111111-2222-3333-4444-555555555555",
            "url":"https://user:synthetic-pass@example.org/x",
            "almost":"synthetic-secret-with@sign.and-more/part",
            "token":"synthetic-token-0123456789"}"#;
        let mut hidden: Vec<String> = login_values(file)
            .iter()
            .map(|value| value.expose().to_owned())
            .collect();
        hidden.sort();
        assert_eq!(
            hidden,
            [
                "11111111-2222-3333-4444-555555555555",
                "https://user:synthetic-pass@example.org/x",
                "synthetic-secret-with@sign.and-more/part",
                "synthetic-token-0123456789",
            ]
        );
    }
}
