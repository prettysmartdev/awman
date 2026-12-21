//! Local onboarding evidence for Antigravity's private settings copy.
//! WI 0143 qualifies the account-login interactive wizard only. The marker
//! cannot establish authentication, terms acceptance or native readiness.

use super::first_party::{ANTIGRAVITY_CLI_SETTINGS, ANTIGRAVITY_ONBOARDING};
use super::profile_state::AntigravityOnboardingState;
use super::{comparable_host_path, AgentRunOptions};
use crate::data::fs::config_file::read_config_file_within;
use crate::engine::container::options::{ContainerOption, OverlayPermission};
use crate::engine::error::EngineError;
use std::path::Path;

const SETTINGS_ROOT: &str = ".gemini";
const CONSUMER_TOKEN: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

#[derive(Debug, PartialEq, Eq)]
enum SetupState {
    Complete,
    Incomplete,
    Unrecognized,
}

fn classify(state: Option<AntigravityOnboardingState>, consumer_route: bool) -> SetupState {
    if !consumer_route {
        return SetupState::Unrecognized;
    }
    match state {
        None
        | Some(AntigravityOnboardingState {
            consumer: Some(false),
            enterprise: Some(false),
            general: Some(false),
        }) => SetupState::Incomplete,
        Some(AntigravityOnboardingState {
            consumer: Some(true),
            enterprise: None | Some(false),
            general: Some(true),
        }) => SetupState::Complete,
        Some(_) => SetupState::Unrecognized,
    }
}

/// The private copy must be the one the guest sees. A more specific mount
/// of an inspected file or its parent would invalidate the observation.
fn verify_delivery(
    root: &Path,
    home: &Path,
    options: &[ContainerOption],
) -> Result<(), EngineError> {
    let guest_root = home.join(SETTINGS_ROOT);
    let mut delivered = false;
    let conflict = || {
        EngineError::Config(
            "an overlay replaces private Antigravity setup settings; remove the conflicting overlay"
                .into(),
        )
    };
    let mut check = |target: &Path, source: Option<(&Path, OverlayPermission)>| {
        if target == guest_root {
            if source.is_some_and(|(host, permission)| {
                permission == OverlayPermission::ReadWrite
                    && comparable_host_path(host) == comparable_host_path(root)
            }) {
                delivered = true;
                return Ok(());
            }
            return Err(conflict());
        }
        if target.starts_with(&guest_root)
            && [
                ANTIGRAVITY_ONBOARDING,
                ANTIGRAVITY_CLI_SETTINGS,
                CONSUMER_TOKEN,
            ]
            .iter()
            .map(|path| home.join(path))
            .any(|file| file.starts_with(target) || target.starts_with(&file))
        {
            return Err(conflict());
        }
        Ok(())
    };
    for option in options {
        match option {
            ContainerOption::Overlay(spec) => check(
                &spec.container_path,
                Some((&spec.host_path, spec.permission)),
            )?,
            ContainerOption::AgentSettingsPassthrough(settings) => {
                for spec in &settings.overlays {
                    check(
                        &spec.container_path,
                        Some((&spec.host_path, spec.permission)),
                    )?;
                }
            }
            ContainerOption::ProtectedGit(plan) => {
                for mount in plan.mounts() {
                    check(mount.guest(), None)?;
                }
            }
            ContainerOption::Tmpfs(container_path)
            | ContainerOption::TemporaryDirectoryMount { container_path, .. }
            | ContainerOption::TemporaryFileMount { container_path, .. }
            | ContainerOption::SystemPromptFile { container_path, .. }
            | ContainerOption::SystemPromptEnvFile { container_path, .. } => {
                check(container_path, None)?;
            }
            _ => {}
        }
    }
    if !delivered {
        return Err(conflict());
    }
    Ok(())
}

fn private_file(root: &Path, relative: &str) -> std::path::PathBuf {
    root.join(
        Path::new(relative)
            .strip_prefix(SETTINGS_ROOT)
            .expect("settings path"),
    )
}

/// Look at the effective provider preference and the presence of the file
/// produced by Antigravity's existing consumer-only secret projection. Its
/// contents are never read. Presence indicates the expected account-login
/// route, independently of whether that credential is still valid. A
/// missing credential or an explicit API/unknown provider leaves the route
/// unrecognized, so the native authentication diagnostics can run.
fn consumer_route(root: &Path) -> Result<bool, EngineError> {
    let cli = read_config_file_within(root, &private_file(root, ANTIGRAVITY_CLI_SETTINGS))?;
    let account_login = match cli {
        None => true,
        Some(cli) => serde_json::from_str::<serde_json::Value>(&cli)
            .ok()
            .and_then(|settings| {
                settings
                    .as_object()
                    .map(|object| !object.contains_key("modelProvider"))
            })
            .unwrap_or(false),
    };
    if !account_login {
        return Ok(false);
    }
    // The selected configuration and profile sanitizers exclude this path.
    // Only the separate secret provider populates it in the private tree.
    Ok(private_file(root, CONSUMER_TOKEN)
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file()))
}

/// A malformed record names its source without echoing its contents.
fn invalid_marker(run: &AgentRunOptions) -> EngineError {
    EngineError::Config(match (&run.profile_state, &run.settings_profile_name) {
        (Some(_), Some(name)) => format!("invalid Antigravity setup state in settings profile '{name}'; use a new profile name seeded from completed Antigravity setup"),
        (Some(_), None) => "invalid Antigravity setup state in the selected settings profile; use a new profile name seeded from completed Antigravity setup".into(),
        (None, _) => format!("invalid Antigravity setup state in host settings (~/{ANTIGRAVITY_ONBOARDING}); complete Antigravity setup again or remove the malformed file, then retry"),
    })
}

pub(super) fn preflight(
    root: Option<&Path>,
    home: &Path,
    run: &AgentRunOptions,
    options: &[ContainerOption],
) -> Result<(), EngineError> {
    let root = root.ok_or_else(|| {
        EngineError::Config("Antigravity has no private settings directory".into())
    })?;
    verify_delivery(root, home, options)?;
    let marker = read_config_file_within(root, &private_file(root, ANTIGRAVITY_ONBOARDING))?
        .map(|text| AntigravityOnboardingState::parse(text.as_bytes()))
        .transpose()
        .map_err(|_| invalid_marker(run))?;
    let consumer = consumer_route(root)?;
    let state = classify(marker, consumer);
    tracing::debug!(?state, "Antigravity local setup evidence");

    // A task in argv or a caller-owned first prompt is automated input,
    // even when the launch uses a PTY. Blank human chat may show setup.
    // Print's local prerequisite remains unqualified, including an explicit
    // provider --print flag on an otherwise interactive launch.
    let print = run.non_interactive || options.iter().any(|option| {
        matches!(option, ContainerOption::AgentFlags(flags) if flags.iter().any(|flag| flag == "--print" || flag.starts_with("--print=")))
    });
    let supplies_task = run.initial_prompt.is_some() || run.first_task_out_of_band;
    if state == SetupState::Unrecognized && consumer && supplies_task && !print {
        // Never reported as complete: the task proceeds under Antigravity's
        // own behavior, and the operator is told the state was not judged.
        tracing::warn!(
            "Antigravity setup state is not recognized; awman cannot confirm setup is complete and Antigravity may ask its setup questions before the task"
        );
    }
    if state != SetupState::Incomplete || print || !supplies_task {
        return Ok(());
    }

    let message = match (&run.profile_state, &run.settings_profile_name) {
        (Some(_), Some(name)) => format!("Antigravity setup required for settings profile '{name}'. Complete native setup with `awman chat --agent antigravity --settings-profile {name}`, close normally, and retry with that profile."),
        (Some(_), None) => "Antigravity setup required for the selected settings profile. Open it in an interactive Antigravity chat, complete native setup, close normally, and retry.".into(),
        (None, _) => "Antigravity setup required for host settings. Complete native Antigravity setup yourself and check host-settings exclusions, then retry. Alternatively, use `awman chat --agent antigravity --settings-profile NAME` on a supported runtime, complete setup, close normally, and retry with that profile. Answers in ordinary disposable sessions do not update host settings.".into(),
    };
    Err(EngineError::AntigravitySetupRequired { message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_matching_consumer_markers_are_complete_local_evidence() {
        let complete = AntigravityOnboardingState {
            consumer: Some(true),
            enterprise: None,
            general: Some(true),
        };
        assert_eq!(classify(Some(complete), true), SetupState::Complete);
        assert_eq!(classify(Some(complete), false), SetupState::Unrecognized);
        assert_eq!(classify(None, true), SetupState::Incomplete);
        assert_eq!(classify(None, false), SetupState::Unrecognized);
        for state in [
            AntigravityOnboardingState::default(),
            AntigravityOnboardingState {
                consumer: Some(false),
                ..Default::default()
            },
            AntigravityOnboardingState {
                general: Some(true),
                ..Default::default()
            },
            AntigravityOnboardingState {
                consumer: None,
                enterprise: Some(true),
                general: Some(true),
            },
            AntigravityOnboardingState {
                enterprise: Some(true),
                ..complete
            },
        ] {
            assert_eq!(classify(Some(state), true), SetupState::Unrecognized);
        }
    }

    #[cfg(unix)]
    #[test]
    fn idle_automation_and_an_out_of_band_task_have_distinct_setup_outcomes() {
        use crate::engine::container::options::OverlaySpec;
        let sandbox = awman_test_support::TestSandbox::new();
        let root = sandbox.tmp().join(SETTINGS_ROOT);
        let marker = private_file(&root, ANTIGRAVITY_ONBOARDING);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, r#"{"consumerOnboardingComplete":false,"enterpriseOnboardingComplete":false,"onboardingComplete":false}"#).unwrap();
        std::fs::write(
            private_file(&root, CONSUMER_TOKEN),
            "consumer projection fixture",
        )
        .unwrap();
        let home = Path::new("/private-guest-home");
        let options = [ContainerOption::Overlay(OverlaySpec {
            host_path: root.clone(),
            container_path: home.join(SETTINGS_ROOT),
            permission: OverlayPermission::ReadWrite,
        })];
        let mut run = AgentRunOptions {
            first_prompt_out_of_band: true,
            ..Default::default()
        };
        preflight(Some(&root), home, &run, &options).unwrap();
        run.first_task_out_of_band = true;
        assert_eq!(
            preflight(Some(&root), home, &run, &options)
                .unwrap_err()
                .code(),
            "antigravity_setup_required"
        );

        // An empty (possibly future-only, then projected) record is
        // unrecognized: neither refused nor judged complete.
        std::fs::write(&marker, "{}").unwrap();
        preflight(Some(&root), home, &run, &options).unwrap();

        // Invalid settings are refused even when no marker-based gate is
        // applied to the entrypoint. The diagnostic must not contain them.
        run.non_interactive = true;
        std::fs::write(
            marker,
            r#"{"onboardingComplete":"PRIVATE_MARKER_SENTINEL"}"#,
        )
        .unwrap();
        let invalid = preflight(Some(&root), home, &run, &options).unwrap_err();
        assert!(matches!(invalid, EngineError::Config(_)));
        assert!(!invalid.to_string().contains("PRIVATE_MARKER_SENTINEL"));
        assert!(
            invalid.to_string().contains(ANTIGRAVITY_ONBOARDING),
            "{invalid}"
        );
    }
}
