//! The state of a git checkout as a tree hash, the same one git would give a
//! commit of that state. Computed in memory: nothing is written to the
//! repository, and the index is not touched.
//!
//! Only the trees on the way to a changed file are loaded and hashed again.
//! Every other tree keeps the hash it has in the checked out commit.

use anyhow::{Context, Result};
use gix::bstr::{BString, ByteSlice};
use gix::objs::tree::{Entry, EntryKind, EntryMode};
use gix::objs::{Kind, Tree, WriteTo};
use gix::status::{Submodule, UntrackedFiles, tree_index::TrackRenames};
use gix::submodule::config::Ignore;
use gix::{ObjectId, Repository};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// What differs from a tree, as a tree of its own.
#[derive(Debug, PartialEq, Eq)]
pub enum Dirty {
    /// A file or symlink with this content.
    File { mode: EntryMode, id: ObjectId },
    /// Nothing is here any more.
    Deleted,
    /// A directory with changes inside, by name.
    Dir(BTreeMap<BString, Dirty>),
}

impl Dirty {
    /// Record `change` at `path`, a path with `/` between its parts.
    pub fn insert(&mut self, path: &[u8], change: Dirty) {
        // Where a directory became a file, its old files are reported as
        // deleted. The file says as much.
        if matches!(self, Dirty::File { .. }) && change == Dirty::Deleted {
            return;
        }
        // Something below this is there, so this is a directory now,
        // whatever it was before.
        if !matches!(self, Dirty::Dir(_)) {
            *self = Dirty::Dir(BTreeMap::new());
        }
        let Dirty::Dir(children) = self else { unreachable!() };
        match path.find_byte(b'/') {
            Some(slash) => children
                .entry(path[..slash].into())
                .or_insert_with(|| Dirty::Dir(BTreeMap::new()))
                .insert(&path[slash + 1..], change),
            None => {
                // A file that became a directory is reported as deleted,
                // next to the files that are now below it. Those win.
                let directory = matches!(children.get(path.as_bstr()), Some(Dirty::Dir(_)));
                if !(directory && change == Dirty::Deleted) {
                    children.insert(path.into(), change);
                }
            }
        }
    }
}

/// The repository that `dir` is in.
pub fn open(dir: &Path) -> Result<Repository> {
    Ok(gix::discover(dir)?)
}

/// The git directory of the repository. All of its worktrees share it, so
/// it names the project wherever it is checked out.
pub fn gitroot(repo: &Repository) -> Result<PathBuf> {
    Ok(repo.common_dir().canonicalize()?)
}

/// The root of the working tree.
pub fn root(repo: &Repository) -> Result<&Path> {
    repo.workdir().context("the repository has no working tree")
}

/// The tree of the commit that is checked out. The empty tree before the first commit.
pub fn head_tree(repo: &Repository) -> Result<ObjectId> {
    Ok(repo.head_tree_id_or_empty()?.detach())
}

/// What is at `path` in the working tree, as git would store it.
fn worktree_change(repo: &Repository, path: &Path) -> Result<Dirty> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(Dirty::Deleted);
    };
    let blob = |data: &[u8]| gix::objs::compute_hash(repo.object_hash(), Kind::Blob, data);
    if metadata.is_symlink() {
        let target = std::fs::read_link(path)?;
        let id = blob(target.as_os_str().as_bytes())?;
        Ok(Dirty::File { mode: EntryKind::Link.into(), id })
    } else if metadata.is_file() {
        // Git only keeps whether the owner may execute the file.
        let executable = metadata.permissions().mode() & 0o100 != 0;
        let kind = if executable { EntryKind::BlobExecutable } else { EntryKind::Blob };
        let id = blob(&std::fs::read(path)?)?;
        Ok(Dirty::File { mode: kind.into(), id })
    } else {
        // A directory where a file was. Its files are reported one by one.
        Ok(Dirty::Deleted)
    }
}

/// Everything in the working tree that differs from the checked out commit,
/// staged or not, with every untracked file that is not ignored.
pub fn dirty(repo: &Repository) -> Result<Dirty> {
    let root = root(repo)?;
    let status = repo
        .status(gix::progress::Discard)?
        .untracked_files(UntrackedFiles::Files)
        .index_worktree_rewrites(None)
        .tree_index_track_renames(TrackRenames::Disabled)
        // A submodule stays at the commit that is recorded for it.
        .index_worktree_submodules(Submodule::Given { ignore: Ignore::All, check_dirty: false });
    let mut dirty = Dirty::Dir(BTreeMap::new());
    for item in status.into_iter(None)? {
        // How it changed does not matter: the working tree says what is there now.
        let item = item?;
        let path = item.location();
        let change = worktree_change(repo, &root.join(gix::path::from_bstr(path)?))?;
        dirty.insert(path, change);
    }
    Ok(dirty)
}

/// The changes below a directory, by name.
type Changes = BTreeMap<BString, Dirty>;

/// A directory: a stored tree, changes on top of it, or both. A tree
/// without entries is not stored, so `None` stands for it.
type Dir<'a> = (Option<ObjectId>, Option<&'a Changes>);

/// An entry of a directory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Node<'a> {
    /// A file, symlink or submodule.
    Leaf {
        mode: EntryMode,
        id: ObjectId,
    },
    Dir(Dir<'a>),
}

/// The entries of a directory, with its changes applied one level deep:
/// a directory with changes inside is returned as such.
fn level<'a>(repo: &Repository, (tree, dirty): Dir<'a>) -> Result<BTreeMap<BString, Node<'a>>> {
    let mut nodes = BTreeMap::new();
    if let Some(id) = tree.filter(|id| !id.is_empty_tree()) {
        for entry in repo.find_tree(id)?.decode()?.entries {
            let node = if entry.mode.is_tree() {
                Node::Dir((Some(entry.oid.into()), None))
            } else {
                Node::Leaf { mode: entry.mode, id: entry.oid.into() }
            };
            nodes.insert(BString::from(entry.filename), node);
        }
    }
    for (name, change) in dirty.into_iter().flatten() {
        match change {
            Dirty::File { mode, id } => {
                nodes.insert(name.clone(), Node::Leaf { mode: *mode, id: *id });
            }
            Dirty::Deleted => {
                // A submodule is a directory in the working tree, which
                // looks like nothing to us. Keep what is recorded.
                let submodule =
                    matches!(nodes.get(name), Some(Node::Leaf { mode, .. }) if mode.is_commit());
                if !submodule {
                    nodes.remove(name);
                }
            }
            Dirty::Dir(children) => {
                // Changes below something that was not a directory start from nothing.
                let before = match nodes.get(name) {
                    Some(Node::Dir((id, _))) => *id,
                    _ => None,
                };
                nodes.insert(name.clone(), Node::Dir((before, Some(children))));
            }
        }
    }
    Ok(nodes)
}

/// The hash of `tree` with the changes in `dirty` applied. `None` stands
/// for a tree without entries, which git does not store, both as `tree` and
/// as the result.
pub fn rebuild(
    repo: &Repository,
    tree: Option<ObjectId>,
    dirty: &Changes,
) -> Result<Option<ObjectId>> {
    let tree = tree.filter(|id| !id.is_empty_tree());
    if dirty.is_empty() {
        return Ok(tree);
    }
    let mut entries = Vec::new();
    for (filename, node) in level(repo, (tree, Some(dirty)))? {
        let (mode, oid) = match node {
            Node::Leaf { mode, id } => (mode, Some(id)),
            Node::Dir((id, None)) => (EntryKind::Tree.into(), id),
            Node::Dir((id, Some(children))) => {
                (EntryKind::Tree.into(), rebuild(repo, id, children)?)
            }
        };
        // A directory with nothing left in it is not recorded.
        if let Some(oid) = oid {
            entries.push(Entry { mode, filename, oid });
        }
    }
    if entries.is_empty() {
        return Ok(None);
    }
    // Git's order: by name, with a directory sorted as if its name ended in a slash.
    entries.sort();
    let mut content = Vec::new();
    Tree { entries }.write_to(&mut content)?;
    Ok(Some(gix::objs::compute_hash(repo.object_hash(), Kind::Tree, &content)?))
}

/// What `node` is as a file and as a directory, one of them at most.
fn split<'a>(node: Option<&Node<'a>>) -> (Option<(EntryMode, ObjectId)>, Option<Dir<'a>>) {
    match node.copied() {
        Some(Node::Leaf { mode, id }) => (Some((mode, id)), None),
        Some(Node::Dir(dir)) => (None, Some(dir)),
        None => (None, None),
    }
}

/// Whether the working tree, given as the tree of `HEAD` with `dirty` on
/// top, has a file at `path`. A file that git ignores is not in it.
pub fn contains(repo: &Repository, head: ObjectId, dirty: &Dirty, path: &[u8]) -> Result<bool> {
    let Dirty::Dir(dirty) = dirty else { unreachable!("the root is a directory") };
    let mut dir: Dir = (Some(head), Some(dirty));
    let mut names = path.split(|byte| *byte == b'/').peekable();
    while let Some(name) = names.next() {
        match level(repo, dir)?.get(name.as_bstr()) {
            Some(Node::Leaf { .. }) => return Ok(names.peek().is_none()),
            Some(Node::Dir(inner)) => dir = *inner,
            None => return Ok(false),
        }
    }
    Ok(false)
}

/// Add to `changed` the path of every file that differs between two directories.
fn compare(
    repo: &Repository,
    old: Dir,
    new: Dir,
    prefix: &BString,
    changed: &mut BTreeSet<BString>,
) -> Result<()> {
    // The same stored tree on both sides: nothing below it differs, and
    // nothing below it is loaded.
    if old.1.is_none() && new.1.is_none() && old.0 == new.0 {
        return Ok(());
    }
    let old = level(repo, old)?;
    let new = level(repo, new)?;
    let names: BTreeSet<&BString> = old.keys().chain(new.keys()).collect();
    for name in names {
        let mut path = prefix.clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        // On each side there is a file, a directory or nothing.
        let (old_file, old_dir) = split(old.get(name));
        let (new_file, new_dir) = split(new.get(name));
        if old_file != new_file {
            changed.insert(path.clone());
        }
        if old_dir.is_some() || new_dir.is_some() {
            let nothing = (None, None);
            compare(repo, old_dir.unwrap_or(nothing), new_dir.unwrap_or(nothing), &path, changed)?;
        }
    }
    Ok(())
}

/// The path of every file that differs between the tree `baseline` and the
/// working tree, given as the tree of `HEAD` with `dirty` on top: changed,
/// added or removed. Paths are from the root of the repository.
pub fn changed(
    repo: &Repository,
    baseline: ObjectId,
    head: ObjectId,
    dirty: &Dirty,
) -> Result<BTreeSet<BString>> {
    let Dirty::Dir(dirty) = dirty else { unreachable!("the root is a directory") };
    let mut changed = BTreeSet::new();
    let new = (Some(head), Some(dirty).filter(|dirty| !dirty.is_empty()));
    compare(repo, (Some(baseline), None), new, &BString::default(), &mut changed)?;
    Ok(changed)
}

/// The tree hash of the working tree: the one that `git add --all` and a
/// commit would record.
#[cfg(test)]
pub fn worktree_tree(repo: &Repository) -> Result<ObjectId> {
    let Dirty::Dir(dirty) = dirty(repo)? else { unreachable!("the root is a directory") };
    let tree = rebuild(repo, Some(head_tree(repo)?), &dirty)?;
    Ok(tree.unwrap_or_else(|| ObjectId::empty_tree(repo.object_hash())))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A repository to test against, removed when dropped.
    pub(crate) struct Repo(pub(crate) PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Repo {
        pub(crate) fn new() -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let name =
                format!("tree-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp").join(name);
            std::fs::create_dir_all(&path).unwrap();
            let repo = Repo(path);
            repo.git(&["init", "--quiet"]);
            repo
        }

        pub(crate) fn command(&self) -> Command {
            let mut command = Command::new("git");
            command
                .current_dir(&self.0)
                // Keep the settings of whoever runs the tests out of it.
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"]);
            command
        }

        pub(crate) fn git(&self, args: &[&str]) -> String {
            let output = self.command().args(args).output().unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        }

        pub(crate) fn write(&self, path: &str, content: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        pub(crate) fn commit(&self) {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "--allow-empty", "-m", "commit"]);
        }

        /// The tree git itself records for the working tree, built in an
        /// index of its own so that the real one stays as the test left it.
        pub(crate) fn expected(&self) -> String {
            let index = self.0.join(".git/test-index");
            let _ = std::fs::remove_file(&index);
            let run = |args: &[&str]| {
                let output =
                    self.command().env("GIT_INDEX_FILE", &index).args(args).output().unwrap();
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                String::from_utf8(output.stdout).unwrap().trim().to_string()
            };
            run(&["add", "--all"]);
            run(&["write-tree"])
        }

        pub(crate) fn actual(&self) -> String {
            worktree_tree(&open(&self.0).unwrap()).unwrap().to_string()
        }

        /// A repository with a few committed files in nested directories.
        pub(crate) fn with_files() -> Self {
            let repo = Repo::new();
            repo.write("Cargo.toml", "[package]\n");
            repo.write("src/lib.rs", "pub fn one() {}\n");
            repo.write("src/nested/deep/mod.rs", "// deep\n");
            repo.write("tests/it.rs", "#[test]\nfn it() {}\n");
            repo.commit();
            repo
        }
    }

    #[test]
    fn empty_tree() {
        // The well-known hash of the empty tree.
        let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let repo = Repo::new();
        assert_eq!(repo.actual(), empty);
    }

    #[test]
    fn before_the_first_commit() {
        let repo = Repo::new();
        repo.write("a.txt", "a\n");
        repo.write("dir/b.txt", "b\n");
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn clean_tree_is_the_tree_of_head() {
        let repo = Repo::with_files();
        let head = repo.git(&["rev-parse", "HEAD^{tree}"]);
        assert_eq!(head_tree(&open(&repo.0).unwrap()).unwrap().to_string(), head);
        assert_eq!(repo.actual(), head);
    }

    #[test]
    fn modified_file() {
        let repo = Repo::with_files();
        let head = repo.actual();
        repo.write("src/nested/deep/mod.rs", "// changed\n");
        assert_ne!(repo.actual(), head);
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn staged_and_unstaged_changes() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn staged() {}\n");
        repo.write("new.rs", "// staged\n");
        repo.git(&["add", "--all"]);
        repo.write("src/lib.rs", "pub fn unstaged() {}\n");
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn untracked_file() {
        let repo = Repo::with_files();
        repo.write("src/new.rs", "// new\n");
        repo.write("fresh/dir/file.txt", "new\n");
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn ignored_file_does_not_count() {
        let repo = Repo::with_files();
        repo.write(".gitignore", "target/\n");
        repo.commit();
        let head = repo.actual();
        repo.write("target/debug/build.log", "noise\n");
        assert_eq!(repo.actual(), head);
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn deleted_file() {
        let repo = Repo::with_files();
        std::fs::remove_file(repo.0.join("tests/it.rs")).unwrap();
        assert_eq!(repo.actual(), repo.expected());
        // Staging the deletion changes nothing.
        repo.git(&["rm", "--quiet", "--cached", "tests/it.rs"]);
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn deleted_directory() {
        let repo = Repo::with_files();
        std::fs::remove_dir_all(repo.0.join("src/nested")).unwrap();
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn reverting_a_change_gives_the_old_hash() {
        let repo = Repo::with_files();
        let head = repo.actual();
        repo.write("src/lib.rs", "pub fn changed() {}\n");
        assert_ne!(repo.actual(), head);
        repo.write("src/lib.rs", "pub fn one() {}\n");
        assert_eq!(repo.actual(), head);
    }

    #[test]
    fn committing_the_working_tree_keeps_the_hash() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn changed() {}\n");
        repo.write("src/more.rs", "// more\n");
        std::fs::remove_file(repo.0.join("tests/it.rs")).unwrap();
        let dirty = repo.actual();
        repo.commit();
        assert_eq!(repo.git(&["rev-parse", "HEAD^{tree}"]), dirty);
        assert_eq!(repo.actual(), dirty);
    }

    #[test]
    fn executable_file() {
        let repo = Repo::with_files();
        repo.write("run.sh", "#!/bin/sh\n");
        let plain = repo.actual();
        let script = repo.0.join("run.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(repo.actual(), plain);
        assert_eq!(repo.actual(), repo.expected());
        // Also when git already knows the file.
        repo.commit();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(repo.actual(), plain);
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn symlink() {
        let repo = Repo::with_files();
        std::os::unix::fs::symlink("src/lib.rs", repo.0.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", repo.0.join("dangling")).unwrap();
        std::os::unix::fs::symlink("src", repo.0.join("to-dir")).unwrap();
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn file_and_directory_swap_places() {
        let repo = Repo::with_files();
        // A file becomes a directory.
        std::fs::remove_file(repo.0.join("Cargo.toml")).unwrap();
        repo.write("Cargo.toml/inner.txt", "inner\n");
        // A directory becomes a file.
        std::fs::remove_dir_all(repo.0.join("tests")).unwrap();
        repo.write("tests", "a file now\n");
        assert_eq!(repo.actual(), repo.expected());
        repo.git(&["add", "--all"]);
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn directories_sort_as_if_they_ended_in_a_slash() {
        // By plain name the order is `a`, `a-b`, `a.b`. Git puts the
        // directory `a` last, because `a/` sorts after both.
        let repo = Repo::new();
        repo.write("a/file", "1\n");
        repo.write("a-b", "2\n");
        repo.write("a.b", "3\n");
        repo.write("a0", "4\n");
        assert_eq!(repo.actual(), repo.expected());
    }

    #[test]
    fn unusual_file_names() {
        let repo = Repo::with_files();
        repo.write("with space.txt", "1\n");
        repo.write("tab\there.txt", "2\n");
        repo.write("ünïcödé/naïve.txt", "3\n");
        repo.write("quote\"and'.txt", "4\n");
        assert_eq!(repo.actual(), repo.expected());
        repo.commit();
        assert_eq!(repo.actual(), repo.git(&["rev-parse", "HEAD^{tree}"]));
    }

    #[test]
    fn nested_repository_is_left_out() {
        let repo = Repo::with_files();
        let head = repo.actual();
        std::fs::create_dir_all(repo.0.join("vendor/other")).unwrap();
        let init = repo.command().args(["init", "--quiet", "vendor/other"]).status().unwrap();
        assert!(init.success());
        repo.write("vendor/other/file.txt", "theirs\n");
        assert_eq!(repo.actual(), head);
    }

    #[test]
    fn toplevel_from_a_subdirectory() {
        let repo = Repo::with_files();
        let found = open(&repo.0.join("src/nested")).unwrap();
        let top = root(&found).unwrap();
        assert_eq!(top.canonicalize().unwrap(), repo.0.canonicalize().unwrap());
    }

    #[test]
    fn worktrees_share_the_gitroot() {
        let repo = Repo::with_files();
        let other = repo.0.with_extension("worktree");
        repo.git(&["worktree", "add", "--quiet", other.to_str().unwrap()]);
        let main = gitroot(&open(&repo.0).unwrap()).unwrap();
        let linked = gitroot(&open(&other.join("src")).unwrap()).unwrap();
        // The path of a file in the repository is the same in both.
        let manifest = |root: &Path| {
            let repo = open(root).unwrap();
            crate::context::cargoroot(&repo, &root.join("Cargo.toml")).unwrap()
        };
        assert_eq!(manifest(&repo.0), "Cargo.toml");
        assert_eq!(manifest(&other), "Cargo.toml");
        std::fs::remove_dir_all(&other).unwrap();
        assert_eq!(main, linked);
        assert_eq!(main, repo.0.join(".git").canonicalize().unwrap());
    }

    #[test]
    fn outside_a_repository() {
        assert!(open(Path::new("/")).is_err());
    }

    fn blob(content: &str) -> Dirty {
        let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, content.as_bytes());
        Dirty::File { mode: EntryKind::Blob.into(), id: id.unwrap() }
    }

    /// `rebuild` on the tree of `HEAD` with the given changes.
    fn rebuilt(repo: &Repo, changes: Vec<(&str, Dirty)>) -> String {
        let mut dirty = Dirty::Dir(BTreeMap::new());
        for (path, change) in changes {
            dirty.insert(path.as_bytes(), change);
        }
        let Dirty::Dir(dirty) = dirty else { unreachable!() };
        let git = open(&repo.0).unwrap();
        let tree = rebuild(&git, Some(head_tree(&git).unwrap()), &dirty).unwrap();
        tree.unwrap_or_else(|| ObjectId::empty_tree(gix::hash::Kind::Sha1)).to_string()
    }

    #[test]
    fn rebuild_without_changes_keeps_the_tree() {
        let repo = Repo::with_files();
        assert_eq!(rebuilt(&repo, vec![]), repo.git(&["rev-parse", "HEAD^{tree}"]));
    }

    #[test]
    fn rebuild_applies_changes_without_looking_at_the_working_tree() {
        let repo = Repo::with_files();
        let changes = vec![
            ("src/lib.rs", blob("pub fn changed() {}\n")),
            ("src/nested/deep/more.rs", blob("// more\n")),
            ("brand/new/file.txt", blob("new\n")),
            ("tests/it.rs", Dirty::Deleted),
            ("not/there.txt", Dirty::Deleted),
        ];
        let hash = rebuilt(&repo, changes);
        // Nothing was written yet. Now make the same changes for real.
        repo.write("src/lib.rs", "pub fn changed() {}\n");
        repo.write("src/nested/deep/more.rs", "// more\n");
        repo.write("brand/new/file.txt", "new\n");
        std::fs::remove_file(repo.0.join("tests/it.rs")).unwrap();
        assert_eq!(hash, repo.expected());
    }

    #[test]
    fn rebuild_drops_a_directory_that_becomes_empty() {
        let repo = Repo::with_files();
        let hash = rebuilt(&repo, vec![("src/nested/deep/mod.rs", Dirty::Deleted)]);
        std::fs::remove_dir_all(repo.0.join("src/nested")).unwrap();
        assert_eq!(hash, repo.expected());
    }

    #[test]
    fn rebuild_to_nothing_is_the_empty_tree() {
        let repo = Repo::new();
        repo.write("dir/only.txt", "1\n");
        repo.commit();
        let hash = rebuilt(&repo, vec![("dir/only.txt", Dirty::Deleted)]);
        assert_eq!(hash, "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    }

    #[test]
    fn rebuild_does_not_load_trees_without_changes() {
        let repo = Repo::with_files();
        // Remove the object of the `tests` tree. A change elsewhere must
        // still work, and a change inside it must fail.
        let tests = repo.git(&["rev-parse", "HEAD:tests"]);
        let object = repo.0.join(".git/objects").join(&tests[..2]).join(&tests[2..]);
        std::fs::remove_file(object).unwrap();
        let changes = vec![("src/lib.rs", blob("pub fn changed() {}\n"))];
        assert_ne!(rebuilt(&repo, changes), repo.git(&["rev-parse", "HEAD^{tree}"]));

        let mut dirty = Dirty::Dir(BTreeMap::new());
        dirty.insert(b"tests/it.rs", Dirty::Deleted);
        let Dirty::Dir(dirty) = dirty else { unreachable!() };
        let git = open(&repo.0).unwrap();
        assert!(rebuild(&git, Some(head_tree(&git).unwrap()), &dirty).is_err());
    }

    #[test]
    fn insert_keeps_a_file_over_deleted_files_below_it() {
        let mut one = Dirty::Dir(BTreeMap::new());
        one.insert(b"a", blob("a\n"));
        one.insert(b"a/b", Dirty::Deleted);
        let mut other = Dirty::Dir(BTreeMap::new());
        other.insert(b"a/b", Dirty::Deleted);
        other.insert(b"a", blob("a\n"));
        assert_eq!(one, other);
        let Dirty::Dir(children) = one else { unreachable!() };
        assert!(matches!(children.get(b"a".as_bstr()), Some(Dirty::File { .. })));
    }

    #[test]
    fn insert_keeps_a_directory_over_a_deleted_file() {
        let mut one = Dirty::Dir(BTreeMap::new());
        one.insert(b"a", Dirty::Deleted);
        one.insert(b"a/b", blob("b\n"));
        let mut other = Dirty::Dir(BTreeMap::new());
        other.insert(b"a/b", blob("b\n"));
        other.insert(b"a", Dirty::Deleted);
        assert_eq!(one, other);
        let Dirty::Dir(children) = one else { unreachable!() };
        assert!(matches!(children.get(b"a".as_bstr()), Some(Dirty::Dir(_))));
    }

    /// What `changed` reports against the commit `baseline`.
    fn changed_since(repo: &Repo, baseline: &str) -> Vec<String> {
        let git = open(&repo.0).unwrap();
        let baseline = ObjectId::from_hex(
            repo.git(&["rev-parse", &format!("{baseline}^{{tree}}")]).as_bytes(),
        );
        let paths =
            changed(&git, baseline.unwrap(), head_tree(&git).unwrap(), &dirty(&git).unwrap());
        paths.unwrap().into_iter().map(|path| path.to_string()).collect()
    }

    /// What git reports between the commit `baseline` and the tree it
    /// would record for the working tree.
    fn git_changed_since(repo: &Repo, baseline: &str) -> Vec<String> {
        let tree = repo.expected();
        let output = repo.git(&["diff", "--name-only", "--no-renames", "-z", baseline, &tree]);
        let mut paths: Vec<String> =
            output.split('\0').filter(|path| !path.is_empty()).map(String::from).collect();
        paths.sort();
        paths
    }

    #[test]
    fn contains_tracked_and_new_files_but_not_ignored_ones() {
        let repo = Repo::with_files();
        repo.write(".gitignore", "ignored/\n");
        repo.commit();
        repo.write("new/file.txt", "new\n");
        repo.write("ignored/Cargo.toml", "[package]\n");
        std::fs::remove_file(repo.0.join("tests/it.rs")).unwrap();
        let git = open(&repo.0).unwrap();
        let (head, dirty) = (head_tree(&git).unwrap(), dirty(&git).unwrap());
        let has = |path: &str| contains(&git, head, &dirty, path.as_bytes()).unwrap();
        assert!(has("Cargo.toml"));
        assert!(has("src/nested/deep/mod.rs"));
        assert!(has("new/file.txt"));
        assert!(!has("ignored/Cargo.toml"));
        assert!(!has("tests/it.rs"));
        assert!(!has("src"));
        assert!(!has("src/lib.rs/below"));
        assert!(!has("nowhere.txt"));
    }

    #[test]
    fn nothing_changed() {
        let repo = Repo::with_files();
        assert!(changed_since(&repo, "HEAD").is_empty());
    }

    #[test]
    fn changes_in_the_working_tree() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn changed() {}\n");
        repo.write("src/nested/new.rs", "// new\n");
        repo.write("docs/guide.md", "# Guide\n");
        std::fs::remove_file(repo.0.join("tests/it.rs")).unwrap();
        let expected = ["docs/guide.md", "src/lib.rs", "src/nested/new.rs", "tests/it.rs"];
        assert_eq!(changed_since(&repo, "HEAD"), expected);
        assert_eq!(changed_since(&repo, "HEAD"), git_changed_since(&repo, "HEAD"));
    }

    #[test]
    fn changes_in_commits_since_the_baseline() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn second() {}\n");
        repo.write("src/added.rs", "// added\n");
        repo.commit();
        std::fs::remove_dir_all(repo.0.join("src/nested")).unwrap();
        repo.commit();
        let expected = ["src/added.rs", "src/lib.rs", "src/nested/deep/mod.rs"];
        assert_eq!(changed_since(&repo, "HEAD~2"), expected);
        assert_eq!(changed_since(&repo, "HEAD~1"), ["src/nested/deep/mod.rs"]);
        assert!(changed_since(&repo, "HEAD").is_empty());
    }

    #[test]
    fn commits_and_the_working_tree_together() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn second() {}\n");
        repo.write("tests/more.rs", "// more\n");
        repo.commit();
        repo.write("Cargo.toml", "[package]\nname = \"x\"\n");
        repo.write("src/nested/deep/mod.rs", "// dirty\n");
        std::fs::remove_file(repo.0.join("tests/more.rs")).unwrap();
        let expected = ["Cargo.toml", "src/lib.rs", "src/nested/deep/mod.rs"];
        assert_eq!(changed_since(&repo, "HEAD~1"), expected);
        assert_eq!(changed_since(&repo, "HEAD~1"), git_changed_since(&repo, "HEAD~1"));
    }

    #[test]
    fn a_change_that_is_undone_is_no_change() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn second() {}\n");
        repo.commit();
        // Back to what the baseline has, without a commit.
        repo.write("src/lib.rs", "pub fn one() {}\n");
        assert!(changed_since(&repo, "HEAD~1").is_empty());
        assert_eq!(changed_since(&repo, "HEAD"), ["src/lib.rs"]);
    }

    #[test]
    fn a_mode_change_is_a_change() {
        let repo = Repo::with_files();
        repo.write("run.sh", "#!/bin/sh\n");
        repo.commit();
        let script = repo.0.join("run.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(changed_since(&repo, "HEAD"), ["run.sh"]);
    }

    #[test]
    fn file_and_directory_swap_places_between_trees() {
        let repo = Repo::with_files();
        std::fs::remove_file(repo.0.join("Cargo.toml")).unwrap();
        repo.write("Cargo.toml/inner.txt", "inner\n");
        std::fs::remove_dir_all(repo.0.join("src")).unwrap();
        repo.write("src", "a file now\n");
        let expected =
            ["Cargo.toml", "Cargo.toml/inner.txt", "src", "src/lib.rs", "src/nested/deep/mod.rs"];
        assert_eq!(changed_since(&repo, "HEAD"), expected);
        // The same when the swap is committed and the baseline is older.
        repo.commit();
        assert_eq!(changed_since(&repo, "HEAD~1"), expected);
        assert_eq!(changed_since(&repo, "HEAD~1"), git_changed_since(&repo, "HEAD~1"));
    }

    #[test]
    fn everything_is_new_against_the_empty_tree() {
        let repo = Repo::with_files();
        repo.write("untracked.txt", "1\n");
        let git = open(&repo.0).unwrap();
        let empty = ObjectId::empty_tree(gix::hash::Kind::Sha1);
        let paths = changed(&git, empty, head_tree(&git).unwrap(), &dirty(&git).unwrap()).unwrap();
        let expected =
            ["Cargo.toml", "src/lib.rs", "src/nested/deep/mod.rs", "tests/it.rs", "untracked.txt"];
        assert_eq!(paths.into_iter().map(|path| path.to_string()).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn changed_does_not_load_trees_that_are_the_same() {
        let repo = Repo::with_files();
        repo.write("src/lib.rs", "pub fn second() {}\n");
        repo.commit();
        // `tests` is the same tree in both commits. Without its object,
        // comparing them still works.
        let tests = repo.git(&["rev-parse", "HEAD:tests"]);
        let object = repo.0.join(".git/objects").join(&tests[..2]).join(&tests[2..]);
        std::fs::remove_file(object).unwrap();
        // The status needs every tree, so leave it out: nothing is dirty.
        let git = open(&repo.0).unwrap();
        let baseline = ObjectId::from_hex(repo.git(&["rev-parse", "HEAD~1^{tree}"]).as_bytes());
        let clean = Dirty::Dir(BTreeMap::new());
        let paths = changed(&git, baseline.unwrap(), head_tree(&git).unwrap(), &clean).unwrap();
        assert_eq!(paths.into_iter().collect::<Vec<_>>(), ["src/lib.rs"]);
    }
}
