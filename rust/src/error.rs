use std::path::PathBuf;

/// Top-level error type for himitsu.
#[derive(Debug, thiserror::Error)]
pub enum HimitsuError {
    // ── Config & project ───────────────────────────────────────────────
    #[error("config file not found: {0}")]
    ConfigNotFound(PathBuf),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("project config required: {0}")]
    ProjectConfigRequired(String),

    // ── Crypto ──────────────────────────────────────────────────────────
    #[error("encryption failed: {0}")]
    EncryptionFailed(String),

    #[error("decryption failed: {0}")]
    DecryptionFailed(String),

    #[error("keychain error: {0}")]
    Keychain(String),

    // ── Secrets & references ────────────────────────────────────────────
    #[error("secret not found: {0}")]
    SecretNotFound(String),

    #[error("invalid reference: {0}")]
    InvalidReference(String),

    /// A tag-selector string failed to parse.
    #[error("invalid selector: {0}")]
    InvalidSelector(String),

    /// A store-local tag definition was not found.
    #[error("tag not found: {0}")]
    TagNotFound(String),

    /// Selector matched no secrets — subprocess not launched.
    #[error("selector '{0}' matched no secrets")]
    ExecEmptyMatch(String),

    #[error("recipient error: {0}")]
    Recipient(String),

    // ── Stores & remotes ────────────────────────────────────────────────
    #[error("remote not found: {0}")]
    RemoteNotFound(String),

    #[error("remote error: {0}")]
    Remote(String),

    #[error("store not found: {0}")]
    StoreNotFound(String),

    #[error(
        "ambiguous store — multiple stores found: {0:?}\n  \
         Use --remote <org/repo> or run `himitsu remote default <org/repo>` to set a default."
    )]
    AmbiguousStore(Vec<String>),

    #[error("git error: {0}")]
    Git(String),

    /// Changes that exist only in the store's working tree.
    #[error("saved but not committed: {0}")]
    NotCommitted(String),

    /// Commits that exist only in the local checkout.
    #[error("committed locally but not pushed: {0}")]
    NotPushed(String),

    /// Secrets (or store files) that changed both here and on the remote.
    #[error(
        "changed both here and on the remote: {}. Nothing was merged or pushed; \
         keep one side with `himitsu sync --prefer local` or `--prefer remote`",
        .0.join(", ")
    )]
    SyncConflict(Vec<String>),

    /// Secrets that cannot be encrypted again without guessing who they are for.
    #[error(
        "last changed by an earlier version of himitsu, which did not record who they \
         are for: {}. Nothing was changed; run `himitsu rekey --force [secret]`, \
         with `--project` for the secrets of a project, and try again",
        .0.join(", ")
    )]
    UnclearRecipients(Vec<String>),

    /// A secret that is not what it was when the user opened it to edit it.
    #[error("{0} was changed in the meantime; open it again and repeat the edit")]
    ChangedMeanwhile(String),

    // ── Output generation & external tooling ────────────────────────────
    #[error("generate error: {0}")]
    GenerateError(String),

    #[error("external tool error: {0}")]
    External(String),

    #[error("not supported: {0}")]
    NotSupported(String),

    // ── Serialization & I/O (auto-converted via `?`) ────────────────────
    #[error("YAML parse error: {0}")]
    Yaml(#[from] serde_yaml::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience alias used throughout the crate.
pub type Result<T> = std::result::Result<T, HimitsuError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_messages() {
        let err = HimitsuError::SecretNotFound("prod/API_KEY".into());
        assert_eq!(err.to_string(), "secret not found: prod/API_KEY");

        let err = HimitsuError::ConfigNotFound(PathBuf::from("/tmp/missing.yaml"));
        assert_eq!(err.to_string(), "config file not found: /tmp/missing.yaml");
    }

    #[test]
    fn io_error_converts() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let err: HimitsuError = io_err.into();
        assert!(matches!(err, HimitsuError::Io(_)));
    }

    #[test]
    fn yaml_error_converts() {
        let yaml_err: std::result::Result<String, _> = serde_yaml::from_str("{{invalid");
        let err: HimitsuError = yaml_err.unwrap_err().into();
        assert!(matches!(err, HimitsuError::Yaml(_)));
    }
}
