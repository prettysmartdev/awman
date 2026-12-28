//! Fixed selection/order and operation budgets; completed obligations need no host.
use super::{
    record::{HostRef, Mode},
    Remaining,
};
use crate::release::plan::Plan;

pub struct Scope<'a> {
    pub plan: &'a Plan,
    pub remaining: &'a Remaining<'a>,
    pub linux_host: Option<&'a str>,
    pub rehearsal: bool,
    /// The attempt pushes to the real image packages (never a rehearsal).
    pub publishes_images: bool,
}
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub operation: u64,
    pub cleanup: u64,
}
#[derive(Debug, Clone)]
pub struct CheckSpec {
    pub id: &'static str,
    pub host: HostRef,
    pub budget: Budget,
    pub native: Option<String>,
}
impl CheckSpec {
    pub fn operation(&self) -> bool {
        matches!(
            self.id,
            "source.fixture-configs" | "mac.apple.lifecycle" | "linux.kvm.access"
        )
    }
}
pub fn select(s: &Scope<'_>, _mode: Mode) -> Vec<CheckSpec> {
    let mut out = Vec::new();
    #[allow(clippy::too_many_arguments)] // One fixed catalogue row: identity, budgets and obligation links.
    fn add(
        out: &mut Vec<CheckSpec>,
        s: &Scope<'_>,
        id: &'static str,
        role: &str,
        op: u64,
        cleanup: u64,
        native: Option<&str>,
    ) {
        let destination = (role == "linux")
            .then(|| s.linux_host.map(str::to_owned))
            .flatten();
        let account = destination
            .as_deref()
            .and_then(|d| d.split_once('@').map(|(u, _)| u.to_owned()));
        out.push(CheckSpec {
            id,
            host: HostRef {
                role: role.into(),
                destination,
                account,
            },
            budget: Budget {
                operation: op,
                cleanup,
            },
            native: native.map(str::to_owned),
        });
    }
    let any = |p: &[&str]| p.iter().any(|p| s.remaining.phases.contains(p));
    add(&mut out, s, "controller.tools", "controller", 20, 0, None);
    if any(&["dispatch", "collect"]) {
        add(&mut out, s, "github.workflows", "github", 120, 0, None);
    }
    if !s.rehearsal && any(&["land", "tag", "publish"]) {
        add(
            &mut out,
            s,
            "github.publication-policy",
            "github",
            120,
            0,
            None,
        );
    }
    if any(&["dispatch"]) {
        add(&mut out, s, "github.runner-capacity", "github", 30, 0, None);
        if s.publishes_images && !s.plan.images.is_empty() {
            add(&mut out, s, "github.image-packages", "github", 120, 0, None);
        }
        add(&mut out, s, "source.kit-manifest", "controller", 5, 0, None);
        add(
            &mut out,
            s,
            "source.fixture-configs",
            "controller",
            420,
            0,
            None,
        );
    }
    let natives: Vec<_> = s
        .remaining
        .natives
        .iter()
        .filter_map(|id| s.plan.native(id))
        .collect();
    for local in [true, false] {
        let host = if local { "local" } else { "ssh" };
        let selected: Vec<_> = natives.iter().filter(|n| n.host == host).collect();
        if let Some(n) = selected.first() {
            add(
                &mut out,
                s,
                if local { "mac.host" } else { "linux.host" },
                if local { "mac" } else { "linux" },
                60,
                0,
                Some(&n.id),
            );
        }
        if local {
            if let Some(n) = selected
                .iter()
                .find(|n| n.id == crate::manifest::release_policy::APPLE_NATIVE)
            {
                add(&mut out, s, "mac.apple.service", "mac", 20, 0, Some(&n.id));
                add(
                    &mut out,
                    s,
                    "mac.apple.lifecycle",
                    "mac",
                    120,
                    120,
                    Some(&n.id),
                );
            }
        } else {
            if let Some(n) = selected.iter().find(|n| n.id == "native.linux-x64") {
                add(
                    &mut out,
                    s,
                    "linux.kvm.access",
                    "linux",
                    60,
                    60,
                    Some(&n.id),
                );
            }
            if let Some(n) = selected
                .iter()
                .find(|n| n.id == crate::manifest::release_policy::DOCKER_NATIVE)
            {
                add(
                    &mut out,
                    s,
                    "linux.docker.engine",
                    "linux",
                    20,
                    0,
                    Some(&n.id),
                );
            }
        }
    }
    // Advisory capacity data is supplied by controller integration, never a gate.
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_docker_only_resume_does_not_require_completed_kvm_access() {
        let plan = crate::release::plan::Plan::parse(&crate::release::plan::tests::fixture_bytes())
            .unwrap()
            .0;
        let remaining = Remaining {
            phases: ["native"].into(),
            natives: vec![crate::manifest::release_policy::DOCKER_NATIVE],
        };
        let checks = select(
            &Scope {
                plan: &plan,
                remaining: &remaining,
                linux_host: Some("build@host"),
                rehearsal: true,
                publishes_images: false,
            },
            Mode::Admission,
        );
        assert!(checks.iter().any(|c| c.id == "linux.docker.engine"));
        assert!(!checks.iter().any(|c| c.id == "linux.kvm.access"));
    }
    #[test]
    fn completed_resume_never_requires_native_hosts_to_verify_publication() {
        let plan = crate::release::plan::Plan::parse(&crate::release::plan::tests::fixture_bytes())
            .unwrap()
            .0;
        let remaining = Remaining {
            phases: ["publish", "verify"].into(),
            natives: vec![],
        };
        let specs = select(
            &Scope {
                plan: &plan,
                remaining: &remaining,
                linux_host: None,
                rehearsal: false,
                publishes_images: true,
            },
            Mode::Admission,
        );
        assert_eq!(
            specs.iter().map(|s| s.id).collect::<Vec<_>>(),
            ["controller.tools", "github.publication-policy"]
        );
    }
}
