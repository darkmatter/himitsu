//! StoreHealth — git/recipient health of a store checkout, with its pill
//! rendering. Graduated out of the search view (2026-06-09 architecture
//! review): the widget owns the health fetch and the pill presentation;
//! host views own layout.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::cli::Context;
use crate::tui::{icons, theme};

/// Health status of a store's git checkout, computed once at view
/// construction. Displayed as a compact indicator in the header bar.
#[derive(Debug, Clone)]
pub enum StoreHealth {
    /// Store checkout is up to date with its remote tracking branch.
    Synced,
    /// The checkout and its remote differ.
    OutOfSync {
        /// Commits that the checkout lacks.
        behind: u32,
        /// Commits that the remote lacks.
        unpushed: u32,
        /// Whether there are changes that are not even committed.
        dirty: bool,
    },
    /// Store directory is not a git repo.
    NotGit,
    /// Git repo exists but has no remote configured.
    NoRemote,
    /// Git repo has a remote but the tracking branch doesn't exist yet
    /// (e.g. never pushed).
    NotPushed,
    /// User's own age key is not in the store's recipient list.
    NotRecipient,
    /// Could not determine status for some other reason.
    Unknown,
}

/// Render the active checkout's health; the scope is shown separately.
pub fn render_health_pill(label: &str, health: &StoreHealth) -> Vec<Span<'static>> {
    let (status, color) = match health {
        StoreHealth::Synced => ("synced".to_string(), theme::success()),
        StoreHealth::OutOfSync {
            behind,
            unpushed,
            dirty,
        } => {
            let parts = [
                (*behind > 0).then(|| format!("{behind} behind")),
                (*unpushed > 0).then(|| format!("{unpushed} not pushed")),
                dirty.then(|| "dirty".to_string()),
            ];
            let color = if *dirty {
                theme::danger()
            } else {
                theme::warning()
            };
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            (parts.join(" + "), color)
        }
        StoreHealth::NotGit => ("not a git repo".to_string(), theme::warning()),
        StoreHealth::NoRemote => ("no remote".to_string(), theme::warning()),
        StoreHealth::NotPushed => ("not pushed".to_string(), theme::warning()),
        StoreHealth::NotRecipient => ("not a recipient".to_string(), theme::warning()),
        StoreHealth::Unknown => ("unknown".to_string(), theme::muted()),
    };
    let body = format!("{label}: {status}");
    if matches!(health, StoreHealth::Synced) {
        // Quiet steady-state: dot + label on the default background. No
        // bright pill for the happy path.
        vec![
            Span::styled(icons::health(), Style::default().fg(color)),
            Span::raw(" "),
            Span::styled(body, Style::default().fg(color)),
        ]
    } else {
        theme::pill_with(
            format!("{} {body}", icons::health()),
            color,
            theme::on_accent(),
        )
    }
}

/// Check the git health of a store checkout (offline — no fetch).
///
/// Returns a [`StoreHealth`] summarising whether the checkout is behind its
/// remote tracking branch and/or has uncommitted local changes. Also checks
/// whether the user's own age key is in the store's recipient list —
/// [`StoreHealth::NotRecipient`] takes priority over git health because the
/// store is unusable without it.
pub fn check_store_health(ctx: &Context) -> StoreHealth {
    use crate::git;

    let store_path = &ctx.store;

    if let Some(override_health) = store_health_override() {
        return override_health;
    }

    if store_path.as_os_str().is_empty() {
        return StoreHealth::Unknown;
    }

    // Recipient membership check — takes priority because the store is
    // unusable (can't decrypt) if you're not a recipient.
    if !crate::cli::join::is_self_recipient(ctx) {
        return StoreHealth::NotRecipient;
    }

    if !store_path.join(".git").exists() {
        return StoreHealth::NotGit;
    }

    // Current branch name
    let branch = match git::run(&["rev-parse", "--abbrev-ref", "HEAD"], store_path) {
        Ok(b) => b.trim().to_string(),
        Err(_) => return StoreHealth::Unknown,
    };

    // Check if any remote is configured at all
    let has_remote = git::run(&["remote"], store_path)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_remote {
        return StoreHealth::NoRemote;
    }

    // Check remote tracking branch exists
    let remote_ref = format!("origin/{branch}");
    if git::run(&["rev-parse", "--verify", &remote_ref], store_path).is_err() {
        return StoreHealth::NotPushed;
    }

    let count = |range: String| -> u32 {
        git::run(&["rev-list", "--count", &range], store_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    let behind = count(format!("HEAD..{remote_ref}"));
    let unpushed = count(format!("{remote_ref}..HEAD"));

    // Dirty working tree
    let dirty = git::run(&["status", "--short"], store_path)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    if behind == 0 && unpushed == 0 && !dirty {
        return StoreHealth::Synced;
    }
    StoreHealth::OutOfSync {
        behind,
        unpushed,
        dirty,
    }
}

fn store_health_override() -> Option<StoreHealth> {
    let raw = std::env::var("HIMITSU_TUI_STORE_HEALTH").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "synced" => Some(StoreHealth::Synced),
        "no-remote" | "no_remote" => Some(StoreHealth::NoRemote),
        "not-pushed" | "not_pushed" => Some(StoreHealth::NotPushed),
        "not-git" | "not_git" => Some(StoreHealth::NotGit),
        "not-recipient" | "not_recipient" => Some(StoreHealth::NotRecipient),
        "dirty" => Some(StoreHealth::OutOfSync {
            behind: 0,
            unpushed: 0,
            dirty: true,
        }),
        "unknown" => Some(StoreHealth::Unknown),
        _ => None,
    }
}
