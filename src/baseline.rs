//! Finding the baseline of a run: the nearest state in the history of the
//! working tree on which a package's tests passed.

// Not wired into the runner yet.
#![allow(dead_code)]

use anyhow::Result;
use gix::revision::walk::Sorting;
use gix::traverse::commit::simple::CommitTimeOrder;
use gix::{ObjectId, Repository};
use std::collections::{HashMap, HashSet};

/// How many commits to go back at most.
pub const LIMIT: usize = 10_000;

/// A tree on which the tests of a package passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Baseline {
    pub tree: ObjectId,
    /// The commit the tree was found on. `None` if it is the tree of the
    /// working tree as it is now.
    pub commit: Option<ObjectId>,
    /// Commits between `HEAD` and the commit: 0 for `HEAD` itself.
    pub distance: usize,
}

/// For each of `packages`, the nearest tree on which it passed: the working
/// tree as it is, or else the tree of the closest commit, going back from
/// `HEAD` through at most `limit` commits. `tested` holds the packages that
/// passed, by the hash of the tree. Packages without a baseline are left out.
pub fn find(
    repo: &Repository,
    worktree: ObjectId,
    tested: &HashMap<String, HashSet<String>>,
    packages: &[&str],
    limit: usize,
) -> Result<HashMap<String, Baseline>> {
    let mut found: HashMap<String, Baseline> = HashMap::new();
    let mut check = |baseline: Baseline| {
        if let Some(passed) = tested.get(&baseline.tree.to_string()) {
            for package in packages.iter().filter(|package| passed.contains(**package)) {
                found.entry(package.to_string()).or_insert(baseline);
            }
        }
        found.len() == packages.len()
    };
    // Nothing to look for, or everything passed on exactly this state.
    if packages.is_empty()
        || tested.is_empty()
        || check(Baseline { tree: worktree, commit: None, distance: 0 })
        || repo.head()?.is_unborn()
    {
        return Ok(found);
    }
    let walk = repo
        .rev_walk([repo.head_id()?.detach()])
        .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
        .all()?;
    for (distance, info) in walk.take(limit).enumerate() {
        let info = info?;
        let tree = info.object()?.tree_id()?.detach();
        if check(Baseline { tree, commit: Some(info.id), distance }) {
            break;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::Repo;
    use crate::tree::{open, worktree_tree};

    /// What was tested, kept the way the database returns it.
    #[derive(Default)]
    struct Tested(HashMap<String, HashSet<String>>);

    impl Tested {
        fn add(&mut self, tree: &str, packages: &[&str]) {
            let entry = self.0.entry(tree.to_string()).or_default();
            entry.extend(packages.iter().map(|package| package.to_string()));
        }
    }

    /// Commit a change to `file`, return (commit, tree).
    fn commit(repo: &Repo, file: &str, content: &str) -> (String, String) {
        repo.write(file, content);
        repo.commit();
        (repo.git(&["rev-parse", "HEAD"]), repo.git(&["rev-parse", "HEAD^{tree}"]))
    }

    fn find_in(repo: &Repo, tested: &Tested, packages: &[&str]) -> HashMap<String, Baseline> {
        find_within(repo, tested, packages, LIMIT)
    }

    fn find_within(
        repo: &Repo,
        tested: &Tested,
        packages: &[&str],
        limit: usize,
    ) -> HashMap<String, Baseline> {
        let git = open(&repo.0).unwrap();
        let worktree = worktree_tree(&git).unwrap();
        find(&git, worktree, &tested.0, packages, limit).unwrap()
    }

    /// The baseline of `package` as (commit, tree, distance).
    fn summary(
        found: &HashMap<String, Baseline>,
        package: &str,
    ) -> (Option<String>, String, usize) {
        let baseline = found[package];
        (baseline.commit.map(|id| id.to_string()), baseline.tree.to_string(), baseline.distance)
    }

    #[test]
    fn nothing_tested_gives_no_baseline() {
        let repo = Repo::with_files();
        assert!(find_in(&repo, &Tested::default(), &["core"]).is_empty());
    }

    #[test]
    fn the_nearest_tested_commit_wins() {
        let repo = Repo::with_files();
        let (_, first) = commit(&repo, "a.txt", "1\n");
        let (second_commit, second) = commit(&repo, "a.txt", "2\n");
        commit(&repo, "a.txt", "3\n");
        commit(&repo, "a.txt", "4\n");
        let mut tested = Tested::default();
        tested.add(&first, &["core"]);
        tested.add(&second, &["core"]);
        let found = find_in(&repo, &tested, &["core"]);
        assert_eq!(summary(&found, "core"), (Some(second_commit), second, 2));
    }

    #[test]
    fn head_is_a_baseline_for_a_dirty_working_tree() {
        let repo = Repo::with_files();
        let (head, tree) = commit(&repo, "a.txt", "1\n");
        let mut tested = Tested::default();
        tested.add(&tree, &["core"]);
        repo.write("a.txt", "dirty\n");
        let found = find_in(&repo, &tested, &["core"]);
        assert_eq!(summary(&found, "core"), (Some(head), tree, 0));
    }

    #[test]
    fn the_working_tree_itself_comes_first() {
        let repo = Repo::with_files();
        let (_, head) = commit(&repo, "a.txt", "1\n");
        repo.write("a.txt", "dirty\n");
        let dirty = worktree_tree(&open(&repo.0).unwrap()).unwrap().to_string();
        let mut tested = Tested::default();
        tested.add(&head, &["core"]);
        tested.add(&dirty, &["core"]);
        let found = find_in(&repo, &tested, &["core"]);
        assert_eq!(summary(&found, "core"), (None, dirty, 0));
    }

    #[test]
    fn a_tested_dirty_tree_is_found_once_it_is_committed() {
        let repo = Repo::with_files();
        repo.write("a.txt", "tested before the commit\n");
        let dirty = worktree_tree(&open(&repo.0).unwrap()).unwrap().to_string();
        let mut tested = Tested::default();
        tested.add(&dirty, &["core"]);
        repo.commit();
        let committed = repo.git(&["rev-parse", "HEAD"]);
        commit(&repo, "a.txt", "later\n");
        let found = find_in(&repo, &tested, &["core"]);
        assert_eq!(summary(&found, "core"), (Some(committed), dirty, 1));
    }

    #[test]
    fn a_tested_dirty_tree_that_was_never_committed_is_not_found() {
        let repo = Repo::with_files();
        repo.write("a.txt", "tested\n");
        let dirty = worktree_tree(&open(&repo.0).unwrap()).unwrap().to_string();
        let mut tested = Tested::default();
        tested.add(&dirty, &["core"]);
        repo.write("a.txt", "changed again\n");
        assert!(find_in(&repo, &tested, &["core"]).is_empty());
    }

    #[test]
    fn each_package_has_its_own_baseline() {
        let repo = Repo::with_files();
        let (old_commit, old) = commit(&repo, "a.txt", "1\n");
        let (new_commit, new) = commit(&repo, "a.txt", "2\n");
        commit(&repo, "a.txt", "3\n");
        let mut tested = Tested::default();
        tested.add(&old, &["core", "app"]);
        tested.add(&new, &["app"]);
        let found = find_in(&repo, &tested, &["core", "app", "never"]);
        assert_eq!(found.len(), 2);
        assert_eq!(summary(&found, "core"), (Some(old_commit), old, 2));
        assert_eq!(summary(&found, "app"), (Some(new_commit), new, 1));
    }

    #[test]
    fn only_packages_that_were_asked_for_are_returned() {
        let repo = Repo::with_files();
        let (_, tree) = commit(&repo, "a.txt", "1\n");
        let mut tested = Tested::default();
        tested.add(&tree, &["core", "app"]);
        let found = find_in(&repo, &tested, &["app"]);
        assert_eq!(found.keys().collect::<Vec<_>>(), ["app"]);
        assert!(find_in(&repo, &tested, &[]).is_empty());
    }

    #[test]
    fn the_walk_stops_at_the_limit() {
        let repo = Repo::with_files();
        let (_, tree) = commit(&repo, "a.txt", "1\n");
        commit(&repo, "a.txt", "2\n");
        commit(&repo, "a.txt", "3\n");
        let mut tested = Tested::default();
        tested.add(&tree, &["core"]);
        // The tested commit is the third one from `HEAD`.
        assert!(find_within(&repo, &tested, &["core"], 2).is_empty());
        assert_eq!(find_within(&repo, &tested, &["core"], 3).len(), 1);
    }

    #[test]
    fn a_commit_on_another_branch_is_not_a_baseline() {
        let repo = Repo::with_files();
        repo.git(&["checkout", "--quiet", "-b", "other"]);
        let (_, other) = commit(&repo, "other.txt", "1\n");
        repo.git(&["checkout", "--quiet", "-"]);
        commit(&repo, "a.txt", "1\n");
        let mut tested = Tested::default();
        tested.add(&other, &["core"]);
        assert!(find_in(&repo, &tested, &["core"]).is_empty());
    }

    #[test]
    fn a_merged_branch_is_part_of_the_history() {
        let repo = Repo::with_files();
        repo.git(&["checkout", "--quiet", "-b", "other"]);
        let (other_commit, other) = commit(&repo, "other.txt", "1\n");
        repo.git(&["checkout", "--quiet", "-"]);
        commit(&repo, "a.txt", "1\n");
        repo.git(&["merge", "--quiet", "--no-ff", "-m", "merge", "other"]);
        let mut tested = Tested::default();
        tested.add(&other, &["core"]);
        let found = find_in(&repo, &tested, &["core"]);
        let (commit, tree, _) = summary(&found, "core");
        assert_eq!((commit, tree), (Some(other_commit), other));
    }

    #[test]
    fn the_same_tree_on_another_commit_counts() {
        let repo = Repo::with_files();
        let (_, tree) = commit(&repo, "a.txt", "1\n");
        let mut tested = Tested::default();
        tested.add(&tree, &["core"]);
        // The same content under a new commit, as after `git commit --amend`.
        repo.git(&["commit", "--quiet", "--amend", "-m", "reworded"]);
        let amended = repo.git(&["rev-parse", "HEAD"]);
        repo.write("a.txt", "dirty\n");
        let found = find_in(&repo, &tested, &["core"]);
        assert_eq!(summary(&found, "core"), (Some(amended), tree, 0));
    }

    #[test]
    fn before_the_first_commit() {
        let repo = Repo::new();
        repo.write("a.txt", "1\n");
        let mut tested = Tested::default();
        tested.add("4b825dc642cb6eb9a060e54bf8d69288fbee4904", &["core"]);
        assert!(find_in(&repo, &tested, &["core"]).is_empty());
        let dirty = worktree_tree(&open(&repo.0).unwrap()).unwrap().to_string();
        tested.add(&dirty, &["core"]);
        assert_eq!(summary(&find_in(&repo, &tested, &["core"]), "core"), (None, dirty, 0));
    }
}
