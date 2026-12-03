//! Plain provider values and errors shared by Layers 1 and 2.
use std::fmt;
use std::time::Duration;

/// [`Issue::provider`] of a Linear issue.
pub const LINEAR_PROVIDER: &str = "linear";

/// Linear-only identity carried beside the shared fields. Presentation values
/// (`identifier`, `workspace_slug`, `team_key`, `url`) may change; the UUIDs
/// never do. The provider validates every field before building one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearIssueMeta {
    /// Immutable issue UUID, lowercase.
    pub issue_id: String,
    /// Human identifier, e.g. `ENG-123`.
    pub identifier: String,
    /// Organization UUID, lowercase.
    pub workspace_id: String,
    /// Organization `urlKey`.
    pub workspace_slug: String,
    /// Team UUID, lowercase.
    pub team_id: String,
    pub team_key: String,
    /// Validated `https://linear.app/...` display URL; never requested.
    pub url: String,
}

/// Where `new spec` creates Linear issues, as returned by the provider's
/// preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearCreationScope {
    pub workspace_id: String,
    pub workspace_slug: String,
    pub workspace_name: String,
    pub team_id: String,
    pub team_key: String,
    pub team_name: String,
}

#[derive(Clone)]
pub struct Issue {
    pub source_id: String,
    pub id: String,
    pub number: Option<u32>,
    pub title: String,
    /// Raw markdown, without a prepended title.
    pub body: String,
    /// Stable routing key: `github`, `linear` or `http:<name>`.
    pub provider: String,
    /// `Some` only for `provider == "linear"`. Boxed so that one provider's
    /// metadata does not enlarge every value and enum carrying an `Issue`.
    pub linear: Option<Box<LinearIssueMeta>>,
}

impl fmt::Debug for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Issue")
            .field("source_id", &display_url(&self.source_id))
            .field("number", &self.number)
            .field("body", &"[redacted]")
            .field("provider", &self.provider)
            .field("linear", &self.linear)
            .finish_non_exhaustive()
    }
}
impl Issue {
    pub fn numeric_id(&self) -> Option<u32> {
        self.number
    }

    /// What messages and outcomes show: the validated Linear URL for Linear,
    /// otherwise the redacted `source_id`.
    pub fn display_source(&self) -> String {
        match &self.linear {
            Some(meta) => meta.url.clone(),
            None => display_url(&self.source_id),
        }
    }

    /// The human identifier (`ENG-123`) of a Linear issue, else `None`.
    pub fn display_identifier(&self) -> Option<&str> {
        self.linear.as_ref().map(|meta| meta.identifier.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueOperation {
    Fetch,
    Create,
    Update,
}

pub enum IssueSourceError {
    NotFound {
        provider: String,
        source_id: String,
    },
    Unauthorized {
        provider: String,
        hint: String,
    },
    Forbidden {
        provider: String,
        hint: String,
    },
    RateLimited {
        provider: String,
        /// How long the provider asked callers to wait, when it said so.
        retry_after: Option<Duration>,
    },
    InvalidRef {
        provider: String,
        input: String,
        hint: String,
    },
    NoRemoteDetected {
        provider: String,
    },
    NoMatchingProvider {
        input: String,
    },
    Network {
        provider: String,
        detail: String,
    },
    ProviderError {
        provider: String,
        detail: String,
    },
    Timeout {
        provider: String,
        operation: IssueOperation,
    },
    CreateOutcomeUnknown {
        provider: String,
        detail: String,
    },
    AmbiguousProvider {
        providers: Vec<String>,
    },
    UnsafeUrl {
        provider: String,
        reason: String,
    },
    ResponseTooLarge {
        provider: String,
        limit: u64,
    },
}
impl fmt::Debug for IssueSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Diagnostic URLs never include credentials, queries or fragments. Used for
/// every user-visible or persisted remote `source_id`.
pub fn display_url(input: &str) -> String {
    if let Ok(mut url) = reqwest::Url::parse(input) {
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.to_string()
    } else {
        input
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_string()
    }
}
impl fmt::Display for IssueSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound {
                provider,
                source_id,
            } => write!(f, "{provider}: issue not found: {}", display_url(source_id)),
            Self::Unauthorized { provider, hint } => write!(f, "{provider}: unauthorized — {hint}"),
            Self::Forbidden { provider, hint } => {
                write!(f, "{provider}: write permission denied — {hint}")
            }
            Self::RateLimited { provider, .. } => write!(f, "{provider}: API rate limit exceeded"),
            Self::InvalidRef {
                provider,
                input,
                hint,
            } => write!(
                f,
                "{provider}: invalid issue reference '{}': {hint}",
                display_url(input)
            ),
            Self::NoRemoteDetected { provider } => write!(
                f,
                "{provider}: no {provider} remote detected for this repository"
            ),
            Self::NoMatchingProvider { input } => {
                write!(f, "no issue provider can handle '{}'", display_url(input))
            }
            Self::Network { provider, detail } => write!(f, "{provider}: network error: {detail}"),
            Self::ProviderError { provider, detail } => write!(f, "{provider}: {detail}"),
            Self::Timeout {
                provider,
                operation,
            } => write!(f, "{provider}: {operation:?} timed out"),
            Self::CreateOutcomeUnknown { provider, detail } => write!(
                f,
                "{provider}: create outcome unknown; check the tracker before retrying: {detail}"
            ),
            Self::AmbiguousProvider { providers } => {
                write!(f, "ambiguous work item providers: {}; choose one in workflow prerequisite review or pass http:<name>:<URL>", providers.join(", "))
            }
            Self::UnsafeUrl { provider, reason } => write!(f, "{provider}: unsafe URL: {reason}"),
            Self::ResponseTooLarge { provider, limit } => {
                write!(f, "{provider}: response exceeds {limit} bytes")
            }
        }
    }
}
impl std::error::Error for IssueSourceError {}

/// Convert text to a filename/ref-safe ASCII slug.
pub fn slugify(text: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.len() <= max_len {
        return trimmed.to_string();
    }
    let cut = &trimmed[..max_len];
    match cut.rfind('-') {
        Some(pos) => cut[..pos].to_string(),
        None => cut.trim_end_matches('-').to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear_issue() -> Issue {
        let workspace_id = "1a2b3c4d-0000-4000-8000-abcdefabcdef";
        let issue_id = "9cfb482a-81e3-4154-b5b9-2c805e70a02d";
        Issue {
            source_id: crate::data::work_item_ref::linear_source_id(workspace_id, issue_id),
            id: issue_id.into(),
            number: None,
            title: "Title".into(),
            body: "SECRET BODY".into(),
            provider: LINEAR_PROVIDER.into(),
            linear: Some(Box::new(LinearIssueMeta {
                issue_id: issue_id.into(),
                identifier: "ENG-123".into(),
                workspace_id: workspace_id.into(),
                workspace_slug: "acme".into(),
                team_id: "5e1f0000-0000-4000-8000-000000000001".into(),
                team_key: "ENG".into(),
                url: "https://linear.app/acme/issue/ENG-123".into(),
            })),
        }
    }

    #[test]
    fn linear_issues_display_their_url_while_identity_stays_the_uuids() {
        let issue = linear_issue();
        assert_eq!(
            issue.display_source(),
            "https://linear.app/acme/issue/ENG-123"
        );
        assert_eq!(issue.display_identifier(), Some("ENG-123"));
        assert_eq!(issue.numeric_id(), None);
        let debug = format!("{issue:?}");
        assert!(debug.contains("ENG-123"), "{debug}");
        assert!(!debug.contains("SECRET"), "{debug}");
    }

    #[test]
    fn other_providers_display_the_redacted_source_id() {
        let issue = Issue {
            source_id: "https://u:p@tracker.example/items/7?key=SECRET#f".into(),
            provider: "http:tracker".into(),
            linear: None,
            ..linear_issue()
        };
        assert_eq!(issue.display_source(), "https://tracker.example/items/7");
        assert_eq!(issue.display_identifier(), None);
    }

    #[test]
    fn rate_limit_message_does_not_depend_on_the_delay() {
        for retry_after in [None, Some(Duration::from_secs(30))] {
            let error = IssueSourceError::RateLimited {
                provider: LINEAR_PROVIDER.into(),
                retry_after,
            };
            assert_eq!(error.to_string(), "linear: API rate limit exceeded");
        }
    }
}
