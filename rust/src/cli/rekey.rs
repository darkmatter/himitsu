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
    /// Re-encrypt every matched secret, even when its recipients are current.
    #[arg(long)]
    pub force: bool,
}

/// Re-encrypt secrets in `ctx.store` for the current recipient set.
///
/// By default, only secrets whose stored recipient metadata differs from the
/// effective recipient set are rewritten. `force` re-encrypts every matched
/// secret. Returns the count of re-encrypted secrets.
/// `path_prefix`, if given, limits re-encryption to secrets under that prefix.
pub fn rekey_store(ctx: &Context, path_prefix: Option<&str>, force: bool) -> Result<usize> {
    let identities = ctx.load_identities()?;
    let recipients = age::collect_recipients(&ctx.store, ctx.recipients_path.as_deref())?;
    if recipients.is_empty() {
        return Err(HimitsuError::Recipient("no recipients found".into()));
    }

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

    let mut count = 0;
    for path in &paths_to_process {
        if !force && is_current(&ctx.store, path, &recipients)? {
            continue;
        }
        let value = read_value(&ctx.store, path, &identities)?;
        write_value(&ctx.store, path, value, &recipients)?;
        count += 1;
    }
    Ok(count)
}

/// Whether the recipients recorded in the secret at `path` are `recipients`.
pub(super) fn is_current(store: &Path, path: &str, recipients: &[Recipient]) -> Result<bool> {
    let mut recorded = store::read_secret_meta(store, path)?.recipients;
    recorded.sort();
    recorded.dedup();
    Ok(recipients.iter().map(ToString::to_string).eq(recorded))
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

/// Encrypt `value` to `recipients` and write it as the newest version of the
/// secret at `path`.
pub(super) fn write_value(
    store: &Path,
    path: &str,
    value: Decoded,
    recipients: &[Recipient],
) -> Result<()> {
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
    let ciphertext = age::encrypt(&secret_value::encode(&value), recipients)?;
    store::write_secret(store, path, &ciphertext, recipients)
}

pub fn run(args: RekeyArgs, ctx: &Context) -> Result<()> {
    let count = rekey_store(ctx, args.path.as_deref(), args.force)?;
    let recipients = age::collect_recipients(&ctx.store, ctx.recipients_path.as_deref())?;
    println!(
        "Re-encrypted {count} secret(s) for {} recipient(s)",
        recipients.len()
    );
    Ok(())
}
