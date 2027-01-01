//! The files that tests use at run time. A library that is loaded into
//! every test records the paths it opens, lists, checks or runs, see
//! `preload/lib.rs`. They are inputs of the test's target, like the files
//! it is built from.

use crate::changed::READ;
use crate::inputs::{Inputs, LOCK, Roots, hashed, in_tree, normalize};
use anyhow::{Context as _, Result};
use gix::bstr::BStr;
use gix::index::entry::Mode;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The library, as `build.rs` built it. Empty where it is not supported.
const LIBRARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libsmartest_preload.so"));

/// What it takes to record the files a test uses.
pub struct Tracer {
    library: PathBuf,
    /// Only paths below this directory are recorded.
    root: PathBuf,
}

impl Tracer {
    /// Put the library into `dir`, unless it is there already. `None` if
    /// there is no library for this platform.
    pub fn new(dir: &Path, root: &Path) -> Result<Option<Self>> {
        if LIBRARY.is_empty() {
            return Ok(None);
        }
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(LIBRARY);
        let name = format!("libsmartest_preload-{:.16}.so", hasher.try_finalize()?.to_string());
        let library = dir.join(name);
        let present =
            std::fs::metadata(&library).is_ok_and(|file| file.len() == LIBRARY.len() as u64);
        if !present {
            std::fs::create_dir_all(dir)?;
            // Another run may be writing it at the same time: only a whole
            // file gets the name.
            let partial = dir.join(format!(".preload-{}", std::process::id()));
            std::fs::write(&partial, LIBRARY)
                .and_then(|()| std::fs::rename(&partial, &library))
                .with_context(|| format!("writing {}", library.display()))?;
        }
        Ok(Some(Tracer { library, root: root.to_path_buf() }))
    }

    /// Make `cmd` record what it uses in the file `trace`.
    pub fn apply(&self, cmd: &mut Command, trace: &Path) {
        let mut preload = self.library.clone().into_os_string();
        // The command does not inherit the environment, so this is all.
        let own = cmd.get_envs().find(|(name, _)| *name == "LD_PRELOAD");
        let existing = own.and_then(|(_, value)| value).map(|value| value.to_os_string());
        if let Some(existing) = existing.filter(|existing| !existing.is_empty()) {
            preload.push(":");
            preload.push(existing);
        }
        cmd.env("LD_PRELOAD", preload)
            .env("SMARTEST_TRACE", trace)
            .env("SMARTEST_TRACE_ROOT", &self.root);
    }
}

/// The recorded paths in `text` as paths in the repository. A directory
/// that was listed ends with a `/` and stands for everything below it.
pub fn parse(text: &str, roots: &Roots) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for line in text.lines() {
        let Some((kind, path)) = line.split_once(' ') else { continue };
        let path = normalize(Path::new(path));
        let Ok(path) = path.strip_prefix(&roots.repo) else { continue };
        let Some(path) = path.to_str() else { continue };
        match kind {
            "d" => paths.insert(format!("{path}/")),
            // The root itself is no file.
            "f" if !path.is_empty() => paths.insert(path.to_string()),
            _ => false,
        };
    }
    paths
}

/// Sort out where each path among `inputs` is, and store it accordingly:
///
/// - In the tree, as git tracks it or would: kept as it is. The tree hash
///   covers it.
/// - Beside the tree, as git ignores it or it is in a submodule or a
///   nested repository: stored with a digest of what is there now.
/// - In git's own directory or in the build directory `build`: dropped.
///
/// Among the files that tests used, those that a listed directory in the
/// tree stands for are dropped as well.
pub fn settle(repo: &gix::Repository, build: Option<&str>, inputs: Inputs) -> Result<Inputs> {
    let index = repo.index_or_empty()?;
    let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
    let mut stack = repo.excludes(&index, None, source)?;
    let workdir = repo.workdir().context("the repository has no working tree")?.to_path_buf();
    // An ignored directory hides all that is in it, so every directory on
    // the way is asked about, once.
    let mut ignored: HashMap<(String, bool), bool> = HashMap::new();
    let mut hidden = |path: &str, directory: bool| -> Result<bool> {
        let key = (path.to_string(), directory);
        if let Some(known) = ignored.get(&key) {
            return Ok(*known);
        }
        let mode = if directory { Mode::DIR } else { Mode::FILE };
        let excluded = stack.at_entry(BStr::new(path), Some(mode))?.is_excluded();
        ignored.insert(key, excluded);
        Ok(excluded)
    };
    // A submodule, checked out or not, or a repository of its own.
    let mut repositories: HashMap<String, bool> = HashMap::new();
    let mut repository = |path: &str| -> bool {
        *repositories.entry(path.to_string()).or_insert_with(|| {
            index.entry_by_path(BStr::new(path)).is_some_and(|entry| entry.mode == Mode::COMMIT)
                || workdir.join(path).join(".git").exists()
        })
    };
    // `Some(true)` for beside the tree, `Some(false)` for in it.
    let mut beside = |path: &str| -> Result<Option<bool>> {
        let directory = path.ends_with('/');
        let plain = path.trim_end_matches('/');
        if plain.is_empty() {
            return Ok(Some(false));
        }
        let within = |dir: &str| {
            plain == dir || plain.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
        };
        if plain.split('/').any(|part| part == ".git") || build.is_some_and(within) {
            return Ok(None);
        }
        let parents = || plain.match_indices('/').map(|(end, _)| &plain[..end]);
        if parents().chain([plain]).any(&mut repository) {
            return Ok(Some(true));
        }
        for parent in parents() {
            if hidden(parent, true)? {
                return Ok(Some(true));
            }
        }
        // A directory that was only checked is recorded like a file.
        let directory = directory || workdir.join(plain).is_dir();
        Ok(Some(hidden(plain, directory)?))
    };
    let mut settled = Inputs::new();
    for (group, paths) in inputs {
        if group == LOCK {
            settled.insert(group, paths);
            continue;
        }
        let mut tree = BTreeSet::new();
        let mut others = BTreeSet::new();
        for path in paths {
            if !in_tree(&path) {
                others.insert(path);
                continue;
            }
            match beside(&path)? {
                Some(true) => others.insert(hashed(&workdir, &path)),
                Some(false) => tree.insert(path),
                None => false,
            };
        }
        if group == READ {
            tree = minimal(tree);
        }
        tree.extend(others);
        settled.insert(group, tree);
    }
    Ok(settled)
}

/// `paths` without those that a listed directory among them stands for.
fn minimal(paths: BTreeSet<String>) -> BTreeSet<String> {
    let directories: Vec<&str> =
        paths.iter().map(String::as_str).filter(|path| path.ends_with('/')).collect();
    let covered = |path: &str| {
        directories.iter().any(|directory| {
            *directory != path
                && (*directory == "/" || path.starts_with(directory))
                // A directory is also checked before it is listed.
                || path == directory.trim_end_matches('/')
        })
    };
    paths.iter().filter(|path| !covered(path)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::Repo;

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    fn roots() -> Roots {
        Roots { workspace: "/repo/ws".into(), repo: "/repo".into() }
    }

    #[test]
    fn parse_makes_paths_relative_to_the_repository() {
        let text = "f /repo/ws/app/data.json\nd /repo/ws/app/tests/data\nf /etc/passwd\n\
                    f /repo/ws/app/../core/./schema.sql\nf /repo\nd /repo\nf /repository/x\n\
                    x /repo/unknown\nnonsense\n";
        assert_eq!(
            parse(text, &roots()),
            set(&["ws/app/data.json", "ws/app/tests/data/", "ws/core/schema.sql", "/"])
        );
    }

    #[test]
    fn minimal_drops_what_a_listed_directory_covers() {
        let paths = set(&["a/data/", "a/data", "a/data/x.json", "a/data/sub/", "a/database", "b"]);
        assert_eq!(minimal(paths), set(&["a/data/", "a/database", "b"]));
        assert_eq!(minimal(set(&["/", "a", "b/"])), set(&["/"]));
        assert_eq!(minimal(set(&[])), set(&[]));
    }

    #[test]
    fn settle_sorts_paths_by_where_they_are() {
        let repo = Repo::new();
        repo.write(
            ".gitignore",
            "target/
*.tmp
local/
",
        );
        repo.write("src/lib.rs", "");
        repo.write("data/a.json", "");
        repo.write("target/debug/app", "");
        repo.write("notes.tmp", "notes");
        repo.write("local/file", "file");
        repo.write("nested/.git/HEAD", "");
        repo.write("nested/file", "nested");
        repo.commit();
        // A submodule that is not checked out.
        let commit = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},vendor", commit.trim()),
        ]);
        let read = [
            "src/lib.rs",
            "src/missing.rs",
            "data/",
            "data/a.json",
            "target/debug/app",
            "target/",
            "notes.tmp",
            "gone.tmp",
            "local/file",
            "local/",
            "local",
            "nested/file",
            "vendor/chip.svd",
            ".git/HEAD",
            "nested/.git/HEAD",
        ];
        let own = ["src/lib.rs", "target/debug/build/out/generated.rs", "env:NAME=value"];
        let inputs = Inputs::from([
            (READ.to_string(), set(&read)),
            ("own".to_string(), set(&own)),
            (LOCK.to_string(), set(&["0123"])),
        ]);
        let settled = settle(&crate::tree::open(&repo.0).unwrap(), Some("target"), inputs).unwrap();
        let root = repo.0.as_path();
        let mut expected = set(&["src/lib.rs", "src/missing.rs", "data/"]);
        for path in ["notes.tmp", "local/file", "local/", "local", "nested/file"] {
            expected.insert(hashed(root, path));
        }
        expected.extend(set(&["hashed:none:gone.tmp", "hashed:none:vendor/chip.svd"]));
        assert_eq!(settled[READ], expected);
        assert_eq!(settled["own"], set(&["src/lib.rs", "env:NAME=value"]));
        assert_eq!(settled[LOCK], set(&["0123"]));
    }

    /// Run a program with the library loaded and return what it recorded.
    fn traced(dir: &Path, program: &str, args: &[&str]) -> BTreeSet<String> {
        let dir = dir.canonicalize().unwrap();
        let tracer = Tracer::new(&dir.join(".lib"), &dir).unwrap().expect("a library for tests");
        let trace = dir.join(".trace");
        let _ = std::fs::remove_file(&trace);
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&dir)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)));
        tracer.apply(&mut cmd, &trace);
        assert!(cmd.output().unwrap().status.success());
        let roots = Roots { workspace: dir.clone(), repo: dir };
        let mut paths = parse(&std::fs::read_to_string(trace).unwrap(), &roots);
        paths.retain(|path| !path.starts_with('.'));
        paths
    }

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn the_library_records_what_programs_use() {
        let repo = Repo::new();
        repo.write("a.txt", "a\n");
        repo.write("sub/b.txt", "b\n");
        repo.write("run.sh", "#!/bin/sh\ncat sub/b.txt\n");
        let dir = &repo.0;
        // Opened, also when it is not there, and not what is elsewhere.
        assert_eq!(traced(dir, "cat", &["a.txt", "/etc/hostname"]), set(&["a.txt"]));
        assert_eq!(traced(dir, "sh", &["-c", "cat missing.txt || true"]), set(&["missing.txt"]));
        // Listed.
        assert!(traced(dir, "ls", &["sub"]).contains("sub/"));
        // Checked.
        assert_eq!(traced(dir, "sh", &["-c", "test -e sub/c.txt || true"]), set(&["sub/c.txt"]));
        // Written: not an input.
        assert_eq!(traced(dir, "sh", &["-c", "echo x > out.txt"]), set(&[]));
        // Run, and what the program it runs uses.
        let run = traced(dir, "sh", &["run.sh"]);
        assert!(run.contains("run.sh") && run.contains("sub/b.txt"), "{run:?}");
    }

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn an_existing_preload_is_kept() {
        let repo = Repo::new();
        let tracer = Tracer::new(&repo.0.join(".lib"), &repo.0).unwrap().unwrap();
        let mut cmd = Command::new("true");
        cmd.env("LD_PRELOAD", "/other.so");
        tracer.apply(&mut cmd, Path::new("/trace"));
        let preload = cmd.get_envs().find(|(name, _)| *name == "LD_PRELOAD").unwrap().1.unwrap();
        let preload = preload.to_str().unwrap();
        assert!(
            preload.starts_with(repo.0.to_str().unwrap()) && preload.ends_with(".so:/other.so")
        );
    }
}
