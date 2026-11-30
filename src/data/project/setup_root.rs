use super::{ProjectDirName, ProjectId, SetupSource};
use crate::data::repo_dockerfile_paths::RepoDockerfilePaths;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SetupRoot {
    Repo {
        root: PathBuf,
    },
    Project {
        root: PathBuf,
        project_id: ProjectId,
        dir_name: ProjectDirName,
    },
}
impl SetupRoot {
    pub fn path(&self) -> &Path {
        match self {
            Self::Repo { root } | Self::Project { root, .. } => root,
        }
    }
    pub fn source(&self) -> SetupSource {
        if self.is_project_owned() {
            SetupSource::Project
        } else {
            SetupSource::PrimaryRepo
        }
    }
    pub fn is_project_owned(&self) -> bool {
        matches!(self, Self::Project { .. })
    }
    pub fn config_path(&self) -> PathBuf {
        if self.is_project_owned() {
            self.path().join("config.json")
        } else {
            self.path().join(".awman/config.json")
        }
    }
    pub fn dockerfiles(&self, path: Option<PathBuf>) -> RepoDockerfilePaths {
        RepoDockerfilePaths::with_project_dockerfile(
            self.path(),
            path.map(|p| {
                if p.is_absolute() {
                    p
                } else {
                    self.path().join(p)
                }
            }),
        )
    }
    pub fn agents_dir(&self) -> PathBuf {
        self.path().join(".awman/agents")
    }
    pub fn workflows_dir(&self) -> PathBuf {
        self.path().join(".awman/workflows")
    }
    pub fn skills_dir(&self) -> PathBuf {
        self.path().join(".awman/skills")
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupRequirements {
    pub missing_config: bool,
    pub missing_project_dockerfile: bool,
    pub project_dockerfile: String,
    pub missing_agent_dockerfiles: Vec<String>,
    pub unwritable: bool,
    pub symlinked_entries: Vec<String>,
}
impl SetupRequirements {
    pub fn inspect(
        root: &SetupRoot,
        agents: &[String],
        dockerfile_override: Option<&Path>,
    ) -> Self {
        let paths = root.dockerfiles(dockerfile_override.map(Path::to_path_buf));
        let base = paths.project_dockerfile();
        let mut result = Self {
            project_dockerfile: base
                .strip_prefix(root.path())
                .unwrap_or(&base)
                .display()
                .to_string(),
            ..Default::default()
        };
        let mut exists = |path: PathBuf| match crate::data::fs::config_file::read_config_file_within(
            root.path(),
            &path,
        ) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => {
                result.symlinked_entries.push(path.display().to_string());
                false
            }
        };
        result.missing_config = !exists(root.config_path());
        result.missing_project_dockerfile = !exists(base);
        for agent in agents {
            if crate::data::session::AgentName::new(agent).is_err()
                || !exists(paths.agent_dockerfile(agent))
            {
                result.missing_agent_dockerfiles.push(agent.clone());
            }
        }
        result.unwritable = std::fs::symlink_metadata(root.path()).map_or(true, |m| {
            !m.is_dir() || m.file_type().is_symlink() || m.permissions().readonly()
        });
        result
    }
    pub fn is_complete(&self) -> bool {
        !self.missing_config
            && !self.missing_project_dockerfile
            && self.missing_agent_dockerfiles.is_empty()
            && !self.unwritable
            && self.symlinked_entries.is_empty()
    }
}
