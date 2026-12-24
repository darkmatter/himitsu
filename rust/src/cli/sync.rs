use std::path::Path;

use clap::{Args, ValueEnum};

use super::{Context, rekey};
use crate::config;
use crate::crypto::age;
use crate::error::{HimitsuError, Result};
use crate::git;
use crate::remote::store;

/// Sync stores: pull from the git remote, then push local commits.
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Store slug to sync (e.g. org/repo). If omitted, syncs all stores.
    pub store: Option<String>,
    /// Which side to keep when a secret was changed both here and on the
    /// remote. Without it, such a store is left alone and sync fails.
    #[arg(long, value_enum, value_name = "SIDE")]
    pub prefer: Option<Side>,
    /// Re-encrypt secrets whose stored recipients differ after pulling.
    ///
    /// Rekeying rewrites ciphertext for every matched secret, so it is opt-in
    /// to avoid needless commits and conflicts during routine syncs.
    #[arg(long, conflicts_with = "no_rekey")]
    pub rekey: bool,
    /// Legacy no-op retained for scripts that explicitly skipped rekeying.
    #[arg(long, hide = true, conflicts_with = "rekey")]
    pub no_rekey: bool,
}

/// One side of a store whose local and remote histories have diverged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Side {
    Local,
    Remote,
}

pub fn run(args: SyncArgs, ctx: &Context) -> Result<()> {
    // Identify stores to sync
    let slugs: Vec<String> = if let Some(ref slug) = args.store {
        config::validate_remote_slug(slug)?;
        vec![slug.clone()]
    } else {
        let all = crate::remote::list_remotes()?;
        if all.is_empty() {
            println!("no stores found; use `himitsu remote add <org/repo>` to add one");
            return Ok(());
        }
        all
    };

    let mut failed = Vec::new();
    for slug in &slugs {
        let (org, repo) = config::validate_remote_slug(slug)?;
        let store_path = config::store_checkout(org, repo);

        if !store_path.exists() {
            eprintln!("warning: store '{slug}' not found locally, skipping");
            continue;
        }

        let store_ctx = Context {
            recipients_path: store::load_store_config(&store_path)
                .ok()
                .and_then(|cfg| cfg.recipients_path),
            store: store_path,
            ..ctx.clone()
        };

        let summary = match sync_store(&store_ctx, args.prefer) {
            Ok(summary) => summary,
            Err(e) => {
                eprintln!("warning: sync failed for '{slug}': {e}");
                failed.push(slug.as_str());
                continue;
            }
        };

        // Rekey only when explicitly requested: age encryption produces fresh
        // ciphertext, so routine rekeying makes every secret conflict-prone.
        let rekey_count = if args.rekey {
            match rekey::rekey_store(&store_ctx, None, false) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("warning: rekey failed for '{slug}': {e}");
                    0
                }
            }
        } else {
            0
        };

        if store_ctx.commit(&format!("himitsu sync: rekey in {slug}"))
            && let Err(e) = store_ctx.push()
        {
            eprintln!("warning: sync failed for '{slug}': {e}");
            failed.push(slug.as_str());
            continue;
        }

        if args.rekey {
            println!("{slug}: {summary}, {rekey_count} secret(s) rekeyed");
        } else {
            println!("{slug}: {summary}");
        }
    }

    if failed.is_empty() {
        Ok(())
    } else {
        Err(HimitsuError::Remote(format!(
            "could not sync {}",
            failed.join(", ")
        )))
    }
}

/// Bring `ctx.store` level with `origin/<current-branch>`: pull what the remote
/// has, keep local edits, and push every commit the remote lacks.
///
/// Returns a one-line summary and prints nothing, so the TUI can call it too.
pub fn sync_store(ctx: &Context, prefer: Option<Side>) -> Result<String> {
    let cwd = &ctx.store;
    let branch = git::run(&["symbolic-ref", "--short", "HEAD"], cwd).map_err(|_| {
        HimitsuError::Git("the store is not on a branch; see `himitsu git status`".into())
    })?;
    let branch = branch.trim();
    let upstream = format!("origin/{branch}");
    let count = |range: &str| -> usize {
        git::run(&["rev-list", "--count", range], cwd)
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0)
    };

    // Pending changes (e.g. from a rekey that was interrupted) are synced like
    // any other local commit.
    ctx.commit("himitsu sync: pending changes");
    git::run(&["fetch", "--quiet", "origin"], cwd)?;

    if git::run(&["rev-parse", "--verify", &upstream], cwd).is_err() {
        // An empty remote is seeded. On one that has other branches, ours would
        // be a branch nobody pulls.
        if !git::run(&["for-each-ref", "refs/remotes/origin"], cwd)?.is_empty() {
            return Err(HimitsuError::Git(format!(
                "origin has no branch named {branch}"
            )));
        }
        let ahead = count("HEAD");
        if ahead == 0 {
            return Ok("skipped pull".to_string());
        }
        git::run(&["push", "--set-upstream", "origin", branch], cwd)?;
        return Ok(format!("skipped pull, pushed {ahead} local commit(s)"));
    }

    let unpushed = format!("{upstream}..HEAD");
    let ahead = count(&unpushed);
    match git::run(&["merge-base", "HEAD", &upstream], cwd) {
        Ok(base) if ahead > 0 && count(&format!("HEAD..{upstream}")) > 0 => {
            reapply_local_changes(ctx, base.trim(), &upstream, prefer)?;
        }
        // Not created from this remote: only an unused store can take it over.
        Err(_) if ahead > 0 => git::pull_or_checkout_origin(cwd)?,
        _ => {
            let args = [
                "pull",
                "--ff-only",
                "--recurse-submodules",
                "origin",
                branch,
            ];
            git::run(&args, cwd)?;
        }
    }
    // Without an upstream, as after `git push origin main`, every push fails.
    if git::run(&["rev-parse", "--verify", "@{upstream}"], cwd).is_err() {
        git::run(&["branch", "--set-upstream-to", &upstream], cwd)?;
    }
    if count(&unpushed) == 0 {
        return Ok("pulled".to_string());
    }
    ctx.push()?;
    Ok(format!("pulled, pushed {ahead} local commit(s)"))
}

/// Re-apply what `base..HEAD` changed on top of `upstream`, as one commit.
///
/// Git cannot merge secret files. A rekey rewrites all of them, so every edit
/// made before pulling one conflicts, and resolving line by line can pair one
/// side's ciphertext with the other side's recipient list. So files are compared
/// whole, and secrets by decrypted value, which a rekey does not change.
///
/// The result is assembled in scratch worktrees and the store only moves to it
/// once it is complete: a conflict leaves the store and its commits as they were.
fn reapply_local_changes(
    ctx: &Context,
    base: &str,
    upstream: &str,
    prefer: Option<Side>,
) -> Result<()> {
    let local = ctx.store.as_path();
    let head = git::run(&["rev-parse", "HEAD"], local)?;
    let changed = git::run(
        &["diff", "--name-only", "--no-renames", "-z", base, "HEAD"],
        local,
    )?;
    let changed: Vec<&str> = changed.split_terminator('\0').collect();
    if let Some(path) = changed
        .iter()
        .find(|path| !path.starts_with(".himitsu/") || local.join(path).is_dir())
    {
        return Err(HimitsuError::Git(format!(
            "local commits also change {path}, which himitsu does not manage; \
             rebase and push those commits with git first"
        )));
    }

    let scratch = tempfile::tempdir()?;
    let before = scratch.path().join("base");
    let next = scratch.path().join("next");
    let applied = (|| {
        for (dir, rev) in [(&before, base), (&next, upstream)] {
            let dir = dir.to_string_lossy();
            git::run(&["worktree", "add", "--detach", &dir, rev], local)?;
        }
        merge_paths(ctx, &before, &next, &changed, prefer)?;

        git::run(&["add", "-A"], &next)?;
        if git::run(&["diff", "--cached", "--quiet"], &next).is_err() {
            let range = format!("{base}..HEAD");
            let subjects = git::run(&["log", "--reverse", "--format=- %s", &range], local)?;
            let message = format!("himitsu sync: re-apply local changes\n\n{subjects}");
            git::run(&["commit", "-m", &message], &next)?;
        }
        let merged = git::run(&["rev-parse", "HEAD"], &next)?;

        // Another himitsu may have committed meanwhile; that must not be lost.
        if git::run(&["rev-parse", "HEAD"], local)? != head {
            return Err(HimitsuError::Git(
                "the store changed during the sync; run it again".into(),
            ));
        }
        git::run(&["reset", "--keep", merged.trim()], local)?;
        git::run(&["submodule", "update", "--init", "--recursive"], local)?;
        Ok(())
    })();
    drop(scratch);
    let _ = git::run(&["worktree", "prune"], local);
    applied
}

/// Carry the local version of each `changed` path over to `next`, a checkout of
/// the remote's version. `before` is a checkout of the common ancestor.
fn merge_paths(
    ctx: &Context,
    before: &Path,
    next: &Path,
    changed: &[&str],
    prefer: Option<Side>,
) -> Result<()> {
    let local = ctx.store.as_path();
    let mut conflicts = Vec::new();

    for path in changed.iter().filter(|path| secret_name(path).is_none()) {
        let mine = read_file(&local.join(path))?;
        let theirs = read_file(&next.join(path))?;
        match pick(&read_file(&before.join(path))?, &mine, &theirs).or(prefer) {
            Some(Side::Local) => write_file(&next.join(path), mine)?,
            Some(Side::Remote) => {}
            None => conflicts.push(path.to_string()),
        }
    }

    // The recipients are settled now, so secrets can be encrypted to them.
    let recipients = age::collect_recipients(next, ctx.recipients_path.as_deref())?;
    let identities = ctx.load_identities()?;
    let value = |store: &Path, name: &str| match rekey::read_value(store, name, &identities) {
        Err(HimitsuError::SecretNotFound(_)) => Ok(None),
        value => value.map(Some),
    };

    for path in changed {
        let Some(name) = secret_name(path) else {
            continue;
        };
        let mine = read_file(&local.join(path))?;
        let theirs = read_file(&next.join(path))?;
        let by_file = pick(&read_file(&before.join(path))?, &mine, &theirs);
        let side = match by_file {
            Some(side) => side,
            None => {
                let base = value(before, name)?;
                match pick(&base, &value(local, name)?, &value(next, name)?).or(prefer) {
                    Some(side) => side,
                    None => {
                        conflicts.push(name.to_string());
                        continue;
                    }
                }
            }
        };

        // Keep the winning file as it is where its history and recipients still
        // hold. Otherwise write its value afresh on top of the remote's file:
        // recipients may have been added or removed there since, and nothing a
        // removed one can decrypt may be pushed.
        let winner = if side == Side::Local { local } else { next };
        let history_holds = side == Side::Remote || by_file.is_some();
        if history_holds && rekey::is_current(winner, name, &recipients)? {
            if side == Side::Local {
                write_file(&next.join(path), mine)?;
            }
        } else if let Some(value) = value(winner, name)? {
            rekey::write_value(next, name, value, &recipients)?;
        } else {
            write_file(&next.join(path), None)?;
        }
    }

    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(HimitsuError::SyncConflict(conflicts))
    }
}

/// Three-way choice: the side that changed since `base`, or `None` when both
/// did, differently.
fn pick<T: PartialEq>(base: &T, local: &T, remote: &T) -> Option<Side> {
    if local == base || local == remote {
        Some(Side::Remote)
    } else if remote == base {
        Some(Side::Local)
    } else {
        None
    }
}

/// The name of the secret stored at `path`, which is relative to the store.
fn secret_name(path: &str) -> Option<&str> {
    path.strip_prefix(".himitsu/secrets/")?
        .strip_suffix(".yaml")
}

fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(std::io::Error::new(e.kind(), format!("{}: {e}", path.display())).into()),
    }
}

/// Make the file at `path` hold `contents`, or not exist.
fn write_file(path: &Path, contents: Option<Vec<u8>>) -> Result<()> {
    if let Some(bytes) = contents {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
