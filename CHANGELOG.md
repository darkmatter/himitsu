# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- TUI search starts in All. Ctrl+I cycles through the stores in context, with one header indicator for the selected scope. If your public key is missing from the active store, you can join it directly from the confirmation dialog.
- `himitsu migrate envs [--dry-run]`: one-shot migration command that:
- Folds `environment` proto field into `tags` for every secret in the store
- Rewrites `.himitsu.yaml` `envs:` → `codegen:` with selector translation
- Removes the legacy env-cache SQLite file
- Creates `.himitsu.yaml.bak` backup before rewriting
- Auto-fold-on-read: secrets with the legacy `environment` proto field set will have that value automatically folded into `tags` on decode (non-mutating — the on-disk file is not modified by reads alone).
- TUI path expansion now accepts the `ctrl+x ctrl+=` leader chord
- `himitsu set <path> [value]` (alias `add`) can now take the secret's value from a local file with `--file <path>`; exactly one of the literal `<value>` argument or `--file` is accepted. The file is read as raw bytes with no MIME or filename metadata recorded -- binary content and trailing whitespace roundtrip byte-for-byte via `himitsu read` / `himitsu get`.
- New public pure reference-grammar parser `reference::ReferenceExpr` (`parse(&str)`): recognizes `tag:<name>`, `path:<path>`, bare slash paths, unresolved bare names, trailing-slash path prefixes (`personal/`, equivalent to `personal/*`), provider-qualified refs (`github:acme/secrets#path`), and explicit `store:provider:org/repo` refs. Rejects malformed input via the existing validators, including org/repo traversal and extra slug segments in qualified/store refs (`config::validate_remote_slug`). Parser-only (hm-zn6): no IO, no store lookup, bare-name tag-vs-path ambiguity is retained for the future resolver, and `himitsu exec` / `himitsu codegen` behavior is unchanged — nothing consumes the new parser yet.
- New store-local tag-definition storage API `himitsu::remote::tag_store` (hm-cw1, storage-only): `TagDefinition { description, keys }` persisted at `<store>/.himitsu/tags/<name>.yaml` with `create_tag` (no-clobber), `read_tag` (re-validates on read), `update_tag`/`delete_tag` (missing tag is a `TagNotFound` error), and `list_tags` (sorted; empty when the tags directory is missing). Every function takes an explicit caller-supplied store root — no global-store resolution convention. `keys` are reference strings (never secret values), validated with `crypto::tags::validate_tag` for names (plus `.`/`..`/path-escape rejection) and `reference::ReferenceExpr::parse` for entries; writes are atomic (temp-file + rename). Storage only — no resolver, CLI, TUI, or codegen change; nothing consumes the API yet and `himitsu` runtime behavior is unchanged.
- TUI search starts in All. Ctrl+I cycles through the stores in context, with one header indicator for the selected scope. If your public key is missing from the active store, you can join it directly from the confirmation dialog
- TUI new-secret form shows compact context hints on short terminals: existing paths matching the typed path, existing tags matching the typed tag with secret counts, per-step format guidance, and a step progress tracker

### Changed
- `himitsu sync` no longer rekeys by default. `--rekey` rewrites only recipient-drifted secrets, and `himitsu rekey --force` rewrites every matched secret
- Made `himitsu sync` skip commit and push for a store whose pull fails, continuing with remaining stores instead
- `himitsu sync` pushes every local commit the remote lacks, always to `origin`, and exits non-zero when a store could not be synced or the rekey it was asked for failed. It does not bring back a branch or commits that origin dropped
- `himitsu sync` with `--remote`, `--project` or `--store` syncs only the store they select, as does the GitHub Action with its `remote` input. `himitsu sync org/repo` fails when that store is not checked out; it used to skip it
- A secret stays with the recipients it was written for: the store's, or those of the project it was set in, if that sets a `recipients_path`. `set`, `rekey`, `sync`, `tag` and edits in the TUI used to encrypt it for the recipients in use where they ran, which opened a project's secret to the whole store. `himitsu rekey --force` still does that, and `himitsu --project set` refuses a secret that is for others. A project's `recipients_path` now wins over the store's own. Secrets from earlier versions do not record whom they are for: `himitsu rekey` treats them as before, while `himitsu sync --rekey` and the TUI's sync leave them to it

### Deprecated
- Proto fields `SecretEntry.environment`, `SecretEnvelope.environment`, `StoreManifest.environments`: marked `[deprecated = true]`. Writing these fields is disabled. A follow-up release will replace them with `reserved`. Rollback to a pre-migration binary is NOT supported once secrets have been re-encrypted by the new binary.

### Fixed
- `himitsu exec --tag <TAG> -- <cmd>` no longer needs a ref. The tags alone select the secrets, the same as `tag:<TAG>`.
- `himitsu sync` and the TUI's sync keep local edits when both sides have new commits. They used to give up, or leave the store in a half-finished rebase. Secrets are now compared by value, so an edit made before pulling a rekey survives and is encrypted for the current recipients. A secret whose value, or the project it is for, changed on both sides stops the sync; `--prefer local` or `--prefer remote` settles it. So does an unpushed edit from an earlier version, which does not say whom the secret is for; `himitsu rekey --force <secret>` settles that.
- `set`, `write`, `rekey` and every other mutation warn when their change could not be committed or pushed. `himitsu check` and the TUI header report commits that were not pushed instead of "up to date" and "synced".
- When a pull could not update a submodule of the store, the next change no longer commits the submodule's old version. A change inside such a submodule is reported until the submodule is updated.
- `himitsu remote add` and `himitsu init --name` no longer discard the unpushed commits of a store that is already checked out.
- A secret records the recipients it was encrypted for. In a store with `recipients_path` set it recorded the keys in the default folder, so `himitsu rekey` could skip a secret that a removed recipient can still read. Run `himitsu rekey --force` once in such a store.
- Recipients in a `recipients_path` outside `.himitsu/` are committed and pushed. They used to stay in the working tree, and nothing said so.
- An edit in the TUI is not saved over a change that something else made to the secret in the meantime.
- Reading a secret in an old protobuf envelope that your key cannot decrypt fails. It used to return the ciphertext as the value.
- A store's own `recipients_path` also applies to qualified references such as `github:org/repo#prod/KEY`. If the store's config cannot be read, writing a secret fails; it used to encrypt it for the default folder.
- `himitsu join` now reads `key.pub`, so joining a store no longer requires the private key to be on disk.
- `himitsu exec` now correctly exits 1 when a selector matches no secrets.
- All secret-path subcommands (`get`, `read`, `set`, `write`, `ls`, `rekey`, `exec`) now emit `himitsu __complete-paths --fuzzy` in generated shell completions; previously `exec` was explicitly excluded from fuzzy matching
- Fitted the new-secret form on short terminals by degrading header, footer, and non-focused fields and hiding the toast/hint strip while the form fills the screen