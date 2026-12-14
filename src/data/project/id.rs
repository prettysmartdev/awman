//! Stable identities and separately validated labels and path components.
use super::ProjectValidationError;
use serde::{Deserialize, Serialize};

macro_rules! uuid_id {
    ($name:ident) => {
        #[derive(
            Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(uuid::Uuid);
        impl $name {
            pub fn new() -> Self {
                Self(uuid::Uuid::new_v4())
            }
            pub fn from_uuid(id: uuid::Uuid) -> Self {
                Self(id)
            }
            pub fn as_uuid(&self) -> uuid::Uuid {
                self.0
            }
            pub fn short(&self) -> String {
                self.0.simple().to_string()[..8].into()
            }
        }
        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
        impl std::str::FromStr for $name {
            type Err = uuid::Error;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                s.parse().map(Self)
            }
        }
    };
}
uuid_id!(ProjectId);
uuid_id!(RepoBindingId);

pub const DEFAULT_PROJECT_NAME: &str = "Default";
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProjectKey {
    Default,
    Named(ProjectId),
}
impl From<Option<ProjectId>> for ProjectKey {
    fn from(id: Option<ProjectId>) -> Self {
        id.map(Self::Named).unwrap_or(Self::Default)
    }
}
impl From<ProjectKey> for Option<ProjectId> {
    fn from(key: ProjectKey) -> Self {
        match key {
            ProjectKey::Default => None,
            ProjectKey::Named(id) => Some(id),
        }
    }
}

macro_rules! string_type {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = ProjectValidationError;
            fn try_from(s: String) -> Result<Self, Self::Error> {
                Self::parse(&s)
            }
        }
        impl From<$name> for String {
            fn from(s: $name) -> Self {
                s.0
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}
string_type!(ProjectName);
string_type!(ProjectDirName);
string_type!(RepoSlug);

pub(crate) fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{0600}'..='\u{0605}' | '\u{06dd}' | '\u{070f}' | '\u{0890}'..='\u{0891}' | '\u{08e2}' | '\u{180e}' | '\u{110bd}' | '\u{110cd}' | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}' | '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}
impl ProjectName {
    pub fn parse(raw: &str) -> Result<Self, ProjectValidationError> {
        if raw.chars().any(unsafe_character) {
            return Err(ProjectValidationError::NameControlCharacter);
        }
        let name = raw.trim();
        if name.is_empty() {
            return Err(ProjectValidationError::NameEmpty);
        }
        if name.chars().count() > 64 {
            return Err(ProjectValidationError::NameTooLong);
        }
        if name.eq_ignore_ascii_case("default") {
            return Err(ProjectValidationError::NameReserved);
        }
        Ok(Self(name.into()))
    }
    pub fn collation_key(&self) -> String {
        self.0.to_lowercase()
    }
}

fn device(name: &str) -> bool {
    matches!(name, "con" | "prn" | "aux" | "nul")
        || (name.len() == 4
            && (name.starts_with("com") || name.starts_with("lpt"))
            && matches!(name.as_bytes()[3], b'1'..=b'9'))
}
fn component(raw: &str, slug: bool) -> bool {
    !raw.is_empty()
        && raw.len() <= 63
        && raw.as_bytes()[0].is_ascii_alphanumeric()
        && raw.bytes().all(|c| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || c == b'-'
                || (slug && matches!(c, b'.' | b'_'))
        })
        && !raw.contains("..")
}
fn sanitize(raw: &str) -> String {
    let mut result = String::new();
    for c in raw.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            result.push(c);
        } else if !result.ends_with('-') && !result.is_empty() {
            result.push('-');
        }
        if result.len() == 48 {
            break;
        }
    }
    result.trim_end_matches('-').into()
}
impl ProjectDirName {
    pub fn parse(raw: &str) -> Result<Self, ProjectValidationError> {
        if !component(raw, false) || raw == "default" || device(raw) {
            return Err(ProjectValidationError::DirNameInvalid(raw.into()));
        }
        Ok(Self(raw.into()))
    }
    pub fn derive(name: &ProjectName, id: ProjectId, existing: &[Self]) -> Self {
        let stem = sanitize(name.as_str());
        let mut value = stem.clone();
        if Self::parse(&value).is_err() || existing.iter().any(|v| v.0.eq_ignore_ascii_case(&value))
        {
            value = format!(
                "{}-{}",
                if stem.is_empty() { "project" } else { &stem },
                id.short()
            );
        }
        Self(value)
    }
}
impl RepoSlug {
    pub fn parse(raw: &str) -> Result<Self, ProjectValidationError> {
        if !component(raw, true) {
            return Err(ProjectValidationError::SlugInvalid(raw.into()));
        }
        Ok(Self(raw.into()))
    }
    pub fn suggest(root_or_url: &str, taken: &[Self]) -> Self {
        let basename = root_or_url
            .trim_end_matches('/')
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("repo")
            .trim_end_matches(".git");
        let stem = sanitize(basename);
        let stem = if stem.is_empty() { "repo" } else { &stem };
        let mut candidate = stem.to_string();
        let mut n = 2;
        while taken.iter().any(|s| s.0.eq_ignore_ascii_case(&candidate)) {
            candidate = format!("{stem}-{n}");
            n += 1;
        }
        Self(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::ProjectName;

    #[test]
    fn creation_rejects_project_names_over_64_characters() {
        assert!(ProjectName::parse(&"🚀".repeat(65)).is_err());
    }
}
