//! Host-private project membership for a squad task. It never lives in the
//! task directory mounted as workflow context.
use crate::{
    command::error::CommandError,
    data::{
        config::EnvSnapshot,
        fs::{data_paths, private_files},
        ids::TaskId,
        worker::ProjectJobSpec,
    },
};
fn path(env: &EnvSnapshot, id: &TaskId) -> Result<std::path::PathBuf, CommandError> {
    Ok(data_paths::data_home(env)?
        .join("project-squad-admissions")
        .join(format!("{id}.json")))
}
pub fn save(env: &EnvSnapshot, id: &TaskId, spec: &ProjectJobSpec) -> Result<(), CommandError> {
    spec.validate()?;
    let path = path(env, id)?;
    private_files::create_private_dir(path.parent().expect("task admission parent"))?;
    private_files::write_private_json_atomic(&path, spec, || Ok(()))?;
    Ok(())
}
pub fn load(env: &EnvSnapshot, id: &TaskId) -> Result<Option<ProjectJobSpec>, CommandError> {
    let result: Option<ProjectJobSpec> = private_files::read_private_json(&path(env, id)?)?;
    if let Some(spec) = &result {
        spec.validate()?;
        if spec.project.is_none() {
            return Err(CommandError::ProjectPlanMissing);
        }
    }
    Ok(result)
}
