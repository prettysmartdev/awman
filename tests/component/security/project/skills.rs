//! Skills are copied from held no-follow handles, never from host aliases.
#[cfg(unix)]
mod unix {
    use awman::data::{
        fs::SkillDirs,
        project::{ProjectDirName, ProjectId, ProjectName, SetupRoot},
    };
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn selected_skill_symlink_escapes_and_hardlink_aliases_are_refused() {
        let s = crate::support::sandbox("security::project::skills::unix::selected_skill_symlink_escapes_and_hardlink_aliases_are_refused");
        let env = crate::support::env_snapshot(&s);
        let root = s.work().join("project");
        let id = ProjectId::new();
        let setup = SetupRoot::Project {
            root: root.clone(),
            project_id: id,
            dir_name: ProjectDirName::derive(&ProjectName::parse("Example").unwrap(), id, &[]),
        };
        let dirs = SkillDirs::from_setup_root(&env, &setup).unwrap();
        let skills = dirs.repo_dir().unwrap();
        fs::create_dir_all(root.join(".awman")).unwrap();
        let outside = s.work().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), "outside").unwrap();
        symlink(&outside, &skills).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "root link");
        fs::remove_file(&skills).unwrap();
        fs::create_dir_all(skills.join("guide")).unwrap();
        symlink(outside.join("SKILL.md"), skills.join("guide/SKILL.md")).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "marker link");
        fs::remove_file(skills.join("guide/SKILL.md")).unwrap();
        fs::write(skills.join("guide/SKILL.md"), "safe marker").unwrap();
        symlink(&outside, skills.join("guide/support")).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "support directory link");
        fs::remove_file(skills.join("guide/support")).unwrap();
        fs::hard_link(outside.join("SKILL.md"), skills.join("guide/support.txt")).unwrap();
        assert!(
            dirs.resolve(false, &[]).is_err(),
            "multiply linked support file"
        );
        fs::remove_file(skills.join("guide/support.txt")).unwrap();
        fs::remove_dir_all(&skills).unwrap();
        fs::remove_dir(root.join(".awman")).unwrap();
        symlink(&outside, root.join(".awman")).unwrap();
        assert!(
            dirs.resolve(false, &[]).is_err(),
            "ancestor link, even with missing skills"
        );
    }

    #[test]
    fn traversal_names_and_library_metadata_symlinks_are_refused() {
        let s = crate::support::sandbox("security::project::skills::unix::traversal_names_and_library_metadata_symlinks_are_refused");
        let dirs = SkillDirs::from_env(&crate::support::env_snapshot(&s), None).unwrap();
        for name in ["../outside", "library/../outside", "/absolute", "library/."] {
            assert!(dirs.resolve(false, &[name.into()]).is_err(), "{name}");
        }
        let library = dirs.library_dir("library");
        fs::create_dir_all(library.join("skills/guide")).unwrap();
        fs::write(library.join("skills/guide/SKILL.md"), "guide").unwrap();
        let metadata = s.work().join("metadata");
        fs::write(
            &metadata,
            r#"{"source":"fixture","owner":"fixture","repo":"library","subdir":"skills"}"#,
        )
        .unwrap();
        symlink(&metadata, library.join(".awman.json")).unwrap();
        assert!(dirs.resolve(false, &["library/guide".into()]).is_err());
    }
}
