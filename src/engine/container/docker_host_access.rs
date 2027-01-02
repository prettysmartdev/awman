//! Which address of this machine a Docker container reaches as
//! `host.awman.internal`.
//!
//! awman maps the name with `--add-host <name>:host-gateway`, which Docker
//! resolves to the gateway of its default bridge, also for a container on
//! another network such as awman's own. That address is only useful
//! to a process on this machine when the Docker daemon runs directly on this
//! machine: with Docker Desktop, a rootless daemon or a remote `DOCKER_HOST`,
//! the bridge belongs to another network namespace or another host.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use crate::engine::container::process::ContainerCli;
use crate::engine::error::EngineError;
use crate::engine::host_cli::checked_output;

/// Each of the two queries, which run side by side.
const QUERY_TIMEOUT: Duration = Duration::from_millis(800);

const GATEWAY_FORMAT: &str = "{{range .IPAM.Config}}{{println .Gateway}}{{end}}";
const DAEMON_FORMAT: &str = "{{.Name}}\t{{json .SecurityOptions}}";

/// The default bridge's gateway, when it is an address of this machine.
pub(super) fn bridge_address(cli: &ContainerCli) -> Result<Option<IpAddr>, EngineError> {
    if !is_local_endpoint(cli.snapshot().get("DOCKER_HOST")) {
        return Ok(None);
    }
    let query = |args: &[&str]| {
        checked_output(cli.command().args(args), cli.bin, QUERY_TIMEOUT)
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let (daemon, gateway) = std::thread::scope(|scope| {
        let daemon = scope.spawn(|| query(&["info", "--format", DAEMON_FORMAT]));
        let gateway = query(&["network", "inspect", "bridge", "--format", GATEWAY_FORMAT]);
        (daemon.join(), gateway)
    });
    let daemon = daemon
        .map_err(|_| EngineError::Container("the Docker daemon query ended early".into()))??;
    if !runs_on_this_machine(&daemon, this_machine().as_deref()) {
        return Ok(None);
    }
    Ok(parse_gateway(&gateway?).filter(|address| is_assigned_here(*address)))
}

/// Whether `DOCKER_HOST` names a socket of this machine. A context that names
/// a remote daemon is found by [`runs_on_this_machine`].
fn is_local_endpoint(docker_host: Option<&str>) -> bool {
    match docker_host.map(str::trim) {
        None | Some("") => true,
        Some(host) => host.starts_with("unix://"),
    }
}

/// Whether the daemon answers with this machine's name and shares its network
/// namespace. A daemon in a virtual machine reports that machine's name.
fn runs_on_this_machine(daemon: &str, hostname: Option<&str>) -> bool {
    let Some((name, security)) = daemon.trim().split_once('\t') else {
        return false;
    };
    !name.is_empty() && Some(name) == hostname && !security.contains("name=rootless")
}

fn this_machine() -> Option<String> {
    #[cfg(unix)]
    {
        nix::unistd::gethostname().ok()?.into_string().ok()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The first IPv4 gateway, else the first other one; never "any address".
fn parse_gateway(output: &str) -> Option<IpAddr> {
    let addresses: Vec<IpAddr> = output
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .filter(|address: &IpAddr| !address.is_unspecified() && !address.is_multicast())
        .collect();
    addresses
        .iter()
        .find(|address| address.is_ipv4())
        .or_else(|| addresses.first())
        .copied()
}

/// Whether a local interface has `address`: only then can a socket bind to
/// it. The UDP socket sends nothing and is closed at once.
fn is_assigned_here(address: IpAddr) -> bool {
    UdpSocket::bind(SocketAddr::new(address, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_ipv4_gateway_is_used_and_any_address_never() {
        let ip = |text: &str| Some(text.parse::<IpAddr>().unwrap());
        assert_eq!(parse_gateway("172.17.0.1\n\n"), ip("172.17.0.1"));
        assert_eq!(parse_gateway("fd00::1\n172.17.0.1\n"), ip("172.17.0.1"));
        assert_eq!(parse_gateway("fd00::1\n"), ip("fd00::1"));
        for none in ["", "\n", "<no value>\n", "0.0.0.0\n", "::\n", "224.0.0.1\n"] {
            assert_eq!(parse_gateway(none), None, "{none:?}");
        }
    }

    #[test]
    fn only_a_daemon_of_this_machine_counts() {
        let here = Some("box");
        assert!(runs_on_this_machine("box\t[\"name=seccomp\"]\n", here));
        assert!(!runs_on_this_machine("box\t[\"name=rootless\"]", here));
        assert!(!runs_on_this_machine("docker-desktop\t[]", here));
        assert!(!runs_on_this_machine("box\t[]", None));
        assert!(!runs_on_this_machine("\t[]", Some("")));
        assert!(!runs_on_this_machine("", here));
        for remote in ["tcp://127.0.0.1:2375", "ssh://box", "npipe:////./pipe/x"] {
            assert!(!is_local_endpoint(Some(remote)), "{remote}");
        }
        for local in [None, Some(""), Some("unix:///run/docker.sock")] {
            assert!(is_local_endpoint(local));
        }
    }

    #[test]
    fn an_address_of_another_machine_is_not_ours() {
        assert!(is_assigned_here("127.0.0.1".parse().unwrap()));
        // TEST-NET-1 is never assigned.
        assert!(!is_assigned_here("192.0.2.1".parse().unwrap()));
    }
}
