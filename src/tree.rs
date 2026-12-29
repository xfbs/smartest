//! The state of a git checkout as a tree hash, the same one git would give a
//! commit of that state. Computed in memory: nothing is written to the
//! repository, and the index is not touched.

// Not wired into the runner yet.
#![allow(dead_code)]

use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub type Hash = [u8; 20];

const MODE_FILE: u32 = 0o100644;
const MODE_EXECUTABLE: u32 = 0o100755;
const MODE_SYMLINK: u32 = 0o120000;
const MODE_TREE: u32 = 0o040000;

/// A file, symlink or submodule in a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub mode: u32,
    pub hash: Hash,
}

/// Every file of a tree, by its path from the root of the repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub files: BTreeMap<Vec<u8>, Entry>,
}

pub fn hex(hash: &Hash) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &[u8]) -> Result<Hash> {
    let text = std::str::from_utf8(text)?;
    if text.len() == 64 {
        bail!("repositories with SHA-256 object names are not supported");
    }
    if text.len() != 40 {
        bail!("not an object name: {text}");
    }
    let mut hash = Hash::default();
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * index..2 * index + 2], 16)?;
    }
    Ok(hash)
}

/// The hash of a git object of the given kind and size, with its content coming from `content`.
fn object(kind: &str, size: u64, mut content: impl Read) -> Result<Hash> {
    let mut hasher = Sha1::new();
    hasher.update(format!("{kind} {size}\0").as_bytes());
    let mut buffer = [0u8; 64 * 1024];
    let mut read = 0;
    loop {
        let count = content.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        read += count as u64;
    }
    if read != size {
        bail!("file changed while it was read");
    }
    Ok(hasher.finalize().into())
}

fn git(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git(root, args)?;
    if !output.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.stdout)
}

/// The root of the checkout that `dir` is in.
pub fn toplevel(dir: &Path) -> Result<PathBuf> {
    let stdout = git_stdout(dir, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(OsStr::from_bytes(stdout.trim_ascii_end())))
}

/// What is at `path` in the working tree, as git would store it. `None` if
/// there is nothing that git tracks: no file, or a directory.
fn worktree_entry(path: &Path) -> Result<Option<Entry>> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if metadata.is_symlink() {
        let target = std::fs::read_link(path)?;
        let target = target.as_os_str().as_bytes();
        let hash = object("blob", target.len() as u64, target)?;
        Ok(Some(Entry { mode: MODE_SYMLINK, hash }))
    } else if metadata.is_file() {
        let file = std::fs::File::open(path)?;
        // Git only keeps whether the owner may execute the file.
        let executable = metadata.permissions().mode() & 0o100 != 0;
        let mode = if executable { MODE_EXECUTABLE } else { MODE_FILE };
        Ok(Some(Entry { mode, hash: object("blob", metadata.len(), file)? }))
    } else {
        Ok(None)
    }
}

enum Node {
    File(Entry),
    Dir(BTreeMap<Vec<u8>, Node>),
}

impl Node {
    fn insert(&mut self, path: &[u8], entry: Entry) {
        let Node::Dir(children) = self else { return };
        match path.iter().position(|byte| *byte == b'/') {
            None => {
                children.insert(path.to_vec(), Node::File(entry));
            }
            Some(slash) => {
                let child = children
                    .entry(path[..slash].to_vec())
                    .or_insert_with(|| Node::Dir(BTreeMap::new()));
                // A file where a directory is needed cannot be in one tree.
                if matches!(child, Node::File(_)) {
                    *child = Node::Dir(BTreeMap::new());
                }
                child.insert(&path[slash + 1..], entry);
            }
        }
    }

    fn entry(&self) -> Entry {
        let children = match self {
            Node::File(entry) => return *entry,
            Node::Dir(children) => children,
        };
        // Git sorts the entries of a tree by name, with a directory sorted
        // as if its name ended in a slash.
        let mut entries: Vec<(Vec<u8>, &[u8], Entry)> = children
            .iter()
            .map(|(name, node)| {
                let mut key = name.clone();
                if matches!(node, Node::Dir(_)) {
                    key.push(b'/');
                }
                (key, name.as_slice(), node.entry())
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut content = Vec::new();
        for (_, name, entry) in entries {
            content.extend_from_slice(format!("{:o} ", entry.mode).as_bytes());
            content.extend_from_slice(name);
            content.push(0);
            content.extend_from_slice(&entry.hash);
        }
        let hash = object("tree", content.len() as u64, content.as_slice())
            .expect("reading from memory does not fail");
        Entry { mode: MODE_TREE, hash }
    }
}

impl Snapshot {
    /// The tree of the commit that is checked out. Empty before the first commit.
    pub fn head(root: &Path) -> Result<Self> {
        if !git(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?.status.success() {
            return Ok(Snapshot::default());
        }
        Self::commit(root, "HEAD")
    }

    /// The tree of a commit.
    pub fn commit(root: &Path, commit: &str) -> Result<Self> {
        let stdout = git_stdout(root, &["ls-tree", "-r", "-z", "--full-tree", commit])?;
        let mut files = BTreeMap::new();
        // Each record is `<mode> <type> <hash>\t<path>`.
        for record in stdout.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
            let tab =
                record.iter().position(|byte| *byte == b'\t').context("git ls-tree record")?;
            let mut fields = record[..tab].split(|byte| *byte == b' ');
            let mode = fields.next().context("git ls-tree mode")?;
            let mode = u32::from_str_radix(std::str::from_utf8(mode)?, 8)?;
            let hash = unhex(fields.nth(1).context("git ls-tree hash")?)?;
            files.insert(record[tab + 1..].to_vec(), Entry { mode, hash });
        }
        Ok(Snapshot { files })
    }

    /// The working tree: the checked out commit with every change on top,
    /// staged or not, and every untracked file that is not ignored. This is
    /// the tree that `git add --all` and a commit would record.
    pub fn worktree(root: &Path) -> Result<Self> {
        let mut snapshot = Self::head(root)?;
        let stdout = git_stdout(
            root,
            &["status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all"],
        )?;
        // Each record is `XY <path>`. What changed does not matter: the
        // working tree says what is there now.
        for record in stdout.split(|byte| *byte == 0).filter(|record| record.len() > 3) {
            let path = &record[3..];
            // An untracked directory is only listed as such when it is a
            // repository of its own, which `git add` does not descend into.
            if path.ends_with(b"/") {
                continue;
            }
            let file = root.join(OsStr::from_bytes(path));
            if file.is_dir() && !file.is_symlink() {
                // A submodule with changes inside, or a directory that took
                // the place of a file. Its files have records of their own.
                if snapshot.files.get(path).is_some_and(|entry| entry.mode & 0o170000 != 0o160000) {
                    snapshot.files.remove(path);
                }
                continue;
            }
            match worktree_entry(&file)? {
                Some(entry) => snapshot.files.insert(path.to_vec(), entry),
                None => snapshot.files.remove(path),
            };
        }
        Ok(snapshot)
    }

    /// The hash of the tree object that holds these files.
    pub fn tree_hash(&self) -> Hash {
        let mut root = Node::Dir(BTreeMap::new());
        for (path, entry) in &self.files {
            root.insert(path, *entry);
        }
        root.entry().hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A repository to test against, removed when dropped.
    struct Repo(PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Repo {
        fn new() -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let name =
                format!("tree-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp").join(name);
            std::fs::create_dir_all(&path).unwrap();
            let repo = Repo(path);
            repo.git(&["init", "--quiet"]);
            repo
        }

        fn command(&self) -> Command {
            let mut command = Command::new("git");
            command
                .current_dir(&self.0)
                // Keep the settings of whoever runs the tests out of it.
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"]);
            command
        }

        fn git(&self, args: &[&str]) -> String {
            let output = self.command().args(args).output().unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        fn commit(&self) {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "--allow-empty", "-m", "commit"]);
        }

        /// The tree git itself records for the working tree, built in an
        /// index of its own so that the real one stays as the test left it.
        fn expected(&self) -> String {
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

        fn actual(&self) -> String {
            hex(&Snapshot::worktree(&self.0).unwrap().tree_hash())
        }

        /// A repository with a few committed files in nested directories.
        fn with_files() -> Self {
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
    fn blob_hash_matches_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        let hash = object("blob", 6, &b"hello\n"[..]).unwrap();
        assert_eq!(hex(&hash), "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn empty_tree() {
        // The well-known hash of the empty tree.
        let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        assert_eq!(hex(&Snapshot::default().tree_hash()), empty);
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
        assert_eq!(hex(&Snapshot::head(&repo.0).unwrap().tree_hash()), head);
        assert_eq!(repo.actual(), head);
    }

    #[test]
    fn older_commit() {
        let repo = Repo::with_files();
        let first = repo.git(&["rev-parse", "HEAD^{tree}"]);
        repo.write("src/lib.rs", "pub fn two() {}\n");
        repo.commit();
        assert_eq!(hex(&Snapshot::commit(&repo.0, "HEAD~1").unwrap().tree_hash()), first);
        assert_ne!(repo.actual(), first);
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
        let top = toplevel(&repo.0.join("src/nested")).unwrap();
        assert_eq!(top.canonicalize().unwrap(), repo.0.canonicalize().unwrap());
    }

    #[test]
    fn outside_a_repository() {
        assert!(toplevel(Path::new("/")).is_err());
    }
}
