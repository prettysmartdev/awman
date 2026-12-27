use super::*;
use crate::data::fs::work_tree::WorkTree;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};
use std::path::Path;

/// In each version of the format, Git reads the new data, and with the old data
/// the index is again byte for byte the one that Git has written.
#[test]
fn only_the_times_change() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::index_times::tests::only_the_times_change",
    ));
    for version in ["2", "3", "4"] {
        let mut builder = RepoBuilder::new(&s, &format!("v{version}"));
        for name in ["a", "dir/a", "dir/abcdefg", "dir/abcdefgh", "e", "marked"] {
            builder = builder.file(name, format!("{name}\n"));
        }
        let repo = builder.init();
        repo.git(&["update-index", "--index-version", version]);
        if version != "2" {
            // This needs the longer entries of version 3.
            repo.git(&["update-index", "--skip-worktree", "marked"]);
        }
        repo.git(&["update-index", "--assume-unchanged", "e"]);
        let index = std::fs::read(repo.path().join(".git/index")).unwrap();
        assert_eq!(index[7], version.as_bytes()[0] - b'0');
        assert!(!is_split(&index));

        let root = WorkTree::open(&repo.path().canonicalize().unwrap()).unwrap();
        let (mut there, mut back) = (Times::new(), Times::new());
        for name in ["dir/abcdefgh", "e", "marked"] {
            let old = root.stat_file(Path::new(name)).unwrap().unwrap();
            let mut new = old.clone();
            new.inode.as_mut().unwrap().changed.0 += 1000;
            new.modified = (77, 88);
            there.insert(name.into(), (old.clone(), new.clone()));
            back.insert(name.into(), (new, old));
        }
        let changed = record(&index, &there).unwrap();
        assert_eq!(record(&changed, &there).unwrap(), changed);
        assert!(record(&changed, &back).unwrap() == index, "{version}");

        std::fs::write(repo.path().join(".git/index"), &changed).unwrap();
        repo.git(&["fsck"]);
        let data = repo.git(&["ls-files", "--debug"]);
        assert_eq!(data.matches("mtime: 77:88").count(), 3, "{data}");
        assert!(repo.git(&["ls-files", "-v"]).contains("h e"));

        repo.git(&["update-index", "--split-index"]);
        let split = std::fs::read(repo.path().join(".git/index")).unwrap();
        assert!(is_split(&split));
    }
    assert!(record(b"", &Times::new()).is_none());
    assert!(record(b"DIRC\0\0\0\x05\0\0\0\0", &Times::new()).is_none());
    s.finish();
}

/// A number or a length that is too large is refused, not computed.
#[test]
fn numbers_out_of_range_are_refused() {
    let mut bytes = vec![0x80];
    bytes.extend([0xfe; 8]);
    bytes.push(0xff);
    bytes.push(0);
    assert_eq!(variable_number(&bytes, &mut 0), None);
    assert_eq!(variable_number(&[0x80, 0x00], &mut 0), Some(128));

    let mut short = b"DIRC".to_vec();
    short.extend([0, 0, 0, 2, 0, 0, 0, 0]);
    for more in 0..20 {
        short.push(0);
        assert!(!is_split(&short), "{more}");
    }
}
