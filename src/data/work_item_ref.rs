//! Work item reference grammar (Layer 0, pure).
//!
//! [`WorkItemRef::parse`] classifies the text a user typed for `--work-item`
//! (or `edit spec`). It performs no config lookup, file access, Git call or
//! network request. The first matching rule wins:
//!
//! | Input | Result |
//! |---|---|
//! | `https://github.com/<o>/<r>/issues/<N>` | [`WorkItemRef::Github`] with a repository |
//! | an `http(s)://` URL whose host is exactly `linear.app` | [`WorkItemRef::Linear`] with a workspace for `https://linear.app/<workspace>/issue/<TEAM>-<N>[/<slug>]`, else an error |
//! | any other `http(s)://` URL | [`WorkItemRef::HttpUrl`] |
//! | `github:<N>` | [`WorkItemRef::Github`] without a repository |
//! | `linear:<TEAM>-<N>`, `linear:<issue-uuid>` | [`WorkItemRef::Linear`] without a workspace |
//! | `local:<N>` | [`WorkItemRef::LocalNumber`] |
//! | `http:<name>:<id>` | [`WorkItemRef::Http`] (the id may hold `:`, `/`, `#`) |
//! | `#<N>` | [`WorkItemRef::Github`] without a repository |
//! | `owner/repo#N` | [`WorkItemRef::Github`] with a repository |
//! | a path separator, or a `.md` suffix | [`WorkItemRef::LocalPath`] |
//! | anything else (`42`, `0042`, `WI-42`, `ENG-123`) | [`WorkItemRef::Bare`] |
//!
//! Only `Bare` follows the configured `workItems.source`; every other form is
//! explicit and wins over it. A `linear:` prefix or a `linear.app` host that
//! fails validation is an error, never a local path, bare value or generic URL.
//! Under the Linear source a bare value is read with [`parse_linear_bare`].

use std::fmt;
use std::path::PathBuf;

use reqwest::Url;

/// The `owner/repo` half of a GitHub reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepository {
    pub owner: String,
    pub repo: String,
}

impl GithubRepository {
    /// GitHub owner and repository names are case-insensitive.
    pub fn same_as(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.repo.eq_ignore_ascii_case(&other.repo)
    }
}

/// Longest team key accepted in a [`LinearIdentifier`].
const LINEAR_TEAM_KEY_MAX: usize = 10;

/// `ENG-123`: uppercase team key and positive issue number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearIdentifier {
    pub team_key: String,
    pub number: u32,
}

impl LinearIdentifier {
    /// Case-insensitive; normalizes to uppercase; ignores leading zeros in the
    /// number. `None` for a malformed team key, a zero, signed or overflowing
    /// number, or any surrounding text.
    pub fn parse(text: &str) -> Option<Self> {
        let (team_key, number) = text.split_once('-')?;
        let bytes = team_key.as_bytes();
        if bytes.len() > LINEAR_TEAM_KEY_MAX
            || !bytes.first()?.is_ascii_alphabetic()
            || !bytes.iter().all(u8::is_ascii_alphanumeric)
        {
            return None;
        }
        Some(Self {
            team_key: team_key.to_ascii_uppercase(),
            number: parse_positive(number)?,
        })
    }
}

impl fmt::Display for LinearIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.team_key, self.number)
    }
}

/// How a Linear reference names its issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinearIssueRef {
    Identifier(LinearIdentifier),
    /// Immutable issue UUID, canonical lowercase 8-4-4-4-12.
    Uuid(String),
}

/// Canonical lowercase UUID when `text` is 8-4-4-4-12 hex (any case); else
/// `None`. Braced and un-hyphenated forms are not accepted.
pub fn canonical_uuid(text: &str) -> Option<String> {
    let well_formed = text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    well_formed.then(|| text.to_ascii_lowercase())
}

/// The lowercased Linear workspace slug (`urlKey`) when `text` has the shape
/// `[a-z0-9][a-z0-9-]{0,62}` in any case; else `None`.
pub fn linear_workspace_slug(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let well_formed = bytes.len() <= 63
        && bytes.first()?.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-');
    well_formed.then(|| text.to_ascii_lowercase())
}

/// A bare value under `workItems.source = "linear"`: an identifier or an issue
/// UUID. All digits (`42`) and anything else is
/// [`WorkItemRefError::InvalidLinearReference`]; a team is never guessed.
pub fn parse_linear_bare(value: &str) -> Result<LinearIssueRef, WorkItemRefError> {
    if let Some(uuid) = canonical_uuid(value) {
        return Ok(LinearIssueRef::Uuid(uuid));
    }
    LinearIdentifier::parse(value)
        .map(LinearIssueRef::Identifier)
        .ok_or_else(|| WorkItemRefError::InvalidLinearReference {
            input: value.to_string(),
        })
}

/// Persisted identity of a Linear issue:
/// `linear:<workspace-uuid>:<issue-uuid>` (lowercase).
pub fn linear_source_id(workspace_id: &str, issue_id: &str) -> String {
    format!(
        "linear:{}:{}",
        workspace_id.to_ascii_lowercase(),
        issue_id.to_ascii_lowercase()
    )
}

/// `(workspace_uuid, issue_uuid)` when `source_id` has exactly the shape
/// [`linear_source_id`] produces from two UUIDs.
pub fn parse_linear_source_id(source_id: &str) -> Option<(String, String)> {
    let (workspace, issue) = source_id.strip_prefix("linear:")?.split_once(':')?;
    let exact = |text: &str| canonical_uuid(text).filter(|uuid| uuid == text);
    Some((exact(workspace)?, exact(issue)?))
}

/// A parsed work item reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkItemRef {
    /// A GitHub issue. `repository` is `None` for `github:N` / `#N`, which
    /// mean "issue `N` on `origin`".
    Github {
        repository: Option<GithubRepository>,
        number: u32,
    },
    /// An `http(s)` URL that is not a GitHub issue; it needs a configured
    /// provider whose `baseUrl` contains it.
    HttpUrl(Url),
    /// `http:<name>:<id>`; `id` stays raw (it becomes one encoded path segment).
    Http { provider: String, id: String },
    /// A Linear issue. `workspace` is the lowercase workspace slug (`urlKey`)
    /// when the reference was a linear.app URL; the fetched issue must belong
    /// to it. `None` for `linear:` and bare forms (the API key's workspace).
    Linear {
        issue: LinearIssueRef,
        workspace: Option<String>,
    },
    /// `local:<N>`: a numbered file in `workItems.dir`.
    LocalNumber(u32),
    /// A path (separator or `.md` suffix) naming a local file.
    LocalPath(PathBuf),
    /// Anything else; resolved against the configured source.
    Bare(String),
}

#[derive(Clone, PartialEq, Eq)]
pub enum WorkItemRefError {
    Empty,
    InvalidScope { input: String },
    ScopeNotSupported,
    InvalidGithubReference { input: String },
    InvalidNumber { input: String },
    InvalidProviderName { name: String },
    MissingHttpId,
    InvalidUrl { input: String, reason: String },
    UnsupportedScheme { scheme: String },
    InvalidCharacter,
    InvalidLinearReference { input: String },
}

impl fmt::Display for WorkItemRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidScope { input } => write!(f, "invalid work item scope {:?}; use repo:<slug>:<reference> or project:<reference>", redact_input(input)),
            Self::ScopeNotSupported => write!(f, "repository-scoped work item references (repo:<slug>:…, project:…) require a named project; select a project or use an unscoped reference"),
            Self::Empty => write!(f, "work item reference is empty"),
            Self::InvalidGithubReference { input } => write!(
                f,
                "invalid GitHub issue reference {:?}; use github:<number>, #<number>, \
                 owner/repo#<number> or a github.com issue URL (numbers are positive integers)",
                redact_input(input)
            ),
            Self::InvalidNumber { input } => {
                write!(
                    f,
                    "invalid work item number in {:?}; expected digits",
                    redact_input(input)
                )
            }
            Self::InvalidProviderName { name } => write!(
                f,
                "invalid provider name {name:?}; names match [a-z0-9][a-z0-9_-]{{0,62}}"
            ),
            Self::MissingHttpId => {
                write!(f, "http reference needs an id; use http:<name>:<id>")
            }
            Self::InvalidUrl { input, reason } => {
                write!(
                    f,
                    "invalid work item URL {:?}: {reason}",
                    redact_input(input)
                )
            }
            Self::UnsupportedScheme { scheme } => write!(
                f,
                "unsupported URL scheme {scheme:?}; only http and https are accepted"
            ),
            Self::InvalidCharacter => {
                write!(f, "work item reference contains a control character")
            }
            Self::InvalidLinearReference { input } => write!(
                f,
                "invalid Linear issue reference {:?}; use linear:<TEAM>-<number>, \
                 linear:<issue-uuid> or https://linear.app/<workspace>/issue/<TEAM>-<number>",
                redact_input(input)
            ),
        }
    }
}

impl std::error::Error for WorkItemRefError {}

impl fmt::Debug for WorkItemRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// What an error may echo of a URL-shaped input: never its userinfo, query or
/// fragment, even when it does not parse. Other inputs are echoed whole.
fn redact_input(input: &str) -> String {
    if !input.contains("://")
        && !["linear:", "http:", "https:"]
            .iter()
            .any(|p| strip_prefix_ci(input, p).is_some())
    {
        return input.to_string();
    }
    let input = input.split(['?', '#']).next().unwrap_or_default();
    let Some(scheme_end) = input.find("://") else {
        // Also redact malformed URL spellings and explicit Linear forms.
        return match input.rfind('@') {
            Some(at) => format!("[redacted]@{}", &input[at + 1..]),
            None => input.to_string(),
        };
    };
    let (scheme, rest) = input.split_at(scheme_end + 3);
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let rest = match rest[..authority_end].rfind('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    format!("{scheme}{rest}")
}

/// A named-project workflow may restrict lookup to one authorized source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkItemScope {
    Repo(String),
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedWorkItemRef {
    pub scope: Option<WorkItemScope>,
    pub reference: WorkItemRef,
}

impl ScopedWorkItemRef {
    pub fn parse(input: &str) -> Result<Self, WorkItemRefError> {
        let input = input.trim();
        let invalid = || WorkItemRefError::InvalidScope {
            input: input.into(),
        };
        let (scope, rest) = if let Some(rest) = strip_prefix_ci(input, "repo:") {
            let (slug, rest) = rest.split_once(':').ok_or_else(invalid)?;
            if slug.is_empty() || slug.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(invalid());
            }
            (Some(WorkItemScope::Repo(slug.into())), rest)
        } else if let Some(rest) = strip_prefix_ci(input, "project:") {
            (Some(WorkItemScope::Project), rest)
        } else {
            (None, input)
        };
        if scope.is_some() && (rest.trim().is_empty() || has_scope_prefix(rest)) {
            return Err(invalid());
        }
        Ok(Self {
            scope,
            reference: WorkItemRef::parse(rest)?,
        })
    }
}

impl WorkItemRef {
    /// Parse `input`; see the module docs for the grammar.
    pub fn parse(input: &str) -> Result<Self, WorkItemRefError> {
        if has_scope_prefix(input) {
            return Err(WorkItemRefError::ScopeNotSupported);
        }
        let text = input.trim();
        if text.is_empty() {
            return Err(WorkItemRefError::Empty);
        }
        if text.chars().any(char::is_control) {
            return Err(WorkItemRefError::InvalidCharacter);
        }

        if let Some(scheme) = url_scheme(text) {
            return parse_url(text, scheme);
        }
        // Explicit prefixes come before the hash forms, so an HTTP id such as
        // `http:tracker:team/ticket#7` is never read as `owner/repo#N`.
        if let Some(rest) = strip_prefix_ci(text, "github:") {
            let number = parse_github_number(rest, text)?;
            return Ok(Self::Github {
                repository: None,
                number,
            });
        }
        if let Some(rest) = strip_prefix_ci(text, "linear:") {
            return match parse_linear_bare(rest) {
                Ok(issue) => Ok(Self::Linear {
                    issue,
                    workspace: None,
                }),
                Err(_) => Err(WorkItemRefError::InvalidLinearReference {
                    input: text.to_string(),
                }),
            };
        }
        if let Some(rest) = strip_prefix_ci(text, "local:") {
            return match parse_digits(rest) {
                Some(n) => Ok(Self::LocalNumber(n)),
                None => Err(WorkItemRefError::InvalidNumber {
                    input: text.to_string(),
                }),
            };
        }
        if let Some(rest) = strip_prefix_ci(text, "http:") {
            // The trusted-provider spelling is http:<name>:<id>. Anything
            // else resembling a URL must fail before local path detection.
            if rest.starts_with(['/', '\\']) {
                return Err(WorkItemRefError::InvalidUrl {
                    input: text.into(),
                    reason: "expected http://<host> or http:<provider>:<id>".into(),
                });
            }
            return parse_http_form(rest);
        }
        if strip_prefix_ci(text, "https:").is_some() {
            return Err(WorkItemRefError::InvalidUrl {
                input: text.into(),
                reason: "expected https://<host>".into(),
            });
        }
        if text.contains('#') {
            if let Some(parsed) = parse_hash_form(text)? {
                return Ok(parsed);
            }
        }
        if text.contains('/') || text.contains('\\') || ends_with_md(text) {
            return Ok(Self::LocalPath(PathBuf::from(text)));
        }
        Ok(Self::Bare(text.to_string()))
    }
}

/// `scheme` when `text` starts with `<scheme>://`. A Windows drive path
/// (`C:\x`) has no `//` after the colon, so it is never mistaken for one.
fn url_scheme(text: &str) -> Option<&str> {
    let end = text.find("://")?;
    let scheme = &text[..end];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        Some(scheme)
    } else {
        None
    }
}

fn parse_url(text: &str, scheme: &str) -> Result<WorkItemRef, WorkItemRefError> {
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(WorkItemRefError::UnsupportedScheme {
            scheme: scheme.to_ascii_lowercase(),
        });
    }
    let url = Url::parse(text).map_err(|e| WorkItemRefError::InvalidUrl {
        input: text.to_string(),
        reason: e.to_string(),
    })?;
    if url.host_str().is_none() {
        return Err(WorkItemRefError::InvalidUrl {
            input: text.to_string(),
            reason: "missing host".into(),
        });
    }
    let strict_github = url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if strict_github {
        let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
        // `/o/r/issues/...` is a GitHub issue reference and must be well formed;
        // any other github.com path is an ordinary URL needing a provider.
        if segments.len() >= 3 && segments[2] == "issues" {
            let malformed = || WorkItemRefError::InvalidGithubReference {
                input: text.to_string(),
            };
            let tail = &segments[3..];
            let number_text = match tail {
                [n] => n,
                [n, ""] => n,
                _ => return Err(malformed()),
            };
            let number = parse_positive(number_text).ok_or_else(malformed)?;
            if !valid_owner(segments[0]) || !valid_repo(segments[1]) {
                return Err(malformed());
            }
            return Ok(WorkItemRef::Github {
                repository: Some(GithubRepository {
                    owner: segments[0].to_string(),
                    repo: segments[1].to_string(),
                }),
                number,
            });
        }
    }
    // `Url` lowercases the host; look-alikes such as `www.linear.app` or
    // `linear.app.` stay ordinary URLs needing a trusted provider.
    if url.host_str() == Some("linear.app") {
        return parse_linear_url(&url, text);
    }
    Ok(WorkItemRef::HttpUrl(url))
}

/// `https://linear.app/<workspace>/issue/<TEAM>-<N>[/<title-slug>][/]`. The
/// title slug, query and fragment never change which issue is named.
fn parse_linear_url(url: &Url, text: &str) -> Result<WorkItemRef, WorkItemRefError> {
    let malformed = || WorkItemRefError::InvalidLinearReference {
        input: text.to_string(),
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(malformed());
    }
    // Validate the spelling before Url removes dot segments or normalizes
    // backslashes / encoded hosts. Case and the default HTTPS port are fine.
    let original = text.split(['?', '#']).next().unwrap_or_default();
    let authority_and_path = original.split_once("://").ok_or_else(malformed)?.1;
    let (authority, path) = authority_and_path
        .split_once('/')
        .unwrap_or((authority_and_path, ""));
    if original.contains('\\')
        || authority.contains('%')
        || path.split('/').any(|part| {
            let dots = part.to_ascii_lowercase().replace("%2e", ".");
            dots == "." || dots == ".." || dots.contains("%2f") || dots.contains("%5c")
        })
    {
        return Err(malformed());
    }
    let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    let [workspace, "issue", identifier, tail @ ..] = segments.as_slice() else {
        return Err(malformed());
    };
    // Nothing, a trailing slash, a title slug, or a title slug and a slash.
    match tail {
        [] | [_] => {}
        [slug, ""] if !slug.is_empty() => {}
        _ => return Err(malformed()),
    }
    let workspace = linear_workspace_slug(workspace).ok_or_else(malformed)?;
    let identifier = LinearIdentifier::parse(identifier).ok_or_else(malformed)?;
    Ok(WorkItemRef::Linear {
        issue: LinearIssueRef::Identifier(identifier),
        workspace: Some(workspace),
    })
}

/// `#N` and `owner/repo#N`. Returns `Ok(None)` when the text is not one of the
/// hash forms (so a path such as `a/b/c#x.md` falls through to the path rule).
fn parse_hash_form(text: &str) -> Result<Option<WorkItemRef>, WorkItemRefError> {
    let malformed = || WorkItemRefError::InvalidGithubReference {
        input: text.to_string(),
    };
    if let Some(rest) = text.strip_prefix('#') {
        let number = parse_positive(rest).ok_or_else(malformed)?;
        return Ok(Some(WorkItemRef::Github {
            repository: None,
            number,
        }));
    }
    let Some((prefix, number_text)) = text.rsplit_once('#') else {
        return Ok(None);
    };
    let mut parts = prefix.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Ok(None);
    };
    // Exactly one `/` before the `#` is a GitHub attempt: a malformed owner or
    // repo is an error, never a fallback to a local path.
    if owner.is_empty() || repo.is_empty() {
        return Ok(None);
    }
    if !valid_owner(owner) || !valid_repo(repo) {
        return Err(malformed());
    }
    let number = parse_positive(number_text).ok_or_else(malformed)?;
    Ok(Some(WorkItemRef::Github {
        repository: Some(GithubRepository {
            owner: owner.to_string(),
            repo: repo.to_string(),
        }),
        number,
    }))
}

fn parse_http_form(rest: &str) -> Result<WorkItemRef, WorkItemRefError> {
    let Some((name, id)) = rest.split_once(':') else {
        // `http:name` with no id; `http:` alone has an empty name.
        return if valid_provider_name(rest) {
            Err(WorkItemRefError::MissingHttpId)
        } else {
            Err(WorkItemRefError::InvalidProviderName {
                name: rest.to_string(),
            })
        };
    };
    if !valid_provider_name(name) {
        return Err(WorkItemRefError::InvalidProviderName {
            name: name.to_string(),
        });
    }
    if id.trim().is_empty() {
        return Err(WorkItemRefError::MissingHttpId);
    }
    Ok(WorkItemRef::Http {
        provider: name.to_string(),
        id: id.to_string(),
    })
}

fn parse_github_number(rest: &str, whole: &str) -> Result<u32, WorkItemRefError> {
    parse_positive(rest).ok_or_else(|| WorkItemRefError::InvalidGithubReference {
        input: whole.to_string(),
    })
}

/// All-digit text as `u32`; leading zeros are ignored. `None` for empty text,
/// non-digits (including a sign) or overflow.
fn parse_digits(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_positive(text: &str) -> Option<u32> {
    parse_digits(text).filter(|n| *n > 0)
}

/// Scope prefixes match case-insensitively like every other prefix, so a
/// mistyped `Repo:web:42` is refused instead of read as a bare value.
fn has_scope_prefix(text: &str) -> bool {
    let text = text.trim();
    strip_prefix_ci(text, "repo:").is_some() || strip_prefix_ci(text, "project:").is_some()
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn ends_with_md(text: &str) -> bool {
    text.len() >= 3
        && text.is_char_boundary(text.len() - 3)
        && text[text.len() - 3..].eq_ignore_ascii_case(".md")
}

/// Provider names match `[a-z0-9][a-z0-9_-]{0,62}`.
fn valid_provider_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_repo(repo: &str) -> bool {
    !repo.is_empty()
        && repo.len() <= 100
        && repo != "."
        && repo != ".."
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(repo: Option<(&str, &str)>, number: u32) -> WorkItemRef {
        WorkItemRef::Github {
            repository: repo.map(|(o, r)| GithubRepository {
                owner: o.into(),
                repo: r.into(),
            }),
            number,
        }
    }

    fn bare(s: &str) -> WorkItemRef {
        WorkItemRef::Bare(s.into())
    }

    const ISSUE_UUID: &str = "9cfb482a-81e3-4154-b5b9-2c805e70a02d";
    const OTHER_UUID: &str = "1a2b3c4d-0000-4000-8000-abcdefabcdef";

    fn identifier(team_key: &str, number: u32) -> LinearIssueRef {
        LinearIssueRef::Identifier(LinearIdentifier {
            team_key: team_key.into(),
            number,
        })
    }

    fn linear(team_key: &str, number: u32, workspace: Option<&str>) -> WorkItemRef {
        WorkItemRef::Linear {
            issue: identifier(team_key, number),
            workspace: workspace.map(str::to_string),
        }
    }

    fn linear_uuid(uuid: &str) -> WorkItemRef {
        WorkItemRef::Linear {
            issue: LinearIssueRef::Uuid(uuid.into()),
            workspace: None,
        }
    }

    #[test]
    fn grammar_table_resolves_every_row() {
        let cases: Vec<(&str, WorkItemRef)> = vec![
            // Row 1: github issue URL (query/fragment do not identify another issue).
            ("https://github.com/o/r/issues/7", gh(Some(("o", "r")), 7)),
            ("https://github.com/o/r/issues/7/", gh(Some(("o", "r")), 7)),
            (
                "https://github.com/o/r/issues/0007",
                gh(Some(("o", "r")), 7),
            ),
            (
                "https://github.com/o/r/issues/7?x=1#c",
                gh(Some(("o", "r")), 7),
            ),
            (
                "  https://github.com/o/r/issues/7  ",
                gh(Some(("o", "r")), 7),
            ),
            // Row 3: owner/repo#N.
            ("owner/repo#42", gh(Some(("owner", "repo")), 42)),
            (
                "my-org/my.repo_x#0042",
                gh(Some(("my-org", "my.repo_x")), 42),
            ),
            // Row 4: github:N and #N.
            ("github:42", gh(None, 42)),
            ("github:0042", gh(None, 42)),
            ("GitHub:42", gh(None, 42)),
            ("#42", gh(None, 42)),
            ("#0042", gh(None, 42)),
            // linear.app issue URLs: slug, trailing slash, query and fragment
            // never change identity; host and identifier case is normalized.
            (
                "https://linear.app/acme/issue/ENG-123",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "https://linear.app/acme/issue/ENG-123/",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "https://linear.app/acme/issue/ENG-123/fix-the-login",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "https://linear.app/acme/issue/ENG-123/fix-the-login/",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "https://linear.app/acme/issue/ENG-123/caf%C3%A9.md",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "https://linear.app/acme/issue/ENG-123?x=1&token=SECRET#comment",
                linear("ENG", 123, Some("acme")),
            ),
            (
                "  HTTPS://Linear.App/Acme-Co2/issue/eng-0123/Slug  ",
                linear("ENG", 123, Some("acme-co2")),
            ),
            (
                "https://linear.app:443/acme/issue/A1-7",
                linear("A1", 7, Some("acme")),
            ),
            // linear: prefix, in any case.
            ("linear:ENG-123", linear("ENG", 123, None)),
            ("LINEAR:eng-123", linear("ENG", 123, None)),
            ("  Linear:Eng-0123\t", linear("ENG", 123, None)),
            ("linear:E-1", linear("E", 1, None)),
            (
                "linear:ABCDEFGHIJ-4294967295",
                linear("ABCDEFGHIJ", u32::MAX, None),
            ),
            (
                "linear:9cfb482a-81e3-4154-b5b9-2c805e70a02d",
                linear_uuid(ISSUE_UUID),
            ),
            (
                " LINEAR:9CFB482A-81E3-4154-B5B9-2C805E70A02D ",
                linear_uuid(ISSUE_UUID),
            ),
            // Unprefixed Linear-shaped values follow the configured source.
            ("ENG-123", bare("ENG-123")),
            ("eng-123", bare("eng-123")),
            (ISSUE_UUID, bare(ISSUE_UUID)),
            // Other forms keep their meaning whatever the text says.
            (
                "http:linear:ENG-123",
                WorkItemRef::Http {
                    provider: "linear".into(),
                    id: "ENG-123".into(),
                },
            ),
            ("linear.md", WorkItemRef::LocalPath("linear.md".into())),
            (
                "linear.app/acme/issue/ENG-1",
                WorkItemRef::LocalPath("linear.app/acme/issue/ENG-1".into()),
            ),
            // Row 5: local:N (zero stays valid for compatibility).
            ("local:7", WorkItemRef::LocalNumber(7)),
            ("local:0007", WorkItemRef::LocalNumber(7)),
            ("local:0", WorkItemRef::LocalNumber(0)),
            // Row 6: http:name:id keeps the id raw.
            (
                "http:jira:PROJ-123",
                WorkItemRef::Http {
                    provider: "jira".into(),
                    id: "PROJ-123".into(),
                },
            ),
            (
                "http:wiki:a:b/c d",
                WorkItemRef::Http {
                    provider: "wiki".into(),
                    id: "a:b/c d".into(),
                },
            ),
            // Row 7: path separator or .md.
            ("notes.md", WorkItemRef::LocalPath("notes.md".into())),
            ("NOTES.MD", WorkItemRef::LocalPath("NOTES.MD".into())),
            ("0042-x.md", WorkItemRef::LocalPath("0042-x.md".into())),
            ("a/b", WorkItemRef::LocalPath("a/b".into())),
            ("./0042", WorkItemRef::LocalPath("./0042".into())),
            (
                "../x/0042-y.md",
                WorkItemRef::LocalPath("../x/0042-y.md".into()),
            ),
            ("/abs/file", WorkItemRef::LocalPath("/abs/file".into())),
            (r"dir\file", WorkItemRef::LocalPath(r"dir\file".into())),
            (r"C:\work\x", WorkItemRef::LocalPath(r"C:\work\x".into())),
            ("a/b/c#frag", WorkItemRef::LocalPath("a/b/c#frag".into())),
            // Row 8: bare values follow the configured source.
            ("42", bare("42")),
            ("0042", bare("0042")),
            ("WI-42", bare("WI-42")),
            ("PROJ-123", bare("PROJ-123")),
            ("foo:bar", bare("foo:bar")),
            ("99999999999", bare("99999999999")),
        ];
        for (input, expected) in cases {
            assert_eq!(
                WorkItemRef::parse(input).as_ref(),
                Ok(&expected),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn other_http_urls_become_http_url() {
        for input in [
            "https://tracker.example.com/api/items/9",
            "http://localhost:8080/items/1",
            "https://github.com/o/r/pull/3",
            "https://github.com/o/r",
            "https://gitlab.com/o/r/issues/3",
            // Not the strict GitHub form, so an ordinary URL needing a provider.
            "http://github.com/o/r/issues/3",
            "https://github.com:8443/o/r/issues/3",
            "https://user@github.com/o/r/issues/3",
            "https://notgithub.com/o/r/issues/3",
            "https://github.com.evil.example/o/r/issues/3",
            "https://example.com/doc.md",
        ] {
            match WorkItemRef::parse(input) {
                Ok(WorkItemRef::HttpUrl(url)) => assert!(!url.as_str().is_empty()),
                other => panic!("{input:?} should be HttpUrl, got {other:?}"),
            }
        }
    }

    #[test]
    fn linear_look_alike_hosts_are_ordinary_urls() {
        for input in [
            "https://linear.app.evil.example/acme/issue/ENG-1",
            "https://www.linear.app/acme/issue/ENG-1",
            "https://api.linear.app/acme/issue/ENG-1",
            "https://xlinear.app/acme/issue/ENG-1",
            "https://linear.apps/acme/issue/ENG-1",
            "https://linear.app./acme/issue/ENG-1",
            // Cyrillic small letter i.
            "https://l\u{456}near.app/acme/issue/ENG-1",
            "https://linear.app@evil.example/acme/issue/ENG-1",
            "https://evil.example/https://linear.app/acme/issue/ENG-1",
        ] {
            assert!(
                matches!(WorkItemRef::parse(input), Ok(WorkItemRef::HttpUrl(_))),
                "{input:?} -> {:?}",
                WorkItemRef::parse(input)
            );
        }
    }

    #[test]
    fn malformed_linear_references_are_errors_not_fallbacks() {
        for input in [
            "linear:",
            "linear:42",
            "linear:ENG",
            "linear:ENG-",
            "linear:-1",
            "linear:ENG-0",
            "linear:ENG-000",
            "linear:ENG-+1",
            "linear:ENG--1",
            "linear:ENG-1-2",
            "linear:ENG-1a",
            "linear:ENG-4294967296",
            "linear:ENG-99999999999999999999",
            "linear:ENG_1",
            "linear:1ENG-1",
            "linear:EN G-1",
            "linear: ENG-1",
            "linear:ENG -1",
            "linear:\u{c9}NG-1",
            "linear:ENG-\u{661}",
            "linear:ABCDEFGHIJK-1",
            "linear:ENG-1.md",
            "linear:ENG-1#5",
            "linear:a/ENG-1",
            "linear:#42",
            "linear:github:42",
            "linear:9cfb482a81e34154b5b92c805e70a02d",
            "linear:{9cfb482a-81e3-4154-b5b9-2c805e70a02d}",
            "linear:9cfb482a-81e3-4154-b5b9-2c805e70a02",
            "linear:9cfb482a-81e3-4154-b5b9-2c805e70a02g",
            "linear:9cfb482a-81e3-4154-b5b92c805-e70a02d",
            // The persisted identity is not something a user types.
            "linear:9cfb482a-81e3-4154-b5b9-2c805e70a02d:1a2b3c4d-0000-4000-8000-abcdefabcdef",
            "linear:https://linear.app/acme/issue/ENG-1",
            "http://linear.app/acme/issue/ENG-1",
            "https://user@linear.app/acme/issue/ENG-1",
            "https://user:pw@linear.app/acme/issue/ENG-1",
            "https://:pw@linear.app/acme/issue/ENG-1",
            "https://linear.app:8443/acme/issue/ENG-1",
            "https://linear.app:80/acme/issue/ENG-1",
            "https://linear.app",
            "https://linear.app/",
            "https://linear.app/acme",
            "https://linear.app/acme/issue",
            "https://linear.app/acme/issue/",
            "https://linear.app/issue/ENG-1",
            "https://linear.app//issue/ENG-1",
            "https://linear.app/-acme/issue/ENG-1",
            "https://linear.app/ac_me/issue/ENG-1",
            "https://linear.app/%61cme/issue/ENG-1",
            "https://linear.app/acme/Issue/ENG-1",
            "https://linear.app/acme/issues/ENG-1",
            "https://linear.app/acme/issue/42",
            "https://linear.app/acme/issue/ENG-0",
            "https://linear.app/acme/issue/ENG-4294967296",
            "https://linear.app/acme/issue/%45NG-1",
            "https://linear.app/acme/issue/9cfb482a-81e3-4154-b5b9-2c805e70a02d",
            "https://linear.app/acme/issue/ENG-1//",
            "https://linear.app/acme/issue/ENG-1/a/b",
            "https://linear.app/acme/issue/ENG-1/a//",
            "https://linear.app/acme/project/x",
            "https://linear.app/team/ENG/active",
        ] {
            assert!(
                matches!(
                    WorkItemRef::parse(input),
                    Err(WorkItemRefError::InvalidLinearReference { .. })
                ),
                "{input:?} -> {:?}",
                WorkItemRef::parse(input)
            );
        }
        assert_eq!(
            WorkItemRef::parse("linear:ENG-\n1"),
            Err(WorkItemRefError::InvalidCharacter)
        );
        assert!(matches!(
            WorkItemRef::parse("ftp://linear.app/acme/issue/ENG-1"),
            Err(WorkItemRefError::UnsupportedScheme { .. })
        ));
    }

    #[test]
    fn linear_workspace_slugs_are_bounded() {
        let slug = "a".repeat(63);
        assert_eq!(
            WorkItemRef::parse(&format!("https://linear.app/{slug}/issue/ENG-1")),
            Ok(linear("ENG", 1, Some(&slug)))
        );
        assert!(WorkItemRef::parse(&format!("https://linear.app/{slug}a/issue/ENG-1")).is_err());
        assert_eq!(linear_workspace_slug("Acme-1"), Some("acme-1".into()));
        for slug in ["", "-a", "a_b", "a b", "a/b", "\u{e9}"] {
            assert_eq!(linear_workspace_slug(slug), None, "{slug:?}");
        }
    }

    #[test]
    fn linear_errors_are_actionable_and_redacted() {
        for input in [
            "https://user:hunter2@linear.app/acme/issue/ENG-1",
            "https://linear.app/acme/project/x?access_key=SECRET#hunter2",
            "http://linear.app/acme/issue/ENG-1?access_key=SECRET",
            "linear:https://u:hunter2@linear.app/acme/issue/ENG-1?k=SECRET",
        ] {
            let text = WorkItemRef::parse(input).unwrap_err().to_string();
            assert!(
                !text.contains("SECRET") && !text.contains("hunter2"),
                "{text}"
            );
            assert!(text.contains("linear:<TEAM>-<number>"), "{text}");
            assert!(text.contains("linear:<issue-uuid>"), "{text}");
        }
    }

    #[test]
    fn bare_values_under_the_linear_source_need_a_team_or_uuid() {
        assert_eq!(parse_linear_bare("eng-42"), Ok(identifier("ENG", 42)));
        assert_eq!(
            parse_linear_bare(&ISSUE_UUID.to_ascii_uppercase()),
            Ok(LinearIssueRef::Uuid(ISSUE_UUID.into()))
        );
        for value in [
            "42",
            "0042",
            "",
            "WI",
            "ENG-0",
            "ENG-4294967296",
            "ENG 1",
            "foo:bar",
            "linear:ENG-1",
        ] {
            assert_eq!(
                parse_linear_bare(value),
                Err(WorkItemRefError::InvalidLinearReference {
                    input: value.into()
                }),
                "{value:?}"
            );
        }
        let identifier = LinearIdentifier::parse("eng-007").unwrap();
        assert_eq!(identifier.to_string(), "ENG-7");
    }

    #[test]
    fn linear_source_ids_round_trip_and_reject_other_shapes() {
        let id = linear_source_id(
            &OTHER_UUID.to_ascii_uppercase(),
            &ISSUE_UUID.to_ascii_uppercase(),
        );
        assert_eq!(id, format!("linear:{OTHER_UUID}:{ISSUE_UUID}"));
        assert_eq!(
            parse_linear_source_id(&id),
            Some((OTHER_UUID.to_string(), ISSUE_UUID.to_string()))
        );
        for other in [
            String::new(),
            "linear:".into(),
            "linear:ENG-1".into(),
            "https://linear.app/acme/issue/ENG-1".into(),
            format!("linear:{ISSUE_UUID}"),
            format!("github:{OTHER_UUID}:{ISSUE_UUID}"),
            format!("LINEAR:{OTHER_UUID}:{ISSUE_UUID}"),
            format!("linear:{OTHER_UUID}:{ISSUE_UUID}:x"),
            format!("linear:{OTHER_UUID}:ENG-1"),
            format!(" linear:{OTHER_UUID}:{ISSUE_UUID}"),
            format!("linear:{}:{ISSUE_UUID}", OTHER_UUID.to_ascii_uppercase()),
        ] {
            assert_eq!(parse_linear_source_id(&other), None, "{other:?}");
        }
    }

    /// Work item keys hash this identity, so it must depend on the two UUIDs
    /// only: not on how the issue was named, its team or its title.
    #[test]
    fn linear_identity_is_per_workspace_and_distinct_from_other_providers() {
        let id = linear_source_id(OTHER_UUID, ISSUE_UUID);
        assert_eq!(
            id,
            linear_source_id(&OTHER_UUID.to_ascii_uppercase(), ISSUE_UUID)
        );
        // The same issue UUID in another workspace, and the reverse pairing.
        assert_ne!(id, linear_source_id(ISSUE_UUID, ISSUE_UUID));
        assert_ne!(id, linear_source_id(ISSUE_UUID, OTHER_UUID));
        // Other providers' identities are `http(s)` URLs, never this shape.
        for other in [
            "https://github.com/acme/widgets/issues/7",
            "https://tracker.example/api/items/ENG-1",
        ] {
            assert_eq!(parse_linear_source_id(other), None);
        }
        // Nor does the identity parse as something a user could have typed.
        assert!(matches!(
            WorkItemRef::parse(&id),
            Err(WorkItemRefError::InvalidLinearReference { .. })
        ));
    }

    #[test]
    fn precedence_between_overlapping_rules() {
        // A linear.app issue URL beats the generic HTTP URL rule, and a `.md`
        // title slug never makes it a path.
        assert!(matches!(
            WorkItemRef::parse("https://linear.app/acme/issue/ENG-1/notes.md"),
            Ok(WorkItemRef::Linear { .. })
        ));
        // `linear:` beats the `.md`, path-separator and hash rules.
        for input in ["linear:x.md", "linear:a/b", "linear:o/r#1"] {
            assert!(
                matches!(
                    WorkItemRef::parse(input),
                    Err(WorkItemRefError::InvalidLinearReference { .. })
                ),
                "{input}"
            );
        }
        // URL beats the `.md` and path-separator rules.
        assert!(matches!(
            WorkItemRef::parse("https://example.com/a/b.md"),
            Ok(WorkItemRef::HttpUrl(_))
        ));
        // A github.com issue URL beats the generic HTTP URL rule.
        assert!(matches!(
            WorkItemRef::parse("https://github.com/o/r/issues/1"),
            Ok(WorkItemRef::Github { .. })
        ));
        // `owner/repo#N` beats the path-separator rule.
        assert_eq!(WorkItemRef::parse("o/r#5"), Ok(gh(Some(("o", "r")), 5)));
        // Explicit prefixes beat `.md`: this is a bad number, not a path.
        assert!(matches!(
            WorkItemRef::parse("local:7.md"),
            Err(WorkItemRefError::InvalidNumber { .. })
        ));
        // `http:` form beats `.md` and path separators inside the id.
        assert_eq!(
            WorkItemRef::parse("http:p:dir/x.md"),
            Ok(WorkItemRef::Http {
                provider: "p".into(),
                id: "dir/x.md".into()
            })
        );
        // `http:` form beats the `owner/repo#N` and `#N` hash forms.
        for id in ["team/ticket#7", "a:b/c#d", "#7", "x/y#z:1"] {
            assert_eq!(
                WorkItemRef::parse(&format!("http:tracker:{id}")),
                Ok(WorkItemRef::Http {
                    provider: "tracker".into(),
                    id: id.into()
                }),
                "{id}"
            );
        }
        // `github:` beats the bare rule even for digits.
        assert_eq!(WorkItemRef::parse("github:5"), Ok(gh(None, 5)));
        // `http://` is a URL, never the `http:<name>:<id>` form.
        assert!(matches!(
            WorkItemRef::parse("http://host/x"),
            Ok(WorkItemRef::HttpUrl(_))
        ));
    }

    #[test]
    fn malformed_values_are_errors_not_fallbacks() {
        use WorkItemRefError as E;
        assert_eq!(WorkItemRef::parse(""), Err(E::Empty));
        assert_eq!(WorkItemRef::parse("   \t "), Err(E::Empty));
        assert_eq!(WorkItemRef::parse("a\nb"), Err(E::InvalidCharacter));
        assert_eq!(WorkItemRef::parse("a\u{0}b"), Err(E::InvalidCharacter));
        for input in [
            "github:abc",
            "github:",
            "github:0",
            "github:-3",
            "github:+3",
            "github:4294967296",
            "#",
            "#abc",
            "#0",
            "o/r#",
            "o/r#abc",
            "o/r#0",
            "bad owner!/r#1",
            "o/..#1",
            "https://github.com/o/r/issues/abc",
            "https://github.com/o/r/issues/0",
            "https://github.com/o/r/issues/",
            "https://github.com/o/r/issues",
            "https://github.com/o/r/issues/1/comments",
            "https://github.com/o/r/issues/%31",
        ] {
            assert!(
                matches!(
                    WorkItemRef::parse(input),
                    Err(E::InvalidGithubReference { .. })
                ),
                "{input:?} -> {:?}",
                WorkItemRef::parse(input)
            );
        }
        assert!(matches!(
            WorkItemRef::parse("local:"),
            Err(E::InvalidNumber { .. })
        ));
        assert!(matches!(
            WorkItemRef::parse("local:abc"),
            Err(E::InvalidNumber { .. })
        ));
        assert!(matches!(
            WorkItemRef::parse("local:-1"),
            Err(E::InvalidNumber { .. })
        ));
        for name in [
            "Upper",
            "-lead",
            "_lead",
            "has space",
            "a.b",
            "",
            &"a".repeat(64),
        ] {
            let input = format!("http:{name}:1");
            assert!(
                matches!(
                    WorkItemRef::parse(&input),
                    Err(E::InvalidProviderName { .. })
                ),
                "{input:?}"
            );
        }
        assert_eq!(WorkItemRef::parse("http:jira"), Err(E::MissingHttpId));
        assert_eq!(WorkItemRef::parse("http:jira:"), Err(E::MissingHttpId));
        assert_eq!(WorkItemRef::parse("http:jira:  "), Err(E::MissingHttpId));
        assert!(matches!(
            WorkItemRef::parse("http:"),
            Err(E::InvalidProviderName { .. })
        ));
        assert!(matches!(
            WorkItemRef::parse("ftp://host/x"),
            Err(E::UnsupportedScheme { .. })
        ));
        assert!(matches!(
            WorkItemRef::parse("file:///etc/passwd"),
            Err(E::UnsupportedScheme { .. })
        ));
        assert!(matches!(
            WorkItemRef::parse("http://"),
            Err(E::InvalidUrl { .. })
        ));
    }

    #[test]
    fn provider_name_at_the_length_limit_is_accepted() {
        let name = "a".repeat(63);
        assert_eq!(
            WorkItemRef::parse(&format!("http:{name}:x")),
            Ok(WorkItemRef::Http {
                provider: name,
                id: "x".into()
            })
        );
    }

    #[test]
    fn error_messages_are_actionable() {
        let msg = WorkItemRef::parse("github:abc").unwrap_err().to_string();
        assert!(msg.contains("github:<number>"), "{msg}");
    }

    #[test]
    fn errors_never_echo_url_credentials_or_queries() {
        for input in [
            "https://user:tok@host:x/items/1?access_key=SECRET",
            "https://github.com/o/r/issues/abc?access_key=SECRET#tok",
        ] {
            let msg = WorkItemRef::parse(input).unwrap_err().to_string();
            assert!(!msg.contains("SECRET") && !msg.contains("tok"), "{msg}");
        }
        assert_eq!(redact_input("o/r#abc"), "o/r#abc");
        assert_eq!(redact_input("https://u:p@h/a/b?q=1#f"), "https://h/a/b");
    }
    #[test]
    fn malformed_remote_attempts_never_become_local_paths() {
        for text in [
            "https:/linear.app/acme/issue/ENG-123",
            "https:linear.app/acme/issue/ENG-123",
            r"https:\linear.app\acme\issue\ENG-123",
            "http:/linear.app/acme/issue/ENG-123",
            "https://linear.app/acme/issue/ENG-123/%2e%2E/ENG-456",
            "https://linear.app/acme/issue/ENG-123/../../../../other/issue/ENG-456",
            "https://linear.app/acme/issue/ENG-123/.%2E/ENG-456",
            "https://linear.app/acme/issue/ENG-123/./title",
            "https://%6cinear.app/acme/issue/ENG-123",
            r"https://linear.app/acme/issue/ENG-123\..\ENG-456",
            "https://linear.app/acme/issue/ENG-123/title%2f..",
        ] {
            assert!(WorkItemRef::parse(text).is_err(), "{text}");
        }
        assert!(matches!(
            WorkItemRef::parse(r"C:\work\spec.md"),
            Ok(WorkItemRef::LocalPath(_))
        ));
        assert!(matches!(
            WorkItemRef::parse("./https:/linear.app/acme/issue/ENG-123"),
            Ok(WorkItemRef::LocalPath(_))
        ));
    }

    #[test]
    fn error_display_and_debug_redact_every_remote_spelling() {
        for text in [
            "linear:ENG-123?token=QUERY_SECRET#FRAGMENT_SECRET",
            "local:https://USER_SECRET:PASS_SECRET@linear.app/acme/issue/ENG-123?token=QUERY_SECRET#FRAGMENT_SECRET",
            "https://USER_SECRET:PASS_SECRET@linear.app/acme/issue/ENG-123?token=QUERY_SECRET#FRAGMENT_SECRET",
            "https:/USER_SECRET:PASS_SECRET@linear.app/acme/issue/ENG-123?token=QUERY_SECRET#FRAGMENT_SECRET",
            "https:USER_SECRET:PASS_SECRET@linear.app/acme/issue/ENG-123?token=QUERY_SECRET#FRAGMENT_SECRET",
            "https://USER_SECRET:PASS_SECRET@linear.app/acme/issue/nope?token=QUERY_SECRET#FRAGMENT_SECRET",
        ] {
            let error = WorkItemRef::parse(text).unwrap_err();
            for message in [format!("{error}"), format!("{error:?}")] {
                for secret in ["USER_SECRET", "PASS_SECRET", "QUERY_SECRET", "FRAGMENT_SECRET"] {
                    assert!(!message.contains(secret), "{message}");
                }
            }
        }
    }
}
