use std::collections::BTreeSet;
use std::path::Path;

use ::age::x25519::{Identity, Recipient};
use clap::{Args, ValueEnum};

use super::{Context, rekey, search};
use crate::config;
use crate::crypto::age;
use crate::error::{HimitsuError, Result};
use crate::git;
use crate::remote::store;

/// Sync stores: pull from the git remote, then push local commits.
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Store slug to sync (e.g. org/repo). If omitted, syncs the store that
    /// `--remote` or `--project` selects, or else all of them.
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
    let mut stores = chosen_stores(args.store.as_deref(), ctx)?;
    if stores.is_empty() {
        println!("no stores found; use `himitsu remote add <org/repo>` to add one");
        return Ok(());
    }
    // Rekey only when explicitly requested: age encryption produces fresh
    // ciphertext, so routine rekeying makes every secret conflict-prone.
    let sync = if args.rekey {
        sync_and_rekey
    } else {
        sync_store
    };

    let mut failed = Vec::new();
    for ctx in &mut stores {
        let store = search::store_label(&ctx.store, ctx);
        let synced = ctx
            .project_recipients_path()
            .and_then(|path| sync(ctx, path.as_deref(), args.prefer));
        match synced {
            Ok(summary) => println!("{store}: {summary}"),
            Err(e) => {
                eprintln!("warning: sync failed for '{store}': {e}");
                failed.push(store);
            }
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

/// The store called `slug`, or else the one a global flag selected, or else all.
fn chosen_stores(slug: Option<&str>, ctx: &Context) -> Result<Vec<Context>> {
    let slugs = match slug {
        Some(slug) => vec![slug.to_string()],
        None if !ctx.store.as_os_str().is_empty() => return Ok(vec![ctx.clone()]),
        None => crate::remote::list_remotes()?,
    };
    let context = |slug: String| {
        let (org, repo) = config::validate_remote_slug(&slug)?;
        let store = config::store_checkout(org, repo);
        if !store.exists() {
            return Err(HimitsuError::StoreNotFound(slug));
        }
        // The selected project says nothing about other stores.
        let project_root = ctx.project_root.clone().filter(|_| store == ctx.store);
        Ok(Context {
            store,
            project_root,
            ..ctx.clone()
        })
    };
    slugs.into_iter().map(context).collect()
}

/// Bring `ctx.store` level with `origin/<current-branch>`: pull what the remote
/// has, keep local edits, and push every commit the remote lacks.
///
/// `project_path` is the recipients folder that the project sets. It applies
/// while the store sets none, and a sync can bring in either.
///
/// Returns a one-line summary and prints nothing, so the TUI can call it too.
pub fn sync_store(
    ctx: &mut Context,
    project_path: Option<&str>,
    prefer: Option<Side>,
) -> Result<String> {
    let synced = pull_and_push(ctx, project_path, prefer);
    // Whatever is encrypted next has to use the setting that was just pulled.
    ctx.recipients_path = recipients_path(&ctx.store, project_path)?;
    let _ = crate::completions_cache::refresh_store(&ctx.state_dir, &ctx.store);
    synced
}

/// [`sync_store`], then re-encrypt the secrets whose recipients have changed.
pub fn sync_and_rekey(
    ctx: &mut Context,
    project_path: Option<&str>,
    prefer: Option<Side>,
) -> Result<String> {
    let summary = sync_store(ctx, project_path, prefer)?;
    let rekeyed = rekey::rekey_store(ctx, None, false);
    // A rekey that stops half-way leaves whole files behind, so what it did is
    // delivered either way.
    if ctx.commit("himitsu sync: rekey")? {
        deliver(ctx)?;
    }
    Ok(format!("{summary}, {} secret(s) rekeyed", rekeyed?))
}

/// The recipients folder that `store` is set to use, or else the project's.
fn recipients_path(store: &Path, project_path: Option<&str>) -> Result<Option<String>> {
    let own = store::load_store_config(store)?.recipients_path;
    Ok(own.or_else(|| project_path.map(str::to_string)))
}

fn current_branch(store: &Path) -> Result<String> {
    let branch = git::run(&["branch", "--show-current"], store)?;
    match branch.trim() {
        "" => Err(HimitsuError::Git(
            "the store is not on a branch; see `himitsu git status`".into(),
        )),
        branch => Ok(branch.to_string()),
    }
}

/// Push the current branch to the one on origin that sync compares it with.
///
/// A plain `git push` can be configured to go to another remote, and fails when
/// the branch tracks nothing, as after `git push origin main`.
fn deliver(ctx: &Context) -> Result<()> {
    let branch = current_branch(&ctx.store)?;
    ctx.push_submodules(&ctx.store)?;
    let refspec = format!("HEAD:refs/heads/{branch}");
    let args = ["push", "--set-upstream", "origin", &refspec];
    git::run(&args, &ctx.store)
        .map_err(|e| HimitsuError::NotPushed(format!("{e}\n  Run `himitsu sync` again.")))?;
    Ok(())
}

fn pull_and_push(
    ctx: &Context,
    project_path: Option<&str>,
    prefer: Option<Side>,
) -> Result<String> {
    let cwd = &ctx.store;
    let branch = current_branch(cwd)?;
    let upstream = format!("origin/{branch}");

    // Pending changes (e.g. from a rekey that was interrupted) are synced like
    // any other local commit.
    ctx.commit("himitsu sync: pending changes")?;
    git::run(&["fetch", "--quiet", "origin"], cwd)?;
    let head = git::branch_tip(&branch, cwd)?;

    if git::run(&["rev-parse", "--verify", &upstream], cwd).is_err() {
        // An empty remote is seeded. On one that has other branches, ours would
        // be a branch nobody pulls.
        if !git::run(&["for-each-ref", "refs/remotes/origin"], cwd)?.is_empty() {
            return Err(HimitsuError::Git(format!(
                "origin has no branch named {branch}"
            )));
        }
        let Some(head) = head else {
            return Ok("skipped pull".to_string());
        };
        let ahead = git::count_commits(&head, cwd)?;
        deliver(ctx)?;
        return Ok(format!("skipped pull, pushed {ahead} local commit(s)"));
    }

    let (ahead, behind) = match &head {
        Some(head) => (
            git::count_commits(&format!("{upstream}..{head}"), cwd)?,
            git::count_commits(&format!("{head}..{upstream}"), cwd)?,
        ),
        None => (0, 0),
    };
    let Some(head) = head.filter(|_| ahead > 0 && behind > 0) else {
        let args = [
            "pull",
            "--ff-only",
            "--recurse-submodules",
            "origin",
            &branch,
        ];
        git::run(&args, cwd)?;
        if ahead == 0 {
            return Ok("pulled".to_string());
        }
        deliver(ctx)?;
        return Ok(format!("pulled, pushed {ahead} local commit(s)"));
    };

    if ahead == git::count_commits(&head, cwd)? {
        // Not created from this remote: only an unused store can take it over.
        git::pull_or_checkout_origin(cwd)?;
        return Ok("pulled".to_string());
    }
    let base = git::run(&["merge-base", &head, &upstream], cwd)?;
    reapply_local_changes(ctx, project_path, [base.trim(), &head, &upstream], prefer)?;
    if git::count_commits(&format!("{upstream}..HEAD"), cwd)? == 0 {
        return Ok("pulled".to_string());
    }
    deliver(ctx)?;
    Ok(format!(
        "pulled, re-applied and pushed {ahead} local commit(s)"
    ))
}

/// Re-apply what `base..head` changed on top of `upstream`, as one commit.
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
    project_path: Option<&str>,
    [base, head, upstream]: [&str; 3],
    prefer: Option<Side>,
) -> Result<()> {
    let local = ctx.store.as_path();
    let changed = git::run(
        &["diff", "--name-only", "--no-renames", "-z", base, head],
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
        merge_paths(ctx, project_path, &before, &next, &changed, prefer)?;

        git::run(&["add", "-A"], &next)?;
        if git::run(&["diff", "--cached", "--quiet"], &next).is_err() {
            let range = format!("{base}..{head}");
            let subjects = git::run(&["log", "--reverse", "--format=- %s", &range], local)?;
            let message = format!("himitsu sync: re-apply local changes\n\n{subjects}");
            git::run(&["commit", "-m", &message], &next)?;
        }
        let merged = git::run(&["rev-parse", "HEAD"], &next)?;
        git::move_branch(head, merged.trim(), local)?;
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
    project_path: Option<&str>,
    before: &Path,
    next: &Path,
    changed: &[&str],
    prefer: Option<Side>,
) -> Result<()> {
    let local = ctx.store.as_path();
    let recipients = |store: &Path| {
        let path = recipients_path(store, project_path)?;
        age::collect_recipients(store, path.as_deref())
    };
    let mine = recipients(local)?;
    let theirs = recipients(next)?;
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

    // The recipients, and which folder lists them, are settled now. Secrets can
    // be encrypted to them.
    let recipients = recipients(next)?;
    let recipients_moved = !recipients
        .iter()
        .map(ToString::to_string)
        .eq(theirs.iter().map(ToString::to_string));
    // Older keys of this user are found through the recipients folder in use here.
    let identities = Context {
        recipients_path: recipients_path(local, project_path)?,
        ..ctx.clone()
    }
    .load_identities()?;
    let value = |store: &Path, name: &str| match rekey::read_value(store, name, &identities) {
        Err(HimitsuError::SecretNotFound(_)) => Ok(None),
        value => value.map(Some),
    };
    // An old store has `.age` files, which a rekey turns into `.yaml`.
    let files = |store: &Path, name: &str| -> Result<_> {
        let dir = store::secrets_dir(store);
        let yaml = read_file(&dir.join(format!("{name}.yaml")))?;
        Ok((yaml, read_file(&dir.join(format!("{name}.age")))?))
    };

    let names: BTreeSet<&str> = changed
        .iter()
        .filter_map(|path| secret_name(path))
        .collect();
    for name in names {
        let by_file = pick(
            &files(before, name)?,
            &files(local, name)?,
            &files(next, name)?,
        );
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

        // A local file is never copied. It can hold earlier values that were not
        // pushed either, and nothing in it proves who can decrypt them. Its value
        // is encrypted afresh instead, on top of the history the remote has.
        let (winner, listed) = match side {
            Side::Local => (local, &mine),
            Side::Remote if recipients_moved => (next, &theirs),
            Side::Remote => continue,
        };
        if let Some(value) = value(winner, name)? {
            let readers = readers(winner, name, listed, &recipients, &identities)?;
            rekey::write_value(next, name, value, &readers)?;
        } else {
            // In whichever format it is, or both.
            while files(next, name)? != (None, None) {
                store::delete_secret(next, name)?;
            }
        }
    }

    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(HimitsuError::SyncConflict(conflicts))
    }
}

/// Who can read the secret `name` of `store` once it is encrypted again.
///
/// If it was encrypted for exactly what `store` had `listed`, that is what is
/// listed now: `recipients`. Otherwise it was written before the list changed, or
/// with `--project` for a list that this sync does not know. Then nobody who
/// could not read it before gets to.
fn readers(
    store: &Path,
    name: &str,
    listed: &[Recipient],
    recipients: &[Recipient],
    identities: &[Identity],
) -> Result<Vec<Recipient>> {
    let recorded = store::read_secret_meta(store, name)?.recipients;
    // Files in an old format do not say who can read them.
    if recorded.is_empty() || rekey::is_current(store, name, listed)? {
        return Ok(recipients.to_vec());
    }
    let mut readers = recipients.to_vec();
    readers.retain(|recipient| recorded.contains(&recipient.to_string()));
    let mut own = identities
        .iter()
        .map(|identity| identity.to_public().to_string());
    if own.any(|key| readers.iter().any(|reader| reader.to_string() == key)) {
        return Ok(readers);
    }
    Err(HimitsuError::Recipient(format!(
        "{name} is encrypted for other recipients than this store lists. If a project \
         lists them, run `himitsu --project sync` there"
    )))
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
    let file = path.strip_prefix(".himitsu/secrets/")?;
    file.strip_suffix(".yaml")
        .or_else(|| file.strip_suffix(".age"))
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
