pub mod adapter;
pub mod cli_adapter;
pub mod in_memory;

pub use adapter::GitAdapter;
pub use cli_adapter::CliGitAdapter;
pub use in_memory::InMemoryGitAdapter;

use std::path::Path;
use std::process::Command;

use crate::error::{HimitsuError, Result};

/// Run a git command with the given arguments in the specified directory.
/// Returns the stdout on success, or an error with stderr on failure.
///
/// All invocations are forced into non-interactive mode and have commit/tag
/// signing disabled. Two interactions with the surrounding environment would
/// otherwise let himitsu hang indefinitely on what should be a fast operation:
///
///   * `commit.gpgsign = true` with an SSH signer (notably 1Password's
///     `op-ssh-sign`) opens a native biometric/password dialog on every
///     commit — including the silent auto-commits himitsu issues from `set`,
///     `init`, `rekey`, etc. We aren't asking the user to sign these on
///     their own behalf, so we strip signing for himitsu-spawned commits.
///   * Stalled SSH/HTTPS fetches can prompt for credentials over the TTY.
///     `GIT_TERMINAL_PROMPT=0` + an `echo` askpass make those fail fast
///     instead of blocking.
///
/// Git's advice for diverged branches is turned off as well: it recommends a
/// plain `git pull` or `git rebase`, which can drop or corrupt secrets.
fn git_command(args: &[&str], cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(["-c", "advice.diverging=false"])
        .args(["-c", "advice.pushUpdateRejected=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "echo");
    cmd
}

pub fn run(args: &[&str], cwd: &Path) -> Result<String> {
    let output = git_command(args, cwd)
        .output()
        .map_err(|e| HimitsuError::Git(format!("failed to execute git: {e}")))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(HimitsuError::Git(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )))
    }
}

/// Clone a repository into the destination directory.
pub fn clone(url: &str, dest: &Path) -> Result<String> {
    let dest_str = dest.to_string_lossy();
    let parent = dest.parent().unwrap_or(dest);
    std::fs::create_dir_all(parent)?;

    let output = Command::new("git")
        .args(["clone", url, &dest_str])
        .output()
        .map_err(|e| HimitsuError::Git(format!("failed to execute git clone: {e}")))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(HimitsuError::Git(format!(
            "git clone failed: {}",
            stderr.trim()
        )))
    }
}

/// Clone a repository in non-interactive mode (no SSH prompts, no terminal
/// password dialogs). Used for lazy cloning where a fast failure is preferred
/// over blocking indefinitely.
pub fn clone_noninteractive(url: &str, dest: &Path) -> Result<String> {
    let dest_str = dest.to_string_lossy();
    let parent = dest.parent().unwrap_or(dest);
    std::fs::create_dir_all(parent)?;

    let output = Command::new("git")
        .args(["clone", url, &dest_str])
        // Disable interactive prompts so the call fails fast instead of hanging.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "echo")
        .env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=3 -o ConnectionAttempts=1",
        )
        .output()
        .map_err(|e| HimitsuError::Git(format!("failed to execute git clone: {e}")))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(HimitsuError::Git(format!(
            "git clone failed: {}",
            stderr.trim()
        )))
    }
}

/// Stage all changes and commit with the given message.
pub fn commit(cwd: &Path, message: &str) -> Result<String> {
    run(&["add", "-A"], cwd)?;
    run(&["commit", "-m", message], cwd)
}

/// Push to the remote origin.
pub fn push(cwd: &Path) -> Result<String> {
    run(&["push", CHECK_SUBMODULES], cwd)
}

/// Makes a push fail if it has a submodule's commit that no remote of it has.
const CHECK_SUBMODULES: &str = "--recurse-submodules=check";

/// How many commits `range` spans.
pub fn count_commits(range: &str, cwd: &Path) -> Result<usize> {
    let count = run(&["rev-list", "--count", range, "--"], cwd)?;
    count
        .trim()
        .parse()
        .map_err(|_| HimitsuError::Git(format!("unexpected commit count: {}", count.trim())))
}

/// The commit at the tip of the local branch `branch`, or `None` if it has none.
pub fn branch_tip(branch: &str, cwd: &Path) -> Result<Option<String>> {
    tip(&format!("refs/heads/{branch}"), cwd)
}

/// The commit that the ref `name` is at, or `None` if there is no such ref.
fn tip(name: &str, cwd: &Path) -> Result<Option<String>> {
    // Unlike `rev-parse`, this fails only when Git cannot look, not when there
    // is nothing to find.
    let tip = run(&["for-each-ref", "--format=%(objectname)", name], cwd)?;
    Ok(tip.lines().next().map(str::to_string))
}

/// The ref that remembers what `branch` on origin was at. It is in full, because
/// for `origin/<branch>` Git first looks for a tag or a local branch of that name.
pub fn origin_ref(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// Fetch `branch` from origin and return the commit that it is at, or `None` if
/// origin is empty and has never had it, as far as this repo knows.
pub fn fetch_branch(branch: &str, cwd: &Path) -> Result<Option<String>> {
    let origin_ref = origin_ref(branch);
    let refspec = format!("+refs/heads/{branch}:{origin_ref}");
    if let Err(e) = run(&["fetch", "--quiet", "origin", &refspec], cwd) {
        // Without that branch on origin, this fails and the ref stays as it was.
        let branches = run(&["ls-remote", "--heads", "origin"], cwd)?;
        let name = format!("\trefs/heads/{branch}");
        let known = tip(&origin_ref, cwd)?;
        return match known {
            _ if branches.lines().any(|line| line.ends_with(&name)) => Err(e),
            None if branches.is_empty() => Ok(None),
            None => Err(HimitsuError::Git(format!(
                "origin has no branch named {branch}"
            ))),
            Some(_) => Err(HimitsuError::Git(format!(
                "origin no longer has a branch named {branch}; push it with git if it should"
            ))),
        };
    }
    tip(&origin_ref, cwd)
}

/// Push the current commit to `branch` on origin, if that is still at the commit
/// `last`, or if it is not there and `last` is `None`.
///
/// A plain push would bring back what origin has dropped since.
pub fn push_branch(branch: &str, last: Option<&str>, cwd: &Path) -> Result<()> {
    let head = run(&["rev-parse", "HEAD"], cwd)?;
    let head = head.trim();
    if let Some(last) = last {
        // The option below would let a push drop commits, if these were missing here.
        run(&["merge-base", "--is-ancestor", last, head], cwd)?;
    }
    let last = last.unwrap_or_default();
    let expected = format!("--force-with-lease=refs/heads/{branch}:{last}");
    let refspec = format!("{head}:refs/heads/{branch}");
    let args = ["push", CHECK_SUBMODULES, &expected, "origin", &refspec];
    run(&args, cwd)?;
    // So that a plain `git push` goes there too. The commits are there either way.
    let _ = run(&["branch", "--set-upstream-to", &origin_ref(branch)], cwd);
    Ok(())
}

/// Move the current branch, and the files, from the commit `from` to `to`.
///
/// Fails when the branch is no longer at `from`. `git reset` and
/// `git checkout -B` move it from wherever it is, which drops a commit made
/// after the caller looked.
pub fn move_branch(from: &str, to: &str, cwd: &Path) -> Result<()> {
    let switch_files = |from: &str, to: &str| run(&["read-tree", "-m", "-u", from, to], cwd);
    // `read-tree` takes a file with a new timestamp for a changed one.
    let _ = run(&["update-index", "-q", "--refresh"], cwd);
    switch_files(from, to)?;
    if run(&["update-ref", "HEAD", to, from], cwd).is_err() {
        switch_files(to, "HEAD")?;
        return Err(HimitsuError::Git(
            "something else was committed to the store meanwhile; try again".into(),
        ));
    }
    Ok(())
}

/// Fetch origin and update the working tree to the remote default branch.
///
/// Uses a normal fast-forward pull when an upstream is configured. For local
/// stores that were initialized before an upstream existed, falls back to
/// checking out `origin/HEAD` (or `origin/main`/`origin/master`) so adding an
/// existing store restores the files instead of leaving the checkout empty.
///
/// That fallback abandons whatever origin does not have, so it is refused unless
/// the store is still as himitsu created it.
pub fn pull_or_checkout_origin(cwd: &Path) -> Result<()> {
    run(&["fetch", "--quiet", "origin"], cwd)?;
    let pull = ["pull", "--ff-only", "--recurse-submodules", "origin"];
    if run(&pull, cwd).is_ok() {
        return Ok(());
    }

    let branch = origin_default_branch(cwd)?;
    let upstream = origin_ref(&branch);
    let tip = branch_tip(&branch, cwd)?;
    let current = run(&["branch", "--show-current"], cwd)?;
    let current = current.trim();
    let head = match current {
        "" => Some(run(&["rev-parse", "HEAD"], cwd)?.trim().to_string()),
        current => branch_tip(current, cwd)?,
    };
    // The branch that is checked out goes out of sight, and the default one moves.
    for commit in head.iter().chain(&tip) {
        ensure_nothing_unpushed(commit, &upstream, cwd)?;
    }

    if let Some(tip) = tip {
        if current != branch {
            run(&["checkout", &branch, "--"], cwd)?;
        }
        move_branch(&tip, &upstream, cwd)?;
        run(&["branch", "--set-upstream-to", &upstream], cwd)?;
    } else {
        run(&["checkout", "-b", &branch, &upstream], cwd)?;
    }
    let _ = run(&["submodule", "update", "--init", "--recursive"], cwd);
    Ok(())
}

/// Fail if `commit` holds anything that `upstream` lacks, other than the start of
/// a store that was created while its remote was out of reach.
fn ensure_nothing_unpushed(commit: &str, upstream: &str, cwd: &Path) -> Result<()> {
    let unpushed = count_commits(&format!("{upstream}..{commit}"), cwd)?;
    if unpushed == 0 {
        return Ok(());
    }
    let total = count_commits(commit, cwd)?;
    // One commit with its creator's public key, until the store is used. The
    // commit alone says nothing: himitsu also turns a folder that is not a git
    // repo into one, with a first commit that holds all of its secrets.
    let files = run(&["ls-tree", "-r", "--name-only", commit], cwd)?;
    if total == 1 && files.lines().eq([".himitsu/recipients/self.pub"]) {
        return Ok(());
    }

    let advice = if unpushed == total {
        "It was not created from origin, so the two cannot be combined. Move it elsewhere, \
         run `himitsu remote add` again and set the secrets that origin lacks."
    } else {
        "Run `himitsu sync` to deliver them."
    };
    Err(HimitsuError::NotPushed(format!(
        "{} has commits that are not on {}. {advice}",
        cwd.display(),
        upstream.trim_start_matches("refs/remotes/")
    )))
}

fn origin_default_branch(cwd: &Path) -> Result<String> {
    if let Ok(default) = run(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        cwd,
    ) && let Some(branch) = default.trim().strip_prefix("origin/")
        && !branch.is_empty()
    {
        return Ok(branch.to_string());
    }

    for branch in ["main", "master"] {
        if tip(&origin_ref(branch), cwd)?.is_some() {
            return Ok(branch.to_string());
        }
    }

    Err(HimitsuError::Git(
        "could not determine origin default branch".to_string(),
    ))
}

/// Get the git status (short form).
pub fn status(cwd: &Path) -> Result<String> {
    run(&["status", "--short"], cwd)
}

/// Initialize a new git repository.
pub fn init(cwd: &Path) -> Result<String> {
    run(&["init"], cwd)
}

/// Returns true when the repo at `cwd` has at least one named remote configured.
///
/// Used to detect the "commits go nowhere" failure mode where a local store
/// has accumulated commits but never had `origin` (or any remote) set up, so
/// `git push` silently fails on every mutation.
pub fn has_any_remote(cwd: &Path) -> bool {
    match run(&["remote"], cwd) {
        Ok(out) => out.lines().any(|l| !l.trim().is_empty()),
        Err(_) => false,
    }
}

/// Add a named remote pointing at `url`. Errors if the remote already exists.
pub fn add_remote(cwd: &Path, name: &str, url: &str) -> Result<String> {
    run(&["remote", "add", name, url], cwd)
}

/// List absolute paths of initialized submodules for the repo at `cwd`.
///
/// Reads `.gitmodules` directly so callers don't depend on a POSIX shell.
/// Submodules that appear in `.gitmodules` but aren't checked out (no `.git`
/// file/dir inside) are filtered so callers can safely run git in each path.
pub fn list_submodules(cwd: &Path) -> Vec<std::path::PathBuf> {
    let Ok(out) = run(
        &[
            "config",
            "-f",
            ".gitmodules",
            "--get-regexp",
            r"submodule\..*\.path",
        ],
        cwd,
    ) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|l| l.split_once(' ').map(|(_, p)| p.to_string()))
        .map(|rel| cwd.join(rel))
        .filter(|p| p.join(".git").exists())
        .collect()
}

/// Paths of the submodules whose checkout lacks the commit that the repo at
/// `cwd` is on for them, as after a pull that could not update them.
pub fn outdated_submodules(cwd: &Path) -> Vec<String> {
    let outdated = |submodule: std::path::PathBuf| {
        let path = submodule.strip_prefix(cwd).ok()?.to_str()?.to_string();
        // Not the staged commit: `git add -A` stages the one of the checkout.
        let recorded = run(&["rev-parse", "--verify", &format!("HEAD:{path}")], cwd).ok()?;
        let args = ["merge-base", "--is-ancestor", recorded.trim(), "HEAD"];
        run(&args, &submodule).is_err().then_some(path)
    };
    list_submodules(cwd)
        .into_iter()
        .filter_map(outdated)
        .collect()
}

/// Returns true when the checkout at `cwd` has commits that no branch on origin
/// has. It does not need an upstream for that.
///
/// Without a branch, only commits that another remote has count. The others can be
/// ones that a submodule is pinned to, and Git holds back those that no remote has.
pub fn has_unpushed_commits(cwd: &Path) -> bool {
    let is_missing_on = |remotes: &str| {
        run(&["rev-list", "--count", "HEAD", "--not", remotes], cwd)
            .is_ok_and(|count| count.trim() != "0")
    };
    let is_on_branch = run(&["symbolic-ref", "--quiet", "HEAD"], cwd).is_ok();
    is_missing_on("--remotes=origin") && (is_on_branch || !is_missing_on("--remotes"))
}

/// Move the repo at `cwd` from detached HEAD onto its default branch, but
/// only when the detached commit already matches the tip of that branch.
///
/// `git clone --recurse-submodules` leaves submodules detached at the pinned
/// commit, and a detached HEAD can't be pushed. Auto-checking out is safe
/// when HEAD == tip of origin/<default> (the pointer and branch tip agree).
/// If they diverge the submodule is genuinely pinned — don't silently unpin;
/// return an error with context so the caller can surface it.
///
/// No-op when HEAD is already symbolic.
pub fn ensure_on_branch(cwd: &Path) -> Result<()> {
    if run(&["symbolic-ref", "-q", "HEAD"], cwd).is_ok() {
        return Ok(());
    }
    let head = run(&["rev-parse", "HEAD"], cwd)?.trim().to_string();
    let default = run(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        cwd,
    )?;
    let branch = default
        .trim()
        .strip_prefix("origin/")
        .unwrap_or_else(|| default.trim())
        .to_string();
    let tip = run(&["rev-parse", &format!("origin/{branch}")], cwd)?
        .trim()
        .to_string();
    if head != tip {
        return Err(HimitsuError::Git(format!(
            "detached HEAD at {} is not the tip of origin/{branch}; \
             checkout the branch manually before writing",
            &head[..head.len().min(7)]
        )));
    }
    run(
        &["checkout", "-B", &branch, &format!("origin/{branch}")],
        cwd,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_captures_output() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path()).unwrap();
        let output = run(&["status"], tmp.path()).unwrap();
        // A fresh repo should have some status output
        assert!(output.is_empty() || output.contains("branch"));
    }

    #[test]
    fn run_returns_error_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        // Running git log in a non-git directory should fail
        let result = run(&["log"], tmp.path());
        assert!(result.is_err());
    }

    #[test]
    fn has_any_remote_false_on_fresh_repo() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path()).unwrap();
        assert!(
            !has_any_remote(tmp.path()),
            "fresh repo should have no remotes"
        );
    }

    #[test]
    fn has_any_remote_true_after_add() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path()).unwrap();
        add_remote(tmp.path(), "origin", "git@github.com:foo/bar.git").unwrap();
        assert!(has_any_remote(tmp.path()));
    }

    #[test]
    fn has_any_remote_false_outside_repo() {
        let tmp = tempfile::tempdir().unwrap();
        // Not a git repo at all → must not panic, must report no remote.
        assert!(!has_any_remote(tmp.path()));
    }

    #[test]
    fn list_submodules_empty_without_gitmodules() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path()).unwrap();
        assert!(list_submodules(tmp.path()).is_empty());
    }

    /// Commit `text` as `file` and return the commit.
    fn commit_file(repo: &Path, file: &str, text: &str) -> String {
        let path = repo.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        commit(repo, file).unwrap();
        run(&["rev-parse", "HEAD"], repo).unwrap().trim().into()
    }

    /// A new repo on `main` with one commit that adds `file`.
    fn repo_with(dir: &Path, file: &str) -> String {
        std::fs::create_dir_all(dir).unwrap();
        run(&["init", "-b", "main"], dir).unwrap();
        run(&["config", "user.email", "t@t"], dir).unwrap();
        run(&["config", "user.name", "t"], dir).unwrap();
        commit_file(dir, file, "first")
    }

    #[test]
    fn move_branch_keeps_a_commit_made_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let from = repo_with(tmp.path(), "a");
        let to = commit_file(tmp.path(), "a", "second");
        run(&["reset", "--hard", &from], tmp.path()).unwrap();
        let meanwhile = commit_file(tmp.path(), "b", "third");

        assert!(move_branch(&from, &to, tmp.path()).is_err());
        assert_eq!(
            branch_tip("main", tmp.path()).unwrap().as_ref(),
            Some(&meanwhile)
        );
        assert_eq!(status(tmp.path()).unwrap(), "");

        move_branch(&meanwhile, &to, tmp.path()).unwrap();
        assert_eq!(branch_tip("main", tmp.path()).unwrap(), Some(to));
        assert_eq!(status(tmp.path()).unwrap(), "");
    }

    #[test]
    fn push_branch_does_not_bring_back_what_origin_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = repo_with(&origin, "a");
        let second = commit_file(&origin, "a", "second");
        run(&["checkout", "--detach"], &origin).unwrap();
        let local = tmp.path().join("local");
        let url = origin.to_str().unwrap();
        run(&["clone", url, local.to_str().unwrap()], tmp.path()).unwrap();
        let mine = commit_file(&local, "b", "mine");

        for (args, left) in [
            (&["update-ref", "refs/heads/main", &first][..], Some(&first)),
            (&["update-ref", "-d", "refs/heads/main"], None),
        ] {
            run(args, &origin).unwrap();
            assert!(push_branch("main", Some(&second), &local).is_err());
            assert_eq!(branch_tip("main", &origin).unwrap().as_ref(), left);
        }

        run(&["update-ref", "refs/heads/main", &second], &origin).unwrap();
        push_branch("main", Some(&second), &local).unwrap();
        assert_eq!(branch_tip("main", &origin).unwrap().as_ref(), Some(&mine));

        // It never drops commits either, though these are all known here.
        run(&["reset", "--hard", &first], &local).unwrap();
        assert!(push_branch("main", Some(&mine), &local).is_err());
    }

    #[test]
    fn checking_out_origin_leaves_no_commit_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let theirs = repo_with(&origin, "theirs");
        let connect = |repo: &Path| {
            add_remote(repo, "origin", origin.to_str().unwrap()).unwrap();
            pull_or_checkout_origin(repo)
        };

        // Only its creator's key: created before the remote could be reached.
        let unused = tmp.path().join("unused");
        repo_with(&unused, ".himitsu/recipients/self.pub");
        connect(&unused).unwrap();
        assert_eq!(branch_tip("main", &unused).unwrap(), Some(theirs));

        // The same files, but only because a secret was deleted again.
        let used = tmp.path().join("used");
        repo_with(&used, ".himitsu/recipients/self.pub");
        commit_file(&used, "secret", "x");
        std::fs::remove_file(used.join("secret")).unwrap();
        commit(&used, "delete").unwrap();
        let tip = branch_tip("main", &used).unwrap();
        assert!(connect(&used).is_err());
        assert_eq!(branch_tip("main", &used).unwrap(), tip);

        // Checked out elsewhere, with a commit on `main` that was never pushed.
        let tip = Some(commit_file(&unused, "secret", "x"));
        run(&["checkout", "-b", "side", "origin/main"], &unused).unwrap();
        run(&["branch", "--unset-upstream"], &unused).unwrap();
        assert!(pull_or_checkout_origin(&unused).is_err());
        assert_eq!(branch_tip("main", &unused).unwrap(), tip);
    }

    #[test]
    fn list_submodules_outside_repo_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(list_submodules(tmp.path()).is_empty());
    }
}
