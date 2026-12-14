//! Skill delivery notices. Only names, paths and source labels belong here.
use std::path::PathBuf;

use crate::data::message::{MessageLevel, UserMessage};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkillWarning {
    pub kind: SkillWarningKind,
    pub subject: SkillSide,
    pub other: Option<SkillSide>,
    pub outcome: SkillOutcome,
    pub resolution: SkillResolution,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkillSide {
    pub skills: Vec<String>,
    pub path: PathBuf,
    pub source: SkillSourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillSourceKind {
    SelectedSetup,
    Global,
    Library { library: String },
    Overlay { reference: String },
    AgentSettings { agent: String },
    RepositoryDiscovery { repository: String, declared: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillOutcome {
    SubjectWins,
    OtherWins,
    AgentDecides,
    NotDelivered,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillResolution {
    RenameOrRemoveSkill,
    ChangeSkillOverlay { reference: String },
    SetSetupDir,
    DeclareRepoSkillDiscovery { agent: String },
    SetSkillsDir { agent: String },
    UseRealDirectory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillWarningKind {
    DeliveredNameCollision,
    AgentSettingsReplaced,
    SetupCandidateNotSelected,
    RepositoryDiscovery,
    NotARealDirectory,
    SetupDirMissing,
    UnselectedSkillFolder,
    NoNativeSkillsDirectory,
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

impl SkillSide {
    pub fn folder(path: impl Into<PathBuf>, source: SkillSourceKind) -> Self {
        Self {
            skills: Vec::new(),
            path: path.into(),
            source,
        }
    }

    fn label(&self) -> String {
        let what = match self.skills.as_slice() {
            [] => "skill folder".into(),
            [name] => format!("skill '{}'", clean(name)),
            names => {
                let mut list = names
                    .iter()
                    .take(8)
                    .map(|n| format!("'{}'", clean(n)))
                    .collect::<Vec<_>>()
                    .join(", ");
                if names.len() > 8 {
                    list.push_str(&format!(" and {} more", names.len() - 8));
                }
                format!("skills {list}")
            }
        };
        format!(
            "{what} ({}, {})",
            self.source.label(),
            clean(&self.path.display().to_string())
        )
    }
}

impl SkillSourceKind {
    fn label(&self) -> String {
        match self {
            Self::SelectedSetup => "selected setup".into(),
            Self::Global => "global skill".into(),
            Self::Library { library } => format!("library {}", clean(library)),
            Self::Overlay { reference } => format!("overlay skill({})", clean(reference)),
            Self::AgentSettings { agent } => format!("agent settings for {}", clean(agent)),
            Self::RepositoryDiscovery { repository, .. } => {
                format!("repository discovery in {}", clean(repository))
            }
        }
    }
}

impl SkillWarning {
    pub fn notice(kind: SkillWarningKind, subject: SkillSide, resolution: SkillResolution) -> Self {
        Self {
            kind,
            subject,
            other: None,
            outcome: SkillOutcome::NotDelivered,
            resolution,
        }
    }

    /// The sole renderer, shared by all frontends.
    pub fn text(&self) -> String {
        let subject = self.subject.label();
        let body = if let Some(other) = &self.other {
            let outcome = match self.outcome {
                SkillOutcome::SubjectWins => {
                    format!("the {} wins for this session", self.subject.source.label())
                }
                SkillOutcome::OtherWins => {
                    format!("the {} wins for this session", other.source.label())
                }
                SkillOutcome::AgentDecides => "the agent's own precedence decides".into(),
                SkillOutcome::NotDelivered => "awman does not deliver this folder".into(),
            };
            format!("{subject} and {}: {outcome}", other.label())
        } else {
            let reason = match self.kind {
                SkillWarningKind::NotARealDirectory => "is a link, not a real directory, or cannot be inventoried; awman does not read it",
                SkillWarningKind::SetupDirMissing => "does not exist; awman tries the next setup candidate",
                SkillWarningKind::UnselectedSkillFolder => "is outside the setup candidates; awman does not deliver it",
                SkillWarningKind::NoNativeSkillsDirectory => "is not delivered because this agent has no native skills directory",
                _ => "is not delivered",
            };
            format!("{subject} {reason}")
        };
        let resolution = match &self.resolution {
            SkillResolution::RenameOrRemoveSkill => "rename or remove one of the two skills".into(),
            SkillResolution::ChangeSkillOverlay { reference } => format!("rename or remove one of the two skills, or change the skill({}) overlay", clean(reference)),
            SkillResolution::SetSetupDir => "set skills.setupDir to the folder you want (awman config set skills.setupDir <dir>), or remove the other folder".into(),
            SkillResolution::DeclareRepoSkillDiscovery { agent } => format!("declare or adjust settings.repo_skill_discovery in the {} agent definition, rename or remove a skill, or set skills.setupDir", clean(agent)),
            SkillResolution::SetSkillsDir { agent } => format!("set settings.skills_dir in the {} agent definition", clean(agent)),
            SkillResolution::UseRealDirectory => "replace the link with a real directory, or set skills.setupDir to another folder".into(),
        };
        let library_hint = self
            .other
            .as_ref()
            .and_then(|side| match &side.source {
                SkillSourceKind::Library { library } if side.skills.is_empty() => Some(format!(
                    "; select a library skill explicitly with skill({}/SKILL)",
                    clean(library)
                )),
                _ => None,
            })
            .unwrap_or_default();
        format!("skill collision: {body}. To resolve: {resolution}{library_hint}.")
    }

    pub fn to_user_message(&self) -> UserMessage {
        UserMessage {
            level: MessageLevel::Warning,
            text: self.text(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_warning_identifies_paths_outcome_and_resolution() {
        for kind in [
            SkillWarningKind::DeliveredNameCollision,
            SkillWarningKind::AgentSettingsReplaced,
            SkillWarningKind::SetupCandidateNotSelected,
            SkillWarningKind::RepositoryDiscovery,
        ] {
            let warning = SkillWarning {
                kind,
                subject: SkillSide {
                    skills: vec!["review".into()],
                    path: "/data/skills/review".into(),
                    source: SkillSourceKind::Overlay {
                        reference: "review".into(),
                    },
                },
                other: Some(SkillSide {
                    skills: vec!["review".into()],
                    path: "/home/u/.pi/agent/skills/review".into(),
                    source: SkillSourceKind::AgentSettings { agent: "pi".into() },
                }),
                outcome: SkillOutcome::SubjectWins,
                resolution: SkillResolution::ChangeSkillOverlay {
                    reference: "review".into(),
                },
            };
            let message = warning.to_user_message();
            assert_eq!(message.level, MessageLevel::Warning);
            for fragment in [
                "skill collision:",
                "skill 'review'",
                "overlay skill(review)",
                "/data/skills/review",
                "agent settings",
                "/home/u/.pi/agent/skills/review",
                "wins for this session",
                "change the skill(review) overlay",
            ] {
                assert!(message.text.contains(fragment), "{}", message.text);
            }
            let mut undecided = warning.clone();
            undecided.outcome = SkillOutcome::AgentDecides;
            assert!(undecided
                .text()
                .contains("the agent's own precedence decides"));
        }
        for (kind, reason, resolution, remedy) in [
            (
                SkillWarningKind::NotARealDirectory,
                "not a real directory",
                SkillResolution::UseRealDirectory,
                "replace the link with a real directory, or set skills.setupDir to another folder",
            ),
            (
                SkillWarningKind::SetupDirMissing,
                "does not exist",
                SkillResolution::SetSetupDir,
                "set skills.setupDir to the folder you want",
            ),
            (
                SkillWarningKind::UnselectedSkillFolder,
                "outside the setup candidates",
                SkillResolution::SetSetupDir,
                "set skills.setupDir to the folder you want",
            ),
            (
                SkillWarningKind::NoNativeSkillsDirectory,
                "no native skills directory",
                SkillResolution::SetSkillsDir { agent: "pi".into() },
                "set settings.skills_dir in the pi agent definition",
            ),
        ] {
            let warning = SkillWarning::notice(
                kind,
                SkillSide::folder("/repo/.agents/skills", SkillSourceKind::SelectedSetup),
                resolution,
            );
            assert!(warning.text().contains(reason));
            assert!(warning.text().contains("/repo/.agents/skills"));
            assert!(warning.text().contains("To resolve:"));
            assert!(warning.text().contains(remedy), "{}", warning.text());
        }
    }

    #[test]
    fn lists_are_bounded_and_control_characters_are_sanitized() {
        let warning = SkillWarning::notice(
            SkillWarningKind::UnselectedSkillFolder,
            SkillSide {
                skills: (0..12).map(|i| format!("name{i}\n")).collect(),
                path: "/repo/skills".into(),
                source: SkillSourceKind::SelectedSetup,
            },
            SkillResolution::SetSetupDir,
        );
        assert!(warning.text().contains("and 4 more"));
        assert!(!warning.text().contains('\n'));
        assert!(!warning.text().contains("name8"));
    }
}
