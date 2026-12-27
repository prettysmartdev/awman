//! Are the image packages ready to be pushed to? Read anonymously: this
//! proves that each package exists and is public. It cannot prove that the
//! workflow may write to it, and a missing package looks like a private one.
use crate::release::{
    error::{Step, Stop},
    plan::{ImagePlan, Plan},
    world::World,
};

pub fn check(w: &World, plan: &Plan, version: &str) -> Step {
    let mut unreadable = Vec::new();
    for image in &plan.images {
        w.interrupted()?;
        if !w.forge.image_package(&image.repository)? {
            unreadable.push(image);
        }
    }
    if !unreadable.is_empty() {
        // A stop message is cut to one short line, so each package and its
        // page are printed in full first.
        print!("{}", describe(&unreadable));
        let names: Vec<_> = unreadable.iter().map(|i| i.name.as_str()).collect();
        return Err(Stop::new(
            "image-package-unavailable",
            format!(
                "missing or private (an anonymous read cannot tell): {}; settings pages are listed above",
                names.join(", ")
            ),
        ));
    }
    // Nothing is tagged before publication, so a version tag now belongs to
    // another release of the same version.
    for image in &plan.images {
        if let Some(digest) = w.forge.image_digest(&image.repository, version)? {
            return Err(Stop::new(
                "version-taken",
                format!("{}:{version} already exists ({digest})", image.repository),
            ));
        }
    }
    Ok(())
}

/// One line per package that nobody can pull from anonymously.
fn describe(unreadable: &[&ImagePlan]) -> String {
    unreadable
        .iter()
        .map(|i| {
            format!(
                "preflight: {} is missing or private: {}\n",
                i.repository,
                settings_url(&i.repository)
            )
        })
        .collect()
}

/// Where a package owner changes the visibility of `ghcr.io/<ns>/<name>`.
fn settings_url(repository: &str) -> String {
    let mut parts = repository.split('/').skip(1);
    let ns = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    format!("https://github.com/orgs/{ns}/packages/container/{name}/settings")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unreadable_package_is_listed_with_its_settings_page() {
        let images: Vec<ImagePlan> = ["awman-base", "awman-codex"]
            .map(|name| ImagePlan {
                name: name.into(),
                repository: format!("ghcr.io/prettysmartdev/{name}"),
                platforms: vec![],
                agent: None,
            })
            .into();
        let text = describe(&images.iter().collect::<Vec<_>>());
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("ghcr.io/prettysmartdev/awman-codex is missing or private: https://github.com/orgs/prettysmartdev/packages/container/awman-codex/settings"));
    }
}
