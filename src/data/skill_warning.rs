//! Skill delivery notices and their one shared renderer. Only names, paths and
//! source labels belong here, never skill bodies.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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
    ChangeSkillOverlay {
        reference: String,
    },
    SetSetupDir,
    /// `setup_dir` is false for project-owned setup, where `skills.setupDir`
    /// selects nothing and must never be suggested.
    DeclareRepoSkillDiscovery {
        agent: String,
        setup_dir: bool,
    },
    SetSkillsDir {
        agent: String,
    },
    /// A setup candidate that is a link or not a real directory.
    UseRealDirectory,
    /// A discovered repository folder that is a link or not a real directory.
    ReplaceLink,
    /// Inventory was bounded or failed: advisory only, nothing to change.
    InventoryAdvisory,
}

/// Whether a record is a true collision (distinct sources sharing one
/// effective directory-based skill name) or a separate diagnostic. Only
/// collisions belong in the aggregated `skill collision:` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillNoticeClass {
    Collision,
    Diagnostic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillWarningKind {
    // Collisions: always two sides sharing at least one skill name.
    /// Two awman-resolved sources (setup, global, library, overlay) share a
    /// name; awman picked the winner (`subject`).
    DeliveredNameCollision,
    /// A delivered skill shares a name with a skill (a `<name>/SKILL.md`)
    /// in the agent's host native skills directory.
    AgentSettingsReplaced,
    /// A delivered skill shares a name with a skill the agent can discover
    /// itself in a mounted repository; the agent's precedence decides.
    RepositoryDiscovery,
    // Diagnostics: one side, never a collision.
    /// A setup candidate or discovered folder is a link, not a real
    /// directory, or cannot be opened.
    NotARealDirectory,
    /// The configured `skills.setupDir` does not exist.
    SetupDirMissing,
    /// Setup skills exist but the agent has no native skills directory.
    NoNativeSkillsDirectory,
    /// A discovered folder could not be fully listed (budget or I/O); its
    /// names are unknown, so neither a collision nor its absence is claimed.
    InventoryIncomplete,
}

impl SkillWarningKind {
    pub fn class(self) -> SkillNoticeClass {
        match self {
            Self::DeliveredNameCollision
            | Self::AgentSettingsReplaced
            | Self::RepositoryDiscovery => SkillNoticeClass::Collision,
            Self::NotARealDirectory
            | Self::SetupDirMissing
            | Self::NoNativeSkillsDirectory
            | Self::InventoryIncomplete => SkillNoticeClass::Diagnostic,
        }
    }
}

/// One launch's structured skill notices, split for reporting: every true
/// collision (aggregated into one `skill collision:` warning) and the
/// separate diagnostics. Both lists are sorted and exact duplicates removed;
/// distinct observations are never dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillReport {
    pub collisions: Vec<SkillWarning>,
    pub diagnostics: Vec<SkillWarning>,
}

impl SkillReport {
    pub fn partition<'a>(records: impl IntoIterator<Item = &'a SkillWarning>) -> Self {
        let mut report = Self::default();
        for record in records {
            if record.is_collision() {
                report.collisions.push(record.clone());
            } else {
                report.diagnostics.push(record.clone());
            }
        }
        for list in [&mut report.collisions, &mut report.diagnostics] {
            list.sort();
            list.dedup();
        }
        report
    }

    pub fn is_empty(&self) -> bool {
        self.collisions.is_empty() && self.diagnostics.is_empty()
    }

    /// The messages for one agent launch, shared by all frontends: at most
    /// one `skill collision:` warning holding every collision, then one
    /// unprefixed warning for each diagnostic. Rendering cannot fail.
    pub fn messages(&self) -> Vec<UserMessage> {
        let collision =
            (!self.collisions.is_empty()).then(|| collision_text(self.collisions.iter()));
        collision
            .into_iter()
            .chain(self.diagnostics.iter().map(SkillWarning::diagnostic_text))
            .map(|text| UserMessage {
                level: MessageLevel::Warning,
                text,
            })
            .collect()
    }
}

/// One place a shared skill name was seen.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    source: SkillSourceKind,
    folder: PathBuf,
    /// Whether each skill has its own `<folder>/<name>` directory. False for
    /// a path that stands for itself, such as a whole library.
    per_name: bool,
}

impl Place {
    fn of(side: &SkillSide, name: &str) -> Self {
        // A repository side's path is the discovered folder; a delivered or
        // host side's path is usually the skill's own directory.
        let repository = matches!(side.source, SkillSourceKind::RepositoryDiscovery { .. });
        let whole = side.skills.is_empty();
        let own_dir =
            !repository && !whole && side.path.file_name() == Some(Path::new(name).as_os_str());
        Self {
            source: side.source.clone(),
            folder: match side.path.parent() {
                Some(parent) if own_dir => parent.to_path_buf(),
                _ => side.path.clone(),
            },
            per_name: own_dir || (repository && !whole),
        }
    }

    fn label(&self, names: &[String]) -> String {
        let path = match names {
            [name] if self.per_name => self.folder.join(name),
            _ if self.per_name => self.folder.join("<name>"),
            _ => self.folder.clone(),
        };
        format!(
            "{} ({})",
            self.source.label(),
            clean(&path.display().to_string())
        )
    }
}

/// Everything said about a shared name. Names with equal facts form one group,
/// so their places and remedies are written once.
#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Shared {
    places: BTreeSet<Place>,
    /// The sources awman chose over the other awman-resolved ones.
    winners: BTreeSet<String>,
    agent_decides: bool,
    remedies: BTreeSet<SkillResolution>,
    library_hints: BTreeSet<String>,
}

impl Shared {
    fn outcome(&self) -> String {
        let winners = self
            .winners
            .iter()
            .map(|winner| format!("the {winner} wins for this session"))
            .collect::<Vec<_>>()
            .join("; ");
        match (winners.is_empty(), self.agent_decides) {
            (false, false) => winners,
            (false, true) => format!(
                "{winners} among the sources awman resolves; against repository discovery the agent's own precedence decides"
            ),
            (true, _) => "the agent's own precedence decides".into(),
        }
    }

    fn text(&self, names: &[String]) -> String {
        let noun = if names.len() == 1 { "skill" } else { "skills" };
        let places = self
            .places
            .iter()
            .map(|place| place.label(names))
            .collect::<Vec<_>>()
            .join(" and ");
        // Several records can imply the same action (for example, an
        // overlay losing to setup plus a native skill also being replaced).
        let rename = if self.places.len() > 2 {
            "rename or remove all but one of these skills"
        } else {
            "rename or remove one of the two skills"
        };
        let mut actions = vec![rename.to_owned()];
        actions.extend(
            self.remedies
                .iter()
                .filter(|r| **r != SkillResolution::RenameOrRemoveSkill)
                .map(SkillResolution::text),
        );
        let remedies = actions.join(", or ");
        let hints: String = self.library_hints.iter().map(String::as_str).collect();
        format!(
            "{noun} {} in {places}: {}. To resolve: {remedies}{hints}.",
            quoted(names),
            self.outcome()
        )
    }
}

fn collision_text<'a>(records: impl Iterator<Item = &'a SkillWarning>) -> String {
    let mut by_name: BTreeMap<&str, Shared> = BTreeMap::new();
    for record in records {
        let Some(other) = &record.other else { continue };
        // A whole shadowed library lists no names of its own.
        let names = if other.skills.is_empty() {
            &record.subject.skills
        } else {
            &other.skills
        };
        for name in names {
            let shared = by_name.entry(name).or_default();
            shared.places.insert(Place::of(&record.subject, name));
            shared.places.insert(Place::of(other, name));
            match record.outcome {
                SkillOutcome::SubjectWins => {
                    shared.winners.insert(record.subject.source.label());
                }
                SkillOutcome::OtherWins => {
                    shared.winners.insert(other.source.label());
                }
                SkillOutcome::AgentDecides | SkillOutcome::NotDelivered => {
                    shared.agent_decides = true;
                }
            }
            shared.remedies.insert(record.resolution.clone());
            if let SkillSourceKind::Library { library } = &other.source {
                if other.skills.is_empty() {
                    shared.library_hints.insert(format!(
                        "; select a library skill explicitly with skill({}/SKILL)",
                        clean(library)
                    ));
                }
            }
        }
    }
    let mut groups: BTreeMap<Shared, Vec<String>> = BTreeMap::new();
    for (name, shared) in by_name {
        groups.entry(shared).or_default().push(name.to_owned());
    }
    let mut groups: Vec<_> = groups
        .into_iter()
        .map(|(shared, names)| (names, shared))
        .collect();
    groups.sort();
    let count = groups.len();
    let body = groups
        .iter()
        .enumerate()
        .map(|(i, (names, shared))| {
            let text = shared.text(names);
            if count == 1 {
                text
            } else {
                format!("[{}/{count}] {text}", i + 1)
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    // One line: every frontend shows the same text, and wraps it itself.
    format!("skill collision: {body}")
}

/// Replace anything that could break the line or reorder the terminal:
/// control characters, line separators and bidirectional overrides.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            let format = matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || format {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("'{}'", clean(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

impl SkillSide {
    /// Default mounts use canonical paths. On Windows that adds a verbatim
    /// prefix to the ordinary paths used for advisory inventory. Compare
    /// the path spellings without following links or folding skill names.
    pub(crate) fn is_source_at(&self, path: &Path) -> bool {
        if self.path == path {
            return true;
        }
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            let mut source = self.path.components();
            let mut other = path.components();
            let (Some(Component::Prefix(a)), Some(Component::Prefix(b))) =
                (source.next(), other.next())
            else {
                return false;
            };
            let same_root = match (a.kind(), b.kind()) {
                (Prefix::VerbatimDisk(x), Prefix::Disk(y)) => x == y,
                (Prefix::VerbatimUNC(host, share), Prefix::UNC(h, s)) => host == h && share == s,
                _ => false,
            };
            same_root && source.eq(other)
        }
        #[cfg(not(windows))]
        false
    }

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
            [_] => format!("skill {}", quoted(&self.skills)),
            names => format!("skills {}", quoted(names)),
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

impl SkillResolution {
    fn text(&self) -> String {
        match self {
            Self::RenameOrRemoveSkill => "rename or remove one of the two skills".into(),
            Self::ChangeSkillOverlay { reference } => format!("change the skill({}) overlay", clean(reference)),
            Self::SetSetupDir => "set skills.setupDir to the folder you want (awman config set skills.setupDir <dir>), or remove the other folder".into(),
            Self::DeclareRepoSkillDiscovery { agent, setup_dir: true } => format!("declare or adjust settings.repo_skill_discovery in the {} agent definition, or set skills.setupDir", clean(agent)),
            Self::DeclareRepoSkillDiscovery { agent, setup_dir: false } => format!("declare or adjust settings.repo_skill_discovery in the {} agent definition", clean(agent)),
            Self::SetSkillsDir { agent } => format!("set settings.skills_dir in the {} agent definition", clean(agent)),
            Self::UseRealDirectory => "replace the link with a real directory, or set skills.setupDir to another folder".into(),
            Self::ReplaceLink => "replace the link with a real directory, or remove it".into(),
            Self::InventoryAdvisory => "nothing is required; reduce the folder's entries or fix its permissions for a complete check".into(),
        }
    }
}

impl SkillWarning {
    /// A true collision: two sides that share `other.skills` by name.
    pub fn collision(
        kind: SkillWarningKind,
        subject: SkillSide,
        other: SkillSide,
        outcome: SkillOutcome,
        resolution: SkillResolution,
    ) -> Self {
        debug_assert_eq!(kind.class(), SkillNoticeClass::Collision);
        Self {
            kind,
            subject,
            other: Some(other),
            outcome,
            resolution,
        }
    }

    /// A one-sided diagnostic, never a collision.
    pub fn notice(kind: SkillWarningKind, subject: SkillSide, resolution: SkillResolution) -> Self {
        debug_assert_eq!(kind.class(), SkillNoticeClass::Diagnostic);
        Self {
            kind,
            subject,
            other: None,
            outcome: SkillOutcome::NotDelivered,
            resolution,
        }
    }

    pub fn class(&self) -> SkillNoticeClass {
        self.kind.class()
    }

    /// A true collision record (collision kind with both sides).
    pub fn is_collision(&self) -> bool {
        self.class() == SkillNoticeClass::Collision && self.other.is_some()
    }

    /// This record alone, as [`SkillReport::messages`] renders it.
    pub fn text(&self) -> String {
        if self.is_collision() {
            collision_text(std::iter::once(self))
        } else {
            self.diagnostic_text()
        }
    }

    fn diagnostic_text(&self) -> String {
        let reason = match self.kind {
            SkillWarningKind::NotARealDirectory => {
                "is a link, not a real directory, or cannot be inventoried; awman does not read it"
            }
            SkillWarningKind::SetupDirMissing => {
                "does not exist; awman tries the next setup candidate"
            }
            SkillWarningKind::InventoryIncomplete => {
                "could not be fully inventoried; skill collisions with it may be unreported"
            }
            SkillWarningKind::NoNativeSkillsDirectory => {
                "is not delivered because this agent has no native skills directory"
            }
            _ => "is not delivered",
        };
        format!(
            "{} {reason}. To resolve: {}.",
            self.subject.label(),
            self.resolution.text()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivered(name: &str, folder: &str, source: SkillSourceKind) -> SkillSide {
        SkillSide {
            skills: vec![name.into()],
            path: Path::new(folder).join(name),
            source,
        }
    }

    fn discovered(name: &str, slug: &str) -> SkillWarning {
        SkillWarning::collision(
            SkillWarningKind::RepositoryDiscovery,
            delivered(name, "/setup", SkillSourceKind::SelectedSetup),
            SkillSide {
                skills: vec![name.into()],
                path: format!("/{slug}/.agents/skills").into(),
                source: SkillSourceKind::RepositoryDiscovery {
                    repository: slug.into(),
                    declared: true,
                },
            },
            SkillOutcome::AgentDecides,
            SkillResolution::RenameOrRemoveSkill,
        )
    }

    #[test]
    fn every_warning_identifies_paths_outcome_and_resolution() {
        for kind in [
            SkillWarningKind::DeliveredNameCollision,
            SkillWarningKind::AgentSettingsReplaced,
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
            let messages = SkillReport::partition([&warning]).messages();
            assert_eq!(messages.len(), 1);
            let message = &messages[0];
            assert_eq!(message.text, warning.text());
            assert_eq!(message.level, MessageLevel::Warning);
            let displayed = message.text.replace(std::path::MAIN_SEPARATOR, "/");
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
                assert!(displayed.contains(fragment), "{}", message.text);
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
                SkillWarningKind::InventoryIncomplete,
                "could not be fully inventoried",
                SkillResolution::InventoryAdvisory,
                "nothing is required",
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

    #[cfg(windows)]
    #[test]
    fn default_mount_prefix_is_not_a_distinct_source() {
        for (canonical, ordinary) in [
            (r"\\?\C:\store", r"C:\store"),
            (r"\\?\UNC\server\share", r"\\server\share"),
        ] {
            let source = delivered("guide", canonical, SkillSourceKind::Global);
            assert!(source.is_source_at(&Path::new(ordinary).join("guide")));
            assert!(!source.is_source_at(&Path::new(ordinary).join("Guide")));
            assert!(!source.is_source_at(&Path::new(ordinary).join("other/guide")));
        }
    }

    #[test]
    fn no_records_render_no_messages() {
        assert!(SkillReport::partition([]).messages().is_empty());
    }

    #[test]
    fn many_collisions_are_one_deterministic_grouped_message() {
        let mut records: Vec<_> = (0..12)
            .flat_map(|i| {
                let name = format!("name{i:02}");
                [discovered(&name, "api"), discovered(&name, "web")]
            })
            .collect();
        records.push(SkillWarning::collision(
            SkillWarningKind::DeliveredNameCollision,
            delivered("deploy", "/setup", SkillSourceKind::SelectedSetup),
            delivered("deploy", "/global", SkillSourceKind::Global),
            SkillOutcome::SubjectWins,
            SkillResolution::RenameOrRemoveSkill,
        ));
        records.push(discovered("deploy", "web"));
        let forward = SkillReport::partition(&records).messages();
        records.reverse();
        records.extend(records.clone());
        assert_eq!(SkillReport::partition(&records).messages(), forward);
        assert_eq!(forward.len(), 1);
        let text = forward[0].text.replace(std::path::MAIN_SEPARATOR, "/");
        assert_eq!(text.matches("skill collision:").count(), 1, "{text}");
        for i in 0..12 {
            assert_eq!(text.matches(&format!("'name{i:02}'")).count(), 1, "{text}");
        }
        // Two groups: the twelve names with equal facts, and `deploy`.
        assert!(text.contains("[2/2]") && !text.contains("[3/"), "{text}");
        assert_eq!(text.matches("To resolve:").count(), 2, "{text}");
        for fragment in [
            "skill 'deploy' in selected setup (/setup/deploy) and global skill (/global/deploy)",
            "repository discovery in web (/web/.agents/skills/deploy)",
            "the selected setup wins for this session among the sources awman resolves",
            "selected setup (/setup/<name>)",
            "repository discovery in api (/api/.agents/skills/<name>)",
            "the agent's own precedence decides",
        ] {
            assert!(text.contains(fragment), "{fragment}: {text}");
        }
        assert!(!text.contains("skills.setupDir"), "{text}");
    }

    #[test]
    fn mixed_overlay_native_and_repository_remedies_are_each_given_once() {
        let mut overlay = discovered("guide", "api");
        overlay.kind = SkillWarningKind::DeliveredNameCollision;
        overlay.outcome = SkillOutcome::SubjectWins;
        overlay.other = Some(delivered(
            "guide",
            "/global",
            SkillSourceKind::Overlay {
                reference: "guide".into(),
            },
        ));
        overlay.resolution = SkillResolution::ChangeSkillOverlay {
            reference: "guide".into(),
        };
        let mut native = overlay.clone();
        native.kind = SkillWarningKind::AgentSettingsReplaced;
        native.other = Some(delivered(
            "guide",
            "/native",
            SkillSourceKind::AgentSettings {
                agent: "custom".into(),
            },
        ));
        native.resolution = SkillResolution::RenameOrRemoveSkill;
        let reports =
            SkillReport::partition([&overlay, &native, &discovered("guide", "api")]).messages();
        assert_eq!(reports.len(), 1);
        let text = &reports[0].text;
        for fragment in [
            "rename or remove",
            "change the skill(guide) overlay",
            "the selected setup wins",
            "the agent's own precedence decides",
        ] {
            assert_eq!(text.matches(fragment).count(), 1, "{text}");
        }
    }

    #[test]
    fn a_whole_shadowed_library_names_its_root_and_the_explicit_form() {
        let text = SkillWarning::collision(
            SkillWarningKind::DeliveredNameCollision,
            delivered("kit", "/global", SkillSourceKind::Global),
            SkillSide::folder(
                "/library/kit",
                SkillSourceKind::Library {
                    library: "kit".into(),
                },
            ),
            SkillOutcome::SubjectWins,
            SkillResolution::RenameOrRemoveSkill,
        )
        .text();
        for fragment in [
            "skill 'kit'",
            "library kit (/library/kit)",
            "skill(kit/SKILL)",
        ] {
            assert!(text.contains(fragment), "{fragment}: {text}");
        }
    }

    #[test]
    fn control_characters_are_sanitized_and_every_name_is_listed() {
        let hostile: Vec<String> = (0..12)
            .map(|i| format!("name{i}\n\u{1b}[31m\u{202e}\u{200f}\u{061c}"))
            .collect();
        let mut side = SkillSide::folder("/repo/\rskills", SkillSourceKind::SelectedSetup);
        side.skills = hostile.clone();
        let diagnostic = SkillWarning::notice(
            SkillWarningKind::SetupDirMissing,
            side,
            SkillResolution::SetSetupDir,
        );
        let collision = discovered(&hostile[0], "web\n");
        for text in [diagnostic.text(), collision.text()] {
            assert!(
                !text
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{202e}' | '\u{200f}' | '\u{061c}')),
                "{text:?}"
            );
        }
        assert!(diagnostic.text().contains("name11"));
    }

    #[test]
    fn diagnostics_are_separate_unprefixed_messages() {
        let notice = |path: &str| {
            SkillWarning::notice(
                SkillWarningKind::InventoryIncomplete,
                SkillSide::folder(path, SkillSourceKind::SelectedSetup),
                SkillResolution::InventoryAdvisory,
            )
        };
        let records = [notice("/b"), discovered("guide", "web"), notice("/a")];
        let messages = SkillReport::partition(&records).messages();
        assert_eq!(messages.len(), 3);
        assert!(messages[0].text.starts_with("skill collision: "));
        for (message, path) in messages[1..].iter().zip(["/a", "/b"]) {
            assert!(message.text.contains(path), "{}", message.text);
            assert!(
                !message.text.contains("skill collision:"),
                "{}",
                message.text
            );
            assert_eq!(message.level, MessageLevel::Warning);
        }
    }

    #[test]
    fn collisions_and_diagnostics_are_separate_classes() {
        let side = |path: &str, source| SkillSide {
            skills: vec!["review".into()],
            path: path.into(),
            source,
        };
        let collision = SkillWarning::collision(
            SkillWarningKind::RepositoryDiscovery,
            side("/data/skills/review", SkillSourceKind::Global),
            side(
                "/repo/.claude/skills",
                SkillSourceKind::RepositoryDiscovery {
                    repository: "api".into(),
                    declared: false,
                },
            ),
            SkillOutcome::AgentDecides,
            SkillResolution::DeclareRepoSkillDiscovery {
                agent: "pi".into(),
                setup_dir: false,
            },
        );
        let diagnostic = SkillWarning::notice(
            SkillWarningKind::InventoryIncomplete,
            SkillSide::folder("/repo/.claude/skills", SkillSourceKind::SelectedSetup),
            SkillResolution::InventoryAdvisory,
        );
        assert!(collision.is_collision());
        assert!(!diagnostic.is_collision());
        assert!(
            !collision.text().contains("skills.setupDir"),
            "{}",
            collision.text()
        );
        let report = SkillReport::partition([&diagnostic, &collision, &collision, &diagnostic]);
        assert_eq!(report.collisions, vec![collision]);
        assert_eq!(report.diagnostics, vec![diagnostic]);
        assert!(SkillReport::partition([]).is_empty());
    }
}
