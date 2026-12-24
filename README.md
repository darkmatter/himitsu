<div align="center">
  <h1>himitsu<sup>秘密</sup></h1><br/>
  <strong>Git-native secret sharing for teams that use Age, SOPS, Nix, and the terminal.</strong><br/><br/>
  <sub>One secret per file • Path-based access control • Self-serve rekeys • TUI-first workflow • Output generation</sub>
</div>

<br/><br/>

![himitsu demo](demo/demo-vhs.gif)

---

## What is himitsu?

himitsu is an Age-based secrets manager built around a simple idea:

> Your secret store should be a Git repo you can review, share, branch, sync, and recover.

Instead of hiding secrets behind a service, database, or cloud control plane, himitsu stores each secret as its own `.age` file inside a plain directory tree. Access is controlled by recipient files, organized by path. Team members can add recipients, rekey subtrees, review secret changes in Git, and run local commands with decrypted values injected into the environment.

It is designed for small teams, infrastructure repos, Nix/devShell workflows, and open-source projects that need something stronger than scattered `.env` files but lighter than Vault.

```bash
himitsu set prod/API_KEY "sk_live_..."
himitsu recipient add ops/alice --age-key age1...
himitsu rekey prod
himitsu exec prod/* -- node app.js
```

## Why himitsu?

Most secret workflows become painful in one of two ways:

- `.env` files and chat-based sharing are easy until they become impossible to audit, rotate, or trust.
- Vault-style systems are powerful, but often too much machinery for small teams, local development, or Git-centered infrastructure.

himitsu sits in the middle. It keeps the operational model boring: encrypted files, Git history, Age recipients, and regular directories.

Use himitsu when you want:

- **Reviewable secret changes**<br/>
  One encrypted file per secret keeps diffs, renames, deletes, and reviews understandable.

- **Git-based collaboration**<br/>
  A store is just a Git repo, and supports multiple repos at once. Your own secrets stay separate without affecting your workflow.
  
- **Tag-based control**<br/>
  Organize recipients and secrets by directory, then rekey only the subtree that changed.
- **Fast local workflows**<br/>
  Use the TUI for browsing and editing, or the CLI for scripts, CI, and shell automation.
- **Generated outputs**<br/>
  Resolve named `codegen:` blocks into SOPS-encrypted YAML files for apps, CI, and deploy tooling.
- **Nix-friendly secret injection**<br/>
  Wrap devShells, packages, and entrypoints without introducing a long-running secrets service.

## Quick Start

```bash
nix profile add github:darkmatter/himitsu

```

Run himitsu with no arguments to open the TUI. On a fresh machine, the init wizard creates your Age key, scaffolds a store, adds you as the first recipient, and drops you into search.

```bash
himitsu
```

From the dashboard you can search secrets, create new entries, edit values, copy references, switch stores, and check sync health.

For scripts and CI, use the CLI directly:

```bash
# Initialize a store
himitsu init --name you/secrets

# Store secrets
himitsu set prod/API_KEY "sk_live_abc123" --tag stripe --tag pci
himitsu set prod/DB_PASSWORD "correct-horse-battery-staple"

# Share access
himitsu recipient add ops/alice --age-key age1...
himitsu rekey prod

# Search and read
himitsu search stripe
himitsu get prod/API_KEY

# Run a command with prod secrets in the environment
himitsu exec prod/* -- node app.js
```

Stores can be local paths or remote Git repos:

```bash
himitsu remote add org/secrets
himitsu -r org/secrets set staging/API_KEY "sk_test_..."
```

---

## Table of Contents

- [Features](#features)
- [Install](#install)
- [Quick Start](#quick-start)
- [TUI](#tui)
- [Store Layout](#store-layout)
- [Commands](#commands)
  - [init](#himitsu-init)
  - [set](#himitsu-set-path-value)
  - [get](#himitsu-get-path)
  - [read](#himitsu-read-path)
  - [write](#himitsu-write-path)
  - [ls](#himitsu-ls-prefix)
  - [rekey](#himitsu-rekey-prefix)
  - [search](#himitsu-search-query)
  - [tag](#himitsu-tag-path-addrmlist)
  - [exec](#himitsu-exec-ref----cmd)
  - [recipient](#himitsu-recipient-addrmlsshow)
  - [remote](#himitsu-remote-addremovelistdefault)
  - [context](#himitsu-context-remoteclear)
  - [migrate](#himitsu-migrate-envs)
  - [sync](#himitsu-sync-store)
  - [import](#himitsu-import)
  - [export](#himitsu-export)
  - [generate](#himitsu-generate)
  - [join](#himitsu-join)
  - [ci](#himitsu-ci)
  - [git](#himitsu-git-args)
  - [check](#himitsu-check-store)
  - [keys](#himitsu-keys-publicprivate)
  - [doctor](#himitsu-doctor)
  - [completions](#himitsu-completions-shell)
  - [prime](#himitsu-prime)
  - [version](#himitsu-version)
  - [docs](#himitsu-docs)
- [Self-Serve Rekeys](#self-serve-rekeys)
- [Global Options](#global-options)
- [Configuration](#configuration)
- [Sync & Store Health](#sync--store-health)
- [Demo & Recordings](#demo--recordings)
- [Nix Integration](#nix-integration)
- [Development](#development)
- [License](#license)

---

## Intro

himitsu solves duplication and eases maintenance, and is made for the following workflow:

- Create your personal store as a git repo e.g. `user/secrets` - personal secrets go here.
- Any orgs/teams you are part of have a store at `org/secrets` - team secrets go here.
- Access-control is path-based - configure who can access `prod/*` in `.himitsu.yaml`
- Store secrets, organizing using plain directories, and tag them for crosscutting groupings (`pci`, `mobile`, `rotate-2026-q1`)
- Map secrets to outputs by path *or* tag:

```yaml
# .himitsu.yaml
...
codegen:
  web-service-{dev,staging,prod}:
    selectors:
      - common/*
      - $1/database-url
    aliases:
      SOME_VALUE: path/to/some-secret
      # Cross-store alias (another store via `github:org/repo#path`). Resolved
      # by `generate`; `exec` does not yet support cross-store secrets.
      SHARED_SECRET: github:org/secrets#prod/api-key

  pci-prod:
    selectors:
      - tag:pci+tag:prod
    aliases:
      STRIPE: tag:stripe
```

With this config you can run `himitsu generate --target gen` which will build SOPS-compatible yaml files to the `gen/` directory, or `himitsu exec <output-label> -- <cmd>` to launch a process with the resolved secrets injected as environment variables. Note: `exec` resolves only local-store secrets; outputs whose aliases reference another store (`github:org/repo#path`) are supported by `generate` but not yet by `exec`.

### Migrating from `envs:` to `codegen:`

Existing stores: run `himitsu migrate envs` once. See [migration guide](docs/migrating-envs-to-tags.md).


## Features

- **Age-only encryption** -- no KMS, no GPG, no SOPS. One `.age` file per secret.
- **One file per secret** -- `.himitsu/secrets/<path>.age` keeps diffs readable.
- **Path-based recipients** -- organize keys into directories (e.g. `ops/alice`, `team/*`); re-encrypt for all with `rekey`.
- **Generated outputs** -- generate SOPS-encrypted YAML files from `codegen:` definitions in project config.
- **Cross-store search** -- `himitsu search` reads every known store directly; results are live, no index to rebuild.
- **Tags** -- attach free-form labels to secrets (`pci`, `stripe`, `rotate-2026-q1`); filter with `--tag` on `set`, `search`, `ls`, and `exec`, or compose outputs with `tag:foo` entries.
- **Run with secrets** -- `himitsu exec <ref> -- <cmd>` resolves an output label, glob, or single secret and launches a process with the values injected as environment variables.
- **TUI** -- in-terminal dashboard with fuzzy search, secret viewer, inline editing, and store health.
- **Import / Export** -- bulk import from 1Password (`op`) or SOPS files; export as SOPS-encrypted YAML/JSON.
- **Nix integration** -- flake library for devShell injection, secret packaging, and container entrypoints.

## Install

```bash
# Nix (run directly)
nix run github:darkmatter/himitsu -- <command>

# Nix (add to a devShell)
{
  inputs.himitsu.url = "github:darkmatter/himitsu";
  # ...
  devShells.default = pkgs.mkShell {
    packages = [ himitsu.packages.${system}.default ];
  };
}

# Build from source
cargo build --release
```

## Quick Start

The fastest path is the TUI. Run `himitsu` with no subcommand: if no age key
exists yet, the init wizard launches automatically and walks you through
scaffolding a store. Once that completes you land on the search dashboard.

```bash
himitsu          # opens the TUI (init wizard on first run, dashboard otherwise)
```

From the dashboard you can fuzzy-search secrets, `ctrl-n` to create one,
`ctrl-p` for the command palette, `enter` to view, `e` to edit -- see
[TUI](#tui) for the full keymap.

### CLI / scripting

The same operations are available as scriptable subcommands. Use these in CI,
shell scripts, or when you'd rather stay in your editor:

```bash
# Initialize headlessly (skip the wizard)
himitsu init --name you/secrets

# Store and read secrets
himitsu set prod/API_KEY     "sk_live_abc123" --tag pci --tag stripe
himitsu set prod/DB_PASSWORD "hunter2"
himitsu set dev/DB_PASSWORD  "devpass" --no-push   # batch-friendly
himitsu get prod/API_KEY                            # -> sk_live_abc123

# List, rekey, search
himitsu ls                  # -> dev/, prod/
himitsu ls prod             # -> API_KEY, DB_PASSWORD
himitsu ls --tag pci        # AND-filter by tag (drops undecryptable entries)
himitsu rekey               # re-encrypt for current recipient set
himitsu search DB           # cross-store fuzzy search
himitsu search "" --tag pci # all secrets carrying tag `pci`

# Run a command with secrets in its environment
himitsu exec prod/* -- node app.js                     # inject every prod secret
himitsu exec pci-prod --tag rotate -- ./run-checks.sh  # output label + tag filter
```

Override the active store with `-s` (path) or `-r` (slug):

```bash
himitsu -s /path/to/.himitsu set prod/API_KEY "sk_live_xxx"
himitsu -r org/repo get prod/API_KEY
```

## TUI

Launch the interactive terminal UI:

```bash
himitsu        # no subcommand opens the TUI
```

Search opens in **All**, with results from every store in context. Press `ctrl-i` to cycle through individual stores and back to All, including stores with no search results. Start typing to narrow the list, use the arrow keys to move, and press `enter` to open a secret. Press `ctrl-x ?` for help or `ctrl-p` for the command palette.

On terminals that send the same byte for `ctrl-i` and `tab`, both keys cycle stores. Use `left` / `right` to select a results column. On terminals that distinguish the keys, `tab` still selects the next column.

If your public key is missing from the active store, the TUI names the store and asks whether to join. Press `ctrl-y` to add your public key through the normal `himitsu join` workflow, or `n` / `esc` to skip that store for the session. Joining does not decrypt existing secrets; a recipient still needs to rekey them for you.

![browse and drill](demo/tui-us-011.gif)

### Search (root)

| Key | Action |
|-----|--------|
| _type_ | filter results |
| `up` / `down` | move selection |
| `enter` | open selected secret |
| `backspace` | delete filter char |
| `ctrl-p` | command palette |
| `ctrl-n` | new secret |
| `ctrl-i` | cycle the search scope: All → each store → All |
| `left` / `right` | select previous / next results column |
| `ctrl-x ctrl-s` | switch store |
| `ctrl-y` | copy selected value |
| `ctrl-x shift-y` | copy `himitsu read <ref>` for the selected row |
| `ctrl-x shift-e` | browse output presets |
| `ctrl-x ?` | help |
| `esc` / `ctrl-c` | quit |

### Secret viewer

| Key | Action |
|-----|--------|
| `r` | reveal / hide value |
| `y` | copy decrypted value to clipboard |
| `ctrl-x shift-y` | copy `himitsu read <ref>` (the *command*, not the value) |
| `e` | edit in `$EDITOR` |
| `R` | rekey for current recipients |
| `d` | delete (confirms with `y`) |
| `ctrl-x ?` | help |
| `esc` | back |

`ctrl-x shift-y` lets you share *how to fetch* a secret in a PR comment, chat message,
or runbook without putting the plaintext on your clipboard. The clipboard
gets `himitsu read prod/API_KEY` (or `himitsu -r org/repo read …` when the
row lives in a different store from the active one), ready to paste into
a terminal that has the right age key.

![secret viewer](demo/tui-us-012.gif)

### New-secret form

Fields: `path`, `value`, `description`, `tags`, `url`, `totp`, `env_key`,
`expires_at`. The `tags` field accepts a comma-separated list (e.g.
`pci, stripe, rotate-2026-q1`); only `[A-Za-z0-9_.-,]` is accepted at
typing time, and each tag is validated against the grammar on submit.

| Key | Action |
|-----|--------|
| `tab` / `enter` | next field |
| `shift-tab` | previous field |
| `ctrl-s` / `ctrl-w` | save |
| `esc` / `ctrl-c` | cancel |

![create secret](demo/tui-us-008.gif)

The secret viewer renders tags as accent-colored chips alongside the
description and other metadata, and search rows show the same chips
inline next to the description column.

## Store Layout

```
.himitsu/
  secrets/
    prod/
      API_KEY.age
      DB_PASSWORD.age
    dev/
      DB_PASSWORD.age
  recipients/
    self.pub                   # your key (added on init)
    ops/
      alice.pub                # path-based: ops/alice
      deploy-bot.pub           # path-based: ops/deploy-bot
  config.yaml                  # store-level config
  schemas/
    secrets.json
```

The keyring lives separately:

```
~/.local/share/himitsu/        # $XDG_DATA_HOME/himitsu
  key                          # age private key
  key.pub                      # age public key

~/.local/state/himitsu/        # $XDG_STATE_HOME/himitsu
  stores/<org>/<repo>/         # managed remote store checkouts
```

## Commands

### `himitsu init`

Create an age keypair and scaffold the store. Adds `self.pub` as a recipient automatically.

```bash
himitsu init                              # interactive TUI wizard
himitsu init --name you/secrets           # headless, creates/restores a primary store
himitsu init --name org/repo --url <url>  # restore from a custom git remote
```

### `himitsu set <path> [value]`

Encrypt and store a secret. Path is slash-delimited (`prod/API_KEY`). The
value comes from the literal argument or from a local file via `--file` --
exactly one of the two must be given. `add` is an alias for `set`.

```bash
himitsu set prod/API_KEY "sk_live_abc123"
himitsu set dev/DB_PASSWORD "devpass" --no-push
himitsu set prod/STRIPE_KEY "sk_live_..." --tag pci --tag stripe
himitsu add prod/TLS_CERT --file certs/server.pem    # value from a file
```

With `--file`, binary content and trailing whitespace are encrypted as-is
and roundtrip byte-for-byte. Read the bytes back with
`himitsu read <path>` (raw, no decoration) or `himitsu get <path>`.


Optional flags:

| Flag | Purpose |
|------|---------|
| `--file <path>` | Take the secret's value from the raw bytes of this local file. Exactly one of `<value>` or `--file` must be given. |
| `--description <text>` | Human-readable description, surfaced in `search` and the TUI viewer. |
| `--url <url>` | Associated dashboard URL. |
| `--totp <otpauth-or-base32>` | TOTP secret (URI or raw base32 ≥ 16 chars). |
| `--env-key <NAME>` | Default env-var name when this secret is injected via `exec` (else derived from the path tail). |
| `--expires-at <when>` | RFC 3339 timestamp, relative duration (`30d`, `6mo`, `1y`), or `never`. |
| `--tag <T>` | Attach a tag. Repeatable. Grammar: `[A-Za-z0-9_.-]+`, 1-64 chars, case-sensitive. |

### `himitsu get <path>`

Decrypt and print a secret for humans. Pass `-` to read the path from stdin:

```bash
himitsu get prod/API_KEY
echo 'prod/API_KEY' | himitsu get -
```

### `himitsu read <path>`

Print a secret's plaintext bytes to stdout with no decoration. Use this in
scripts where extra formatting would be unsafe or annoying.

```bash
himitsu read prod/API_KEY
himitsu read github:org/repo/prod/API_KEY
```

### `himitsu write <path> [value]`

Write a secret's plaintext from an argument or stdin. Like `set`, this encrypts
before writing and can attach tags.

```bash
himitsu write prod/API_KEY "sk_live_abc123"
printf '%s' "$TOKEN" | himitsu write prod/API_KEY --stdin --tag pci --tag stripe
himitsu write dev/DB_PASSWORD "devpass" --no-push
```

### `himitsu ls [prefix]`

Browse secrets like a directory. Pass `--tag` to filter to secrets carrying
the listed tag(s); the filter decrypts each candidate to read its tags, so
entries the current identity can't decrypt are dropped (we can't verify
their tags). Plain `himitsu ls` never touches the identity.

```bash
himitsu ls                # -> dev/, prod/
himitsu ls prod           # -> API_KEY, DB_PASSWORD
himitsu ls --tag pci      # AND across multiple --tag flags
himitsu ls prod --tag pci --tag rotate-2026-q1
```

### `himitsu rekey [prefix]`

Re-encrypt secrets whose recipients have changed. Run after adding or removing recipients.

```bash
himitsu rekey         # everything
himitsu rekey prod    # one subtree
```

A secret stays with the recipients it was written for. These are the store's,
unless it was set in a project whose config has a `recipients_path`: a folder in
the store that lists who that project's secrets are for. Set such a secret with
`--project`, or in the TUI opened in that project. Setting it again, rekeying it
or syncing it elsewhere does not open it to the rest of the store.

`--force` re-encrypts every matched secret for the recipients in use where you run
it: the project's with `--project`, or else the store's. Use it to give a secret
that exists already to a project, or back to the store. `himitsu --project set`
refuses to do that on the side.

Secrets that an earlier version of himitsu wrote do not record whom they are for.
A plain `rekey` takes them to be for the recipients in use too.

### `himitsu search <query>`

Fuzzy-search secret paths across every known store. Results are read live
from store files on every invocation -- there is no SQLite index to rebuild,
and decrypted descriptions and tags are pulled best-effort with the ambient
age key.

```bash
himitsu search DB                 # fuzzy across all stores
himitsu search "" --tag pci       # empty query + tag = "all PCI secrets"
himitsu search stripe --tag pci   # fuzzy AND tag-filtered
himitsu search DB --refresh       # accepted as a no-op; kept for backward compat
```

`--tag` is repeatable with AND-semantics. Secrets the current identity
can't decrypt are excluded when any `--tag` is set, since their tags
can't be verified.

### `himitsu tag <path> add|rm|list`

Add, remove, or list tags on a single secret. Mutates by decrypt → edit
`tags` → re-encrypt → write, preserving every other field.

```bash
himitsu tag prod/STRIPE_KEY add pci stripe rotate-2026-q1
himitsu tag prod/STRIPE_KEY list           # -> pci\nrotate-2026-q1\nstripe
himitsu tag prod/STRIPE_KEY rm rotate-2026-q1
```

`add` is idempotent (existing tags don't duplicate); `rm` is a no-op for
absent tags. The grammar `[A-Za-z0-9_.-]+` (1-64 chars, case-sensitive)
is validated up front for both `add` and `rm`.

### `himitsu exec <REF>... -- <CMD>...`

Run a command with secrets injected as environment variables. One or more
refs may be passed; the union of all refs is injected. Each `<REF>` is
one of:

1. **Output label** from project config `codegen:` (e.g. `pci-prod`) -- uses
   the output's alias key (or path-derived key) as the variable name. Resolves
   local-store secrets only.
2. **Path glob** ending in `/*` (e.g. `prod/*`).
3. **Concrete secret path** (e.g. `prod/API_KEY`).
4. **Tag selector** (e.g. `tag:pci+tag:prod`).

You can leave the ref out and select with `--tag` alone: `--tag pci --tag prod`
is the same as `tag:pci+tag:prod`. Next to a ref, `--tag` narrows what the ref
matched.

Cross-store / provider-qualified refs (e.g. `github:org/repo/prod/API_KEY`)
are not yet supported by `exec` and return a clear error -- run from the owning
store with `-r <org/repo> exec <local-ref>`. Output (`codegen:`) entries that
reference a cross-store secret are likewise not yet supported by `exec`.

```bash
himitsu exec pci-prod -- node app.js
himitsu exec tag:pci+tag:prod -- node app.js
himitsu exec --tag pci -- node app.js                 # tags alone, no ref
himitsu exec prod/*+tag:pci -- ./run-checks.sh
himitsu exec prod/API_KEY -i -- env | grep API_KEY    # `-i` = clean env
himitsu exec pci-prod common/DB_URL -- node app.js    # union of two refs
```

The variable name for each secret comes from (in priority order): the output
alias key → `SecretValue.env_key` → `derive_env_key(path tail)` (e.g.
`api-key` → `API_KEY`, `group/item-name` → `GROUP__ITEM_NAME`). Two
secrets resolving to the same env-var name is a hard error naming both
source paths. With multiple refs, every ref must match at least one secret,
and an env var resolving to *different* values via different refs is a hard
error (the same secret reached by overlapping refs is fine).

If a selector matches no secrets, `himitsu exec` exits 1 with `error: selector 'X' matched no secrets`.

`--clean` / `-i` starts the child with an empty environment plus only
`PATH`, `HOME`, and `TERM`. The child's exit code is propagated; signal
termination reports `128 + signum` on Unix.

### `himitsu recipient add|rm|ls|show`

Manage recipients with path-based names. Slash-separated paths create a directory hierarchy (e.g. `ops/alice` -> `recipients/ops/alice.pub`).

```bash
himitsu recipient add laptop --self
himitsu recipient add ops/alice --age-key "age1abc..." --description "Alice"
himitsu recipient show ops/alice
himitsu recipient rm ops/alice
himitsu recipient ls
```

### `himitsu remote add|remove|list|default`

Manage remote store registrations.

```bash
himitsu remote add org/repo                           # clone from GitHub
himitsu remote add git@github.com:org/repo.git        # full URL also works
himitsu remote add org/repo --url https://custom/url   # custom git host
himitsu remote default org/repo                        # set default store
himitsu remote list
himitsu remote remove org/repo
```

### `himitsu context remote|clear`

Set or clear the active store context used to disambiguate bare secret paths
when multiple stores are configured.

```bash
himitsu context
himitsu context remote org/secrets
himitsu context remote github:org/secrets
himitsu context clear
```

### `himitsu migrate envs`

Migrate legacy environment-based stores to `codegen:` and tags.

```bash
himitsu migrate envs --dry-run
himitsu migrate envs
```

The migration folds legacy secret `environment` fields into tags, rewrites
legacy `envs:` and `outputs:` config blocks to `codegen:`, removes the old env-cache file,
and writes a config backup before changing project YAML.

### `himitsu sync [store] [--rekey]`

Pull from the git remote, then push the local commits it does not have yet.
Rekeying is explicit because it rewrites ciphertext when a secret's stored
recipients differ from the current recipient set.

```bash
himitsu sync                # sync all stores; does not rekey
himitsu sync org/repo       # sync one store; does not rekey
himitsu sync --rekey        # also re-encrypt secrets with recipient drift
himitsu sync --prefer local # settle a conflict by keeping your value (or `remote`)
himitsu --project sync      # sync the project's store
```

`--project`, `--remote` and `--store` limit sync to the store they select. The
first two clone it if it is not here yet, as they do for every command. A store
that you name as the argument has to be checked out already.

When both sides have new commits, your edits are re-applied on top of the
remote's and encrypted for the current recipients, so an edit made before
pulling someone's rekey is kept. Only the value you ended with is sent, not the
ones you wrote on the way there.

If both sides changed a secret's value, or whom it is for, sync stops and exits
non-zero until you pass `--prefer`, which settles only what both changed. Deleting
a secret counts as changing both. Sync also stops at an edit that an earlier
version of himitsu made, since that does not say whom the secret is for, and tells
you how to settle it. Until then your secrets stay as they are and nothing is
pushed, though changes you had not committed yet are now a local commit.

Do not merge or rebase a store with plain git. Git merges ciphertext line by
line, and under `pull.rebase` the "ours" in `git pull -X ours` is the *remote*
side: local edits are dropped.

See [Sync & Store Health](#sync--store-health) for the auto-commit / auto-push
behavior, `--no-push`, and the `auto_pull` config switch.

### `himitsu import`

Import secrets from 1Password (`--op`) or a SOPS-encrypted file (`--sops`).
Both backends shell out to external tools, so they must be on `PATH`:

- **1Password** -- requires the [`op`](https://developer.1password.com/docs/cli/)
  CLI, signed in to the relevant account.
- **SOPS** -- requires [`sops`](https://github.com/getsops/sops); decryption
  runs as `sops -d <file>`.

```bash
himitsu import prod/STRIPE_KEY --op "op://Engineering/Stripe/api_key"
himitsu import prod          --op "op://Engineering/Stripe"   # whole item
himitsu import prod          --sops secrets.enc.yaml --dry-run
```

### `himitsu export`

Export secrets matching a glob as a SOPS-encrypted file. Requires `sops` on
`PATH`; encryption is piped through `sops --encrypt` so plaintext never hits
disk.

```bash
himitsu export "prod/*" -o prod.sops.yaml
```

### `himitsu generate`

Generate SOPS-encrypted output files from `codegen:` definitions in project
config. Also requires `sops` on `PATH` -- same pipe-through-stdin contract as
`export`. Pass `--stdout` to print plaintext YAML instead of writing encrypted
files.

```bash
himitsu generate           # all codegen outputs defined in himitsu.yaml
himitsu generate --output prod
himitsu generate --output prod --stdout
```

Note: the `--env` flag has been removed; use `--output` to specify which output to generate.

### `himitsu join`

Join a store by adding your own age public key to its recipient list.
If your key is not already a recipient, this adds it, commits, and pushes the change so other members can rekey the store for you.

```bash
himitsu join
himitsu join --name my-laptop
```

### `himitsu ci`

Manage the GitHub Actions workflow for self-serve rekeys.

```bash
himitsu ci install --default-remote org/repo
himitsu ci status
himitsu ci run --operation add-recipient --recipient-name ops/alice
```

### `himitsu git [args...]`

Run any git command inside the store directory.

```bash
himitsu git status
himitsu git log --oneline
himitsu git --all status       # all stores
```

### `himitsu check [store]`

Verify that known store checkouts are up to date with their remotes. Exits
non-zero when a checked store is behind its remote tracking branch. Commits that
were never pushed are reported too.

```bash
himitsu check
himitsu check org/repo --offline
```

### `himitsu keys public|private`

Print age keys for yourself or a named recipient.

```bash
himitsu keys                 # own public key
himitsu keys public          # own public key
himitsu keys public ops/alice
himitsu keys private self
```

### `himitsu doctor`

Audit the active store's recipients, encrypted secret recipient lists, and
configured key provider.

```bash
himitsu doctor
himitsu -r org/repo doctor
```

### `himitsu completions [shell]`

Generate shell completion scripts. Completion scripts include dynamic secret
path completion for path-oriented commands.

```bash
himitsu completions bash
himitsu completions zsh
himitsu completions fish
himitsu completions --refresh-cache
```

### `himitsu prime`

Print an `AGENTS.md` snippet that teaches coding agents how to use himitsu in
the current repository.

```bash
himitsu prime >> AGENTS.md
```

### `himitsu version`

Print version information.

```bash
himitsu version
```

### `himitsu docs`

Render this README in the terminal.

```bash
himitsu docs
```

## Self-Serve Rekeys

himitsu allows teams to manage secret access via GitHub Actions. When a new team member needs access to a store, they don't have to wait for an operator to manually rekey secrets for them. Instead, they can request access, and GitHub Actions handles the rekeying automatically.

To configure self-serve rekeys:

1. Install the workflow into your repository:
   ```bash
   himitsu ci install --default-remote org/repo
   ```
   This creates a `.github/workflows/himitsu.yml` file.

2. Ensure your GitHub repository has a `HIMITSU_AGE_KEY` secret configured with an age private key that has read/write access to the store.

3. Edit the generated `.github/workflows/himitsu.yml` to write the key to disk before the `darkmatter/himitsu` action runs:
   ```yaml
    steps:
      - uses: actions/checkout@v4
      - name: Setup age key
        run: |
          mkdir -p ~/.local/share/himitsu
          echo "${{ secrets.HIMITSU_AGE_KEY }}" > ~/.local/share/himitsu/key
      - uses: darkmatter/himitsu@main
   ```

4. Commit and push the workflow:
   ```bash
   himitsu git add .github/workflows/himitsu.yml
   himitsu git commit -m "chore: add himitsu self-serve rekey workflow"
   himitsu git push
   ```

When a user wants to request access, they can run `himitsu join` to add their public key to the repository. Once their key is merged, the GitHub Action can be triggered manually via `gh workflow run himitsu.yml --field operation=sync` or automatically via your own triggers to pull the new recipient and rekey the secrets.

## Global Options

| Flag | Description |
|------|-------------|
| `--project[=<path>]` | Use project context. Bare `--project` resolves the nearest git repository from `cwd`; `--project=<path>` uses the repo at that path. Requires a project config (`.himitsu/config.yaml` or `himitsu.yaml`) inside the repo. Without this flag, store-touching commands ignore project config and use the global default. |
| `-r, --remote <slug>` | Select a store by `org/repo` slug (or full git URL). |
| `-v, --verbose` | Increase log verbosity (`-v` debug, `-vv` trace). |
| `-s, --store <path>` | Hidden / advanced: override the store path directly. Prefer `--project` for repo-scoped workflows and `--remote` for explicit slugs. |

## Configuration

User-level settings live at `~/.config/himitsu/config.yaml`. Every field has a
`HIMITSU_<FIELD>` environment override (uppercased, dots become underscores)
that takes precedence over the file.

```yaml
# Default store when neither -s nor -r is given.
default_store: myorg/secrets        # env: HIMITSU_DEFAULT_STORE

# Where the age private key lives:
#   "disk"           — `<data_dir>/key` (the default).
#   "macos-keychain" — macOS Keychain entry under
#                      `io.darkmatter.himitsu.agekey.byfp.v1`. Switching
#                      to keychain on an already-initialized machine
#                      auto-migrates the on-disk secret into the keychain
#                      and removes `<data_dir>/key`. The pubkey file
#                      always stays on disk for fingerprint discovery.
key_provider: disk                  # env: HIMITSU_KEY_PROVIDER

# When true, every store-touching command first runs `git fetch` and
# fast-forwards before dispatching, so reads see latest state and writes
# can't fast-fail on a remote-side commit. Failures are non-fatal.
auto_pull: false                    # env: HIMITSU_AUTO_PULL

tui:
  # Color palette: one theme for every search scope, or a map with
  # `user`, `project` and `all` entries. Missing entries use `random`.
  # Accepted: random, himitsu, apathy, apathy-minted, apathy-theory,
  #           apathy-storm, ayu, catppuccin, material, rose-pine.
  #
  # Scalar form (env: HIMITSU_TUI_THEME — applies to all modes):
  theme: random
  #
  # Per-mode form:
  # theme:
  #   user: himitsu
  #   project: catppuccin
  #   all: apathy-storm

  # Opt in to Nerd Font glyphs in the dashboard. Off by default because
  # there is no reliable runtime check for font support.
  nerd_fonts: false

  # Per-action keybindings. Each action takes a list, so multiple keys can
  # trigger the same action. Unspecified actions fall back to the
  # hardcoded defaults documented in [TUI](#tui). Leader-key chords are
  # whitespace-separated (see "Leader-key chords" below).
  keys:
    new_secret:  ["F2", "ctrl+n"]
    save_secret: ["ctrl+x s"]
    quit:        ["esc", "ctrl+q"]
```

Binding strings are `<mod>+<mod>+<code>`, lowercased, modifiers first --
e.g. `"ctrl+n"`, `"shift+tab"`, `"esc"`, `"?"`, `"F2"`. Uppercase
characters imply `shift` (`"Y"` == `"shift+y"`). Bare letters match
case-insensitively, so `"y"` matches both `y` and `Y`. Malformed bindings
surface as a clear config error at startup.

#### Leader-key chords

Multi-step chord bindings are written as whitespace-separated steps:

```yaml
tui:
  keys:
    # Press Ctrl+X, then s. Useful when terminal/tmux ate Ctrl+S (XOFF).
    save_secret: ["ctrl+x s"]
    # Mix and match — multiple bindings per action; chord and single-step
    # entries can coexist.
    new_secret:  ["F2", "ctrl+x ctrl+n"]
```

When you press the first step of a chord, the dashboard shows a `ctrl+x …`
breadcrumb at the bottom of the screen and waits for the continuation.
A non-continuation key aborts the chord (no spurious action fires; the
breadcrumb flips to `chord aborted: …`). Single-step bindings still flow
through each view's normal key handling, so you can keep typing into the
search box without your letters getting eaten.

There is no chord timeout — the dispatcher resolves on the next key,
not on a wall clock. If you bind both `ctrl+x` (single-step) and
`ctrl+x s` (chord) to different actions, the chord wins: pressing
`ctrl+x` enters the pending state instead of firing the single-step
binding immediately.

The full action list (with defaults) is in
[`rust/src/tui/keymap.rs`](rust/src/tui/keymap.rs):
`quit`, `help`, `command_palette`, `new_secret`, `switch_store`,
`copy_selected`, `copy_ref_selected`, `codegen` (legacy aliases: `outputs`, `envs`),
`collapse_paths`, `expand_paths`, `refine_tag`,
`sort_column`, `reveal`, `copy_value`, `copy_ref`, `rekey`, `edit`,
`delete`, `back`, `save_secret`, `next_field`, `prev_field`, `cancel`.

## Sync & Store Health

Himitsu treats the store as an append-only git repo and keeps `git status`
clean for you.

- **Auto-commit on every mutation.** `set`, `write`, `rekey`, `import`,
  `recipient add/rm`, etc. each produce a commit (`himitsu: <action>`) on
  success or `himitsu: FAILED: <action>: <error>` on failure -- the working
  tree is not left dirty. If Git refuses the commit, as a hook can, the command
  warns, and `himitsu sync` fails until the change can be committed.
- **Auto-push on success.** When the commit lands and a remote is
  configured, himitsu also runs `git push`. Pass `--no-push` on `set`,
  `write`, or `import` to skip the push (handy for batch loads); the next
  mutation without `--no-push` will flush everything. If the push fails, the
  command still succeeds and prints a warning: the commit exists only on this
  machine until `himitsu sync` delivers it.
- **Explicit rekey.** `himitsu sync` does not rekey. Pass `--rekey` after a
  recipient or policy change; it rewrites only secrets with recipient drift.
  `himitsu rekey --force` intentionally rewrites every matched secret.
- **Auto-pull (opt-in).** Set `auto_pull: true` (or `HIMITSU_AUTO_PULL=1`)
  to fetch and fast-forward before every store-touching command. Failures
  surface as a stderr warning rather than aborting the command.

The TUI dashboard renders a store-health indicator in the header bar with
the following states:

| State          | Meaning                                                              |
|----------------|----------------------------------------------------------------------|
| `synced`       | Local checkout matches the remote tracking branch.                   |
| `N behind`     | Tracking branch is ahead of local by N commits -- run `himitsu sync`.|
| `N not pushed` | Local has N commits the remote lacks -- run `himitsu sync`.          |
| `dirty`        | Working tree has uncommitted changes (rare; usually a manual edit).  |
| `no remote`    | Repo exists but no remote -- run `himitsu remote add <slug>`.        |
| `not pushed`   | Remote configured, tracking branch missing -- run `himitsu git push -u origin main`. |
| `not git`      | Store directory is not a git repo (init bug, almost never happens).  |
| `unknown`      | Status couldn't be determined; treat as a hint to investigate.       |

`N behind`, `N not pushed` and `dirty` can apply together, as in
`2 behind + 1 not pushed`.

## Demo & Recordings

The headline demo at the top of this README is `demo/demo-vhs.gif`,
rendered from `demo/demo.tape`. The smaller `demo/tui-us-*.{tape,gif,cast}`
files are per-user-story regression / demo artifacts -- one per shipped TUI
story (US-008 new-secret form, US-011 browse, US-012 viewer, etc.) -- and
double as visual tests that the documented flow still works.

To regenerate locally:

```bash
cargo build --release
vhs demo/demo.tape                 # canonical headline GIF
vhs demo/tui-us-011.tape           # one specific story
```

CI re-renders every tape on changes to `demo/**`, `rust/**`, or the
workflow file (`.github/workflows/vhs.yml`). The CI run redirects each
tape's `Output` line to a scratch path under `target/vhs-out/` so the
checkout never picks up binary diffs; the rendered GIFs are uploaded as a
build artifact (`vhs-demo-renders`) for inspection. Commit a refreshed
`demo-vhs.gif` only when you intend the README hero to change.

## Nix Integration

The Nix helper library currently exposes the older env-oriented packing API
(`env`, `mergeEnvs`, and `.himitsu/vars/<env>`). The CLI's current project
output model is `codegen:`; use `himitsu generate` for new SOPS output files
and the Nix helpers for existing devShell / entrypoint integration.

```nix
{
  inputs.himitsu.url = "github:darkmatter/himitsu";

  outputs = { self, nixpkgs, himitsu, ... }: let
    system = "x86_64-linux";
    lib = himitsu.lib.${system};
  in {
    devShells.default = lib.mkDevShell {
      devShell = pkgs.mkShell { packages = [ nodejs ]; };
      store    = ./.himitsu;
      env      = "dev";
    };

    packages.my-secrets = lib.packSecrets ./.himitsu/vars/prod;
  };
}
```

| Output | Description |
|--------|-------------|
| `packages.default` | The `himitsu` CLI binary. |
| `packages.age-key-cmd` | Prints the local age private key (useful as `SOPS_AGE_KEY_CMD`). |
| `lib.${system}.mkDevShell` | Wrap a devShell with automatic secret decryption. |
| `lib.${system}.packSecrets` | Collect `.age` files into a Nix derivation. |
| `lib.${system}.wrapAge` | `age` pre-configured with the local identity. |
| `lib.${system}.wrapSops` | `sops` pre-configured to discover the himitsu key. |
| `lib.${system}.mkEntrypoint` | Container entrypoint that decrypts then execs. |

## Development

```bash
nix develop                    # enter dev shell
cargo build                    # debug build
cargo build --release          # release build
cargo test --workspace         # all tests
cargo fmt --all -- --check     # format check
cargo clippy --workspace --all-targets -- -D warnings
```

## License

MIT
