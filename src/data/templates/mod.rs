//! Layer 0 template inclusions — embedded Dockerfile templates and audit
//! prompts. These exist as a single Layer-0 module so callers everywhere
//! can resolve the templates without having to redefine paths.

pub mod audit_prompts;

pub use audit_prompts::{project_audit_prompt, ProjectAuditRepo};

/// The project base Dockerfile. Written by `awman init` and `awman ready`
/// when no `Dockerfile.dev` exists at the git root.
pub fn project_dockerfile_dev() -> &'static str {
    include_str!("../../../templates/Dockerfile.project")
}

/// Per-agent Dockerfile template (fallback when network download fails).
pub fn agent_dockerfile_for(agent: &str) -> Option<&'static str> {
    Some(match agent {
        "aw" => include_str!("../../../templates/Dockerfile.aw"),
        "claude" => include_str!("../../../templates/Dockerfile.claude"),
        "codex" => include_str!("../../../templates/Dockerfile.codex"),
        "opencode" => include_str!("../../../templates/Dockerfile.opencode"),
        "opencode-v2" => include_str!("../../../templates/Dockerfile.opencode-v2"),
        "cursor" => include_str!("../../../templates/Dockerfile.cursor"),
        "copilot" => include_str!("../../../templates/Dockerfile.copilot"),
        "cline" => include_str!("../../../templates/Dockerfile.cline"),
        "antigravity" => include_str!("../../../templates/Dockerfile.antigravity"),
        _ => return None,
    })
}

/// Returns `true` when the given content matches the bundled project base
/// template (ignoring leading/trailing whitespace). Used by the ready engine
/// to decide whether an audit should be offered.
pub fn dockerfile_matches_template(content: &str) -> bool {
    content.trim() == project_dockerfile_dev().trim()
}

/// Default OpenCode artifact selected by the bundled Dockerfile. Users may
/// choose another build; runtime compatibility checks only the selected major.
pub fn pinned_cli_version(agent: &str) -> Option<&'static str> {
    match agent {
        "opencode" => Some("1.19.6"),
        "opencode-v2" => Some("2.3.2"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENTS: &[&str] = &[
        "claude",
        "codex",
        "copilot",
        "opencode",
        "cline",
        "antigravity",
        "aw",
        "cursor",
        "opencode-v2",
    ];

    #[test]
    fn every_first_party_agent_has_a_bundled_dockerfile_and_nothing_else_does() {
        for agent in AGENTS {
            assert!(agent_dockerfile_for(agent).is_some(), "{agent}");
        }
        for agent in ["gemini", "custom", "project", "", "unknown", "OpenCode"] {
            assert!(agent_dockerfile_for(agent).is_none());
            assert!(pinned_cli_version(agent).is_none());
        }
    }

    #[test]
    fn owned_installers_use_reviewed_sources() {
        assert!(agent_dockerfile_for("cline")
            .unwrap()
            .contains("RUN npm install -g --prefix=/usr/local cline\n"));
        assert!(agent_dockerfile_for("antigravity")
            .unwrap()
            .contains("https://antigravity.google/cli/install.sh"));
    }

    #[test]
    fn opencode_images_keep_the_pinned_major_and_never_float_to_latest() {
        let image = agent_dockerfile_for("opencode").unwrap();
        assert!(image.contains(&format!(
            "OC_VERSION={}",
            pinned_cli_version("opencode").unwrap()
        )));
        assert!(image.contains("expected opencode 1.x"));
        for agent in AGENTS {
            let source = agent_dockerfile_for(agent).unwrap();
            assert!(!source.contains("releases/latest"));
            assert!(!source.contains("/latest/download"));
        }
        let v2 = agent_dockerfile_for("opencode-v2").unwrap();
        assert!(v2.contains("expected opencode 2.x"));
        assert_ne!(image, v2);
        let cursor = agent_dockerfile_for("cursor").unwrap();
        assert!(cursor.contains("https://cursor.com/install"));
        assert!(cursor.contains("cursor-agent --help"));
        assert!(pinned_cli_version("cursor").is_none());
    }
}
