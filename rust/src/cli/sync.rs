use std::collections::BTreeSet;
use std::path::Path;

use ::age::x25519::Identity;
use clap::{Args, ValueEnum};

use super::rekey::{Rekeyed, Scope};
use super::{Context, rekey, search};
use crate::config;
use crate::crypto::{age, keystore};
use crate::error::{HimitsuError, Result};
use crate::git;
use crate::remote::store;

/// Sync stores: pull from the git remote, then push local commits.
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Store slug to sync (e.g. org/repo). If omitted, syncs the store that
    /// `--remote` or `--project` selects, or else all of them.
    // Not called `store`: clap would take it for the global `--store`.
    #[arg(value_name = "STORE")]
    pub slug: Option<String>,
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
    let stores = chosen_stores(args.slug.as_deref(), ctx)?;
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
    for ctx in &stores {
        let store = search::store_label(&ctx.store, ctx);
        match sync(ctx, args.prefer) {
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
    let is_selected = !ctx.store.as_os_str().is_empty();
    let slugs = match slug {
        Some(slug) => vec![slug.to_string()],
        None if is_selected => return Ok(vec![ctx.clone()]),
        None => crate::remote::list_remotes()?,
    };
    let context = |slug: String| {
        let (org, repo) = config::validate_remote_slug(&slug)?;
        let store = config::store_checkout(org, repo);
        if !store.exists() {
            return Err(HimitsuError::StoreNotFound(slug));
        }
        if is_selected && store.canonicalize()? != ctx.store.canonicalize()? {
            return Err(HimitsuError::InvalidReference(format!(
                "{slug} is not the store that `--remote`, `--project` or `--store` selects"
            )));
        }
        Ok(Context {
            store,
            ..ctx.clone()
        })
    };
    slugs.into_iter().map(context).collect()
}

/// Bring `ctx.store` level with `origin/<current-branch>`: pull what the remote
/// has, keep local edits, and push every commit the remote lacks.
///
/// Returns a one-line summary and prints nothing, so the TUI can call it too.
pub fn sync_store(ctx: &Context, prefer: Option<Side>) -> Result<String> {
    let synced = pull_and_push(ctx, prefer);
    let _ = crate::completions_cache::refresh_store(&ctx.state_dir, &ctx.store);
    synced
}

/// [`sync_store`], then re-encrypt the secrets whose recipients have changed.
pub fn sync_and_rekey(ctx: &Context, prefer: Option<Side>) -> Result<String> {
    let mut summary = sync_store(ctx, prefer)?;
    // Origin is there too now.
    let synced = git::branch_tip(&current_branch(&ctx.store)?, &ctx.store)?;
    let rekeyed = rekey::rekey_store(ctx, None, Scope::Known);
    // A rekey that stops half-way leaves whole files behind, so what it did is
    // delivered either way.
    if ctx.commit("himitsu sync: rekey")? {
        deliver(ctx, synced.as_deref())?;
    }
    let Rekeyed { count, left } = rekeyed?;
    summary += &format!(", {count} secret(s) rekeyed");
    if left > 0 {
        summary += &format!(", {left} left to `himitsu rekey`");
    }
    Ok(summary)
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

/// Push the current branch to the one on origin that sync compares it with, which
/// was at the commit `upstream` when it did, or not there.
///
/// A plain `git push` can be configured to go to another remote, and fails when
/// the branch tracks nothing, as after `git push origin main`.
fn deliver(ctx: &Context, upstream: Option<&str>) -> Result<()> {
    let branch = current_branch(&ctx.store)?;
    ctx.push_submodules(&ctx.store)?;
    git::push_branch(&branch, upstream, &ctx.store)
        .map_err(|e| HimitsuError::NotPushed(format!("{e}\n  Run `himitsu sync` again.")))
}

/// Whether `ctx.store` is the checkout of a store.
///
/// `--store` takes any folder. That could be a repo with somebody's code, or a
/// folder in one, and sync would commit and push what is in it. A project's repo
/// can even have a `.himitsu` folder, for the project's config, and a folder like
/// the one that this config names. A new store is still empty, but it is where
/// himitsu keeps them.
fn is_store(ctx: &Context) -> bool {
    let has_contents = store::secrets_dir(&ctx.store).exists()
        || store::recipients_dir(&ctx.store).exists()
        || ctx.store.starts_with(ctx.stores_dir());
    has_contents && ctx.store.join(".git").exists()
}

fn pull_and_push(ctx: &Context, prefer: Option<Side>) -> Result<String> {
    let cwd = &ctx.store;
    if !is_store(ctx) {
        return Err(HimitsuError::Git(
            "this is not a checkout of a store".into(),
        ));
    }
    let branch = current_branch(cwd)?;

    // Pending changes (e.g. from a rekey that was interrupted) are synced like
    // any other local commit.
    ctx.commit("himitsu sync: pending changes")?;
    let upstream = git::fetch_branch(&branch, cwd)?;
    let head = git::branch_tip(&branch, cwd)?;

    let Some(upstream) = upstream else {
        let Some(head) = head else {
            return Ok("skipped pull".to_string());
        };
        let ahead = git::count_commits(&head, cwd)?;
        deliver(ctx, None)?;
        return Ok(format!("skipped pull, pushed {ahead} local commit(s)"));
    };

    let (ahead, behind) = match &head {
        Some(head) => (
            git::count_commits(&format!("{upstream}..{head}"), cwd)?,
            git::count_commits(&format!("{head}..{upstream}"), cwd)?,
        ),
        None => (0, 0),
    };
    // The last commit in the log of what origin was at that this store has too.
    let origin_ref = git::origin_ref(&branch);
    let last = ["merge-base", "--fork-point", &origin_ref, "HEAD"];
    if let Ok(last) = git::run(&last, cwd) {
        let gone = git::count_commits(&format!("{upstream}..{}", last.trim()), cwd)?;
        if gone > 0 {
            return Err(HimitsuError::Git(format!(
                "origin no longer has {gone} commit(s) that are still here; \
                 drop them or push them with git first"
            )));
        }
    }
    let Some(head) = head.filter(|_| ahead > 0 && behind > 0) else {
        // `git pull` would fetch again, and could get something else.
        git::run(&["merge", "--ff-only", &upstream], cwd)?;
        git::run(&["submodule", "update", "--recursive"], cwd)?;
        if ahead == 0 {
            return Ok("pulled".to_string());
        }
        deliver(ctx, Some(&upstream))?;
        return Ok(format!("pulled, pushed {ahead} local commit(s)"));
    };

    if ahead == git::count_commits(&head, cwd)? {
        // Not created from this remote: only an unused store can take it over.
        git::pull_or_checkout_origin(cwd)?;
        return Ok("pulled".to_string());
    }
    let base = git::run(&["merge-base", &head, &upstream], cwd)?;
    reapply_local_changes(ctx, [base.trim(), &head, &upstream], prefer)?;
    if git::count_commits(&format!("{upstream}..HEAD"), cwd)? == 0 {
        return Ok("pulled".to_string());
    }
    deliver(ctx, Some(&upstream))?;
    Ok(format!(
        "pulled, re-applied {ahead} local commit(s) as one and pushed it"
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
    [base, head, upstream]: [&str; 3],
    prefer: Option<Side>,
) -> Result<()> {
    let local = ctx.store.as_path();
    // Unlike `git diff`, this can be made to show every submodule that changed.
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--ignore-submodules=none",
        base,
        head,
    ];
    let diff = git::run(&args, local)?;
    let mut fields = diff.split_terminator('\0');
    let mut changed = Vec::new();
    while let (Some(modes), Some(path)) = (fields.next(), fields.next()) {
        let is_here = |path: &str| changed.contains(&path) || local.join(path).exists();
        if !is_plain_file(modes, path) || !is_managed(path, is_here) {
            return Err(HimitsuError::Git(format!(
                "local commits also change {path} in a way that himitsu does not; \
                 rebase and push those commits with git first"
            )));
        }
        changed.push(path);
    }

    let scratch = tempfile::tempdir()?;
    let before = scratch.path().join("base");
    let next = scratch.path().join("next");
    let applied = (|| {
        for (dir, rev) in [(&before, base), (&next, upstream)] {
            // A hook could leave files in there, which would be published.
            let no_hooks = ["-c", "core.hooksPath=/dev/null"];
            let add = ["worktree", "add", "--detach", &dir.to_string_lossy(), rev];
            git::run(&[&no_hooks[..], &add].concat(), local)?;
        }
        merge_paths(ctx, scratch.path(), &changed, prefer)?;

        // Nothing else is in there, so an ignore rule must not leave anything out.
        git::run(&["add", "--all", "--force"], &next)?;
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
/// the remote's version in `scratch`. `base` is one of the common ancestor.
fn merge_paths(
    ctx: &Context,
    scratch: &Path,
    changed: &[&str],
    prefer: Option<Side>,
) -> Result<()> {
    let (before, next) = (&scratch.join("base"), &scratch.join("next"));
    let local = ctx.store.as_path();
    let mut conflicts = Vec::new();

    for path in changed.iter().filter(|path| secret_name(path).is_none()) {
        let mine = read_file(local, path)?;
        let theirs = read_file(next, path)?;
        match pick(&read_file(before, path)?, &mine, &theirs).or(prefer) {
            Some(Side::Local) => write_file(&next.join(path), mine)?,
            Some(Side::Remote) => {}
            None => conflicts.push(path.to_string()),
        }
    }

    // The recipients, and which folder lists them, are settled now. Secrets can
    // be encrypted to them.
    //
    // A key in the keychain is found by its public key. Between them, the two
    // checkouts have every one that any version lists, in whichever folder.
    let names: BTreeSet<&str> = changed
        .iter()
        .filter_map(|path| secret_name(path))
        .collect();
    let identities = if names.is_empty() {
        Vec::new()
    } else {
        keystore::load_identities(&ctx.key_provider, &ctx.data_dir, Some(scratch))?
    };
    let mut unclear = Vec::new();
    for name in names {
        match merge_secret(name, [before, local, next], &identities, prefer)? {
            Merged::Done => {}
            Merged::Conflict(note) => conflicts.push(format!("{name}{note}")),
            Merged::Unclear => unclear.push(name.to_string()),
        }
    }

    if !conflicts.is_empty() {
        return Err(HimitsuError::SyncConflict(conflicts));
    }
    if !unclear.is_empty() {
        return Err(HimitsuError::UnclearRecipients(unclear));
    }
    Ok(())
}

/// What came of carrying a secret over.
enum Merged {
    Done,
    /// It changed on both sides. The note is for the user.
    Conflict(&'static str),
    /// It would have to be encrypted again, and its file does not say for whom.
    Unclear,
}

/// Carry over the secret `name`, which changed in `local`, as [`merge_paths`] does.
fn merge_secret(
    name: &str,
    [before, local, next]: [&Path; 3],
    identities: &[Identity],
    prefer: Option<Side>,
) -> Result<Merged> {
    // An old store has `.age` files, which a rekey turns into `.yaml`.
    let files = |store: &Path| -> Result<_> {
        let yaml = read_file(store, &format!(".himitsu/secrets/{name}.yaml"))?;
        let age = read_file(store, &format!(".himitsu/secrets/{name}.age"))?;
        Ok((yaml, age))
    };
    let value = |store: &Path| match rekey::read_value(store, name, identities) {
        Err(HimitsuError::SecretNotFound(_)) => Ok(None),
        value => value.map(Some),
    };
    let meta = |store| store::read_secret_meta(store, name);
    let (base, mine, theirs) = (meta(before)?, meta(local)?, meta(next)?);
    let is_moved =
        |to: &store::SecretMeta| to.project_recipients_path != base.project_recipients_path;
    let mut note = "";
    let by_value = || match (value(local), value(next)) {
        // Deleting a secret goes against giving it to others.
        (Ok(Some(_)), Ok(None)) if is_moved(&mine) => None,
        (Ok(None), Ok(Some(_))) if is_moved(&theirs) => None,
        // This machine may have got access later than the base was written.
        (Ok(mine), Ok(theirs)) => pick(&value(before).ok(), &Some(mine), &Some(theirs)),
        _ => {
            note = " (your key cannot read both versions)";
            None
        }
    };
    let by_file = pick(&files(before)?, &files(local)?, &files(next)?);
    let Some(side) = by_file.or_else(by_value).or(prefer) else {
        return Ok(Merged::Conflict(note));
    };

    // Whom a secret is for can change without its value, so that is settled
    // separately where both sides say it.
    let is_there = files(next)? != (None, None);
    let for_side = match [mine.written_for(), theirs.written_for()] {
        [Some(mine), Some(theirs)] => pick(&base.written_for(), &Some(mine), &Some(theirs)),
        // An earlier version changed the value there. That does not say whether the
        // new one is for whom the secret is for here.
        [Some(_), None] if side == Side::Remote && is_moved(&mine) && is_there => None,
        _ => Some(side),
    };
    let Some(for_side) = for_side.or(prefer) else {
        return Ok(Merged::Conflict(" (who can read it)"));
    };
    let written_for = match for_side {
        Side::Local => mine.written_for(),
        Side::Remote => theirs.written_for(),
    };

    let value = match (side, written_for) {
        (Side::Local, _) => value(local)?,
        // The remote's file stays as it is if it does not say whom it is for. So it
        // does if this machine cannot read it: someone else has to encrypt it again.
        (Side::Remote, None) => return Ok(Merged::Done),
        (Side::Remote, Some(_)) => match value(next) {
            Err(_) if theirs.written_for() == written_for => return Ok(Merged::Done),
            value => value?,
        },
    };
    let Some(value) = value else {
        // Deleted here, so there too: in whichever format it is, or both.
        while files(next)? != (None, None) {
            store::delete_secret(next, name)?;
        }
        return Ok(Merged::Done);
    };
    let Some(project_path) = written_for else {
        return Ok(Merged::Unclear);
    };
    let is_done = side == Side::Remote
        && theirs.written_for() == written_for
        && rekey::is_current(&theirs, &age::collect_recipients(next, project_path)?);
    if !is_done {
        // A local file is never copied. It can hold earlier values that were not
        // pushed either, for recipients who were removed since. Its value is
        // encrypted afresh instead, on top of the history the remote has.
        rekey::write_value(next, name, value, project_path)?;
    }
    Ok(Merged::Done)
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

/// Whether `path` is a file like those that himitsu writes, on both sides of a
/// diff. `modes` is what `git diff-tree` says about it, starting with the two
/// modes. Only the contents of such a file can be carried over.
fn is_plain_file(modes: &str, path: &str) -> bool {
    let mut modes = modes.trim_start_matches(':').split(' ').take(2);
    // This stands for bytes that are not UTF-8, so it is not the file's name.
    !path.contains(char::REPLACEMENT_CHARACTER)
        && modes.all(|mode| ["100644", "000000"].contains(&mode))
}

/// Whether himitsu manages the file at `path`: one in its own folder, or, as a
/// recipients directory can be elsewhere, a public key or the description of one.
/// `is_here` says whether local commits have, or had, a file.
fn is_managed(path: &str, is_here: impl Fn(&str) -> bool) -> bool {
    let described = path.strip_suffix(".yaml").map(|name| format!("{name}.pub"));
    path.starts_with(".himitsu/")
        || path.ends_with(".pub")
        || described.is_some_and(|key| is_here(&key))
}

/// The name of the secret stored at `path`, which is relative to the store.
fn secret_name(path: &str) -> Option<&str> {
    let file = path.strip_prefix(".himitsu/secrets/")?;
    file.strip_suffix(".yaml")
        .or_else(|| file.strip_suffix(".age"))
}

/// The contents of the file at `path`, which is relative to `store`, if it exists.
fn read_file(store: &Path, path: &str) -> Result<Option<Vec<u8>>> {
    // What a link leads to would be compared, and overwritten.
    let mut parts = Path::new(path).ancestors();
    if let Some(link) = parts.find(|part| store.join(part).is_symlink()) {
        return Err(HimitsuError::Git(format!(
            "{} is a link, which himitsu does not follow; \
             rebase and push your local commits with git first",
            link.display()
        )));
    }
    match std::fs::read(store.join(path)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(std::io::Error::new(e.kind(), format!("{path}: {e}")).into()),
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
