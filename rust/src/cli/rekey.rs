use clap::Args;

use super::Context;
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
    let recipient_names: Vec<String> = recipients.iter().map(ToString::to_string).collect();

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
        let mut current_recipients = store::read_secret_meta(&ctx.store, path)?.recipients;
        current_recipients.sort();
        current_recipients.dedup();
        if !force && current_recipients == recipient_names {
            continue;
        }
        let payload = store::read_secret_payload(&ctx.store, path)?;
        let plaintext = match age::decrypt_with_identities(&payload.ciphertext, &identities) {
            Ok(plaintext) => plaintext,
            Err(_) if payload.legacy_proto_envelope => payload.ciphertext,
            Err(err) => return Err(err),
        };
        let decoded = secret_value::decode_with_legacy_environment(
            &plaintext,
            payload.legacy_environment.as_deref(),
        );
        let value = SecretValue {
            data: decoded.data,
            content_type: String::new(),
            annotations: decoded.annotations,
            totp: decoded.totp,
            url: decoded.url,
            expires_at: decoded.expires_at,
            description: decoded.description,
            env_key: decoded.env_key,
            tags: decoded.tags,
        };
        let new_ciphertext = age::encrypt(&secret_value::encode(&value), &recipients)?;
        store::write_secret(&ctx.store, path, &new_ciphertext)?;
        count += 1;
    }
    Ok(count)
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
