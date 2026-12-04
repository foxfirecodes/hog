use std::os::unix::fs::symlink;

use tempfile::TempDir;

use super::*;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn fixture() -> TempDir {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    git(root, &["init", "--quiet"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("target")).unwrap();
    fs::write(root.join(".gitignore"), "target/\ntracked.log\n").unwrap();
    fs::write(root.join(".ignore"), "src/\n").unwrap();
    fs::write(root.join("src/.gitignore"), "generated*\n").unwrap();
    fs::write(root.join("src/handwritten.rs"), "hello").unwrap();
    fs::write(root.join("src/generated.rs"), "generated").unwrap();
    fs::write(root.join("target/build"), "build output").unwrap();
    fs::write(root.join("tracked.log"), "tracked even though ignored").unwrap();
    fs::write(root.join("gone"), "").unwrap();
    fs::write(root.join("swapped"), "").unwrap();
    git(
        root,
        &[
            "add",
            "-f",
            "--",
            ".gitignore",
            "tracked.log",
            "gone",
            "swapped",
        ],
    );
    fs::remove_file(root.join("gone")).unwrap();
    fs::remove_file(root.join("swapped")).unwrap();
    fs::create_dir(root.join("swapped")).unwrap();
    fs::write(root.join("swapped/child"), "new file").unwrap();
    repo
}

fn scan_tree(root: &Path, scope: Scope) -> Tree {
    let mut tree = Tree::new(scope);
    assert!(
        scan(root, scope, false, |changes, _| {
            tree.apply(changes.drain(..));
            ControlFlow::Continue(None)
        })
        .unwrap()
    );
    assert_eq!(tree.issues, 0, "{:?}", tree.first_issue);
    tree
}

#[test]
fn a_filesystem_walk_can_apply_ignore_rules_to_tracked_paths() {
    let repo = fixture();
    let all = scan_tree(repo.path(), Scope::All);
    let ignored = scan_tree(repo.path(), Scope::Ignore);
    for path in ["target/build", "src/generated.rs", "tracked.log"] {
        assert!(all.find(Path::new(path)).is_some(), "{path}");
        assert!(ignored.find(Path::new(path)).is_none(), "{path}");
    }
    for path in [".git", ".gitignore", "src/handwritten.rs"] {
        assert!(ignored.find(Path::new(path)).is_some(), "{path}");
    }
}

#[test]
fn git_scope_uses_git_membership_and_on_disk_sizes() {
    let repo = fixture();
    let root = repo.path();
    let raw_path = Path::new(OsStr::from_bytes(b"file\nwith-\xFF"));
    fs::write(root.join(raw_path), "hello").unwrap();
    let worktree = scan_tree(root, Scope::Git);
    for path in [".git", "gone", "target/build", "src/generated.rs"] {
        assert!(worktree.find(Path::new(path)).is_none(), "{path}");
    }
    for path in ["tracked.log", "src/handwritten.rs", "swapped/child"] {
        assert!(worktree.find(Path::new(path)).is_some(), "{path}");
    }
    assert_eq!(
        worktree.nodes[worktree.find(raw_path).unwrap()]
            .sizes
            .apparent,
        5
    );
    assert_eq!(
        worktree
            .nodes
            .iter()
            .filter(|node| node.name == "swapped")
            .count(),
        1
    );

    let tracked = scan_tree(root, Scope::Tracked);
    assert!(tracked.find(Path::new("tracked.log")).is_some());
    assert!(tracked.find(Path::new("swapped/child")).is_none());
    assert!(tracked.find(raw_path).is_none());

    let subtree = scan_tree(&root.join("src"), Scope::Git);
    assert!(subtree.find(Path::new("handwritten.rs")).is_some());
    assert!(subtree.find(Path::new("src")).is_none());
}

#[test]
fn allocated_totals_count_sparse_files_and_hard_links_by_disk_usage() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let sparse = fs::File::create(root.join("a")).unwrap();
    sparse.set_len(8 * 1024 * 1024).unwrap();
    fs::hard_link(root.join("a"), root.join("b")).unwrap();
    symlink(root, root.join("loop")).unwrap();
    let tree = scan_tree(root, Scope::All);
    let first = &tree.nodes[tree.find(Path::new("a")).unwrap()];
    let second = &tree.nodes[tree.find(Path::new("b")).unwrap()];
    let link = &tree.nodes[tree.find(Path::new("loop")).unwrap()];
    assert_eq!(first.sizes.apparent, 8 * 1024 * 1024);
    assert_eq!(
        first.sizes.allocated,
        u128::from(sparse.metadata().unwrap().blocks()) * 512
    );
    assert!(first.sizes.allocated < first.sizes.apparent);
    assert!(second.shared);
    assert_eq!(second.sizes.apparent, 0);
    assert_eq!(link.kind, Kind::Symlink);
    assert!(link.children.is_empty());
    assert_eq!(
        tree.nodes[ROOT].sizes.apparent,
        u128::from(root.metadata().unwrap().len()) + first.sizes.apparent + link.sizes.apparent,
    );
}

#[test]
fn a_superseded_scan_stops_at_the_next_checkpoint() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), "contents").unwrap();
    let mut checkpoints = 0;
    assert!(
        !scan(dir.path(), Scope::All, false, |_, _| {
            checkpoints += 1;
            ControlFlow::Break(())
        })
        .unwrap()
    );
    assert_eq!(checkpoints, 1);
}

#[test]
fn opening_a_branch_prioritizes_its_descendants_and_then_resumes_the_walk() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for folder in ["a/deep", "b/deep"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    fs::write(root.join("a/deep/link"), "shared").unwrap();
    fs::hard_link(root.join("a/deep/link"), root.join("b/deep/link")).unwrap();
    fs::write(root.join("b/deep/data"), "file contents").unwrap();
    let mut tree = Tree::new(Scope::All);
    let mut opened = false;
    let mut saw_preferred_finish = false;
    assert!(
        scan(root, Scope::All, false, |changes, _| {
            tree.apply(changes.drain(..));
            if let (Some(a), Some(b)) = (tree.find(Path::new("a")), tree.find(Path::new("b"))) {
                if !opened {
                    assert!(tree.nodes[a].loading() && tree.nodes[b].loading());
                    assert!(tree.nodes[a].children.is_empty() && tree.nodes[b].children.is_empty());
                    opened = true;
                    return ControlFlow::Continue(Some("b".into()));
                }
                if !tree.nodes[b].loading() && !saw_preferred_finish {
                    assert!(tree.nodes[a].loading() && tree.nodes[ROOT].loading());
                    assert!(tree.nodes[a].children.is_empty());
                    let link = tree.find(Path::new("b/deep/link")).unwrap();
                    assert_eq!(tree.nodes[link].sizes.apparent, 6);
                    assert!(tree.nodes[b].sizes.apparent > 13);
                    saw_preferred_finish = true;
                }
            }
            ControlFlow::Continue(None)
        })
        .unwrap()
    );
    assert!(opened && saw_preferred_finish);
    assert!(!tree.nodes[ROOT].loading());
    let earlier = tree.find(Path::new("a/deep/link")).unwrap();
    let later = tree.find(Path::new("b/deep/link")).unwrap();
    assert_eq!(tree.nodes[earlier].sizes.apparent, 6);
    assert_eq!(tree.nodes[later].sizes.apparent, 0);
    assert!(tree.nodes[later].shared);
}

#[test]
fn git_paths_do_not_follow_a_replaced_parent_directory() {
    let repo = TempDir::new().unwrap();
    let external = TempDir::new().unwrap();
    let root = repo.path();
    git(root, &["init", "--quiet"]);
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/payload"), "tracked").unwrap();
    git(root, &["add", "-f", "--", "dir/payload"]);
    fs::remove_file(root.join("dir/payload")).unwrap();
    fs::remove_dir(root.join("dir")).unwrap();
    fs::write(external.path().join("payload"), "outside scan root").unwrap();
    symlink(external.path(), root.join("dir")).unwrap();

    let tree = scan_tree(root, Scope::Git);
    assert!(tree.find(Path::new("dir/payload")).is_none());
    let symlink = tree.find(Path::new("dir")).unwrap();
    assert_eq!(tree.nodes[symlink].kind, Kind::Symlink);
}
