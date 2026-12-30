use std::path::Path;

use ::age::x25519::{Identity, Recipient};
use clap::Args;

use super::Context;
use crate::crypto::secret_value::Decoded;
use crate::crypto::{age, secret_value};
use crate::error::{HimitsuError, Result};
use crate::proto::SecretValue;
use crate::remote::store;

/// Re-encrypt secrets for the current recipient set.
#[derive(Debug, Args)]
pub struct RekeyArgs {
    /// Path prefix to filter which secrets to re-encrypt. If omitted, checks all.
    pub path: Option<String>,
    /// Re-encrypt every matched secret, for the recipients in use here: the
    /// project's with `--project`, or else the store's.
    #[arg(long)]
    pub force: bool,
}

/// Which secrets to rekey.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Those whose recipients have changed, if their files say who these are.
    Known,
    /// Also files from earlier versions. They do not say, and are taken to be for
    /// the recipients in use here.
    Changed,
    /// All of them, for the recipients in use here.
    All,
}

/// What a rekey did.
#[derive(Debug, Default)]
pub struct Rekeyed {
    /// How many secrets were re-encrypted.
    pub count: usize,
    /// How many were left alone although their recipients have changed.
    pub left: usize,
}

/// Re-encrypt secrets in `ctx.store`.
///
/// Unless `scope` is [`Scope::All`], a secret stays with the recipients it was
/// written for: the store's, or those of the project it was set in.
/// `path_prefix`, if given, limits re-encryption to secrets under that prefix.
pub fn rekey_store(ctx: &Context, path_prefix: Option<&str>, scope: Scope) -> Result<Rekeyed> {
    let identities = ctx.load_identities()?;
    let all_paths = store::list_secrets(&ctx.store, None)?;
    let paths_to_process: Vec<String> = match path_prefix {
        Some(prefix) => {
            let pfx_slash = format!("{prefix}/");
            all_paths
                .into_iter()
                .filter(|p| p == prefix || p.starts_with(&pfx_slash))
                .collect()
        }
        None => all_paths,
    };

    let mut done = Rekeyed::default();
    let mut for_nobody = Vec::new();
    for path in &paths_to_process {
        let meta = store::read_secret_meta(&ctx.store, path)?;
        let in_use = ctx.recipients_path.as_deref();
        let project_path = match scope {
            Scope::All => in_use,
            Scope::Known | Scope::Changed => meta.written_for().unwrap_or(in_use),
        };
        let recipients = age::collect_recipients(&ctx.store, project_path)?;
        if scope != Scope::All {
            if is_current(&meta, &recipients) {
                continue;
            }
            if scope == Scope::Known && meta.written_for().is_none() {
                done.left += 1;
                continue;
            }
            if recipients.is_empty() {
                for_nobody.push(path.as_str());
                continue;
            }
            // A project's secret is for its own people to re-encrypt.
            let is_mine = |id: &Identity| recipients.contains(&id.to_public());
            if meta.project_recipients_path.is_some() && !identities.iter().any(is_mine) {
                done.left += 1;
                continue;
            }
        }
        let value = read_value(&ctx.store, path, &identities)?;
        write_value(&ctx.store, path, value, project_path)?;
        done.count += 1;
    }
    if !for_nobody.is_empty() {
        return Err(HimitsuError::Recipient(format!(
            "the folder that lists who these are for is empty: {}. Whoever could read them \
             still can. Add a recipient there, delete them, or give them to others with \
             `himitsu rekey --force <secret>`",
            for_nobody.join(", ")
        )));
    }
    Ok(done)
}

/// Whether the recipients recorded in a secret are `recipients`.
///
/// Never so if there are none: a `.age` file does not record any either.
pub(super) fn is_current(meta: &store::SecretMeta, recipients: &[Recipient]) -> bool {
    let mut recorded = meta.recipients.clone();
    recorded.sort();
    recorded.dedup();
    !recipients.is_empty() && recipients.iter().map(ToString::to_string).eq(recorded)
}

/// Decrypt the current value of the secret at `path`.
pub(super) fn read_value(store: &Path, path: &str, identities: &[Identity]) -> Result<Decoded> {
    let payload = store::read_secret_payload(store, path)?;
    let plaintext = match age::decrypt_with_identities(&payload.ciphertext, identities) {
        Ok(plaintext) => plaintext,
        Err(_) if payload.legacy_proto_envelope => payload.ciphertext,
        Err(HimitsuError::DecryptionFailed(e)) => {
            return Err(HimitsuError::DecryptionFailed(format!("{path}: {e}")));
        }
        Err(e) => return Err(e),
    };
    Ok(secret_value::decode_with_legacy_environment(
        &plaintext,
        payload.legacy_environment.as_deref(),
    ))
}

/// Write `value` as the newest version of the secret at `path`, encrypted for the
/// recipients of `store`, or for those that `project_path` lists there.
pub(super) fn write_value(
    store: &Path,
    path: &str,
    value: Decoded,
    project_path: Option<&str>,
) -> Result<()> {
    let recipients = age::collect_recipients(store, project_path)?;
    if recipients.is_empty() {
        return Err(HimitsuError::Recipient(format!(
            "no recipients found for {path}"
        )));
    }
    let value = SecretValue {
        data: value.data,
        content_type: String::new(),
        annotations: value.annotations,
        totp: value.totp,
        url: value.url,
        expires_at: value.expires_at,
        description: value.description,
        env_key: value.env_key,
        tags: value.tags,
    };
    let ciphertext = age::encrypt(&secret_value::encode(&value), &recipients)?;
    store::write_secret(store, path, &ciphertext, &recipients, project_path)
}

pub fn run(args: RekeyArgs, ctx: &Context) -> Result<()> {
    let scope = if args.force {
        Scope::All
    } else {
        Scope::Changed
    };
    let Rekeyed { count, left } = rekey_store(ctx, args.path.as_deref(), scope)?;
    println!("Re-encrypted {count} secret(s)");
    if left > 0 {
        eprintln!("warning: {left} secret(s) left to a project that does not list your key");
    }
    Ok(())
}
