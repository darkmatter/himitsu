use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ::age::x25519::Recipient;
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::error::{HimitsuError, Result};
use crate::proto;

// ── Store-internal layout ──────────────────────────────────────────────────
//
//   store/.himitsu/secrets/<path>.yaml
//   store/.himitsu/recipients/<name>.pub          (flat)
//   store/.himitsu/recipients/<name>.yaml         (optional metadata)
//   store/.himitsu/config.yaml                    (groups mapping)
//
// Secret files use a SOPS-inspired YAML envelope:
//
//   value: ENC[age,<base64-encoded-age-ciphertext>]
//   sops:
//     version: 2
//     created_at: '2024-01-10'
//     lastmodified: '2024-01-15T10:23:45Z'
//     age:
//       - recipient: age1abc...
//     project_recipients_path: team                 (optional)
//     history:
//       - modified_at: '2024-01-10T08:00:00Z'
//         value: ENC[age,<base64-encoded-age-ciphertext>]
//
// The `sops:` block is always plaintext (metadata); only the `value` fields
// inside `ENC[age,...]` wrappers are encrypted.  Binary values are handled
// transparently: age operates on raw bytes, and the ciphertext is base64-
// encoded for storage.
//
// On read, `.age` (legacy binary) files are still accepted so that existing
// stores do not break.  On write, only `.yaml` is produced.

/// Maximum number of historical versions retained per secret.
const MAX_HISTORY: usize = 10;

/// Envelope version. From 2 on, an envelope says who can read the secret: `age`
/// has the keys it is encrypted for, and `project_recipients_path` where they are
/// listed. Earlier ones have no version, and their `age` has the keys in the
/// default folder, whoever the secret was for.
const ENVELOPE_VERSION: u64 = 2;

// ── Envelope types ─────────────────────────────────────────────────────────

/// An age-encrypted value serialised as `ENC[age,<base64>]`.
///
/// The inner bytes are the raw age binary ciphertext.  Base64 encoding makes
/// the value safe to embed in YAML without escaping.
#[derive(Debug, Clone)]
pub struct EncValue(pub Vec<u8>);

impl Serialize for EncValue {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let b64 = STANDARD.encode(&self.0);
        s.serialize_str(&format!("ENC[age,{b64}]"))
    }
}

impl<'de> Deserialize<'de> for EncValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let s = String::deserialize(d)?;
        let inner = s
            .strip_prefix("ENC[age,")
            .and_then(|s| s.strip_suffix(']'))
            .ok_or_else(|| serde::de::Error::custom(format!("expected ENC[age,...], got {s:?}")))?;
        let bytes = STANDARD
            .decode(inner)
            .map_err(|e| serde::de::Error::custom(format!("base64 decode failed: {e}")))?;
        Ok(EncValue(bytes))
    }
}

/// One entry in the version history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// ISO 8601 datetime of the previous write.
    pub modified_at: String,
    /// The previous ciphertext.
    pub value: EncValue,
}

/// Age recipient entry in the `sops:` metadata block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgeRecipientMeta {
    /// The age public key of the recipient.
    pub recipient: String,
}

/// The `himitsu:` metadata block — always stored in plaintext.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HimitsuMeta {
    /// [`ENVELOPE_VERSION`], or `None` in an envelope older than that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// ISO 8601 date when this secret was first created.
    pub created_at: String,
    /// ISO 8601 datetime of the most recent write.
    pub lastmodified: String,
    /// Age recipients that can decrypt this secret.
    pub age: Vec<AgeRecipientMeta>,
    /// The recipients directory of the project that this secret was written for,
    /// if that project sets one. The store's own list applies otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_recipients_path: Option<String>,
    /// Previous versions, newest first, capped at [`MAX_HISTORY`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistoryEntry>,
}

/// The full YAML envelope stored as one `.yaml` file per secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretEnvelope {
    /// The current encrypted value.
    pub value: EncValue,
    /// Plaintext metadata block.
    pub himitsu: HimitsuMeta,
}

/// Lightweight metadata returned without loading the ciphertext.
#[derive(Debug, Clone, Default)]
pub struct SecretMeta {
    pub created_at: Option<String>,
    pub lastmodified: Option<String>,
    pub recipients: Vec<String>,
    pub version: Option<u64>,
    pub project_recipients_path: Option<String>,
}

impl SecretMeta {
    /// Whom this secret is for: the `project_path` that `collect_recipients` takes.
    /// `None` if the file does not say, as those from earlier versions do not.
    pub fn written_for(&self) -> Option<Option<&str>> {
        self.version
            .map(|_| self.project_recipients_path.as_deref())
    }
}

/// Ciphertext plus legacy proto-envelope metadata recovered from older `.age`
/// files.
#[derive(Debug, Clone, Default)]
pub struct SecretPayload {
    pub ciphertext: Vec<u8>,
    pub legacy_environment: Option<String>,
    /// Set if `ciphertext` is from a proto envelope that holds the value as it is,
    /// without encryption.
    pub legacy_proto_envelope: bool,
}

// ── Path helpers ───────────────────────────────────────────────────────────

/// Path to the secrets directory inside a store.
pub fn secrets_dir(store: &Path) -> PathBuf {
    store.join(".himitsu").join("secrets")
}

/// Path to the recipients directory inside a store.
pub fn recipients_dir(store: &Path) -> PathBuf {
    store.join(".himitsu").join("recipients")
}

/// Path to the recipients directory in `store`: `project_path`, which a project
/// sets for its own secrets, or else the one that the store's config sets, or else
/// the default.
pub fn recipients_dir_with_override(store: &Path, project_path: Option<&str>) -> Result<PathBuf> {
    if let Some(path) = project_path {
        return Ok(store.join(path));
    }
    let own = load_store_config(store)?.recipients_path;
    Ok(own.map_or_else(|| recipients_dir(store), |path| store.join(path)))
}

/// Path to the store's own config file.
pub fn store_config_path(store: &Path) -> PathBuf {
    store.join(".himitsu").join("config.yaml")
}

// ── Store-internal config.yaml ─────────────────────────────────────────────

/// Store-internal `config.yaml` shape.
///
/// Persists both the recipients-path override and the group → member mapping.
/// Unknown fields are preserved on round-trip via `#[serde(flatten)]` only
/// for known keys; anything else is silently dropped.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoreFileConfig {
    /// Override for the recipients directory path within the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipients_path: Option<String>,

    /// Recipients block — currently only a group → members mapping.
    #[serde(default, skip_serializing_if = "RecipientsBlock::is_empty")]
    pub recipients: RecipientsBlock,
}

/// Recipients-related store config.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecipientsBlock {
    /// Group name → ordered list of recipient names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Vec<String>>,
}

impl RecipientsBlock {
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

/// Load the store-internal config.yaml, returning defaults if absent.
pub fn load_store_config(store: &Path) -> Result<StoreFileConfig> {
    let path = store_config_path(store);
    if !path.exists() {
        return Ok(StoreFileConfig::default());
    }
    let contents = std::fs::read_to_string(&path)?;
    if contents.trim().is_empty() {
        return Ok(StoreFileConfig::default());
    }
    serde_yaml::from_str(&contents).map_err(|e| {
        HimitsuError::InvalidConfig(format!(
            "failed to parse store config at {}: {e}",
            path.display()
        ))
    })
}

/// Write the store-internal config.yaml (creating parent dirs).
pub fn save_store_config(store: &Path, cfg: &StoreFileConfig) -> Result<()> {
    let path = store_config_path(store);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let yaml = serde_yaml::to_string(cfg)?;
    std::fs::write(&path, yaml)?;
    Ok(())
}

// ── Secret I/O ─────────────────────────────────────────────────────────────

/// Write an encrypted secret to `.himitsu/secrets/<path>.yaml`.
///
/// - Records `recipients`, which must be the ones it was encrypted for, and the
///   `project_path` they were collected with: a later rekey goes by both.
/// - On first write: sets `sops.created_at` to today's UTC date.
/// - On subsequent writes: preserves `created_at` and pushes the previous
///   value into `sops.history` (capped at [`MAX_HISTORY`] entries).
/// - Also removes any legacy `.age` file at the same path, if present.
pub fn write_secret(
    store: &Path,
    secret_path: &str,
    ciphertext: &[u8],
    recipients: &[Recipient],
    project_path: Option<&str>,
) -> Result<()> {
    let yaml_path = secrets_dir(store).join(format!("{secret_path}.yaml"));

    // Preserve metadata from any existing envelope.
    let (created_at, history) = if yaml_path.exists() {
        let existing = read_envelope(&yaml_path)?;
        let mut h = existing.himitsu.history;
        h.insert(
            0,
            HistoryEntry {
                modified_at: existing.himitsu.lastmodified.clone(),
                value: existing.value,
            },
        );
        h.truncate(MAX_HISTORY);
        (existing.himitsu.created_at, h)
    } else {
        (today(), vec![])
    };

    let age = recipients
        .iter()
        .map(|r| AgeRecipientMeta {
            recipient: r.to_string(),
        })
        .collect();

    let envelope = SecretEnvelope {
        value: EncValue(ciphertext.to_vec()),
        himitsu: HimitsuMeta {
            version: Some(ENVELOPE_VERSION),
            created_at,
            lastmodified: utc_datetime(),
            age,
            project_recipients_path: project_path.map(str::to_string),
            history,
        },
    };

    if let Some(parent) = yaml_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&yaml_path, serde_yaml::to_string(&envelope)?)?;

    // Remove legacy binary .age file at the same path if it exists.
    let legacy = secrets_dir(store).join(format!("{secret_path}.age"));
    if legacy.exists() {
        let _ = std::fs::remove_file(&legacy);
    }

    Ok(())
}

/// Read the raw age ciphertext from `.himitsu/secrets/<path>.yaml`.
///
/// Falls back to the legacy binary `.age` format for backward compatibility.
pub fn read_secret(store: &Path, secret_path: &str) -> Result<Vec<u8>> {
    Ok(read_secret_payload(store, secret_path)?.ciphertext)
}

/// Read the raw age ciphertext and any legacy proto-envelope metadata from a
/// secret file.
#[allow(deprecated)]
pub fn read_secret_payload(store: &Path, secret_path: &str) -> Result<SecretPayload> {
    let yaml_path = secrets_dir(store).join(format!("{secret_path}.yaml"));
    if yaml_path.exists() {
        return Ok(SecretPayload {
            ciphertext: read_envelope(&yaml_path)?.value.0,
            ..Default::default()
        });
    }

    // Legacy binary age format.
    let age_path = secrets_dir(store).join(format!("{secret_path}.age"));
    if age_path.exists() {
        let bytes = std::fs::read(&age_path)?;
        if let Ok(envelope) = proto::SecretEnvelope::decode(bytes.as_slice())
            && !envelope.ciphertext.is_empty()
        {
            return Ok(SecretPayload {
                legacy_environment: (!envelope.environment.is_empty())
                    .then_some(envelope.environment),
                legacy_proto_envelope: !envelope.ciphertext.starts_with(b"age-encryption.org/"),
                ciphertext: envelope.ciphertext,
            });
        }
        return Ok(SecretPayload {
            ciphertext: bytes,
            ..Default::default()
        });
    }

    Err(HimitsuError::SecretNotFound(secret_path.to_string()))
}

/// Read only the plaintext metadata from a secret file (no decryption needed).
///
/// Returns a default `SecretMeta` if the file does not exist or is legacy.
pub fn read_secret_meta(store: &Path, secret_path: &str) -> Result<SecretMeta> {
    let yaml_path = secrets_dir(store).join(format!("{secret_path}.yaml"));
    if yaml_path.exists() {
        let envelope = read_envelope(&yaml_path)?;
        return Ok(SecretMeta {
            created_at: Some(envelope.himitsu.created_at),
            lastmodified: Some(envelope.himitsu.lastmodified),
            recipients: envelope
                .himitsu
                .age
                .into_iter()
                .map(|r| r.recipient)
                .collect(),
            version: envelope.himitsu.version,
            project_recipients_path: envelope.himitsu.project_recipients_path,
        });
    }
    Ok(SecretMeta::default())
}

/// Delete a secret file.
pub fn delete_secret(store: &Path, secret_path: &str) -> Result<()> {
    let yaml_path = secrets_dir(store).join(format!("{secret_path}.yaml"));
    if yaml_path.exists() {
        std::fs::remove_file(&yaml_path)?;
        return Ok(());
    }
    let age_path = secrets_dir(store).join(format!("{secret_path}.age"));
    if age_path.exists() {
        std::fs::remove_file(&age_path)?;
        return Ok(());
    }
    Err(HimitsuError::SecretNotFound(secret_path.to_string()))
}

/// Rename (move) a secret from `from` to `to`, preserving the SOPS-style
/// envelope (`created_at`, `history`, recipients). Bumps `lastmodified` to
/// reflect the rename and removes the old file.
///
/// Errors if:
/// - `from` does not exist (legacy `.age` files are not supported as a rename
///   source — they have no envelope to preserve; callers should write through
///   the new path instead).
/// - `to` already exists (refuses to clobber an unrelated secret).
/// - `to` resolves to the same path as `from` (no-op error so the caller can
///   surface a clear message instead of silently doing nothing).
pub fn rename_secret(store: &Path, from: &str, to: &str) -> Result<()> {
    if from == to {
        return Err(HimitsuError::InvalidReference(
            "rename target equals source".into(),
        ));
    }
    let base = secrets_dir(store);
    let from_yaml = base.join(format!("{from}.yaml"));
    let to_yaml = base.join(format!("{to}.yaml"));
    let to_age = base.join(format!("{to}.age"));

    if !from_yaml.exists() {
        // Legacy .age sources are intentionally unsupported: rewriting through
        // the new path on a normal save will create a fresh envelope at the
        // new location, which is the simplest correct upgrade story.
        return Err(HimitsuError::SecretNotFound(from.to_string()));
    }
    if to_yaml.exists() || to_age.exists() {
        return Err(HimitsuError::InvalidReference(format!(
            "secret already exists at {to}"
        )));
    }

    let envelope = read_envelope(&from_yaml)?;
    let renamed = SecretEnvelope {
        value: envelope.value,
        himitsu: HimitsuMeta {
            // Touch lastmodified so consumers can see the rename event.
            lastmodified: utc_datetime(),
            ..envelope.himitsu
        },
    };

    if let Some(parent) = to_yaml.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&to_yaml, serde_yaml::to_string(&renamed)?)?;
    std::fs::remove_file(&from_yaml)?;

    // Best-effort: prune any now-empty parent directories left over from the
    // old path so listings don't show ghost folders. Stops at `secrets_dir`.
    if let Some(mut p) = from_yaml.parent().map(Path::to_path_buf) {
        while p.starts_with(&base) && p != base {
            if std::fs::read_dir(&p)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&p);
                if let Some(parent) = p.parent() {
                    p = parent.to_path_buf();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    }

    Ok(())
}

/// List all secret paths in the store, optionally filtered by a path prefix.
///
/// Returns paths relative to `secrets_dir` without the file extension.
/// Recognises both `.yaml` (current) and `.age` (legacy) files.
pub fn list_secrets(store: &Path, prefix: Option<&str>) -> Result<Vec<String>> {
    let base = secrets_dir(store);
    let mut paths = vec![];
    if !base.exists() {
        return Ok(paths);
    }
    collect_paths_recursive(&base, "", &mut paths)?;
    paths.sort();

    if let Some(pfx) = prefix {
        let pfx_slash = format!("{pfx}/");
        paths.retain(|p| p == pfx || p.starts_with(&pfx_slash));
    }

    Ok(paths)
}

// ── Internal helpers ───────────────────────────────────────────────────────

fn read_envelope(path: &Path) -> Result<SecretEnvelope> {
    let contents = std::fs::read_to_string(path)?;
    serde_yaml::from_str(&contents).map_err(|e| {
        HimitsuError::InvalidConfig(format!(
            "failed to parse secret envelope at {}: {e}",
            path.display()
        ))
    })
}

fn collect_paths_recursive(dir: &Path, prefix: &str, paths: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().to_string();
        if ft.is_dir() {
            let new_prefix = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            collect_paths_recursive(&entry.path(), &new_prefix, paths)?;
        } else if ft.is_file() {
            let key = if let Some(n) = name.strip_suffix(".yaml") {
                n.to_string()
            } else if let Some(n) = name.strip_suffix(".age") {
                n.to_string()
            } else {
                continue;
            };
            let full = if prefix.is_empty() {
                key
            } else {
                format!("{prefix}/{key}")
            };
            paths.push(full);
        }
    }
    Ok(())
}

// ── Date/time helpers (no external date library) ───────────────────────────

/// Current UTC date as `YYYY-MM-DD`.
fn today() -> String {
    civil_date(epoch_secs())
}

/// Current UTC datetime as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_datetime() -> String {
    let secs = epoch_secs();
    let date = civil_date(secs);
    let hms = secs % 86400;
    let h = hms / 3600;
    let m = (hms % 3600) / 60;
    let s = hms % 60;
    format!("{date}T{h:02}:{m:02}:{s:02}Z")
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Convert Unix epoch seconds to a `YYYY-MM-DD` string.
///
/// Uses Howard Hinnant's civil_from_days algorithm.
/// <https://howardhinnant.github.io/date_algorithms.html>
fn civil_date(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86400) as i32;
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe as i32 + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

// ── SecretStore ────────────────────────────────────────────────────────────

/// A resolved secret store with pre-computed directory paths.
///
/// Constructed via [`SecretStore::open`] which resolves the recipients directory
/// once from the store path and optional override. All methods use the resolved
/// paths instead of re-computing `recipients_dir_with_override` on every call.
pub struct SecretStore {
    /// The store root path (e.g. `/path/to/.himitsu`).
    root: PathBuf,
    /// Pre-computed secrets directory.
    secrets: PathBuf,
    /// Pre-computed recipients directory (respecting override).
    recipients: PathBuf,
}

impl SecretStore {
    /// Open a secret store, resolving directory paths once.
    ///
    /// `project_path` comes from `Context.recipients_path`.
    pub fn open(store: &Path, project_path: Option<&str>) -> Result<Self> {
        Ok(Self {
            root: store.to_path_buf(),
            secrets: secrets_dir(store),
            recipients: recipients_dir_with_override(store, project_path)?,
        })
    }

    /// The store root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Pre-computed secrets directory.
    pub fn secrets_dir(&self) -> &Path {
        &self.secrets
    }

    /// Pre-computed recipients directory (with override applied).
    pub fn recipients_dir(&self) -> &Path {
        &self.recipients
    }

    /// Read a secret's raw ciphertext bytes.
    pub fn read_secret(&self, secret_path: &str) -> Result<Vec<u8>> {
        read_secret(&self.root, secret_path)
    }

    /// Read a secret's parsed payload (envelope + metadata).
    pub fn read_secret_payload(&self, secret_path: &str) -> Result<SecretPayload> {
        read_secret_payload(&self.root, secret_path)
    }

    /// Read a secret's metadata only (no ciphertext).
    pub fn read_secret_meta(&self, secret_path: &str) -> Result<SecretMeta> {
        read_secret_meta(&self.root, secret_path)
    }

    /// Write (encrypt) a secret to the store.
    pub fn write_secret(
        &self,
        secret_path: &str,
        ciphertext: &[u8],
        recipients: &[Recipient],
        project_path: Option<&str>,
    ) -> Result<()> {
        write_secret(
            &self.root,
            secret_path,
            ciphertext,
            recipients,
            project_path,
        )
    }

    /// Delete a secret from the store.
    pub fn delete_secret(&self, secret_path: &str) -> Result<()> {
        delete_secret(&self.root, secret_path)
    }

    /// Rename a secret within the store.
    pub fn rename_secret(&self, from: &str, to: &str) -> Result<()> {
        rename_secret(&self.root, from, to)
    }

    /// List secret paths under an optional prefix.
    pub fn list_secrets(&self, prefix: Option<&str>) -> Result<Vec<String>> {
        list_secrets(&self.root, prefix)
    }

    /// Load the store's internal config.yaml.
    pub fn load_config(&self) -> Result<StoreFileConfig> {
        load_store_config(&self.root)
    }

    /// Save the store's internal config.yaml.
    pub fn save_config(&self, cfg: &StoreFileConfig) -> Result<()> {
        save_store_config(&self.root, cfg)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_store() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".himitsu/secrets")).unwrap();
        std::fs::create_dir_all(dir.path().join(".himitsu/recipients")).unwrap();
        dir
    }

    #[test]
    fn write_and_read_secret() {
        let store = make_store();
        let data = b"hello world";
        write_secret(store.path(), "prod/API_KEY", data, &[], None).unwrap();
        let read_back = read_secret(store.path(), "prod/API_KEY").unwrap();
        assert_eq!(read_back, data);
    }

    #[test]
    fn write_creates_yaml_file() {
        let store = make_store();
        write_secret(store.path(), "prod/API_KEY", b"secret", &[], None).unwrap();
        assert!(
            store
                .path()
                .join(".himitsu/secrets/prod/API_KEY.yaml")
                .exists()
        );
    }

    #[test]
    fn yaml_file_contains_enc_prefix() {
        let store = make_store();
        write_secret(store.path(), "prod/KEY", b"val", &[], None).unwrap();
        let content =
            std::fs::read_to_string(store.path().join(".himitsu/secrets/prod/KEY.yaml")).unwrap();
        assert!(content.contains("ENC[age,"), "content: {content}");
        assert!(content.contains("created_at:"), "content: {content}");
        assert!(content.contains("lastmodified:"), "content: {content}");
    }

    #[test]
    fn second_write_preserves_created_at_and_adds_history() {
        let store = make_store();
        write_secret(store.path(), "prod/KEY", b"v1", &[], None).unwrap();
        let after_first =
            read_envelope(&store.path().join(".himitsu/secrets/prod/KEY.yaml")).unwrap();
        let created = after_first.himitsu.created_at.clone();

        write_secret(store.path(), "prod/KEY", b"v2", &[], None).unwrap();
        let after_second =
            read_envelope(&store.path().join(".himitsu/secrets/prod/KEY.yaml")).unwrap();

        assert_eq!(
            after_second.himitsu.created_at, created,
            "created_at must not change"
        );
        assert_eq!(
            after_second.himitsu.history.len(),
            1,
            "should have 1 history entry"
        );
        assert_eq!(after_second.himitsu.history[0].value.0, after_first.value.0);
    }

    #[test]
    fn envelope_says_whom_the_secret_is_for() {
        let store = make_store();
        let check = |path: &str, expected: Option<Option<&str>>| {
            let meta = read_secret_meta(store.path(), path).unwrap();
            assert_eq!(meta.written_for(), expected);
        };
        write_secret(store.path(), "k", b"v", &[], None).unwrap();
        check("k", Some(None));
        write_secret(store.path(), "k", b"v", &[], Some("team")).unwrap();
        check("k", Some(Some("team")));
        rename_secret(store.path(), "k", "renamed").unwrap();
        check("renamed", Some(Some("team")));

        // Earlier versions write neither of the two fields.
        let file = secrets_dir(store.path()).join("renamed.yaml");
        let envelope = std::fs::read_to_string(&file).unwrap();
        let lines = envelope.lines();
        let old: Vec<&str> = lines
            .filter(|line| !line.contains("version:") && !line.contains("project_"))
            .collect();
        std::fs::write(&file, old.join("\n")).unwrap();
        check("renamed", None);
    }

    #[test]
    fn history_is_capped_at_max() {
        let store = make_store();
        for i in 0..=(MAX_HISTORY + 2) {
            write_secret(store.path(), "k", format!("v{i}").as_bytes(), &[], None).unwrap();
        }
        let env = read_envelope(&store.path().join(".himitsu/secrets/k.yaml")).unwrap();
        assert_eq!(env.himitsu.history.len(), MAX_HISTORY);
    }

    #[test]
    fn read_nonexistent_secret_fails() {
        let store = make_store();
        let result = read_secret(store.path(), "prod/MISSING");
        assert!(result.is_err());
    }

    #[test]
    fn list_secrets_returns_all_paths() {
        let store = make_store();
        let base = secrets_dir(store.path());
        std::fs::create_dir_all(base.join("prod")).unwrap();
        std::fs::write(base.join("prod/API_KEY.yaml"), "fake: yaml").unwrap();
        std::fs::write(base.join("prod/DB_PASS.yaml"), "fake: yaml").unwrap();
        std::fs::create_dir_all(base.join("dev")).unwrap();
        std::fs::write(base.join("dev/API_KEY.yaml"), "fake: yaml").unwrap();
        let paths = list_secrets(store.path(), None).unwrap();
        assert_eq!(paths, vec!["dev/API_KEY", "prod/API_KEY", "prod/DB_PASS"]);
    }

    #[test]
    fn list_secrets_filters_by_prefix() {
        let store = make_store();
        let base = secrets_dir(store.path());
        std::fs::create_dir_all(base.join("prod")).unwrap();
        std::fs::write(base.join("prod/API_KEY.yaml"), "fake: yaml").unwrap();
        std::fs::create_dir_all(base.join("dev")).unwrap();
        std::fs::write(base.join("dev/OTHER.yaml"), "fake: yaml").unwrap();
        let paths = list_secrets(store.path(), Some("prod")).unwrap();
        assert_eq!(paths, vec!["prod/API_KEY"]);
    }

    #[test]
    fn delete_secret_removes_yaml_file() {
        let store = make_store();
        write_secret(store.path(), "test/KEY", b"data", &[], None).unwrap();
        assert!(read_secret(store.path(), "test/KEY").is_ok());
        delete_secret(store.path(), "test/KEY").unwrap();
        assert!(read_secret(store.path(), "test/KEY").is_err());
    }

    #[test]
    fn read_secret_meta_returns_created_at() {
        let store = make_store();
        write_secret(store.path(), "prod/KEY", b"val", &[], None).unwrap();
        let meta = read_secret_meta(store.path(), "prod/KEY").unwrap();
        assert!(meta.created_at.is_some());
        let date = meta.created_at.unwrap();
        assert_eq!(date.len(), 10, "date should be YYYY-MM-DD, got: {date}");
    }

    #[test]
    fn recipients_dir_with_override_uses_custom_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = |project| recipients_dir_with_override(tmp.path(), project).unwrap();
        assert_eq!(dir(Some("project")), tmp.path().join("project"));

        // The project's setting wins over the store's own.
        std::fs::create_dir(tmp.path().join(".himitsu")).unwrap();
        std::fs::write(store_config_path(tmp.path()), "recipients_path: own\n").unwrap();
        assert_eq!(dir(Some("project")), tmp.path().join("project"));
        assert_eq!(dir(None), tmp.path().join("own"));
    }

    #[test]
    fn recipients_dir_with_override_none_uses_default() {
        let tmp = tempfile::tempdir().unwrap();
        let default = recipients_dir_with_override(tmp.path(), None).unwrap();
        assert_eq!(default, recipients_dir(tmp.path()));
    }

    #[test]
    fn civil_date_known_values() {
        // 2024-01-15 = 19737 days since epoch
        assert_eq!(civil_date(19737 * 86400), "2024-01-15");
        // Unix epoch itself
        assert_eq!(civil_date(0), "1970-01-01");
    }
}
