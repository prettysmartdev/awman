//! Link this machine to a work server.
use crate::command::{
    dispatch::{BuildContext, CommandFrontend},
    error::CommandError,
};
use crate::data::{
    message::{MessageLevel, UserMessage, UserMessageSink},
    session::Session,
};

use crate::engine::remote::work_server_link::{DeviceFlowClient, RefreshToken};
pub trait LinkFrontend: UserMessageSink + Send + Sync {
    fn token_input(&mut self) -> Result<String, CommandError>;
}
impl<T: CommandFrontend> LinkFrontend for T {
    fn token_input(&mut self) -> Result<String, CommandError> {
        self.read_link_token()
    }
}
pub fn invalid(reason: &str) -> CommandError {
    CommandError::InvalidArgumentValue {
        command: vec!["link".into()],
        argument: "target".into(),
        reason: reason.into(),
    }
}
#[derive(Debug, PartialEq)]
pub enum LinkTarget {
    WorkServer(String),
}
impl LinkTarget {
    pub fn parse(target: &str) -> Result<Self, CommandError> {
        if target.to_ascii_lowercase().starts_with("web-") {
            return Err(invalid(
                "browser linking was removed with the web app; expected https://server.example",
            ));
        }
        DeviceFlowClient::validate_url(target)
            .map_err(|_| invalid("expected https://server.example"))?;
        Ok(Self::WorkServer(target.trim_end_matches('/').into()))
    }
}
pub struct LinkCommand {
    session: Session,
    target: LinkTarget,
    name: Option<String>,
    labels: Vec<String>,
    token: Option<String>,
}
impl LinkCommand {
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let target = LinkTarget::parse(ctx.args.get("target").unwrap_or(""))?;
        let name = ctx.flags.string("name");
        let labels = ctx.flags.strs("label").to_vec();
        let token = ctx.flags.string("token");
        Ok(Self {
            session: ctx.session.clone(),
            target,
            name,
            labels,
            token,
        })
    }
}
fn say(f: &mut dyn LinkFrontend, text: String) {
    f.write_message(UserMessage {
        level: MessageLevel::Info,
        text,
    });
}
#[async_trait::async_trait]
impl super::Command for LinkCommand {
    type Frontend = Box<dyn LinkFrontend>;
    type Outcome = String;
    async fn run_with_frontend(self, mut f: Self::Frontend) -> Result<String, CommandError> {
        match self.target {
            LinkTarget::WorkServer(url) => {
                let client = DeviceFlowClient::new(&url)?;
                let token = match self.token {
                    Some(t) => RefreshToken::new(if t == "-" { f.token_input()? } else { t })?,
                    None => {
                        let flow = client.begin().await?;
                        say(
                            &mut *f,
                            format!(
                                "Open {} and enter code {}",
                                flow.verification_uri, flow.user_code
                            ),
                        );
                        DeviceFlowClient::open_verification(
                            self.session.env(),
                            &flow.verification_uri,
                        );
                        client.finish(flow).await?
                    }
                };
                let name = self.name.unwrap_or_else(|| client.default_name());
                client.store(self.session.env(), &name, &self.labels, token)?;
                Ok(format!("Linked work server {name}."))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser code from the removed web app is refused with the reason,
    /// in any letter case; a work-server URL still parses.
    #[test]
    fn a_browser_code_is_refused_and_a_work_server_url_parses() {
        for code in ["web-ABCD-EFGH", "WEB-abcd-efgh", "web-"] {
            let error = LinkTarget::parse(code).unwrap_err().to_string();
            assert!(
                error.contains("browser linking was removed with the web app"),
                "{code}: {error}"
            );
        }
        let error = LinkTarget::parse("not a url").unwrap_err().to_string();
        assert!(!error.contains("browser"), "{error}");
        assert!(error.contains("https://server.example"), "{error}");
        assert_eq!(
            LinkTarget::parse("https://server.example/").unwrap(),
            LinkTarget::WorkServer("https://server.example".into())
        );
    }
}
