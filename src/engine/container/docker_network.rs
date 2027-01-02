//! The Docker network that awman's containers join.
//!
//! Every container awman starts on Docker with network access joins one
//! bridge network, which awman creates when it is first needed and then
//! reuses. Docker passes no traffic between the containers on it; the
//! internet, DNS and the host stay reachable. A network of that name which
//! awman cannot use stops the launch: there is no fallback to another one.
//!
//! Containers join by network ID, never by name, so that the network that was
//! checked is the one that is used. `awman clean` can remove an idle network
//! between the check and `docker run`; Docker then refuses the run.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use serde::Deserialize;

use crate::engine::container::process::ContainerCli;
use crate::engine::error::EngineError;
use crate::engine::host_cli::{checked_output, CLI_TIMEOUT};

pub(crate) const NETWORK_NAME: &str = "awman-agents";
/// Docker's `name` filter takes a regular expression.
pub(crate) const NETWORK_FILTER: &str = "name=^awman-agents$";

const TRAFFIC_OPTION: &str = "com.docker.network.bridge.enable_icc";
const MTU_OPTION: &str = "com.docker.network.driver.mtu";
const NETWORK_FORMAT: &str = r#"{"id":{{json .ID}},"driver":{{json .Driver}},"created":{{json .Created}},"options":{{json .Options}},"labels":{{json .Labels}}}"#;

#[derive(Debug, Deserialize)]
struct Network {
    id: String,
    driver: String,
    created: chrono::DateTime<chrono::Utc>,
    options: Option<BTreeMap<String, String>>,
    labels: Option<BTreeMap<String, String>>,
}

impl Network {
    fn is_awmans(&self) -> bool {
        let label = self.labels.as_ref().and_then(|labels| labels.get("awman"));
        label.is_some_and(|value| value == "true")
    }

    fn keeps_containers_apart(&self) -> bool {
        let option = self.options.as_ref().and_then(|o| o.get(TRAFFIC_OPTION));
        self.driver == "bridge" && option.is_some_and(|value| value == "false")
    }
}

/// The ID of awman's network, created now if Docker does not have it.
pub(super) fn ensure(cli: &ContainerCli) -> Result<Option<String>, EngineError> {
    if let Some(id) = find(cli)? {
        return Ok(Some(id));
    }
    // The launches of this process ask one after the other, because an old
    // engine can make a network for each; see `find`.
    static CREATING: Mutex<()> = Mutex::new(());
    let _creating = CREATING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(id) = find(cli)? {
        return Ok(Some(id));
    }
    let created = create(cli);
    // Another awman may have created it meanwhile, in which case Docker
    // refused ours. What exists now decides, not whose request won.
    match find(cli)? {
        Some(id) => Ok(Some(id)),
        None => Err(created.err().unwrap_or_else(|| {
            EngineError::Container(format!(
                "Docker created the network `{NETWORK_NAME}` but does not list it"
            ))
        })),
    }
}

/// Docker Engine 24 and older can create two networks of one name when two
/// clients ask at once, and then start no container on either of them, also
/// when asked by ID. The oldest is kept, so that all awman processes agree,
/// and the others are removed.
fn find(cli: &ContainerCli) -> Result<Option<String>, EngineError> {
    let listed = query(
        cli,
        &[
            "network",
            "ls",
            "--quiet",
            "--no-trunc",
            "--filter",
            NETWORK_FILTER,
        ],
    )?;
    let ids: Vec<&str> = listed.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let mut args = vec!["network", "inspect", "--format", NETWORK_FORMAT];
    args.extend(ids);
    let mut networks = query(cli, &args)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<Network>, _>>()
        .map_err(|e| {
            EngineError::Container(format!(
                "Docker's description of the network `{NETWORK_NAME}` is unreadable: {e}"
            ))
        })?;
    networks.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
    for network in &networks {
        check(network)?;
    }
    let mut ids = networks.into_iter().map(|network| network.id);
    let oldest = ids.next();
    for id in ids {
        // Another awman may have removed it already. Docker keeps one that a
        // container is on, and then says itself why ours does not start.
        if let Err(error) = query(cli, &["network", "rm", &id]) {
            tracing::warn!(%error, "a second network `{NETWORK_NAME}` was not removed");
        }
    }
    Ok(oldest)
}

fn check(network: &Network) -> Result<(), EngineError> {
    let problem = if !network.is_awmans() {
        "was not created by awman"
    } else if !network.keeps_containers_apart() {
        "allows traffic between containers"
    } else {
        return Ok(());
    };
    Err(EngineError::Container(format!(
        "the Docker network `{NETWORK_NAME}` {problem}, so awman did not start the container. \
         awman creates this network itself: stop the containers that use it, remove it with \
         `docker network rm {}` and try again",
        network.id
    )))
}

fn create(cli: &ContainerCli) -> Result<(), EngineError> {
    let traffic = format!("{TRAFFIC_OPTION}=false");
    let mtu = default_mtu(cli).map(|mtu| format!("{MTU_OPTION}={mtu}"));
    let mut args = vec!["network", "create", "--driver", "bridge"];
    args.extend(["--label", cli.label, "--opt", &traffic]);
    if let Some(mtu) = &mtu {
        args.extend(["--opt", mtu]);
    }
    args.push(NETWORK_NAME);
    query(cli, &args).map(drop).map_err(|e| {
        EngineError::Container(format!(
            "could not create the Docker network `{NETWORK_NAME}`: {e}"
        ))
    })
}

/// The daemon's `mtu` setting applies to its default network only. Without
/// it, a host behind a VPN loses connections on any other network.
fn default_mtu(cli: &ContainerCli) -> Option<u32> {
    let format = format!("{{{{index .Options \"{MTU_OPTION}\"}}}}");
    let answer = query(cli, &["network", "inspect", "bridge", "--format", &format]).ok()?;
    answer.trim().parse().ok().filter(|mtu| *mtu > 0)
}

fn query(cli: &ContainerCli, args: &[&str]) -> Result<String, EngineError> {
    checked_output(cli.command().args(args), cli.bin, CLI_TIMEOUT)
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}
