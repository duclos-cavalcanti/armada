//! The `git` worktree driver — reclaims a finished ticket's local worktree (+ its branch) at reap,
//! and berths each lookout in a review clone. Single surface: `git`. A *ticket's* worktree is
//! the dispatcher's `/fleet-berth` skill; here it's only torn down. A *review* clone (a detached
//! copy of an MR's head under `review/`, beside the checkout, with a git of its own) is cut and
//! struck here, one per lookout. Runs from the project checkout — the main checkout that owns the
//! worktrees.

use crate::proc::OutputWithin;
use anyhow::{anyhow, ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct GitWorktrees {
    project: String,
}

impl GitWorktrees {
    pub fn new(project: impl Into<String>) -> Self {
        Self { project: project.into() }
    }

    /// Preflight: the project checkout exists, is a git work tree, has an `origin` remote, and knows
    /// origin's default branch.
    pub fn preflight(&self) -> Result<String> {
        ensure!(
            Path::new(&self.project).is_dir(),
            "no project checkout at {p} — clone it once: git clone <remote> {p}",
            p = self.project
        );
        crate::preflight::cli("git", &["-C", &self.project, "rev-parse", "--is-inside-work-tree"])?;
        let origin = crate::preflight::cli("git", &["-C", &self.project, "remote", "get-url", "origin"])?;
        Ok(format!("{} (origin {origin}) · default {}", self.project, self.default_branch()?))
    }

    /// origin's default branch as a fork ref (`origin/main`), read from the clone's `origin/HEAD` —
    /// recorded by `git clone` and shared by every ticket worktree, so no forge call is needed.
    pub fn default_branch(&self) -> Result<String> {
        crate::preflight::cli("git", &["-C", &self.project, "symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
            .map_err(|_| {
                anyhow!("origin's default branch is unknown — set it: git -C {} remote set-head origin -a", self.project)
            })
    }

    /// Remove the worktree at `path` and delete its local branch. NEVER `--force`: a dirty worktree
    /// (uncommitted work) makes git refuse — we'd rather keep it and log than nuke unsaved changes.
    /// The branch delete is best-effort (the worktree is already gone; a leftover ref is cheap).
    pub fn remove(&self, path: &str) -> Result<()> {
        self.remove_with(path, false)
    }

    /// Remove the worktree at `path` and its local branch, unsaved work and all: a recalled ticket's
    /// work is forgotten on purpose. What was pushed stays on the forge.
    pub fn discard(&self, path: &str) -> Result<()> {
        self.remove_with(path, true)
    }

    fn remove_with(&self, path: &str, force: bool) -> Result<()> {
        let branch = current_branch(path); // read before we remove it

        let mut args = vec!["-C", self.project.as_str(), "worktree", "remove"];
        if force {
            args.push("--force");
        }
        let out = Command::new("git").args(&args).arg(path).output_within(crate::proc::GIT)?;
        ensure!(
            out.status.success(),
            "git worktree remove {path} failed: {}",
            crate::preflight::one_line(&out.stderr)
        );

        if let Some(b) = branch {
            let _ = Command::new("git").args(["-C", &self.project, "branch", "-D", &b]).output_within(crate::proc::GIT);
        }
        Ok(())
    }

    /// Where a review clone's pushes go: nowhere, so a lookout can't push a branch of anyone's.
    pub const NO_PUSH: &'static str = "a-lookout-never-pushes";

    /// The folder the lookouts' review clones live in: `review/`, beside the checkout.
    pub fn reviews(&self) -> PathBuf {
        Path::new(&self.project).parent().unwrap_or(Path::new(".")).join("review")
    }

    /// Berth a lookout: fetch the MR's head and its target into the checkout, then cut `review/<iid>`:
    /// a repository of its own that borrows the checkout's objects, detached at the head, its base
    /// (`origin/<target>`) current and its origin the forge to fetch from, never to push to, with the
    /// checkout's shared caches linked in. Nothing the lookout does to its git reaches the checkout's. A stale one (a lookout that
    /// died) is struck first — a new head brings a new lookout, never a reused tree.
    pub fn cut_review(&self, iid: i64, fetch_ref: &str, target: &str, head_sha: &str) -> Result<String> {
        let path = self.reviews().join(iid.to_string());
        self.strike_review(&path)?;
        std::fs::create_dir_all(self.reviews())?;
        let base = format!("refs/remotes/origin/{target}");
        self.git(&["fetch", "--quiet", "--no-tags", "origin", fetch_ref, &format!("+refs/heads/{target}:{base}")])?;
        let base_sha = crate::preflight::cli("git", &["-C", &self.project, "rev-parse", &base])?;
        let url = crate::preflight::cli("git", &["-C", &self.project, "remote", "get-url", "origin"])?;
        let objects = Path::new(&self.project).join(".git/objects").canonicalize()?;
        let p = path.to_string_lossy();
        git_in(&self.reviews(), &["init", "--quiet", &p])?;
        std::fs::write(path.join(".git/objects/info/alternates"), format!("{}\n", objects.display()))?;
        git_in(&path, &["remote", "add", "origin", &url])?;
        git_in(&path, &["remote", "set-url", "--push", "origin", Self::NO_PUSH])?;
        git_in(&path, &["update-ref", &base, &base_sha])?;
        git_in(&path, &["checkout", "--quiet", "--detach", head_sha])?;
        link_shared_caches(Path::new(&self.project), &path);
        Ok(p.into_owned())
    }

    /// Strike a review clone: it's disposable, a lookout's test run and all. Only ever under
    /// `review/` — a path anywhere else is left alone. The prune clears the entry of a berth cut as a
    /// worktree, before review clones.
    pub fn strike_review(&self, path: &Path) -> Result<()> {
        if path.parent() != Some(self.reviews().as_path()) {
            return Ok(());
        }
        if path.exists() {
            std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
        }
        self.git(&["worktree", "prune"])
    }

    /// Strike every review clone no live lookout is berthed in (`live`: their paths) — the ones
    /// left behind while fleetd was down.
    pub fn sweep_reviews(&self, live: &[String]) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(self.reviews()) else { return Ok(()) };
        // Berths are folders: a stray file someone left in review/ is no berth, and never stops the sweep.
        for path in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            if !live.iter().any(|l| Path::new(l) == path) {
                self.strike_review(&path)?;
            }
        }
        Ok(())
    }

    pub fn lay_up(&self, branch: &str, iid: i64, push_option: Option<&str>) -> Result<String> {
        let kept = format!("recalled/{iid}/{branch}");
        let tracking = format!("refs/remotes/origin/{branch}");
        self.git(&["fetch", "--quiet", "--no-tags", "origin", &format!("+refs/heads/{branch}:{tracking}")])?;
        let (keep, drop) = (format!("{tracking}:refs/heads/{kept}"), format!(":refs/heads/{branch}"));
        let mut push = vec!["push", "--quiet", "--atomic"];
        if let Some(option) = push_option {
            push.extend(["-o", option]);
        }
        push.extend(["origin", keep.as_str(), drop.as_str()]);
        self.git(&push)?;
        let _ = self.git(&["update-ref", "-d", &tracking]);
        Ok(kept)
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        git_in(Path::new(&self.project), args)
    }
}

fn git_in(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output_within(crate::proc::GIT)?;
    ensure!(out.status.success(), "git {} failed: {}", args.join(" "), crate::preflight::one_line(&out.stderr));
    Ok(())
}

/// Link the checkout's shared caches into a fresh berth, as `/fleet-berth` does for a ticket's:
/// the dirs the target repo declares in `.claude/settings.json` (`worktree.symlinkDirectories`), so
/// a review doesn't cold-build. Best-effort: a cache the checkout hasn't built yet is skipped.
fn link_shared_caches(checkout: &Path, worktree: &Path) {
    let Ok(settings) = std::fs::read_to_string(checkout.join(".claude/settings.json")) else { return };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&settings) else { return };
    let dirs = json.pointer("/worktree/symlinkDirectories").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    for rel in dirs.iter().filter_map(|d| d.as_str()) {
        let (src, dst) = (checkout.join(rel), worktree.join(rel));
        if src.exists() && !dst.exists() {
            let _ = dst.parent().map(std::fs::create_dir_all);
            let _ = std::os::unix::fs::symlink(&src, &dst);
        }
    }
}

/// The branch checked out in the worktree at `path`; `None` if detached, or not a git work tree.
pub fn current_branch(path: &str) -> Option<String> {
    Command::new("git")
        .args(["-C", path, "branch", "--show-current"])
        .output_within(crate::proc::GIT)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|b| !b.is_empty())
}

/// The commit checked out in the worktree at `path`; `None` if not a git work tree.
pub fn head(path: &str) -> Option<String> {
    Command::new("git")
        .args(["-C", path, "rev-parse", "HEAD"])
        .output_within(crate::proc::GIT)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(dir).args(args).output().unwrap().status.success(), "git {args:?}");
    }

    #[test]
    fn default_branch_reads_origin_head_or_says_how_to_set_it() {
        let dir = std::env::temp_dir().join(format!("fleetd-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        let wt = GitWorktrees::new(dir.to_string_lossy());

        let e = wt.default_branch().unwrap_err().to_string();
        assert!(e.contains("remote set-head origin -a"), "{e}");

        git(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        assert_eq!(wt.default_branch().unwrap(), "origin/main");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_laid_up_branch_moves_to_recalled_on_origin_and_frees_its_name() {
        let (dir, project, sha) = fixture::checkout("lay-up", &[]);
        git(Path::new(&project), &["push", "-q", "origin", "HEAD:refs/heads/feature/PROJ-1-x"]);
        let wt = GitWorktrees::new(&project);

        git(&dir.join("origin.git"), &["config", "receive.advertisePushOptions", "true"]);
        assert_eq!(wt.lay_up("feature/PROJ-1-x", 7, Some("ci.skip")).unwrap(), "recalled/7/feature/PROJ-1-x");
        let heads = Command::new("git").arg("-C").arg(dir.join("origin.git")).args(["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"]).output().unwrap();
        let heads = String::from_utf8_lossy(&heads.stdout);
        assert!(heads.contains(&format!("refs/heads/recalled/7/feature/PROJ-1-x {sha}")), "{heads}");
        assert!(!heads.contains("refs/heads/feature/"), "{heads}");
        assert!(wt.lay_up("feature/PROJ-1-x", 7, None).is_err(), "nothing left to lay up");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_review_clone_fetches_from_the_forge_and_can_push_nowhere() {
        let (dir, project, sha) = fixture::checkout("no-push", &[1]);
        let berth = GitWorktrees::new(&project).cut_review(1, "pull/1/head", "master", &sha).unwrap();
        let url = |push: bool| {
            let mut args = vec!["remote", "get-url"];
            if push {
                args.push("--push");
            }
            args.push("origin");
            String::from_utf8(Command::new("git").arg("-C").arg(&berth).args(&args).output().unwrap().stdout).unwrap()
        };
        assert!(url(false).trim().ends_with("origin.git"), "fetches from the forge: {}", url(false));
        assert_eq!(url(true).trim(), GitWorktrees::NO_PUSH);
        let push = Command::new("git").arg("-C").arg(&berth).args(["push", "-q", "origin", "HEAD:refs/heads/x"]).output().unwrap();
        assert!(!push.status.success(), "a push goes nowhere");
        let heads = Command::new("git").arg("-C").arg(dir.join("origin.git")).args(["for-each-ref", "refs/heads/x"]).output().unwrap();
        assert!(heads.stdout.is_empty(), "the forge's branches untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sweep_strikes_the_berths_no_live_lookout_holds_and_nothing_outside_review() {
        let (dir, project, sha) = fixture::checkout("sweep", &[1, 2]);
        let wt = GitWorktrees::new(&project);
        let one = wt.cut_review(1, "pull/1/head", "master", &sha).unwrap();
        let two = wt.cut_review(2, "pull/2/head", "master", &sha).unwrap();
        assert_eq!(Path::new(&two), dir.join("review/2"));
        let stray = dir.join("review/0-notes");
        std::fs::write(&stray, "a cog's scratch").unwrap();

        wt.sweep_reviews(std::slice::from_ref(&one)).unwrap();
        assert!(Path::new(&one).exists(), "a live lookout keeps its berth");
        assert!(!Path::new(&two).exists(), "an orphan is struck");
        assert!(stray.exists(), "a stray file is left, and the sweep goes on past it");

        wt.strike_review(Path::new(&project)).unwrap();
        assert!(Path::new(&project).exists(), "never a path outside review/");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A real project for the berth tests: a checkout (`<dir>/master`) with a shared `target/` cache
/// declared, whose bare origin carries `pull/<iid>/head` for each iid — what a lookout's berth
/// fetches. Returns the project folder, the checkout, and the heads' SHA.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::PathBuf;
    use std::process::Command;

    pub(crate) fn checkout(tag: &str, iids: &[i64]) -> (PathBuf, String, String) {
        let dir = std::env::temp_dir().join(format!("fleetd-berth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let master = dir.join("master");
        std::fs::create_dir_all(master.join(".claude")).unwrap();
        std::fs::create_dir_all(master.join("target")).unwrap();
        std::fs::write(master.join(".claude/settings.json"), r#"{"worktree":{"symlinkDirectories":["target"]}}"#).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let origin = dir.join("origin.git");
        git(&["init", "-q", "--bare", "origin.git"]);
        git(&["-C", "master", "init", "-q", "-b", "master"]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
        git(&[&["-C", "master"], &id[..], &["commit", "-q", "--allow-empty", "-m", "head"]].concat());
        git(&["-C", "master", "remote", "add", "origin", &origin.to_string_lossy()]);
        git(&["-C", "master", "push", "-q", "origin", "HEAD:refs/heads/master"]); // the target a review fetches
        git(&["-C", "master", "fetch", "-q", "origin"]);
        git(&["-C", "master", "remote", "set-head", "origin", "master"]); // as a clone has it
        for iid in iids {
            git(&["-C", "master", "push", "-q", "origin", &format!("HEAD:refs/pull/{iid}/head")]);
        }
        let sha = git(&["-C", "master", "rev-parse", "HEAD"]);
        (dir, master.to_string_lossy().into_owned(), sha)
    }
}
