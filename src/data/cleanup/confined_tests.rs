//! Filesystem tests for confined removal, in a private sandbox.

use std::path::{Path, PathBuf};

use super::confined::{inspect, remove, ConfinedRemoval};
use super::plan::ResourceIdentity;
use crate::data::error::DataError;

fn ok() -> Result<(), DataError> {
    Ok(())
}

struct Tree {
    _sandbox: awman_test_support::TestSandbox,
    /// The owned root, in its canonical spelling.
    root: PathBuf,
    /// A directory outside the owned root that must never be touched.
    outside: PathBuf,
}

fn tree() -> Tree {
    let sandbox = awman_test_support::TestSandbox::new();
    let base = std::fs::canonicalize(sandbox.root()).expect("sandbox root");
    let root = base.join("owned");
    let outside = base.join("outside");
    std::fs::create_dir_all(root.join("candidate/nested/deeper")).expect("mkdir");
    std::fs::write(root.join("candidate/a.txt"), b"hello").expect("write");
    std::fs::write(root.join("candidate/nested/deeper/b.bin"), vec![7u8; 9000]).expect("write");
    std::fs::create_dir_all(&outside).expect("mkdir");
    std::fs::write(outside.join("precious"), b"keep me").expect("write");
    Tree {
        _sandbox: sandbox,
        root,
        outside,
    }
}

fn reviewed(root: &Path, relative: &str) -> ResourceIdentity {
    let node = inspect(root, Path::new(relative), &mut ok)
        .expect("inspect")
        .expect("exists");
    ResourceIdentity::confined_path(root, relative, node.root_node, node.node).expect("identity")
}

#[test]
fn inspect_measures_and_reports_absence() {
    let t = tree();
    let node = inspect(&t.root, Path::new("candidate"), &mut ok)
        .expect("inspect")
        .expect("exists");
    assert!(node.bytes >= 9000, "allocated bytes: {}", node.bytes);
    // candidate, a.txt, nested, deeper, b.bin
    assert_eq!(node.entries, 5);
    assert_eq!(
        node.estimate().quality,
        super::plan::EstimateQuality::Estimated
    );
    assert_eq!(
        inspect(&t.root, Path::new("missing"), &mut ok).expect("inspect"),
        None
    );
    assert_eq!(
        inspect(&t.root.join("nowhere"), Path::new("x"), &mut ok).expect("inspect"),
        None
    );
}

#[test]
fn removes_exactly_the_reviewed_tree() {
    let t = tree();
    std::fs::create_dir_all(t.root.join("sibling")).expect("mkdir");
    let identity = reviewed(&t.root, "candidate");
    let outcome = remove(&identity, &mut ok).expect("remove");
    if cfg!(unix) {
        assert_eq!(outcome, ConfinedRemoval::Removed { entries: 5 });
        assert!(!t.root.join("candidate").exists());
    } else {
        assert_eq!(outcome, ConfinedRemoval::Unsupported);
        assert_eq!(
            std::fs::read(t.root.join("candidate/a.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read(t.root.join("candidate/nested/deeper/b.bin")).unwrap(),
            vec![7u8; 9000]
        );
    }
    assert!(t.root.join("sibling").is_dir());
    assert!(t.outside.join("precious").is_file());
    // Removal is idempotent: a second run finds nothing and takes no credit.
    assert_eq!(
        remove(&identity, &mut ok).expect("remove"),
        if cfg!(unix) {
            ConfinedRemoval::AlreadyAbsent
        } else {
            ConfinedRemoval::Unsupported
        }
    );
}

#[test]
fn a_single_file_is_removed_by_identity() {
    let t = tree();
    let identity = reviewed(&t.root, "candidate/a.txt");
    let outcome = remove(&identity, &mut ok).expect("remove");
    if cfg!(unix) {
        assert_eq!(outcome, ConfinedRemoval::Removed { entries: 1 });
        assert!(!t.root.join("candidate/a.txt").exists());
    } else {
        assert_eq!(outcome, ConfinedRemoval::Unsupported);
        assert_eq!(
            std::fs::read(t.root.join("candidate/a.txt")).unwrap(),
            b"hello"
        );
    }
    assert!(t.root.join("candidate/nested").is_dir());
}

#[test]
fn a_replacement_at_the_same_path_is_not_removed() {
    let t = tree();
    let identity = reviewed(&t.root, "candidate");
    std::fs::rename(t.root.join("candidate"), t.root.join("moved")).expect("rename");
    std::fs::create_dir_all(t.root.join("candidate")).expect("mkdir");
    std::fs::write(t.root.join("candidate/new-work"), b"new").expect("write");
    let outcome = remove(&identity, &mut ok).expect("remove");
    if cfg!(unix) {
        assert!(matches!(outcome, ConfinedRemoval::Changed { .. }));
    } else {
        assert_eq!(outcome, ConfinedRemoval::Unsupported);
    }
    assert!(t.root.join("candidate/new-work").is_file());
    assert!(t.root.join("moved/a.txt").is_file());
}

#[test]
fn a_path_without_a_reviewed_identity_is_not_removed() {
    let t = tree();
    let identity =
        ResourceIdentity::confined_path(&t.root, "candidate", None, None).expect("identity");
    let outcome = remove(&identity, &mut ok).expect("remove");
    if cfg!(unix) {
        assert!(matches!(outcome, ConfinedRemoval::Changed { .. }));
    } else {
        assert_eq!(outcome, ConfinedRemoval::Unsupported);
    }
    assert!(t.root.join("candidate/a.txt").is_file());
}

#[test]
fn only_a_confined_path_identity_is_accepted() {
    assert!(remove(&ResourceIdentity::runtime_object("abc"), &mut ok).is_err());
}

#[test]
fn an_interrupted_removal_reports_an_error_and_can_be_rerun() {
    let t = tree();
    let identity = reviewed(&t.root, "candidate");
    let mut calls = 0;
    let mut stop_midway = || {
        calls += 1;
        if !cfg!(unix) || calls > 2 {
            Err(DataError::Other("cancelled".into()))
        } else {
            Ok(())
        }
    };
    assert!(remove(&identity, &mut stop_midway).is_err());
    // The directory itself survives, so its identity still matches and a
    // later run converges.
    let outcome = remove(&identity, &mut ok).expect("rerun");
    if cfg!(unix) {
        assert!(matches!(outcome, ConfinedRemoval::Removed { .. }));
        assert!(!t.root.join("candidate").exists());
    } else {
        assert_eq!(calls, 1);
        assert_eq!(outcome, ConfinedRemoval::Unsupported);
        assert!(t.root.join("candidate/a.txt").is_file());
    }
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_symlink_swapped_in_for_the_candidate_is_refused() {
        let t = tree();
        let identity = reviewed(&t.root, "candidate");
        std::fs::rename(t.root.join("candidate"), t.root.join("moved")).expect("rename");
        symlink(&t.outside, t.root.join("candidate")).expect("symlink");
        assert!(matches!(
            remove(&identity, &mut ok).expect("remove"),
            ConfinedRemoval::Changed { .. }
        ));
        assert!(t.outside.join("precious").is_file());
        assert!(t.root.join("candidate").is_symlink());
    }

    #[test]
    fn a_symlinked_candidate_is_never_reviewed() {
        let t = tree();
        symlink(&t.outside, t.root.join("link")).expect("symlink");
        assert!(inspect(&t.root, Path::new("link"), &mut ok).is_err());
        assert!(inspect(&t.root, Path::new("link/precious"), &mut ok).is_err());
    }

    #[test]
    fn a_symlink_on_the_way_to_the_candidate_is_refused() {
        let t = tree();
        let identity = reviewed(&t.root, "candidate/nested/deeper");
        // Replace an intermediate directory with a link to a look-alike tree
        // outside the root.
        std::fs::create_dir_all(t.outside.join("nested/deeper")).expect("mkdir");
        std::fs::write(t.outside.join("nested/deeper/b.bin"), b"outside").expect("write");
        std::fs::rename(t.root.join("candidate"), t.root.join("moved")).expect("rename");
        symlink(&t.outside, t.root.join("candidate")).expect("symlink");
        assert!(matches!(
            remove(&identity, &mut ok).expect("remove"),
            ConfinedRemoval::Changed { .. }
        ));
        assert!(t.outside.join("nested/deeper/b.bin").is_file());
    }

    #[test]
    fn a_replaced_root_is_refused() {
        let t = tree();
        let identity = reviewed(&t.root, "candidate");
        let moved = t.root.with_file_name("owned-moved");
        std::fs::rename(&t.root, &moved).expect("rename");
        std::fs::create_dir_all(t.root.join("candidate")).expect("mkdir");
        std::fs::write(t.root.join("candidate/other"), b"other").expect("write");
        assert!(matches!(
            remove(&identity, &mut ok).expect("remove"),
            ConfinedRemoval::Changed { .. }
        ));
        assert!(t.root.join("candidate/other").is_file());
        assert!(moved.join("candidate/a.txt").is_file());
    }

    #[test]
    fn a_symlinked_root_is_refused() {
        let t = tree();
        let identity = reviewed(&t.root, "candidate");
        let moved = t.root.with_file_name("owned-moved");
        std::fs::rename(&t.root, &moved).expect("rename");
        symlink(&moved, &t.root).expect("symlink");
        assert!(remove(&identity, &mut ok).is_err());
        assert!(moved.join("candidate/a.txt").is_file());
    }

    #[test]
    fn links_inside_the_tree_are_unlinked_not_followed() {
        let t = tree();
        symlink(&t.outside, t.root.join("candidate/escape")).expect("symlink");
        symlink(
            t.outside.join("precious"),
            t.root.join("candidate/nested/file-link"),
        )
        .expect("symlink");
        std::fs::hard_link(
            t.outside.join("precious"),
            t.root.join("candidate/hard-link"),
        )
        .expect("hard link");
        let identity = reviewed(&t.root, "candidate");
        assert!(matches!(
            remove(&identity, &mut ok).expect("remove"),
            ConfinedRemoval::Removed { .. }
        ));
        assert!(!t.root.join("candidate").exists());
        assert_eq!(
            std::fs::read(t.outside.join("precious")).expect("read"),
            b"keep me"
        );
    }

    #[test]
    fn hard_links_are_measured_once() {
        let t = tree();
        std::fs::hard_link(
            t.root.join("candidate/nested/deeper/b.bin"),
            t.root.join("candidate/second-name"),
        )
        .expect("hard link");
        let once = inspect(&t.root, Path::new("candidate/nested"), &mut ok)
            .expect("inspect")
            .expect("exists")
            .bytes;
        let both = inspect(&t.root, Path::new("candidate"), &mut ok)
            .expect("inspect")
            .expect("exists")
            .bytes;
        assert!(both < once * 2, "{both} counts the file twice ({once})");
    }
}
