//! Readable checkout names. This module never probes Git or the filesystem.
//!
//! Slugs use lowercase ASCII words without transliteration. Unusable metadata
//! falls back to purpose words; opaque tokens are omitted, never hashed. Names
//! are suggestions, not identity or evidence of ownership/availability.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const GENERATED_NAME_MAX_BYTES: usize = 100;
pub const ORDINAL_RESERVED_BYTES: usize = 4;
pub const IDENTIFIER_MAX_BYTES: usize = 32;
pub const TITLE_MAX_BYTES: usize = 50;
pub const EXPLICIT_LEAF_MAX_BYTES: usize = 255;

/// Separator between a nonempty prefix and the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PrefixSeparator {
    #[serde(rename = "/")]
    Slash,
    #[serde(rename = ".")]
    Dot,
    #[serde(rename = "-")]
    Dash,
    #[serde(rename = "_")]
    Underscore,
}

/// Separator between identifier, title words and collision ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PartSeparator {
    #[serde(rename = "-")]
    Dash,
    #[serde(rename = "_")]
    Underscore,
    #[serde(rename = ".")]
    Dot,
}

impl PrefixSeparator {
    pub const ALL: [&'static str; 4] = ["/", ".", "-", "_"];

    pub fn as_char(self) -> char {
        self.as_str().as_bytes()[0] as char
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slash => "/",
            Self::Dot => ".",
            Self::Dash => "-",
            Self::Underscore => "_",
        }
    }
}

impl PartSeparator {
    pub const ALL: [&'static str; 3] = ["-", "_", "."];

    pub fn as_char(self) -> char {
        self.as_str().as_bytes()[0] as char
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dash => "-",
            Self::Underscore => "_",
            Self::Dot => ".",
        }
    }
}

impl FromStr for PrefixSeparator {
    type Err = NamingPolicyError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "/" => Ok(Self::Slash),
            "." => Ok(Self::Dot),
            "-" => Ok(Self::Dash),
            "_" => Ok(Self::Underscore),
            _ => Err(NamingPolicyError::UnsupportedSeparator {
                value: value.into(),
                expected: "/, ., -, _",
            }),
        }
    }
}

impl FromStr for PartSeparator {
    type Err = NamingPolicyError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "-" => Ok(Self::Dash),
            "_" => Ok(Self::Underscore),
            "." => Ok(Self::Dot),
            _ => Err(NamingPolicyError::UnsupportedSeparator {
                value: value.into(),
                expected: "-, _, .",
            }),
        }
    }
}

/// An admitted policy. Private fields and validated deserialization keep the
/// generator total. Callers freeze this value at admission, not at allocation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "PolicyFields", into = "PolicyFields")]
pub struct NamingPolicy {
    prefix: String,
    prefix_separator: PrefixSeparator,
    part_separator: PartSeparator,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyFields {
    prefix: String,
    prefix_separator: PrefixSeparator,
    part_separator: PartSeparator,
}

impl TryFrom<PolicyFields> for NamingPolicy {
    type Error = NamingPolicyError;

    fn try_from(value: PolicyFields) -> Result<Self, Self::Error> {
        Self::new(&value.prefix, value.prefix_separator, value.part_separator)
    }
}

impl From<NamingPolicy> for PolicyFields {
    fn from(value: NamingPolicy) -> Self {
        Self {
            prefix: value.prefix,
            prefix_separator: value.prefix_separator,
            part_separator: value.part_separator,
        }
    }
}

impl Default for NamingPolicy {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_PREFIX,
            PrefixSeparator::Slash,
            PartSeparator::Dash,
        )
        .expect("default naming policy is valid")
    }
}

impl NamingPolicy {
    pub const DEFAULT_PREFIX: &'static str = "awman";

    /// Validate the effective combination without repairing configured values.
    pub fn new(
        prefix: &str,
        prefix_separator: PrefixSeparator,
        part_separator: PartSeparator,
    ) -> Result<Self, NamingPolicyError> {
        let invalid = |reason: &str| NamingPolicyError::InvalidPrefix {
            prefix: prefix.into(),
            reason: reason.into(),
        };
        if let Some(separator @ ('/' | '.' | '-' | '_')) = prefix.chars().last() {
            return Err(NamingPolicyError::PrefixEndsWithSeparator {
                prefix: prefix.into(),
                separator,
                trimmed: prefix.trim_end_matches(['/', '.', '-', '_']).into(),
            });
        }
        if !prefix.is_empty() {
            if prefix.len() > 40 {
                return Err(invalid("must be at most 40 bytes"));
            }
            if !prefix.as_bytes()[0].is_ascii_alphanumeric()
                || !prefix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
            {
                return Err(invalid("must start with a letter or digit and contain only ASCII letters, digits, '.', '_', '/', '-'"));
            }
            if prefix.contains("..") || prefix.contains("//") {
                return Err(invalid("must not contain '..' or '//'"));
            }
            if prefix
                .split('/')
                .any(|c| c.starts_with('.') || ends_lock(c))
            {
                return Err(invalid(
                    "components must not start with '.' or end with '.lock'",
                ));
            }
            if !prefix.contains('/') && reserved_device(prefix) {
                return Err(invalid("must not be a reserved device name"));
            }
        }
        let policy = Self {
            prefix: prefix.into(),
            prefix_separator,
            part_separator,
        };
        // Some otherwise valid prefixes cannot compose with these separators:
        // `refs/` is a private namespace; `CON.txt/...` remains a device leaf.
        let probe = format!("{}session", policy.branch_prefix());
        BranchCandidate::parse(&probe).map_err(|e| invalid(&e.to_string()))?;
        WorktreeLeaf::parse(&probe.replace('/', part_separator.as_str()))
            .map_err(|e| invalid(&e.to_string()))?;
        Ok(policy)
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn prefix_separator(&self) -> PrefixSeparator {
        self.prefix_separator
    }

    pub fn part_separator(&self) -> PartSeparator {
        self.part_separator
    }

    pub fn branch_prefix(&self) -> String {
        if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}{}", self.prefix, self.prefix_separator.as_str())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NamingPolicyError {
    #[error("prefix {prefix:?} ends with the separator {separator:?}; enter the prefix without it (\"{trimmed}\") and set the prefix separator separately")]
    PrefixEndsWithSeparator {
        prefix: String,
        separator: char,
        trimmed: String,
    },
    #[error("prefix {prefix:?} is invalid: {reason}")]
    InvalidPrefix { prefix: String, reason: String },
    #[error("unsupported separator {value:?}; expected one of {expected}")]
    UnsupportedSeparator {
        value: String,
        expected: &'static str,
    },
}

/// What the checkout is for; carries no identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamingPurpose {
    WorkItem,
    Workflow,
    Session,
    PullRequest { number: u32 },
    WorkerRun,
}

/// Collision ordinal; absence of an ordinal is represented by `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct NameOrdinal(u16);

impl NameOrdinal {
    pub const FIRST: NameOrdinal = NameOrdinal(2);
    pub const MAX: u16 = 999;

    pub fn new(n: u16) -> Option<Self> {
        (2..=Self::MAX).contains(&n).then_some(Self(n))
    }

    pub fn get(self) -> u16 {
        self.0
    }

    pub fn next(self) -> Option<Self> {
        Self::new(self.0 + 1)
    }
}

impl TryFrom<u16> for NameOrdinal {
    type Error = &'static str;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value).ok_or("name ordinal must be in 2..=999")
    }
}

impl From<NameOrdinal> for u16 {
    fn from(value: NameOrdinal) -> Self {
        value.get()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamingRequest<'a> {
    pub purpose: NamingPurpose,
    /// Public identifier, not a stable key, URL, UUID or provider ID.
    pub identifier: Option<&'a str>,
    pub title: Option<&'a str>,
    /// Workflow file stem, task label or selected session branch.
    pub label: Option<&'a str>,
    pub policy: &'a NamingPolicy,
    pub ordinal: Option<NameOrdinal>,
}

/// Hermetic branch validation; Layer 1 must also run the production Git
/// validator and check availability immediately before exclusive creation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BranchCandidate(String);

impl BranchCandidate {
    /// Validate an explicit/edited branch without rewriting it.
    pub fn parse(value: &str) -> Result<Self, NamingError> {
        let reason = if value.is_empty() {
            Some("must not be empty")
        } else if value.len() > 244 {
            Some("must be at most 244 bytes")
        } else if value.chars().any(char::is_control)
            || value.chars().any(|c| " ~^:?*[\\".contains(c))
        {
            Some("must not contain control characters, spaces or Git ref metacharacters")
        } else if value.contains("..") || value.contains("@{") || value.contains("//") {
            Some("must not contain '..', '@{' or '//'")
        } else if value == "@" || value == "HEAD" {
            Some("checkout shorthand is not a branch name")
        } else if value.starts_with(['-', '/']) || value.ends_with(['/', '.']) {
            Some("must not start with '-' or '/', or end with '/' or '.'")
        } else if value.starts_with("refs/") {
            Some("must not start with 'refs/'")
        } else if value.split('/').any(|c| c.starts_with('.') || ends_lock(c)) {
            Some("components must not start with '.' or end with '.lock'")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(NamingError::InvalidBranch {
                value: value.into(),
                reason: reason.into(),
            }),
            None => Ok(Self(value.into())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A portable normal path component. This does not authorize access to a path;
/// Layer 1 still verifies containment, full-path limits and symlinks/reparse points.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WorktreeLeaf(String);

impl WorktreeLeaf {
    /// Validate an explicit/edited leaf without rewriting it.
    pub fn parse(value: &str) -> Result<Self, NamingError> {
        let reason = if value.is_empty() {
            Some("must not be empty")
        } else if value.len() > EXPLICIT_LEAF_MAX_BYTES {
            Some("must be at most 255 bytes")
        } else if value.chars().any(char::is_control)
            || value.chars().any(|c| "/\\<>:\"|?*".contains(c))
        {
            Some("must be one component without controls, separators or filesystem metacharacters")
        } else if value.starts_with(['.', '-']) || value.ends_with(['.', ' ']) {
            Some("must not start with '.' or '-', or end with '.' or space")
        } else if ends_lock(value) {
            Some("must not end with '.lock'")
        } else if reserved_device(value) {
            Some("must not be a reserved device name (including with an extension)")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(NamingError::InvalidLeaf {
                value: value.into(),
                reason: reason.into(),
            }),
            None => Ok(Self(value.into())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// Validate persisted values too: derived deserialization of the private String
// alone would let an invalid edited name bypass the types' invariants.
macro_rules! validated_string {
    ($ty:ty) => {
        impl TryFrom<String> for $ty {
            type Error = NamingError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }
        impl From<$ty> for String {
            fn from(value: $ty) -> Self {
                value.0
            }
        }
    };
}
validated_string!(BranchCandidate);
validated_string!(WorktreeLeaf);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedCheckoutName {
    pub branch: BranchCandidate,
    pub leaf: WorktreeLeaf,
    /// Truncated body, without prefix or ordinal. Stable across ordinal attempts.
    pub base: String,
    pub ordinal: Option<NameOrdinal>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NamingError {
    #[error("invalid branch name {value:?}: {reason}")]
    InvalidBranch { value: String, reason: String },
    #[error("invalid worktree name {value:?}: {reason}")]
    InvalidLeaf { value: String, reason: String },
}

fn ends_lock(value: &str) -> bool {
    value
        .as_bytes()
        .get(value.len().saturating_sub(5)..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(b".lock"))
}

fn reserved_device(value: &str) -> bool {
    let stem = value.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

fn opaque(value: &str) -> bool {
    if value.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && value
            .split('-')
            .all(|g| g.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }
    value
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|run| run.len() > 10 && run.bytes().any(|c| c.is_ascii_digit()))
}

fn public_identifier(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix('#').unwrap_or(value)
}

/// Trim whitespace and one leading '#', then recognize a public ASCII token.
/// Preserve its case and interior punctuation; reject UUIDs and opaque hex runs.
pub fn is_human_identifier(identifier: &str) -> bool {
    let value = public_identifier(identifier);
    !value.is_empty()
        && value.len() <= IDENTIFIER_MAX_BYTES
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        && !value.contains("..")
        && !opaque(value)
}

/// Bound allocations as well as output: at most 50 bytes of ASCII words.
fn words(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut used = 0;
    // Omit opaque metadata tokens before punctuation is split into words (UUIDs
    // would otherwise turn into several apparently readable short numbers).
    for token in value.split(|c: char| !c.is_ascii_alphanumeric() && !"._-".contains(c)) {
        if opaque(token) {
            continue;
        }
        for word in token
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            let cost = word.len() + usize::from(!result.is_empty());
            if used + cost > TITLE_MAX_BYTES {
                if result.is_empty() {
                    result.push(word[..TITLE_MAX_BYTES].to_ascii_lowercase());
                }
                return result;
            }
            used += cost;
            result.push(word.to_ascii_lowercase());
        }
    }
    result
}

fn fallback(purpose: NamingPurpose, separator: &str) -> String {
    match purpose {
        NamingPurpose::Workflow => "workflow".into(),
        NamingPurpose::Session => "session".into(),
        NamingPurpose::PullRequest { number } => format!("pr{separator}{number}"),
        NamingPurpose::WorkItem | NamingPurpose::WorkerRun => format!("work{separator}item"),
    }
}

fn truncate(value: &mut String, max: usize) {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

fn trim_base(value: &str, separator: char) -> &str {
    value.trim_end_matches([separator, '.'])
}

fn without_lock(mut value: &str) -> &str {
    while ends_lock(value) {
        value = &value[..value.len() - 5];
    }
    value
}

/// Strip trailing separators, dots and `.lock` endings until none remain.
/// One pass is not enough: removing `.lock` from `a.lock-.lock` exposes
/// `a.lock-`, whose trimmed form ends in `.lock` again.
fn clean_tail(mut value: &str, separator: char) -> &str {
    loop {
        let next = trim_base(without_lock(value), separator);
        if next.len() == value.len() {
            return value;
        }
        value = next;
    }
}

/// THE single composition point for generated checkout names. Pure and total
/// for an admitted NamingPolicy; availability/ownership belong to Layer 1.
pub fn generate_checkout_name(request: &NamingRequest<'_>) -> GeneratedCheckoutName {
    let policy = request.policy;
    let sep = policy.part_separator.as_str();
    let prefix = policy.branch_prefix();
    let available = GENERATED_NAME_MAX_BYTES - prefix.len() - ORDINAL_RESERVED_BYTES;
    let stem = fallback(request.purpose, sep);
    let mut parts = Vec::new();
    let mut protected = 0;
    match request.purpose {
        NamingPurpose::WorkItem | NamingPurpose::WorkerRun => {
            if let Some(identifier) = request.identifier.filter(|id| is_human_identifier(id)) {
                parts.push(public_identifier(identifier).to_string());
                protected = 1;
            }
            parts.extend(words(request.title.unwrap_or("")));
            if parts.is_empty() && request.purpose == NamingPurpose::WorkerRun {
                parts = words(request.label.unwrap_or(""));
            }
        }
        NamingPurpose::Workflow | NamingPurpose::Session => {
            parts = words(request.label.unwrap_or(""));
        }
        NamingPurpose::PullRequest { number } => {
            parts.extend(["pr".into(), number.to_string()]);
            protected = 2;
            parts.extend(words(request.title.unwrap_or("")));
        }
    }
    if policy.part_separator == PartSeparator::Dot {
        while parts.last().is_some_and(|p| p.eq_ignore_ascii_case("lock")) {
            parts.pop();
        }
    }
    if parts.is_empty() {
        parts.push(stem.clone());
    }
    // Remove title/label words first. Only the final hard cut may touch an ID.
    while parts.join(sep).len() > available && parts.len() > protected.max(1) {
        parts.pop();
    }
    let mut base = parts.join(sep);
    truncate(&mut base, available);
    base = clean_tail(&base, policy.part_separator.as_char()).into();
    if base.is_empty() {
        base = stem.clone();
    }
    let branch_base = format!("{prefix}{base}");
    let leaf_base = branch_base.replace('/', sep);
    if reserved_device(&leaf_base) || BranchCandidate::parse(&branch_base).is_err() {
        // With an admitted prefix, only metadata (e.g. bare HEAD or CON.txt)
        // can need a purpose stem. Preserve the recognizable metadata after it.
        let extra = stem.len() + sep.len();
        while base.len() + extra > available && parts.len() > protected.max(1) {
            parts.pop();
            base = parts.join(sep);
        }
        truncate(&mut base, available - extra);
        let tail = clean_tail(&base, policy.part_separator.as_char());
        base = if tail.is_empty() {
            stem.clone()
        } else {
            format!("{stem}{sep}{tail}")
        };
    }
    let suffix = request
        .ordinal
        .map(|n| format!("{sep}{}", n.get()))
        .unwrap_or_default();
    let branch = format!("{prefix}{base}{suffix}");
    let leaf = branch.replace('/', sep);
    GeneratedCheckoutName {
        branch: BranchCandidate::parse(&branch).expect("generator produces a valid branch"),
        leaf: WorktreeLeaf::parse(&leaf).expect("generator produces a portable leaf"),
        base,
        ordinal: request.ordinal,
    }
}

/// Derive a portable leaf for a branch without adding a hash or claiming it.
/// Preserve existing punctuation; collapse separator runs caused by encoding.
pub fn leaf_for_branch(branch: &str, policy: &NamingPolicy) -> WorktreeLeaf {
    let sep = policy.part_separator.as_char();
    let mut leaf = String::new();
    let mut previous_replaced = false;
    for c in branch.chars() {
        let replaced = !c.is_ascii_alphanumeric() && !"._-".contains(c);
        let c = if replaced { sep } else { c };
        if c != sep || !leaf.ends_with(sep) || !(replaced && previous_replaced) {
            leaf.push(c);
        }
        previous_replaced = replaced;
    }
    leaf = clean_tail(leaf.trim_start_matches(['.', '-', sep]), sep).into();
    if reserved_device(&leaf) {
        leaf = format!("branch{sep}{leaf}");
    }
    // Preserve an appended ordinal so a generated 100-byte name round-trips.
    let has_ordinal = leaf.rsplit_once(sep).is_some_and(|(_, n)| {
        !n.starts_with('0')
            && n.len() <= 3
            && n.parse::<u16>().ok().and_then(NameOrdinal::new).is_some()
    });
    let max = if has_ordinal && leaf.len() <= GENERATED_NAME_MAX_BYTES {
        GENERATED_NAME_MAX_BYTES
    } else {
        GENERATED_NAME_MAX_BYTES - ORDINAL_RESERVED_BYTES
    };
    truncate(&mut leaf, max);
    leaf = clean_tail(&leaf, sep).into();
    if reserved_device(&leaf) {
        // Reachable only when truncation and tail cleaning shortened the
        // first component back to a device stem.
        leaf = format!("branch{sep}{leaf}");
        truncate(&mut leaf, max);
        leaf = clean_tail(&leaf, sep).into();
    }
    if leaf.is_empty() {
        leaf = "session".into();
    }
    WorktreeLeaf::parse(&leaf).expect("branch encoding produces a portable leaf")
}

/// Add an ordinal to the supplied semantic base, reserving the suffix intact.
/// Callers retain the original base rather than suffixing a prior suggestion.
pub fn suffixed_name(text: &str, ordinal: NameOrdinal, policy: &NamingPolicy) -> String {
    let suffix = format!("{}{}", policy.part_separator.as_str(), ordinal.get());
    let mut base = text.to_string();
    truncate(&mut base, GENERATED_NAME_MAX_BYTES - suffix.len());
    format!(
        "{}{suffix}",
        trim_base(&base, policy.part_separator.as_char())
    )
}
