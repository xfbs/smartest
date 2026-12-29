//! The state of a git checkout as a tree hash, the same one git would give a
//! commit of that state. Computed in memory: nothing is written to the
//! repository, and the index is not touched.
//!
//! Only the trees on the way to a changed file are loaded and hashed again.
//! Every other tree keeps the hash it has in the checked out commit.

// Not wired into the runner yet.
#![allow(dead_code)]

use anyhow::{Context, Result};
use gix::bstr::{BString, ByteSlice};
use gix::objs::tree::{Entry, EntryKind, EntryMode};
use gix::objs::{Kind, Tree, WriteTo};
use gix::status::{Submodule, UntrackedFiles, tree_index::TrackRenames};
use gix::submodule::config::Ignore;
use gix::{ObjectId, Repository};
use std::collections::BTreeMap;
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

/// The hash of `tree` with the changes in `dirty` applied. `None` stands
/// for a tree without entries, which git does not store, both as `tree` and
/// as the result.
pub fn rebuild(
    repo: &Repository,
    tree: Option<ObjectId>,
    dirty: &BTreeMap<BString, Dirty>,
) -> Result<Option<ObjectId>> {
    let tree = tree.filter(|id| !id.is_empty_tree());
    if dirty.is_empty() {
        return Ok(tree);
    }
    let mut entries: Vec<Entry> = match tree {
        Some(id) => Tree::from(repo.find_tree(id)?.decode()?).entries,
        None => Vec::new(),
    };
    for (name, change) in dirty {
        let position = entries.iter().position(|entry| entry.filename == *name);
        let replacement = match change {
            Dirty::File { mode, id } => Some((*mode, *id)),
            Dirty::Deleted => {
                // A submodule is a directory in the working tree, which
                // looks like nothing to us. Keep what is recorded.
                if position.is_some_and(|position| entries[position].mode.is_commit()) {
                    continue;
                }
                None
            }
            Dirty::Dir(children) => {
                // Changes below something that was not a directory start from nothing.
                let before = position
                    .map(|position| &entries[position])
                    .filter(|entry| entry.mode.is_tree())
                    .map(|entry| entry.oid);
                rebuild(repo, before, children)?.map(|id| (EntryKind::Tree.into(), id))
            }
        };
        match (position, replacement) {
            (Some(position), Some((mode, oid))) => {
                entries[position].mode = mode;
                entries[position].oid = oid;
            }
            (Some(position), None) => {
                entries.remove(position);
            }
            (None, Some((mode, oid))) => entries.push(Entry { mode, filename: name.clone(), oid }),
            (None, None) => {}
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

/// The tree hash of the working tree: the one that `git add --all` and a
/// commit would record.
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
}
