//! Loopback Linear GraphQL fake shared by component tests (owner:
//! linear-provider). It answers `POST /graphql` on a sandbox-owned listener,
//! dispatches on the operation name, records each request's `Authorization`
//! header, operation and variables, and holds a small in-memory workspace.
//!
//! Use [`LinearFake::uri`] for `LinearIssueSource::with_endpoint` and for
//! `AWMAN_TEST_LINEAR_API_URL`, together with
//! [`LinearFake::configure`] (sets `LINEAR_API_KEY` and redacts it).
use awman_test_support::TestSandbox;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, Request, Respond, ResponseTemplate,
};

pub const API_KEY: &str = "test-secret-linear";
pub const WORKSPACE_ID: &str = "0b1e2c3d-0000-4000-8000-00000000a001";
pub const WORKSPACE_SLUG: &str = "acme";
pub const WORKSPACE_NAME: &str = "Acme";
pub const TEAM_ID: &str = "0b1e2c3d-0000-4000-8000-00000000b001";
pub const TEAM_KEY: &str = "ENG";
pub const TEAM_NAME: &str = "Engineering";
pub const OTHER_TEAM_ID: &str = "0b1e2c3d-0000-4000-8000-00000000b002";
pub const OTHER_TEAM_KEY: &str = "OPS";
pub const ISSUE_ID: &str = "0b1e2c3d-0000-4000-8000-00000000c123";
pub const IDENTIFIER: &str = "ENG-123";

/// One issue held by the fake.
#[derive(Debug, Clone)]
pub struct FakeIssue {
    pub id: String,
    pub identifier: String,
    /// Earlier identifiers that still resolve (Linear keeps them after a move).
    pub aliases: Vec<String>,
    pub title: String,
    pub description: Option<String>,
    pub team_id: String,
    pub team_key: String,
    /// `None` → the canonical URL; `Some(text)` → returned verbatim.
    pub url: Option<String>,
}

/// One recorded request.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub observed_at: std::time::Instant,
    pub operation: String,
    pub query: String,
    pub authorization: Option<String>,
    pub variables: Value,
}

/// A scripted response that replaces the next answer for an operation.
#[derive(Debug, Clone)]
pub enum Reply {
    /// Status and JSON body.
    Json(u16, Value),
    /// Status and raw body text.
    Raw(u16, String),
    /// Status, headers and JSON body.
    WithHeaders(u16, Vec<(String, String)>, Value),
    /// Redirect to `location`.
    Redirect(String),
    /// Answer normally, but only after `delay`.
    Delayed(Duration),
    /// A response held until its owner explicitly releases it.
    Held(Arc<Mutex<mpsc::Receiver<()>>>, Duration),
}

/// Owns one pending response. Dropping it unblocks the server with a failing
/// response, so a failed assertion cannot leave a request or worker alive.
pub struct HeldResponse(mpsc::SyncSender<()>);

impl HeldResponse {
    pub fn release(self) {
        self.0.send(()).expect("held Linear response expired");
    }
}

#[derive(Default)]
struct State {
    issues: Vec<FakeIssue>,
    teams: Vec<(String, String, String)>,
    requests: Vec<Recorded>,
    replies: VecDeque<(String, Reply)>,
    created: u32,
}

pub struct LinearFake {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

struct Responder(Arc<Mutex<State>>);

fn operation_name(query: &str) -> String {
    query
        .split_whitespace()
        .skip_while(|word| *word != "query" && *word != "mutation")
        .nth(1)
        .map(|word| {
            word.split(['(', '{'])
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_default()
}

fn issue_json(issue: &FakeIssue) -> Value {
    let url = issue.url.clone().unwrap_or_else(|| {
        format!(
            "https://linear.app/{WORKSPACE_SLUG}/issue/{}/some-title",
            issue.identifier
        )
    });
    json!({
        "id": issue.id,
        "identifier": issue.identifier,
        "title": issue.title,
        "description": issue.description,
        "url": url,
        "team": {"id": issue.team_id, "key": issue.team_key, "name": TEAM_NAME},
    })
}

fn organization() -> Value {
    json!({"id": WORKSPACE_ID, "urlKey": WORKSPACE_SLUG, "name": WORKSPACE_NAME})
}

fn not_found() -> Value {
    json!({
        "data": null,
        "errors": [{
            "message": "Entity not found: Issue",
            "extensions": {"type": "invalid input", "code": "INPUT_ERROR", "userError": true}
        }]
    })
}

impl State {
    fn answer(&mut self, operation: &str, variables: &Value) -> ResponseTemplate {
        let ok = |data: Value| ResponseTemplate::new(200).set_body_json(json!({ "data": data }));
        match operation {
            "AwmanIssue" => {
                let id = variables["id"].as_str().unwrap_or_default();
                let issue = self.issues.iter().find(|issue| {
                    issue.id == id
                        || issue.identifier == id
                        || issue.aliases.iter().any(|alias| alias == id)
                });
                match issue {
                    Some(issue) => ok(json!({"organization": organization(), "issue": issue_json(issue)})),
                    None => ResponseTemplate::new(200).set_body_json(not_found()),
                }
            }
            "AwmanWorkspace" => ok(json!({"organization": organization()})),
            "AwmanCreationScope" => {
                let id = variables["teamId"].as_str().unwrap_or_default();
                let team = self
                    .teams
                    .iter()
                    .find(|(team, _, _)| team == id)
                    .map(|(id, key, name)| json!({"id": id, "key": key, "name": name}));
                match team {
                    Some(team) => ok(json!({"organization": organization(), "team": team})),
                    None => ResponseTemplate::new(200).set_body_json(json!({
                        "data": null,
                        "errors": [{"message": "Entity not found: Team",
                                    "extensions": {"type": "invalid input", "code": "INPUT_ERROR"}}]
                    })),
                }
            }
            "AwmanIssueCreate" => {
                let input = &variables["input"];
                let Some((team_id, team_key, _)) = self
                    .teams
                    .iter()
                    .find(|(id, _, _)| input["teamId"].as_str() == Some(id.as_str()))
                    .cloned()
                else {
                    return ResponseTemplate::new(200).set_body_json(not_found());
                };
                self.created += 1;
                let issue = FakeIssue {
                    id: format!("0b1e2c3d-0000-4000-8000-{:012x}", 0xd000 + self.created),
                    identifier: format!("{team_key}-{}", 200 + self.created),
                    aliases: Vec::new(),
                    title: input["title"].as_str().unwrap_or_default().into(),
                    description: input["description"].as_str().map(str::to_owned),
                    team_id,
                    team_key,
                    url: None,
                };
                let body = issue_json(&issue);
                self.issues.push(issue);
                ok(json!({"issueCreate": {"success": true, "issue": body}}))
            }
            "AwmanIssueUpdate" => {
                let id = variables["id"].as_str().unwrap_or_default();
                // Updates are keyed by the immutable UUID only.
                let Some(issue) = self.issues.iter_mut().find(|issue| issue.id == id) else {
                    return ResponseTemplate::new(200).set_body_json(not_found());
                };
                if let Some(description) = variables["input"]["description"].as_str() {
                    issue.description = Some(description.into());
                }
                let body = issue_json(issue);
                ok(json!({"issueUpdate": {"success": true, "issue": body}}))
            }
            _ => ResponseTemplate::new(400).set_body_json(json!({
                "errors": [{"message": "unknown operation", "extensions": {"code": "GRAPHQL_VALIDATION_FAILED"}}]
            })),
        }
    }
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let query = body["query"].as_str().unwrap_or_default().to_string();
        let operation = operation_name(&query);
        let variables = body["variables"].clone();
        let mut state = self.0.lock().unwrap();
        state.requests.push(Recorded {
            observed_at: std::time::Instant::now(),
            operation: operation.clone(),
            query,
            authorization: request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            variables: variables.clone(),
        });
        let scripted = state
            .replies
            .iter()
            .position(|(op, _)| op == "*" || *op == operation)
            .and_then(|index| state.replies.remove(index))
            .map(|(_, reply)| reply);
        match scripted {
            None => state.answer(&operation, &variables),
            Some(Reply::Delayed(delay)) => state.answer(&operation, &variables).set_delay(delay),
            Some(Reply::Held(receiver, timeout)) => {
                let response = state.answer(&operation, &variables);
                // Keep request history readable while this response is held.
                drop(state);
                // Wiremock owns a dedicated thread for this server. A bounded
                // channel wait holds only this response's server until its test
                // releases it; dropping the owner disconnects the channel.
                let released = receiver.lock().unwrap().recv_timeout(timeout);
                if released.is_ok() {
                    response
                } else {
                    ResponseTemplate::new(500).set_body_string("held Linear response not released")
                }
            }
            Some(Reply::Json(status, value)) => ResponseTemplate::new(status).set_body_json(value),
            Some(Reply::Raw(status, text)) => {
                ResponseTemplate::new(status).set_body_raw(text, "application/json")
            }
            Some(Reply::WithHeaders(status, headers, value)) => headers
                .into_iter()
                .fold(ResponseTemplate::new(status), |template, (name, value)| {
                    template.insert_header(name.as_str(), value.as_str())
                })
                .set_body_json(value),
            Some(Reply::Redirect(location)) => {
                ResponseTemplate::new(302).insert_header("Location", location.as_str())
            }
        }
    }
}

impl LinearFake {
    /// Start the fake on a sandbox-owned loopback listener with one workspace,
    /// teams `ENG` and `OPS`, and issue `ENG-123`.
    pub async fn start(sandbox: &TestSandbox) -> Self {
        let server = MockServer::builder()
            .listener(sandbox.ports().tcp_listener())
            .start()
            .await;
        let state = Arc::new(Mutex::new(State {
            issues: vec![FakeIssue {
                id: ISSUE_ID.into(),
                identifier: IDENTIFIER.into(),
                aliases: Vec::new(),
                title: "Fix the widget".into(),
                description: Some("Original description".into()),
                team_id: TEAM_ID.into(),
                team_key: TEAM_KEY.into(),
                url: None,
            }],
            teams: vec![
                (TEAM_ID.into(), TEAM_KEY.into(), TEAM_NAME.into()),
                (
                    OTHER_TEAM_ID.into(),
                    OTHER_TEAM_KEY.into(),
                    "Operations".into(),
                ),
            ],
            ..State::default()
        }));
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(Responder(state.clone()))
            .mount(&server)
            .await;
        Self { server, state }
    }

    /// Hold the next response on this fake's dedicated server thread. The
    /// deadline fails closed; release the response or drop the owner handle.
    pub fn hold_next_response(&self, operation: &str, timeout: Duration) -> HeldResponse {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.script(
            operation,
            Reply::Held(Arc::new(Mutex::new(receiver)), timeout),
        );
        HeldResponse(sender)
    }

    /// Set `LINEAR_API_KEY` and `AWMAN_TEST_LINEAR_API_URL` on the sandbox env
    /// and redact the key from sandbox output.
    pub fn configure(&self, sandbox: &mut TestSandbox) {
        sandbox.redact(API_KEY);
        sandbox.env_mut().set("LINEAR_API_KEY", API_KEY);
        sandbox
            .env_mut()
            .set("AWMAN_TEST_LINEAR_API_URL", self.uri());
    }

    /// The GraphQL endpoint (`http://127.0.0.1:<port>/graphql`).
    pub fn uri(&self) -> String {
        format!("{}/graphql", self.server.uri())
    }
    pub fn server(&self) -> &MockServer {
        &self.server
    }
    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }
    pub fn operations(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.operation).collect()
    }
    /// The issue with UUID `id`.
    pub fn issue(&self, id: &str) -> Option<FakeIssue> {
        self.state
            .lock()
            .unwrap()
            .issues
            .iter()
            .find(|issue| issue.id == id)
            .cloned()
    }
    pub fn issues(&self) -> Vec<FakeIssue> {
        self.state.lock().unwrap().issues.clone()
    }
    /// Change issue `id` in place (concurrent edit, rename, null description,
    /// hostile URL, ...).
    pub fn edit(&self, id: &str, change: impl FnOnce(&mut FakeIssue)) {
        let mut state = self.state.lock().unwrap();
        let issue = state
            .issues
            .iter_mut()
            .find(|issue| issue.id == id)
            .expect("fake issue exists");
        change(issue);
    }
    /// Move issue `id` to team `OPS` with identifier `new_identifier`; the old
    /// identifier keeps resolving.
    pub fn move_team(&self, id: &str, new_identifier: &str) {
        self.edit(id, |issue| {
            let old = std::mem::replace(&mut issue.identifier, new_identifier.into());
            issue.aliases.push(old);
            issue.team_id = OTHER_TEAM_ID.into();
            issue.team_key = OTHER_TEAM_KEY.into();
        });
    }
    /// Replace the next answer to `operation` (`"*"` for any operation).
    pub fn script(&self, operation: &str, reply: Reply) {
        self.state
            .lock()
            .unwrap()
            .replies
            .push_back((operation.into(), reply));
    }
}
