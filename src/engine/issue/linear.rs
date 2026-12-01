//! Linear transport: bounded GraphQL over the shared HTTP mechanics.
//!
//! Every request goes to one fixed endpoint with a constant document and JSON
//! `variables`; nothing from a response is ever used as a request
//! destination. The personal API key is sent only as the `Authorization`
//! header and never appears in errors, logs or `Debug` output. Upstream error
//! messages are inspected only to classify them and are never rendered.
//!
//! Provider-ready inputs accepted by [`LinearIssueSource::fetch_issue`]:
//!
//! | Input | Workspace check |
//! |---|---|
//! | `ENG-123`, `<issue-uuid>` | none (the API key's workspace) |
//! | `<slug>/ENG-123` | `organization.urlKey` must equal `slug` |
//! | `linear:<workspace-uuid>:<issue-uuid>` | `organization.id` must equal the workspace UUID |
use super::{transport, Issue, IssueOperation, IssueSource, IssueSourceError};
use crate::data::{
    config::{env::EnvSnapshot, work_items::is_loopback_host},
    issue::{display_url, LinearCreationScope, LinearIssueMeta, LINEAR_PROVIDER},
    work_item_ref::{
        canonical_uuid, linear_source_id, linear_workspace_slug, parse_linear_source_id,
        LinearIdentifier, LinearIssueRef, WorkItemRef,
    },
};
use reqwest::{
    header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE},
    Url,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fmt,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The only production destination for Linear requests.
pub const LINEAR_API_URL: &str = "https://api.linear.app/graphql";

const PROVIDER: &str = LINEAR_PROVIDER;
const AUTH_HINT: &str = "set LINEAR_API_KEY to a Linear personal API key";
const TEAM_HINT: &str = "workItems.linear.teamId does not name a team LINEAR_API_KEY can access";
const WORKSPACE_HINT: &str =
    "this issue belongs to a different Linear workspace than LINEAR_API_KEY";
const FORBIDDEN_HINT: &str = "check the API key's access to this team or issue";
const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(3600);

const ISSUE_FIELDS: &str = "id identifier title description url team { id key name }";

fn issue_query() -> String {
    format!(
        "query AwmanIssue($id: String!) {{ organization {{ id urlKey name }} issue(id: $id) {{ {ISSUE_FIELDS} }} }}"
    )
}
const CREATION_SCOPE_QUERY: &str = "query AwmanCreationScope($teamId: String!) { organization { id urlKey name } team(id: $teamId) { id key name } }";
fn create_mutation() -> String {
    format!(
        "mutation AwmanIssueCreate($input: IssueCreateInput!) {{ issueCreate(input: $input) {{ success issue {{ {ISSUE_FIELDS} }} }} }}"
    )
}
fn update_mutation() -> String {
    format!(
        "mutation AwmanIssueUpdate($id: String!, $input: IssueUpdateInput!) {{ issueUpdate(id: $id, input: $input) {{ success issue {{ {ISSUE_FIELDS} }} }} }}"
    )
}

/// Linear work items through the GraphQL API with a personal API key.
pub struct LinearIssueSource {
    endpoint: Url,
    api_key: Option<String>,
    team_id: Option<String>,
}

impl fmt::Debug for LinearIssueSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinearIssueSource")
            .field("endpoint", &self.endpoint.as_str())
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("team_id", &self.team_id)
            .finish()
    }
}

/// What a GraphQL operation means for error classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Fetch,
    Scope,
    Create,
    Update,
}
impl Op {
    fn operation(self) -> IssueOperation {
        match self {
            Op::Fetch | Op::Scope => IssueOperation::Fetch,
            Op::Create => IssueOperation::Create,
            Op::Update => IssueOperation::Update,
        }
    }
}

/// A parsed provider-ready fetch input.
struct FetchTarget {
    /// The value sent as `issue(id:)`.
    id: String,
    /// The issue UUID the response must carry, when the input named one.
    expected_id: Option<String>,
    workspace: WorkspaceCheck,
    /// Redacted text for `NotFound` / `InvalidRef`.
    display: String,
}
enum WorkspaceCheck {
    None,
    Slug(String),
    Id(String),
}

#[derive(Deserialize)]
struct RawOrganization {
    id: String,
    #[serde(rename = "urlKey")]
    url_key: String,
    #[serde(default)]
    name: Option<String>,
}
#[derive(Deserialize)]
struct RawTeam {
    id: String,
    key: String,
    #[serde(default)]
    name: Option<String>,
}
#[derive(Deserialize)]
struct RawIssue {
    id: String,
    identifier: String,
    title: String,
    // A selected nullable field must be present. Serde's ordinary Option
    // deserializer also accepts omission, which would invent an empty baseline.
    #[serde(deserialize_with = "Option::<String>::deserialize")]
    description: Option<String>,
    #[serde(default)]
    url: Option<String>,
    team: RawTeam,
}

/// The validated workspace identity of the API key.
struct Workspace {
    id: String,
    slug: String,
    name: String,
}

fn malformed() -> IssueSourceError {
    transport::error(PROVIDER, "malformed GraphQL response")
}
fn invalid_ref(input: &str, hint: &str) -> IssueSourceError {
    IssueSourceError::InvalidRef {
        provider: PROVIDER.into(),
        input: input.into(),
        hint: hint.into(),
    }
}
fn unauthorized(hint: &str) -> IssueSourceError {
    IssueSourceError::Unauthorized {
        provider: PROVIDER.into(),
        hint: hint.into(),
    }
}
fn forbidden() -> IssueSourceError {
    IssueSourceError::Forbidden {
        provider: PROVIDER.into(),
        hint: FORBIDDEN_HINT.into(),
    }
}

impl LinearIssueSource {
    /// Production constructor. The endpoint is [`LINEAR_API_URL`], except under
    /// test isolation with a loopback `http://` `AWMAN_TEST_LINEAR_API_URL`.
    /// Never fails: a missing key or team is reported by the operation that
    /// needs it.
    pub fn new(env: &EnvSnapshot, team_id: Option<String>) -> Self {
        let endpoint = env
            .test_linear_api_url()
            .and_then(|text| Url::parse(text).ok())
            .filter(|url| {
                url.scheme() == "http"
                    && is_loopback_host(url)
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .unwrap_or_else(|| Url::parse(LINEAR_API_URL).expect("static API URL"));
        Self {
            endpoint,
            api_key: env.linear_api_key().map(str::to_owned),
            team_id,
        }
    }

    /// Test seam for provider protocol tests: `https://…` or loopback
    /// `http://…`, without query or fragment.
    pub fn with_endpoint(
        env: &EnvSnapshot,
        team_id: Option<String>,
        endpoint: Url,
    ) -> Result<Self, IssueSourceError> {
        super::http::validate_url(&endpoint, PROVIDER)?;
        if endpoint.query().is_some() || endpoint.fragment().is_some() {
            return Err(transport::error(
                PROVIDER,
                "API endpoint must not have query or fragment",
            ));
        }
        transport::outbound(PROVIDER, &endpoint)?;
        Ok(Self {
            endpoint,
            api_key: env.linear_api_key().map(str::to_owned),
            team_id,
        })
    }

    /// The same transport with another creation team.
    pub(super) fn with_team(&self, team_id: Option<String>) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            api_key: self.api_key.clone(),
            team_id,
        }
    }

    /// Blocking. Validates the key and the configured team; no mutation.
    pub fn creation_scope(&self) -> Result<LinearCreationScope, IssueSourceError> {
        let team_id = self
            .team_id
            .as_deref()
            .ok_or_else(|| transport::error(PROVIDER, "workItems.linear.teamId is not set"))?;
        let team_id = canonical_uuid(team_id)
            .ok_or_else(|| invalid_ref("", "workItems.linear.teamId must be a Linear team UUID"))?;
        let data = self.graphql(
            Op::Scope,
            CREATION_SCOPE_QUERY,
            json!({ "teamId": team_id }),
            "",
        )?;
        let workspace = workspace(&data)?;
        let team = match data.get("team") {
            Some(Value::Null) | None => return Err(invalid_ref("", TEAM_HINT)),
            Some(team) => RawTeam::deserialize(team).map_err(|_| malformed())?,
        };
        if canonical_uuid(&team.id).as_deref() != Some(team_id.as_str()) {
            return Err(malformed());
        }
        if LinearIdentifier::parse(&format!("{}-1", team.key)).is_none() {
            return Err(malformed());
        }
        Ok(LinearCreationScope {
            workspace_id: workspace.id,
            workspace_slug: workspace.slug,
            workspace_name: workspace.name,
            team_id,
            team_key: team.key.to_ascii_uppercase(),
            team_name: team.name.unwrap_or_default(),
        })
    }

    fn parse_input(&self, input: &str) -> Result<FetchTarget, IssueSourceError> {
        let invalid = || {
            invalid_ref(
                "",
                "expected linear:<TEAM>-<number>, linear:<issue-uuid> or a linear.app issue URL",
            )
        };
        if let Some((workspace, issue)) = parse_linear_source_id(input) {
            return Ok(FetchTarget {
                id: issue.clone(),
                expected_id: Some(issue.clone()),
                workspace: WorkspaceCheck::Id(workspace),
                display: format!("linear:{issue}"),
            });
        }
        let (slug, rest) = match input.split_once('/') {
            Some((slug, rest)) => (Some(linear_workspace_slug(slug).ok_or_else(invalid)?), rest),
            None => (None, input),
        };
        let issue = if let Some(uuid) = canonical_uuid(rest) {
            LinearIssueRef::Uuid(uuid)
        } else {
            LinearIssueRef::Identifier(LinearIdentifier::parse(rest).ok_or_else(invalid)?)
        };
        let (id, expected_id) = match issue {
            LinearIssueRef::Uuid(uuid) => (uuid.clone(), Some(uuid)),
            LinearIssueRef::Identifier(identifier) => (identifier.to_string(), None),
        };
        let display = match &slug {
            Some(slug) => format!("https://linear.app/{slug}/issue/{id}"),
            None => format!("linear:{id}"),
        };
        Ok(FetchTarget {
            id,
            expected_id,
            workspace: slug.map_or(WorkspaceCheck::None, WorkspaceCheck::Slug),
            display,
        })
    }

    fn headers(&self) -> Result<HeaderMap, IssueSourceError> {
        let key = self
            .api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| unauthorized(AUTH_HINT))?;
        let mut value = HeaderValue::from_str(key)
            .map_err(|_| unauthorized("LINEAR_API_KEY is not a valid API key value"))?;
        value.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, value);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        Ok(headers)
    }

    /// One bounded GraphQL request; returns `data` only when there are no
    /// errors. `subject` is the redacted display form for `NotFound`.
    fn graphql(
        &self,
        op: Op,
        document: &str,
        variables: Value,
        subject: &str,
    ) -> Result<Value, IssueSourceError> {
        let headers = self.headers()?;
        transport::outbound(PROVIDER, &self.endpoint)?;
        let client = transport::client_for(PROVIDER, &self.endpoint)?;
        let response = client
            .post(self.endpoint.clone())
            .headers(headers)
            .json(&json!({ "query": document, "variables": variables }))
            .send()
            .map_err(|e| transport::request_error(PROVIDER, op.operation(), e))?;
        let status = response.status().as_u16();
        let retry_after = retry_delay(response.headers());
        // Retain the ordinary HTTP rejection while examining a create body
        // for evidence that contradicts it. Redirects/timeouts/5xx are already
        // uncertain and never need a rejection classification.
        let create_rejection = if op == Op::Create && (401..=499).contains(&status) && status != 408
        {
            transport::status(PROVIDER, &response, subject, AUTH_HINT, op.operation()).err()
        } else {
            None
        };
        match status {
            // Inspect create bodies even on rejection statuses: contradictory
            // partial mutation data must never authorize another create.
            401..=499 if create_rejection.is_some() => {}
            429 => {
                return Err(IssueSourceError::RateLimited {
                    provider: PROVIDER.into(),
                    retry_after,
                })
            }
            401 => return Err(unauthorized(AUTH_HINT)),
            403 => return Err(forbidden()),
            200..=299 | 400 => {}
            300..=399 | 408 | 500..=599 => {
                return Err(if op == Op::Create {
                    transport::unknown(PROVIDER)
                } else {
                    transport::error(
                        PROVIDER,
                        &format!("HTTP {status}; redirects are not followed"),
                    )
                })
            }
            _ => {
                transport::status(PROVIDER, &response, subject, AUTH_HINT, op.operation())?;
                return Err(malformed());
            }
        }
        let bytes = transport::read_response(PROVIDER, response, op.operation())?;
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(Value::Object(map))
                if map.contains_key("data")
                    || map.contains_key("errors")
                    || create_rejection.is_some() =>
            {
                Value::Object(map)
            }
            _ if create_rejection.is_some() => Value::Null,
            _ if op == Op::Create => return Err(transport::unknown(PROVIDER)),
            _ => return Err(malformed()),
        };
        let data = body.get("data").cloned().unwrap_or(Value::Null);
        if op == Op::Create
            && data.get("issueCreate").is_some_and(|p| !p.is_null())
            && (!(200..=299).contains(&status)
                || body
                    .get("errors")
                    .is_some_and(|e| !e.is_null() && e != &json!([])))
        {
            return Err(transport::unknown(PROVIDER));
        }
        match status {
            429 => {
                return Err(IssueSourceError::RateLimited {
                    provider: PROVIDER.into(),
                    retry_after,
                })
            }
            401 => return Err(unauthorized(AUTH_HINT)),
            403 => return Err(forbidden()),
            _ => {}
        }
        if let Some(error) = create_rejection {
            return Err(error);
        }
        let errors = body
            .get("errors")
            .and_then(Value::as_array)
            .filter(|errors| !errors.is_empty());
        if let Some(errors) = errors {
            return Err(classify(op, errors, &data, retry_after, subject));
        }
        if body
            .get("errors")
            .is_some_and(|e| !e.is_array() && !e.is_null())
        {
            return Err(if op == Op::Create {
                transport::unknown(PROVIDER)
            } else {
                malformed()
            });
        }
        if status == 400 || !data.is_object() {
            return Err(if op == Op::Create {
                transport::unknown(PROVIDER)
            } else {
                malformed()
            });
        }
        Ok(data)
    }

    fn fetch(&self, target: &FetchTarget) -> Result<Issue, IssueSourceError> {
        let data = self.graphql(
            Op::Fetch,
            &issue_query(),
            json!({ "id": target.id }),
            &target.display,
        )?;
        let workspace = workspace(&data)?;
        match &target.workspace {
            WorkspaceCheck::None => {}
            WorkspaceCheck::Slug(slug) if *slug == workspace.slug => {}
            WorkspaceCheck::Id(id) if *id == workspace.id => {}
            _ => return Err(invalid_ref(&target.display, WORKSPACE_HINT)),
        }
        let raw = match data.get("issue") {
            Some(Value::Null) | None => {
                return Err(IssueSourceError::NotFound {
                    provider: PROVIDER.into(),
                    source_id: target.display.clone(),
                })
            }
            Some(issue) => RawIssue::deserialize(issue).map_err(|_| malformed())?,
        };
        let issue = build_issue(raw, &workspace.id, &workspace.slug).ok_or_else(malformed)?;
        if target
            .expected_id
            .as_ref()
            .is_some_and(|id| *id != issue.id)
        {
            return Err(transport::error(
                PROVIDER,
                "response changed work item identity",
            ));
        }
        Ok(issue)
    }
}

/// Validated `organization` of a response.
fn workspace(data: &Value) -> Result<Workspace, IssueSourceError> {
    let raw = data
        .get("organization")
        .filter(|v| !v.is_null())
        .ok_or_else(malformed)?;
    let raw = RawOrganization::deserialize(raw).map_err(|_| malformed())?;
    Ok(Workspace {
        id: canonical_uuid(&raw.id).ok_or_else(malformed)?,
        slug: linear_workspace_slug(&raw.url_key).ok_or_else(malformed)?,
        name: raw.name.unwrap_or_default(),
    })
}

/// An `Issue` from a validated response, or `None` when a required field is
/// missing or malformed.
fn build_issue(raw: RawIssue, workspace_id: &str, workspace_slug: &str) -> Option<Issue> {
    let issue_id = canonical_uuid(&raw.id)?;
    let identifier = LinearIdentifier::parse(&raw.identifier)?.to_string();
    let team_id = canonical_uuid(&raw.team.id)?;
    let team_key = LinearIdentifier::parse(&format!("{}-1", raw.team.key))?.team_key;
    let url = validated_url(raw.url.as_deref(), &identifier, workspace_slug);
    Some(Issue {
        source_id: linear_source_id(workspace_id, &issue_id),
        id: issue_id.clone(),
        number: None,
        title: raw.title,
        body: raw.description.unwrap_or_default(),
        provider: PROVIDER.into(),
        linear: Some(Box::new(LinearIssueMeta {
            issue_id,
            identifier,
            workspace_id: workspace_id.into(),
            workspace_slug: workspace_slug.into(),
            team_id,
            team_key,
            url,
        })),
    })
}

/// The returned display URL when it is a linear.app issue URL for exactly
/// this identifier and workspace; otherwise one synthesized from validated
/// parts. Display and persistence only: never requested.
fn validated_url(returned: Option<&str>, identifier: &str, slug: &str) -> String {
    let matches = returned.is_some_and(|text| {
        matches!(
            WorkItemRef::parse(text),
            Ok(WorkItemRef::Linear {
                issue: LinearIssueRef::Identifier(ref id),
                workspace: Some(ref ws),
            }) if id.to_string() == identifier && ws == slug
        )
    });
    match returned {
        Some(text) if matches => display_url(text.trim()),
        _ => format!("https://linear.app/{slug}/issue/{identifier}"),
    }
}

/// Normalized `extensions.code` / `extensions.type` values of one error.
fn signals(error: &Value) -> Vec<String> {
    let extensions = error.get("extensions");
    ["code", "type"]
        .iter()
        .filter_map(|field| extensions?.get(field)?.as_str())
        .map(|text| text.trim().to_ascii_uppercase().replace([' ', '-'], "_"))
        .collect()
}

fn sanitized_code(code: &str) -> String {
    if !code.is_empty()
        && code.len() <= 40
        && code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        code.into()
    } else {
        "unspecified".into()
    }
}

/// Map GraphQL `errors` to a typed error. Message text is examined only to
/// recognise not-found and is never echoed.
fn classify(
    op: Op,
    errors: &[Value],
    data: &Value,
    retry_after: Option<Duration>,
    subject: &str,
) -> IssueSourceError {
    let all: Vec<String> = errors.iter().flat_map(signals).collect();
    let has = |code: &str| all.iter().any(|c| c == code);
    let created = data
        .get("issueCreate")
        .is_some_and(|payload| !payload.is_null());
    // A partial create result means something may exist upstream.
    if op == Op::Create && created {
        return transport::unknown(PROVIDER);
    }
    if has("RATELIMITED") || has("RATE_LIMITED") {
        return IssueSourceError::RateLimited {
            provider: PROVIDER.into(),
            retry_after,
        };
    }
    if has("AUTHENTICATION_ERROR") || has("UNAUTHENTICATED") || has("AUTHENTICATION") {
        return unauthorized(AUTH_HINT);
    }
    if has("FORBIDDEN") {
        return forbidden();
    }
    let not_found = has("NOT_FOUND")
        || has("ENTITY_NOT_FOUND")
        || errors.iter().any(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .is_some_and(|m| m.contains("entity not found") || m.contains("could not find"))
        });
    if not_found {
        return match op {
            Op::Fetch | Op::Update => IssueSourceError::NotFound {
                provider: PROVIDER.into(),
                source_id: subject.into(),
            },
            Op::Scope | Op::Create => invalid_ref("", TEAM_HINT),
        };
    }
    if op == Op::Create {
        return transport::unknown(PROVIDER);
    }
    let code = all
        .first()
        .map(|c| sanitized_code(c))
        .unwrap_or_else(|| "unspecified".into());
    transport::error(PROVIDER, &format!("GraphQL error ({code})"))
}

/// The provider-requested wait: `Retry-After` seconds, else the nearest
/// `X-RateLimit-*-Reset` (UTC epoch milliseconds), clamped to 1 s ..= 1 h.
fn retry_delay(headers: &HeaderMap) -> Option<Duration> {
    let header = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
    let delay = if let Some(seconds) = header("retry-after").and_then(|v| v.parse::<u64>().ok()) {
        Some(Duration::from_secs(seconds))
    } else {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis();
        [
            "x-ratelimit-requests-reset",
            "x-ratelimit-complexity-reset",
            "x-ratelimit-endpoint-requests-reset",
        ]
        .iter()
        .filter_map(|name| header(name)?.parse::<u128>().ok())
        .filter_map(|reset| reset.checked_sub(now).filter(|ms| *ms > 0))
        .min()
        .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX)))
    };
    delay.map(|d| d.clamp(MIN_RETRY_DELAY, MAX_RETRY_DELAY))
}

/// The `issueCreate` / `issueUpdate` payload of a mutation response.
fn payload<'a>(data: &'a Value, field: &str) -> Option<(bool, &'a Value)> {
    let payload = data.get(field).filter(|p| p.is_object())?;
    let success = payload.get("success")?.as_bool()?;
    let issue = payload.get("issue")?;
    if !issue.is_null() && !issue.is_object() {
        return None;
    }
    Some((success, issue))
}

impl IssueSource for LinearIssueSource {
    fn provider_name(&self) -> &str {
        "Linear"
    }
    fn provider_prefix(&self) -> &str {
        "lin"
    }
    fn issue_identifier(&self, issue: &Issue) -> String {
        issue
            .display_identifier()
            .map(str::to_owned)
            .unwrap_or_else(|| issue.id.clone())
    }
    /// Constant: checkout names must not change when the title, team or
    /// identifier does (the stable key distinguishes issues).
    fn title_slug(&self, _issue: &Issue) -> String {
        "linear".into()
    }
    fn fetch_issue(&self, input: &str, _git_root: &Path) -> Result<Issue, IssueSourceError> {
        let target = self.parse_input(input)?;
        self.fetch(&target)
    }
    fn create_issue(
        &self,
        title: &str,
        body: &str,
        _git_root: &Path,
    ) -> Result<Issue, IssueSourceError> {
        transport::check_body(PROVIDER, body)?;
        // Definite non-creation on any failure here: no mutation was sent.
        let scope = self.creation_scope()?;
        let data = self.graphql(
            Op::Create,
            &create_mutation(),
            json!({ "input": { "teamId": scope.team_id, "title": title, "description": body } }),
            "",
        )?;
        let (success, issue) =
            payload(&data, "issueCreate").ok_or_else(|| transport::unknown(PROVIDER))?;
        match (success, issue.is_null()) {
            (false, true) => Err(transport::error(PROVIDER, "issueCreate reported failure")),
            (false, false) | (true, true) => Err(transport::unknown(PROVIDER)),
            (true, false) => RawIssue::deserialize(issue)
                .ok()
                .and_then(|raw| build_issue(raw, &scope.workspace_id, &scope.workspace_slug))
                .ok_or_else(|| transport::unknown(PROVIDER)),
        }
    }
    fn update_issue(&self, issue: &Issue, body: &str) -> Result<Issue, IssueSourceError> {
        transport::check_body(PROVIDER, body)?;
        let meta = match (&issue.linear, issue.provider == PROVIDER) {
            (Some(meta), true) => meta,
            _ => {
                return Err(transport::error(
                    PROVIDER,
                    "issue belongs to another provider",
                ))
            }
        };
        let consistent = parse_linear_source_id(&issue.source_id)
            .is_some_and(|(ws, id)| ws == meta.workspace_id && id == meta.issue_id)
            && issue.id == meta.issue_id;
        if !consistent {
            return Err(transport::error(PROVIDER, "inconsistent issue identity"));
        }
        let data = self.graphql(
            Op::Update,
            &update_mutation(),
            json!({ "id": meta.issue_id, "input": { "description": body } }),
            &meta.url,
        )?;
        let (success, returned) = payload(&data, "issueUpdate").ok_or_else(malformed)?;
        if !success {
            return Err(transport::error(PROVIDER, "issueUpdate reported failure"));
        }
        let updated = RawIssue::deserialize(returned)
            .ok()
            .and_then(|raw| build_issue(raw, &meta.workspace_id, &meta.workspace_slug))
            .ok_or_else(malformed)?;
        if updated.id != meta.issue_id {
            return Err(transport::error(
                PROVIDER,
                "update response changed work item identity",
            ));
        }
        Ok(Issue {
            source_id: issue.source_id.clone(),
            ..updated
        })
    }
}
