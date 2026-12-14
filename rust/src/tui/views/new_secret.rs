//! New-secret form: in-TUI creation of a secret without shelling out.
//!
//! The form walks through a fixed sequence of fields:
//!
//! 1. **Path** — full secret path (e.g. `prod/API_KEY`). Slashes are allowed
//!    and purely organisational; they show up as folder headers in the
//!    search view.
//! 2. **Value** — multi-line buffer. `Enter` inserts a newline.
//! 3. **Description** — human-readable note.
//! 4. **Tags** — comma-separated labels (`pci,stripe`). Each tag must match
//!    the grammar `[A-Za-z0-9_.-]+`, 1-64 chars. Compact mode lists the
//!    active store's tags by how many secrets carry them, filtered by the
//!    tag being typed.
//! 5. **URL** — associated website or API.
//! 6. **More options** — toggle row; Enter/Space expands or collapses the
//!    advanced fields below. When collapsed, Tab skips straight to Submit.
//! 7. **TOTP** — `otpauth://` URI or base32 secret (validated).
//! 8. **Env key** — default env-var name (validated).
//! 9. **Expires at** — `never`, relative duration (`30d`/`6mo`/`1y`), or an
//!    RFC 3339 timestamp.
//!
//! Tab / Shift-Tab move between fields with wrap-around. `Ctrl+S` or `Ctrl+W`
//! submits from any field. Submission goes through
//! [`crate::cli::store_ops::set_secret`] — the same mutation core (and the
//! same commit/push/completions chain) that backs `himitsu set` — so the
//! TUI and CLI cannot drift. Validation leans on the `pub(crate)` helpers
//! in [`crate::cli::set`] and [`crate::cli::duration`].
//!
//! On success the outer app router refreshes search; on failure the view
//! surfaces the error in its status line and stays open so the user can
//! correct the input.

use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};

use crate::tui::layout::{
    CANVAS_MARGIN, CANVAS_MAX_HEIGHT, CANVAS_MAX_WIDTH, CANVAS_MIN_HEIGHT, CANVAS_MIN_WIDTH,
    CONFIRM_POPUP_HEIGHT, CONFIRM_POPUP_WIDTH, FOOTER_HEIGHT, FORM_FIELD_HEIGHT, HEADER_HEIGHT,
    centered_bounded_rect, centered_length_rect,
};
use crate::tui::theme;
use ratatui::Frame;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::cli::Context;
use crate::cli::duration::{self, ExpiresAt};
use crate::cli::set::{validate_env_key, validate_totp};
use crate::crypto::tags as tag_grammar;
use crate::proto::SecretValue;
use crate::remote::store;
use crate::tui::keymap::{Bindings, KeyAction, KeyMap};

/// New-secret form's keymap action priority (excluding NextField, which
/// is dispatched inside the field-specific handlers since it must run
/// the per-field validator before advancing). Cancel comes before save
/// so an explicit Esc binding always wins over any save chord that
/// happens to share its first key.
const FORM_ACTION_PRIORITY: &[KeyAction] = &[
    KeyAction::Cancel,
    KeyAction::SaveSecret,
    KeyAction::PrevField,
];

/// Outcome of handling a key — routed by [`crate::tui::app::App`].
#[derive(Debug, Clone)]
pub enum NewSecretAction {
    None,
    /// User cancelled (Esc). Return to search without creating anything.
    Cancel,
    /// Ctrl-C quit.
    Quit,
    /// Secret was created successfully. Carries the full path so the caller
    /// can refresh search and surface a confirmation.
    Created(String),
    /// Submission failed but the form should stay open so the user can
    /// edit. Carries the error message to show in the status line.
    Failed(String),
    /// Ask the router to publish an ambient bottom-left hint. Routed
    /// through the action enum (rather than reaching into the App
    /// directly) to mirror the existing pattern used for toasts.
    SetHint(String),
    /// Ask the router to clear the ambient hint, e.g. when focus leaves
    /// a field that had a tip pinned.
    ClearHint,
}

/// Which field currently has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Path,
    Value,
    Description,
    Tags,
    Url,
    /// Collapsible toggle for advanced fields (totp, env_key, expires_at).
    /// Enter/Space toggles the section; Tab advances past it.
    MoreOptions,
    Totp,
    EnvKey,
    ExpiresAt,
    /// Final tab stop — a submit-button row. Pressing Enter here triggers
    /// the same `submit()` path as Ctrl+S/Ctrl+W.
    Submit,
}

impl Step {
    /// All steps in display/tab order. Used for Tab / Shift-Tab cycling
    /// and for tests asserting the cycle visits every field.
    const ORDER: [Step; 10] = [
        Step::Path,
        Step::Value,
        Step::Description,
        Step::Tags,
        Step::Url,
        Step::MoreOptions,
        Step::Totp,
        Step::EnvKey,
        Step::ExpiresAt,
        Step::Submit,
    ];

    fn is_advanced(self) -> bool {
        matches!(self, Self::Totp | Self::EnvKey | Self::ExpiresAt)
    }

    fn index(self) -> usize {
        Self::ORDER
            .iter()
            .position(|s| *s == self)
            .expect("step is always in ORDER")
    }

    fn next(self, more_options_open: bool) -> Step {
        let i = self.index();
        let candidate = Self::ORDER[(i + 1) % Self::ORDER.len()];
        if !more_options_open && candidate.is_advanced() {
            // Skip advanced fields when collapsed; jump to Submit.
            Step::Submit
        } else {
            candidate
        }
    }

    fn prev(self, more_options_open: bool) -> Step {
        let i = self.index();
        let candidate = Self::ORDER[(i + Self::ORDER.len() - 1) % Self::ORDER.len()];
        if !more_options_open && candidate.is_advanced() {
            // Skip advanced fields when collapsed; jump to MoreOptions.
            Step::MoreOptions
        } else {
            candidate
        }
    }
}

/// Buttons in the unsaved-changes confirm dialog. Drawn left-to-right in the
/// declared order; `KeepEditing` is the safe default focus when the modal
/// opens (a stray Esc + Enter shouldn't lose work).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmButton {
    KeepEditing,
    Save,
    Discard,
}

impl ConfirmButton {
    const ORDER: [ConfirmButton; 3] = [
        ConfirmButton::KeepEditing,
        ConfirmButton::Save,
        ConfirmButton::Discard,
    ];

    fn index(self) -> usize {
        Self::ORDER.iter().position(|b| *b == self).unwrap()
    }

    fn next(self) -> Self {
        let i = self.index();
        Self::ORDER[(i + 1) % Self::ORDER.len()]
    }

    fn prev(self) -> Self {
        let i = self.index();
        Self::ORDER[(i + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }

    fn label(self) -> &'static str {
        match self {
            ConfirmButton::KeepEditing => "[ keep editing ]",
            ConfirmButton::Save => "[ save ]",
            ConfirmButton::Discard => "[ discard ]",
        }
    }
}

pub struct NewSecretView {
    step: Step,
    path: String,
    value: String,
    description: String,
    tags: String,
    url: String,
    totp: String,
    env_key: String,
    expires_at: String,
    status: Option<String>,
    path_corpus: Vec<String>,
    /// Active-store tags with the number of secrets carrying each, ranked
    /// by descending count then name. Snapshot taken from search's cache
    /// when the form opens; empty when none was handed over.
    tag_counts: Vec<(String, usize)>,
    /// `true` when the advanced fields (totp, env_key, expires_at) are
    /// visible in the form. `false` collapses them behind the MoreOptions
    /// toggle row.
    more_options_open: bool,
    /// `Some(focused_button)` while the unsaved-changes modal is up.
    /// `None` means the modal is closed and the form behaves normally.
    confirm_exit: Option<ConfirmButton>,
    ctx: Context,
}

impl NewSecretView {
    pub fn new(ctx: &Context) -> Self {
        let path_corpus = if ctx.store.as_os_str().is_empty() {
            Vec::new()
        } else {
            store::list_secrets(&ctx.store, None).unwrap_or_default()
        };
        Self {
            step: Step::Path,
            path: String::new(),
            value: String::new(),
            description: String::new(),
            tags: String::new(),
            url: String::new(),
            totp: String::new(),
            env_key: String::new(),
            expires_at: String::new(),
            status: None,
            path_corpus,
            tag_counts: Vec::new(),
            more_options_open: false,
            confirm_exit: None,
            ctx: ctx.clone(),
        }
    }

    /// Hand over ranked active-store tag counts (see
    /// [`crate::tui::views::search::SearchView::active_tag_counts`]).
    pub(crate) fn with_tag_counts(mut self, counts: Vec<(String, usize)>) -> Self {
        self.tag_counts = counts;
        self
    }

    #[cfg(test)]
    pub fn confirm_exit(&self) -> Option<ConfirmButton> {
        self.confirm_exit
    }

    /// `true` if any field carries content the user might want to save.
    /// Used to decide whether Esc opens the confirm dialog or just bails.
    fn has_unsaved_changes(&self) -> bool {
        !self.path.is_empty()
            || !self.value.is_empty()
            || !self.description.is_empty()
            || !self.tags.is_empty()
            || !self.url.is_empty()
            || !self.totp.is_empty()
            || !self.env_key.is_empty()
            || !self.expires_at.is_empty()
    }

    #[cfg(test)]
    pub fn step(&self) -> Step {
        self.step
    }

    #[cfg(test)]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[cfg(test)]
    pub fn value(&self) -> &str {
        &self.value
    }

    #[cfg(test)]
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// Mutable accessor to the buffer that backs the currently focused step.
    /// `Value` is multi-line so it lives in its own helper; every other field
    /// routes through this single-line path. The `Submit` step has no
    /// buffer — its handler is keyboard-only.
    fn field_buffer_mut(&mut self, step: Step) -> Option<&mut String> {
        match step {
            Step::Path => Some(&mut self.path),
            Step::Value => None,
            Step::Description => Some(&mut self.description),
            Step::Tags => Some(&mut self.tags),
            Step::Url => Some(&mut self.url),
            Step::MoreOptions => None,
            Step::Totp => Some(&mut self.totp),
            Step::EnvKey => Some(&mut self.env_key),
            Step::ExpiresAt => Some(&mut self.expires_at),
            Step::Submit => None,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent, keymap: &KeyMap) -> NewSecretAction {
        // Ctrl-C is always a quit; it is hard-coded rather than remappable
        // because users need a reliable panic button even if the configured
        // `quit` binding happens to overlap a printable character the form
        // is trying to capture.
        if matches!(
            (key.code, key.modifiers),
            (KeyCode::Char('c'), KeyModifiers::CONTROL)
        ) {
            return NewSecretAction::Quit;
        }

        // Confirm dialog swallows everything else while active.
        if self.confirm_exit.is_some() {
            return self.handle_confirm_exit_key(key);
        }

        // Snapshot the step before key dispatch so we can detect step
        // transitions and emit a hint action without any per-field handler
        // having to know about the bottom-left strip.
        let before = self.step;

        // Resolve cancel / save / prev_field up front so a chord-completed
        // action takes the same path as the bare keystroke. NextField
        // stays inside the field-specific handlers because it interacts
        // with per-field validation. Note: outcomes from `dispatch_action`
        // are forwarded untouched — submission/save can refocus fields
        // internally (e.g. snap back to Path on validation error), and
        // we don't want that internal step churn to clobber the action.
        if let Some(action) = keymap.action_for_key_in(&key, FORM_ACTION_PRIORITY)
            && let Some(outcome) = self.dispatch_action(action)
        {
            // Only `PrevField` is purely navigational; map its `None`
            // outcome to a hint sync if the step actually moved.
            if matches!(action, KeyAction::PrevField) {
                return self.maybe_swap_for_hint(outcome, before);
            }
            return outcome;
        }

        let inner = match self.step {
            Step::Value => self.handle_value_key(key, keymap),
            Step::Submit => self.handle_submit_step_key(key, keymap),
            Step::MoreOptions => self.handle_more_options_key(key, keymap),
            _ => self.handle_single_line_key(key, keymap),
        };
        self.maybe_swap_for_hint(inner, before)
    }

    /// Replace `inner` with a `SetHint`/`ClearHint` action when the step
    /// changed and the inner action carried no other meaning (i.e. `None`).
    /// Submission/cancellation outcomes are forwarded untouched so a hint
    /// transition never masks a meaningful router action.
    fn maybe_swap_for_hint(&self, inner: NewSecretAction, before: Step) -> NewSecretAction {
        if !matches!(inner, NewSecretAction::None) || before == self.step {
            return inner;
        }
        match Self::hint_for_step(self.step) {
            Some(msg) => NewSecretAction::SetHint(msg.to_string()),
            None => NewSecretAction::ClearHint,
        }
    }

    /// Hint message associated with each step. `None` means the step has
    /// no ambient tip — the router should clear any leftover hint.
    pub(crate) fn hint_for_step(step: Step) -> Option<&'static str> {
        match step {
            // Slashes turn into folder headers in the search view, so the
            // tip nudges users toward the same convention used elsewhere.
            Step::Path => Some("· tip: use slashes (prod/api/KEY) for grouping"),
            // Commas separate tags and the grammar forbids whitespace.
            Step::Tags => Some("· tip: comma-separated, no spaces"),
            // RFC 3339 + relative durations + `never` is a lot to remember.
            Step::ExpiresAt => Some("· tip: never, 30d, 6mo, 1y, or RFC 3339"),
            _ => None,
        }
    }

    /// Run a [`KeyAction`] against the new-secret form. Returns `None` for
    /// actions this form doesn't own (e.g. NextField, which is intentionally
    /// scoped to the field-specific handlers below so it interacts with the
    /// per-field validate-then-advance flow). Cancel routes through the
    /// confirm-exit gate so a stray Esc never silently throws away typed
    /// input.
    pub fn dispatch_action(&mut self, action: KeyAction) -> Option<NewSecretAction> {
        match action {
            KeyAction::Cancel => {
                if self.has_unsaved_changes() {
                    self.confirm_exit = Some(ConfirmButton::KeepEditing);
                    Some(NewSecretAction::None)
                } else {
                    Some(NewSecretAction::Cancel)
                }
            }
            KeyAction::SaveSecret => Some(self.submit()),
            KeyAction::PrevField => {
                self.move_to(self.step.prev(self.more_options_open));
                Some(NewSecretAction::None)
            }
            _ => None,
        }
    }

    /// Submit-step keys: Enter triggers submission; Up/Tab/Down navigate;
    /// every other key is ignored (no buffer to type into).
    fn handle_submit_step_key(&mut self, key: KeyEvent, keymap: &KeyMap) -> NewSecretAction {
        if keymap.next_field.matches(&key) {
            self.move_to(self.step.next(self.more_options_open));
            return NewSecretAction::None;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => self.submit(),
            (KeyCode::Up, _) => {
                self.move_to(self.step.prev(self.more_options_open));
                NewSecretAction::None
            }
            (KeyCode::Down, _) => {
                self.move_to(self.step.next(self.more_options_open));
                NewSecretAction::None
            }
            _ => NewSecretAction::None,
        }
    }

    /// Modal key handler for the unsaved-changes confirm dialog. Left/Right
    /// (and Tab) cycle the focused button, Enter activates it, Esc resolves
    /// to the safe option (`keep editing`) — i.e. dismiss the modal without
    /// taking action.
    fn handle_confirm_exit_key(&mut self, key: KeyEvent) -> NewSecretAction {
        let Some(focused) = self.confirm_exit else {
            return NewSecretAction::None;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.confirm_exit = None;
                NewSecretAction::None
            }
            (KeyCode::Left, _) => {
                self.confirm_exit = Some(focused.prev());
                NewSecretAction::None
            }
            (KeyCode::Right, _) | (KeyCode::Tab, _) => {
                self.confirm_exit = Some(focused.next());
                NewSecretAction::None
            }
            (KeyCode::Enter, _) => match focused {
                ConfirmButton::Save => {
                    self.confirm_exit = None;
                    self.submit()
                }
                ConfirmButton::Discard => {
                    self.confirm_exit = None;
                    NewSecretAction::Cancel
                }
                ConfirmButton::KeepEditing => {
                    self.confirm_exit = None;
                    NewSecretAction::None
                }
            },
            _ => NewSecretAction::None,
        }
    }

    /// Single-line editor used by every field except `Value`. `Tab` / `Enter`
    /// advances to the next field (running field-local validation first);
    /// `Backspace` erases; printable chars append.
    fn handle_single_line_key(&mut self, key: KeyEvent, keymap: &KeyMap) -> NewSecretAction {
        // Configurable "advance to next field" takes precedence over the
        // raw Enter/Tab fall-through so a custom `next_field` binding can
        // still steer field navigation.
        if keymap.next_field.matches(&key) {
            if let Err(msg) = self.validate_current_field() {
                self.status = Some(msg);
                return NewSecretAction::None;
            }
            self.status = None;
            self.move_to(self.step.next(self.more_options_open));
            return NewSecretAction::None;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                if let Err(msg) = self.validate_current_field() {
                    self.status = Some(msg);
                    return NewSecretAction::None;
                }
                self.status = None;
                self.move_to(self.step.next(self.more_options_open));
                NewSecretAction::None
            }
            (KeyCode::Up, _) => {
                if let Err(msg) = self.validate_current_field() {
                    self.status = Some(msg);
                    return NewSecretAction::None;
                }
                self.status = None;
                self.move_to(self.step.prev(self.more_options_open));
                NewSecretAction::None
            }
            (KeyCode::Down, _) => {
                if let Err(msg) = self.validate_current_field() {
                    self.status = Some(msg);
                    return NewSecretAction::None;
                }
                self.status = None;
                self.move_to(self.step.next(self.more_options_open));
                NewSecretAction::None
            }
            (KeyCode::Backspace, _) => {
                if let Some(buf) = self.field_buffer_mut(self.step) {
                    buf.pop();
                }
                NewSecretAction::None
            }
            (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => {
                if !Self::accepts_char(self.step, c) {
                    return NewSecretAction::None;
                }
                if let Some(buf) = self.field_buffer_mut(self.step) {
                    buf.push(c);
                }
                NewSecretAction::None
            }
            _ => NewSecretAction::None,
        }
    }

    /// Per-step input filter. The `Tags` step restricts typing to the
    /// `[A-Za-z0-9_.-,]` alphabet so the buffer can never carry a byte
    /// the grammar would later reject. Every other step accepts any
    /// printable char and defers validation to leave/submit time.
    fn accepts_char(step: Step, c: char) -> bool {
        match step {
            Step::Tags => c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' || c == ',',
            Step::MoreOptions => false,
            _ => true,
        }
    }

    /// Multi-line editor for `Value`. `Enter` inserts a newline; `Tab` moves
    /// to the next field; `Backspace` erases; `Ctrl+S` / `Ctrl+W` submit
    /// (handled in `on_key` before dispatch).
    fn handle_value_key(&mut self, key: KeyEvent, keymap: &KeyMap) -> NewSecretAction {
        // `next_field` is checked before the `Enter` case so a configured
        // `Tab`/custom binding advances instead of inserting a newline.
        if keymap.next_field.matches(&key) {
            self.move_to(self.step.next(self.more_options_open));
            return NewSecretAction::None;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                self.value.push('\n');
                NewSecretAction::None
            }
            (KeyCode::Backspace, _) => {
                self.value.pop();
                NewSecretAction::None
            }
            (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => {
                self.value.push(c);
                NewSecretAction::None
            }
            _ => NewSecretAction::None,
        }
    }

    /// MoreOptions toggle: Enter/Space toggles the section open/closed;
    /// Tab advances to the next visible step; Up/Down navigate.
    fn handle_more_options_key(&mut self, key: KeyEvent, keymap: &KeyMap) -> NewSecretAction {
        if keymap.next_field.matches(&key) {
            self.move_to(self.step.next(self.more_options_open));
            return NewSecretAction::None;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) | (KeyCode::Char(' '), _) => {
                self.more_options_open = !self.more_options_open;
                // If collapsing while focus would be on a hidden field,
                // snap back to MoreOptions.
                if !self.more_options_open && self.step.is_advanced() {
                    self.step = Step::MoreOptions;
                }
                NewSecretAction::None
            }
            (KeyCode::Up, _) => {
                self.move_to(self.step.prev(self.more_options_open));
                NewSecretAction::None
            }
            (KeyCode::Down, _) => {
                self.move_to(self.step.next(self.more_options_open));
                NewSecretAction::None
            }
            _ => NewSecretAction::None,
        }
    }

    fn move_to(&mut self, step: Step) {
        self.step = step;
    }

    /// Validate the field the user is about to leave. Empty optional fields
    /// are fine — we only complain about required inputs (path) or
    /// syntactically bad values.
    fn validate_current_field(&self) -> Result<(), String> {
        match self.step {
            Step::Path => {
                if self.path.trim().is_empty() {
                    return Err("path cannot be empty".into());
                }
                Ok(())
            }
            Step::Value => Ok(()),
            Step::Description | Step::Url => Ok(()),
            Step::Tags => parse_tags_input(&self.tags).map(|_| ()),
            Step::MoreOptions => Ok(()),
            Step::Totp => {
                if self.totp.trim().is_empty() {
                    return Ok(());
                }
                validate_totp(&self.totp).map_err(|e| format!("{e}"))
            }
            Step::EnvKey => {
                if self.env_key.trim().is_empty() {
                    return Ok(());
                }
                validate_env_key(&self.env_key).map_err(|e| format!("{e}"))
            }
            Step::ExpiresAt => {
                if self.expires_at.trim().is_empty() {
                    return Ok(());
                }
                duration::parse(&self.expires_at)
                    .map(|_| ())
                    .map_err(|e| format!("{e}"))
            }
            Step::Submit => Ok(()),
        }
    }

    /// Build a `SecretValue` populated with every entered field. Mirrors
    /// `cli::set::run`: empty optional fields become empty strings.
    fn build_secret_value(&self) -> Result<SecretValue, String> {
        let expires_at_ts = if self.expires_at.trim().is_empty() {
            None
        } else {
            match duration::parse(&self.expires_at).map_err(|e| format!("{e}"))? {
                ExpiresAt::Never => None,
                ExpiresAt::At(dt) => Some(duration::to_proto_timestamp(dt)),
            }
        };

        let tags = parse_tags_input(&self.tags)?;

        Ok(SecretValue {
            data: self.value.as_bytes().to_vec(),
            content_type: String::new(),
            annotations: Default::default(),
            totp: self.totp.clone(),
            url: self.url.clone(),
            expires_at: expires_at_ts,
            description: self.description.clone(),
            env_key: self.env_key.clone(),
            tags,
        })
    }

    /// Run every field validator before we attempt to encrypt, pulling focus
    /// back to the offending field if something is wrong. Reuses the same
    /// `validate_current_field` path so save-time and leave-time checks stay
    /// in sync.
    fn validate_all(&mut self) -> Result<(), NewSecretAction> {
        if self.path.trim().is_empty() {
            self.status = Some("path cannot be empty".into());
            self.step = Step::Path;
            return Err(NewSecretAction::None);
        }
        if self.value.is_empty() {
            self.status = Some("value cannot be empty".into());
            self.step = Step::Value;
            return Err(NewSecretAction::None);
        }

        for step in [Step::Tags, Step::Totp, Step::EnvKey, Step::ExpiresAt] {
            let saved = self.step;
            self.step = step;
            let check = self.validate_current_field();
            self.step = saved;
            if let Err(msg) = check {
                self.status = Some(msg);
                self.step = step;
                // Auto-expand if the failing field is an advanced field
                // that is currently hidden behind the collapsed toggle.
                if step.is_advanced() {
                    self.more_options_open = true;
                }
                return Err(NewSecretAction::None);
            }
        }

        Ok(())
    }

    /// Validate every field, encrypt, and persist. On success returns
    /// `Created(..)`; on failure leaves the form untouched and returns
    /// either `None` (validation, so the user keeps editing) or
    /// `Failed(..)` (underlying crypto/store error).
    fn submit(&mut self) -> NewSecretAction {
        if let Err(action) = self.validate_all() {
            return action;
        }

        let full = self.path.trim().to_string();

        let sv = match self.build_secret_value() {
            Ok(sv) => sv,
            Err(msg) => {
                self.status = Some(msg.clone());
                return NewSecretAction::Failed(msg);
            }
        };

        // The mutation core owns the full chain — validation, encryption to
        // the effective store's recipients, write, append-only commit+push,
        // completions-cache refresh — so the TUI cannot drift from the CLI.
        if let Err(e) = crate::cli::store_ops::set_secret(&self.ctx, &full, &sv) {
            let msg = format!("{e}");
            self.status = Some(msg.clone());
            return NewSecretAction::Failed(msg);
        }

        NewSecretAction::Created(full)
    }

    // ── Drawing ────────────────────────────────────────────────────────

    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        if frame.area().is_empty() {
            return;
        }

        let steps = Step::ORDER
            .iter()
            .copied()
            .filter(|step| self.more_options_open || !step.is_advanced());
        let total = steps.clone().count();
        let required = HEADER_HEIGHT + FORM_FIELD_HEIGHT * total as u16 + FOOTER_HEIGHT;
        // The expanded form needs more rows than the standard canvas cap.
        // Keep the shared margins and width, raising only this view's cap.
        let area = centered_bounded_rect(
            frame.area(),
            CANVAS_MIN_WIDTH,
            CANVAS_MIN_HEIGHT,
            CANVAS_MAX_WIDTH,
            CANVAS_MAX_HEIGHT.max(required),
            CANVAS_MARGIN,
        );

        // Give up the header first, then the shortcuts. A validation error
        // can still share two rows with an inline editor.
        let header = if area.height >= HEADER_HEIGHT + FORM_FIELD_HEIGHT + FOOTER_HEIGHT {
            HEADER_HEIGHT
        } else {
            0
        };
        let footer = if area.height >= FORM_FIELD_HEIGHT + FOOTER_HEIGHT
            || (self.status.is_some() && area.height > FOOTER_HEIGHT)
        {
            FOOTER_HEIGHT
        } else {
            0
        };
        let [header, fields, footer] = Layout::vertical([
            Constraint::Length(header),
            Constraint::Min(1),
            Constraint::Length(footer),
        ])
        .areas(area);
        if !header.is_empty() {
            self.draw_header(frame, header);
        }
        if let Some(surplus) = area.height.checked_sub(required) {
            let mut y = fields.y;
            for step in steps {
                let height = FORM_FIELD_HEIGHT + if step == Step::Value { surplus } else { 0 };
                let field = Rect {
                    y,
                    height,
                    ..fields
                };
                self.draw_step(frame, field, step);
                y += height;
            }
        } else if self.step == Step::Value {
            self.draw_step(frame, fields, self.step);
        } else {
            // A single-line editor never needs more than one bordered
            // field; its smaller fallbacks win first. Spare rows below
            // carry read-only context instead of an empty stretched box.
            let editor = fields.height.min(FORM_FIELD_HEIGHT);
            let field = Rect {
                height: editor,
                ..fields
            };
            let context = Rect {
                y: fields.y + editor,
                height: fields.height - editor,
                ..fields
            };
            self.draw_step(frame, field, self.step);
            let position = steps
                .clone()
                .position(|s| s == self.step)
                .map_or(0, |i| i + 1);
            self.draw_compact_context(frame, context, position, total);
        }
        if !footer.is_empty() {
            self.draw_footer(frame, footer);
        }

        // Modal overlay paints last so it sits above the form.
        if let Some(focused) = self.confirm_exit {
            self.draw_confirm_exit(frame, focused);
        }
    }

    fn draw_header(&self, frame: &mut Frame<'_>, area: Rect) {
        let mut spans = theme::brand_chip("秘 himitsu");
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            "new secret",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_step(&self, frame: &mut Frame<'_>, area: Rect, step: Step) {
        let focused = self.step == step;
        let border = Self::border_style(focused);
        let (title, content, placeholder) = match step {
            Step::Path => (" path ", &self.path, "prod/api/STRIPE_KEY"),
            Step::Value => (
                " value ",
                &self.value,
                "value here — Enter inserts a newline",
            ),
            Step::Description => (
                " description ",
                &self.description,
                "human-readable note (optional)",
            ),
            Step::Tags => (" tags ", &self.tags, "comma-separated, e.g. pci,stripe"),
            Step::Url => (" url ", &self.url, "https://example.com"),
            Step::Totp => (" totp ", &self.totp, "otpauth://... or base32 secret"),
            Step::EnvKey => (" env_key ", &self.env_key, "STRIPE_KEY"),
            Step::ExpiresAt => (
                " expires_at ",
                &self.expires_at,
                "never | 30d | 6mo | 2027-01-01T00:00:00Z",
            ),
            Step::MoreOptions => {
                let (title, hint) = if self.more_options_open {
                    (" ▾ more options ", "press enter or space to collapse")
                } else {
                    (
                        " ▸ more options (totp, env_key, expires_at) ",
                        "press enter or space to expand",
                    )
                };
                if area.height == 1 {
                    frame.render_widget(Span::styled(title.trim(), border), area);
                } else {
                    let body = Self::field_body(frame, area, title, border);
                    frame.render_widget(Span::styled(hint, border), body);
                }
                return;
            }
            Step::Submit => {
                let body = Self::field_body(frame, area, "", border);
                let style = if focused {
                    border.add_modifier(Modifier::BOLD)
                } else {
                    border
                };
                let button =
                    Paragraph::new(Span::styled("[ submit ]", style)).alignment(Alignment::Center);
                frame.render_widget(button, body);
                return;
            }
        };

        let body = Self::field_body(frame, area, title, border);
        if !focused && content.is_empty() {
            let hint = Span::styled(placeholder, Style::default().fg(theme::muted()));
            frame.render_widget(hint, body);
            return;
        }

        let paragraph = if step == Step::Value {
            // The editor appends at the end. Keep the current line in view
            // even when there is only one row inside the field.
            let value = if focused {
                let mut lines: Vec<_> = content
                    .rsplit('\n')
                    .take(usize::from(body.height))
                    .map(Line::from)
                    .collect();
                // rsplit includes the empty line after a trailing Enter.
                lines[0].push_span("_");
                lines.reverse();
                Paragraph::new(lines)
            } else {
                Paragraph::new(content.as_str())
            };
            value.wrap(Wrap { trim: false })
        } else {
            let mut line = Line::from(content.as_str());
            if focused {
                if step == Step::Path
                    && let Some(suffix) = self.path_completion_suffix()
                {
                    line.push_span(Span::styled(suffix, Style::default().fg(theme::muted())));
                }
                line.push_span("_");
            }
            Paragraph::new(line)
        };
        frame.render_widget(paragraph, body);
    }

    /// Never spend the last editable row on borders. With two rows the
    /// title occupies the top edge; with one, put it beside the input.
    fn field_body(frame: &mut Frame<'_>, mut area: Rect, title: &str, border: Style) -> Rect {
        if area.height == 1 {
            let label = Span::styled(title.trim_start(), border);
            let width = label.width() as u16;
            if width < area.width {
                frame.render_widget(label, area);
                area.x += width;
                area.width -= width;
            }
            return area;
        }
        let borders = if area.width <= 2 {
            Borders::NONE
        } else if area.height < FORM_FIELD_HEIGHT {
            Borders::TOP
        } else {
            Borders::ALL
        };
        let block = Block::default()
            .borders(borders)
            .title(title)
            .title_style(Style::default().fg(theme::border_label()))
            .border_style(border);
        let body = block.inner(area);
        frame.render_widget(block, area);
        body
    }

    fn path_completion_suffix(&self) -> Option<String> {
        if self.path.is_empty() {
            return None;
        }
        self.path_corpus
            .iter()
            .find(|candidate| candidate.starts_with(&self.path) && candidate.as_str() != self.path)
            .map(|candidate| candidate[self.path.len()..].to_string())
    }

    /// Read-only rows under a compact single-line field: existing path or
    /// tag matches, or format guidance, then step progress. Progress needs
    /// one spare row; the block above it appears only once its minimum
    /// fits. Tags fall back to their guidance when a match list can't fit.
    /// Nothing here echoes a draft buffer.
    fn draw_compact_context(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        position: usize,
        total: usize,
    ) {
        let Some(rows) = area.height.checked_sub(1) else {
            return;
        };
        // Align with the field's text, just inside its left border.
        let area = if area.width > 2 {
            Rect {
                x: area.x + 1,
                width: area.width - 1,
                ..area
            }
        } else {
            area
        };
        // Keep a blank row before progress once there is room for it.
        let gap = u16::from(rows >= 3);
        let budget = usize::from(rows - gap);
        let muted = Style::default().fg(theme::muted());
        let lines: Vec<Line<'_>> = match self.step {
            Step::Path => self.path_match_lines(budget),
            Step::Tags if budget >= 2 => self.tag_match_lines(budget),
            step => Self::guidance_for_step(step)
                .iter()
                .take(budget)
                .map(|text| Line::styled(*text, muted))
                .collect(),
        };
        let used = if lines.is_empty() {
            0
        } else {
            lines.len() as u16 + gap
        };
        if !lines.is_empty() {
            let height = lines.len() as u16;
            frame.render_widget(Paragraph::new(lines), Rect { height, ..area });
        }
        let progress = Rect {
            y: area.y + used,
            height: 1,
            ..area
        };
        Self::draw_step_tracker(frame, progress, position, total);
    }

    /// Left-aligned `●─●─◆─◇` tracker for 1-based `position` of `total`.
    /// Connectors drop when the row is under `2 * total - 1` cells; under
    /// `total` cells it shows a window of markers around the current step,
    /// clamped at the ends. One cell shows only `◆`; zero shows nothing.
    fn draw_step_tracker(frame: &mut Frame<'_>, row: Rect, position: usize, total: usize) {
        let width = usize::from(row.width);
        if width == 0 || total == 0 {
            return;
        }
        let current = position.clamp(1, total) - 1;
        let connectors = width >= 2 * total - 1;
        let shown = total.min(width);
        let start = current.saturating_sub(shown / 2).min(total - shown);
        let done = Style::default().fg(theme::border_label());
        let here = Style::default()
            .fg(theme::accent())
            .add_modifier(Modifier::BOLD);
        let ahead = Style::default().fg(theme::muted());
        let buf = frame.buffer_mut();
        let mut x = row.x;
        for step in start..start + shown {
            if connectors && step > start {
                buf.set_string(x, row.y, "─", ahead);
                x += 1;
            }
            let (glyph, style) = match step.cmp(&current) {
                std::cmp::Ordering::Less => ("●", done),
                std::cmp::Ordering::Equal => ("◆", here),
                std::cmp::Ordering::Greater => ("◇", ahead),
            };
            buf.set_string(x, row.y, glyph, style);
            x += 1;
        }
    }

    /// Heading plus the first active-store paths containing the trimmed
    /// draft path, case-insensitively, in the corpus's sorted order.
    /// Lines borrow the corpus; filtering stops at the visible rows.
    /// Empty when the heading and one row don't fit.
    fn path_match_lines(&self, budget: usize) -> Vec<Line<'_>> {
        if budget < 2 {
            return Vec::new();
        }
        let needle = fold_needle(self.path.trim());
        let mut lines = Vec::with_capacity(budget);
        lines.push(Line::styled(
            "Existing paths",
            Style::default().fg(theme::border_label()),
        ));
        lines.extend(
            self.path_corpus
                .iter()
                .filter(|path| contains_ignore_case(path, &needle))
                .take(budget - 1)
                .map(|path| Line::from(path.as_str())),
        );
        if lines.len() == 1 {
            lines.push(Line::styled(
                "No matching paths",
                Style::default().fg(theme::muted()),
            ));
        }
        lines
    }

    /// Heading plus the ranked tags containing the tag being typed (text
    /// after the last comma, trimmed), case-insensitively, each prefixed
    /// by its secret count. Tags already completed earlier in the draft
    /// are left out by exact match. Lines borrow the snapshot; filtering
    /// stops at the visible rows. Callers guarantee `budget >= 2`.
    fn tag_match_lines(&self, budget: usize) -> Vec<Line<'_>> {
        let (completed, query) = self
            .tags
            .rsplit_once(',')
            .unwrap_or(("", self.tags.as_str()));
        let needle = fold_needle(query.trim());
        let muted = Style::default().fg(theme::muted());
        let mut lines = Vec::with_capacity(budget);
        lines.push(Line::styled(
            "Existing tags",
            Style::default().fg(theme::border_label()),
        ));
        lines.extend(
            self.tag_counts
                .iter()
                .filter(|(tag, _)| {
                    contains_ignore_case(tag, &needle)
                        && !completed.split(',').any(|done| done.trim() == tag)
                })
                .take(budget - 1)
                .map(|(tag, count)| {
                    Line::from(vec![
                        Span::styled(format!("{count} "), muted),
                        Span::raw(tag.as_str()),
                    ])
                }),
        );
        if lines.len() == 1 {
            lines.push(Line::styled("No matching tags", muted));
        }
        lines
    }

    /// Static format notes for compact single-line steps, most useful
    /// first so short terminals keep the leading lines. Each fits the
    /// minimum canvas width.
    fn guidance_for_step(step: Step) -> &'static [&'static str] {
        match step {
            Step::Description => &["Optional note shown in search.", "e.g. Stripe live API key"],
            Step::Tags => &[
                "Comma-separated, no spaces.",
                "Letters, digits, _ . - (1-64 each)",
                "e.g. pci,stripe",
            ],
            Step::Url => &[
                "Optional website or API endpoint.",
                "e.g. https://dashboard.stripe.com",
            ],
            Step::Totp => &[
                "otpauth:// URI, or a base32 secret",
                "of 16+ characters (A-Z, 2-7).",
            ],
            Step::EnvKey => &[
                "Default environment variable name.",
                "Letter or _ first, then letters,",
                "digits or _. e.g. STRIPE_KEY",
            ],
            Step::ExpiresAt => &[
                "never, or a duration: 30d, 6mo, 1y",
                "or RFC 3339: 2027-01-01T00:00:00Z",
                "Leave empty for no expiry.",
            ],
            Step::Path | Step::Value | Step::MoreOptions | Step::Submit => &[],
        }
    }

    fn border_style(focused: bool) -> Style {
        if focused {
            Style::default().fg(theme::accent())
        } else {
            Style::default().fg(theme::muted())
        }
    }

    /// Centered "unsaved changes" popup. Painted on top of the form when the
    /// user presses Esc with at least one populated field.
    fn draw_confirm_exit(&self, frame: &mut Frame<'_>, focused: ConfirmButton) {
        let area = centered_length_rect(frame.area(), CONFIRM_POPUP_WIDTH, CONFIRM_POPUP_HEIGHT);
        frame.render_widget(Clear, area);
        if area.height < FORM_FIELD_HEIGHT {
            let style = Self::border_style(true);
            let body = Self::field_body(frame, area, " unsaved changes ", style);
            let button = Span::styled(focused.label(), style.add_modifier(Modifier::BOLD));
            frame.render_widget(button, body);
            return;
        }

        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                " unsaved changes ",
                Style::default()
                    .fg(theme::border_label())
                    .add_modifier(Modifier::BOLD),
            ))
            .border_style(Style::default().fg(theme::accent()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [_, message, _, actions, _] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(u16::from(inner.height >= 2)),
            Constraint::Length(u16::from(inner.height >= 3)),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(inner);

        let body = Paragraph::new(Line::from(Span::styled(
            "save the new secret, discard, or keep editing?",
            Style::default().fg(theme::footer_text()),
        )))
        .alignment(Alignment::Center);
        frame.render_widget(body, message);

        let buttons: Vec<Span<'_>> = ConfirmButton::ORDER
            .iter()
            .enumerate()
            .flat_map(|(i, b)| {
                let style = if *b == focused {
                    Style::default()
                        .fg(theme::accent())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::muted())
                };
                let mut spans = vec![Span::styled(b.label(), style)];
                if i + 1 < ConfirmButton::ORDER.len() {
                    spans.push(Span::raw("  "));
                }
                spans
            })
            .collect();
        frame.render_widget(
            Paragraph::new(Line::from(buttons)).alignment(Alignment::Center),
            actions,
        );
    }

    fn draw_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let line = if let Some(msg) = &self.status {
            Line::from(Span::styled(
                msg.as_str(),
                Style::default().fg(theme::danger()),
            ))
        } else {
            let footer = Style::default().fg(theme::footer_text());
            Line::from(vec![
                Span::styled("tab", Style::default().fg(theme::accent())),
                Span::styled(" next    ", footer),
                Span::styled("shift-tab", Style::default().fg(theme::accent())),
                Span::styled(" prev    ", footer),
                Span::styled("ctrl-s / ctrl-w", Style::default().fg(theme::accent())),
                Span::styled(" save    ", footer),
                Span::styled("esc", Style::default().fg(theme::accent())),
                Span::styled(" cancel    ", footer),
                Span::styled("ctrl-c", Style::default().fg(theme::accent())),
                Span::styled(" quit", footer),
            ])
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    /// Help rows: rebindable form actions rendered from the LIVE keymap,
    /// plus the form's fixed enter semantics and the hardwired Ctrl-C quit.
    pub fn help_entries(keymap: &KeyMap) -> Vec<(String, String)> {
        let mut rows =
            crate::tui::keymap::help_rows(keymap, crate::tui::keymap::Scope::NewSecretForm);
        rows.extend([
            ("enter (value)".to_string(), "insert newline".to_string()),
            (
                "enter (submit)".to_string(),
                "save the new secret".to_string(),
            ),
        ]);
        rows.push(crate::tui::keymap::help_row(keymap, KeyAction::Help));
        rows.push(("ctrl-c".into(), "quit".into()));
        rows
    }

    pub fn help_title() -> &'static str {
        "new secret · keys"
    }
}

/// Lowercase a match query for [`contains_ignore_case`], borrowing it
/// when it is already lowercase ASCII.
fn fold_needle(query: &str) -> Cow<'_, str> {
    if query.is_ascii() && !query.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(query)
    } else {
        Cow::Owned(query.to_lowercase())
    }
}

/// Literal substring test ignoring case. `needle` must already be
/// lowercase. ASCII pairs compare byte windows in place; anything else
/// falls back to Unicode lowercasing of the haystack.
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
    } else {
        haystack.to_lowercase().contains(needle)
    }
}

/// Parse the raw "comma-separated tags" buffer into a validated list.
///
/// Splits on `,`, trims whitespace around each piece, drops empties, and
/// runs every remaining piece through [`tag_grammar::validate_tag`]. The
/// returned `Vec` is owned so it can move straight into
/// `SecretValue.tags`. Empty input yields an empty vec.
fn parse_tags_input(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for piece in raw.split(',') {
        let trimmed = piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        tag_grammar::validate_tag(trimmed)?;
        out.push(trimmed.to_string());
    }
    Ok(out)
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::keymap::KeyMap;
    use std::path::PathBuf;

    fn empty_ctx() -> Context {
        Context {
            data_dir: PathBuf::new(),
            state_dir: PathBuf::new(),
            store: PathBuf::new(),
            recipients_path: None,
            key_provider: crate::config::KeyProvider::default(),
            project_root: None,
            git: std::sync::Arc::new(crate::git::CliGitAdapter),
            project_config_cell: Default::default(),
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn back_tab() -> KeyEvent {
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)
    }

    fn typ(view: &mut NewSecretView, s: &str) {
        let km = KeyMap::default();
        for c in s.chars() {
            view.on_key(press(KeyCode::Char(c)), &km);
        }
    }

    #[test]
    fn new_view_starts_on_path_step_with_empty_fields() {
        let view = NewSecretView::new(&empty_ctx());
        assert_eq!(view.step(), Step::Path);
        assert_eq!(view.path(), "");
        assert_eq!(view.value(), "");
    }

    #[test]
    fn enter_advances_from_path_to_value() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/API_KEY");
        view.on_key(press(KeyCode::Enter), &km);
        assert_eq!(view.step(), Step::Value);
        assert_eq!(view.path(), "prod/API_KEY");
    }

    #[test]
    fn path_completion_suffix_uses_first_existing_prefix_match() {
        let mut view = NewSecretView::new(&empty_ctx());
        view.path_corpus = vec![
            "foo/bar/baz".to_string(),
            "foo/qux".to_string(),
            "prod/API_KEY".to_string(),
        ];
        typ(&mut view, "fo");
        assert_eq!(view.path_completion_suffix(), Some("o/bar/baz".to_string()));
    }

    #[test]
    fn path_matches_are_case_insensitive_literal_substrings() {
        assert!(contains_ignore_case("prod/API_KEY", "api"));
        assert!(contains_ignore_case("prod/API_KEY", ""));
        assert!(!contains_ignore_case("prod/DATABASE_URL", "api"));
        // Regex-like input is matched literally.
        assert!(!contains_ignore_case("prod/API_KEY", "a.i"));
        assert!(contains_ignore_case("prod/ÄPI_KEY", "äpi"));
        assert!(contains_ignore_case(
            "prod/KEY",
            &"\u{212A}EY".to_lowercase()
        ));
    }

    #[test]
    fn path_match_lines_trim_query_and_report_no_matches() {
        let mut view = NewSecretView::new(&empty_ctx());
        view.path_corpus = vec![
            "prod/API_KEY".to_string(),
            "prod/DATABASE_URL".to_string(),
            "staging/api_token".to_string(),
        ];
        let text = |view: &NewSecretView, budget| -> Vec<String> {
            view.path_match_lines(budget)
                .iter()
                .map(|line| line.to_string())
                .collect()
        };
        view.path = "  API ".to_string();
        assert_eq!(
            text(&view, 5),
            ["Existing paths", "prod/API_KEY", "staging/api_token"]
        );
        // Bounded to the visible rows; nothing when one row is left.
        assert_eq!(text(&view, 2), ["Existing paths", "prod/API_KEY"]);
        assert!(text(&view, 1).is_empty());
        view.path = String::new();
        assert_eq!(
            text(&view, 3),
            ["Existing paths", "prod/API_KEY", "prod/DATABASE_URL"]
        );
        view.path = "zzz".to_string();
        assert_eq!(text(&view, 4), ["Existing paths", "No matching paths"]);
    }

    #[test]
    fn enter_on_empty_path_is_rejected_with_status() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        view.on_key(press(KeyCode::Enter), &km);
        assert_eq!(view.step(), Step::Path);
        assert!(view.status().unwrap().contains("path"));
    }

    #[test]
    fn path_accepts_slashes_as_plain_characters() {
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "some/nested/path");
        assert_eq!(view.path(), "some/nested/path");
    }

    #[test]
    fn backspace_erases_last_char_in_current_field() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod");
        view.on_key(press(KeyCode::Backspace), &km);
        assert_eq!(view.path(), "pro");
    }

    #[test]
    fn value_step_treats_enter_as_newline() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Enter), &km); // path -> value
        typ(&mut view, "line1");
        view.on_key(press(KeyCode::Enter), &km);
        typ(&mut view, "line2");
        assert_eq!(view.value(), "line1\nline2");
        assert_eq!(view.step(), Step::Value);
    }

    #[test]
    fn esc_on_empty_form_cancels_immediately() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        // No fields populated → no point prompting.
        assert!(matches!(
            view.on_key(press(KeyCode::Esc), &km),
            NewSecretAction::Cancel
        ));
        assert!(view.confirm_exit().is_none());
    }

    #[test]
    fn esc_with_unsaved_changes_opens_confirm_dialog() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "x");
        let out = view.on_key(press(KeyCode::Esc), &km);
        // Modal swallows the cancel — the form must stay alive.
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::KeepEditing));
    }

    #[test]
    fn ctrl_c_quits_from_any_step() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        assert!(matches!(view.on_key(ctrl('c'), &km), NewSecretAction::Quit));
    }

    #[test]
    fn submit_with_empty_value_fails_and_refocuses_value_step() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Enter), &km);
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::Value);
        assert!(view.status().unwrap().contains("value"));
    }

    #[test]
    fn submit_with_missing_path_refocuses_path_step() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        // Jump forward with Tab even though path is empty — submit() should
        // drag focus back to Path.
        view.on_key(press(KeyCode::Tab), &km);
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::Path);
    }

    #[test]
    fn ctrl_w_submits_like_ctrl_s() {
        let km = KeyMap::default();
        // hm-y6n: tmux-safe alternative to ctrl+s.
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Enter), &km);
        let out = view.on_key(ctrl('w'), &km);
        // Empty value rejects — confirms the chord reached submit().
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::Value);
        assert!(view.status().unwrap().contains("value"));
    }

    #[test]
    fn tab_cycle_visits_every_field_and_wraps_to_path() {
        let km = KeyMap::default();
        // hm-r4i + hm-3rr: cycling forward must hit every visible field
        // and wrap back to path. When collapsed, Totp/EnvKey/ExpiresAt
        // are skipped.
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        let expected = [
            Step::Path,
            Step::Value,
            Step::Description,
            Step::Tags,
            Step::Url,
            Step::MoreOptions,
            Step::Submit,
            Step::Path, // wrap-around
        ];
        let mut seen = vec![view.step()];
        for _ in 0..expected.len() - 1 {
            view.on_key(press(KeyCode::Tab), &km);
            seen.push(view.step());
        }
        assert_eq!(seen, expected);
    }

    #[test]
    fn shift_tab_wraps_backward_from_path_to_submit() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        assert_eq!(view.step(), Step::Path);
        view.on_key(back_tab(), &km);
        // Submit is the last tab stop when collapsed.
        assert_eq!(view.step(), Step::Submit);
        view.on_key(back_tab(), &km);
        // Submit → MoreOptions (collapsed skips advanced fields).
        assert_eq!(view.step(), Step::MoreOptions);
    }

    #[test]
    fn enter_on_submit_step_invokes_submit() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        // Walk to Submit (6 Tab presses from Path when collapsed:
        // Path→Value→Desc→Tags→Url→MoreOptions→Submit).
        for _ in 0..6 {
            view.on_key(press(KeyCode::Tab), &km);
        }
        assert_eq!(view.step(), Step::Submit);
        let out = view.on_key(press(KeyCode::Enter), &km);
        // Empty value rejects with focus snapped back to Value — confirms
        // Enter on the Submit step reached submit(). The step transition
        // (Submit → Value) gets translated into a hint sync; Value has
        // no ambient tip, so ClearHint is the expected outcome.
        assert!(
            matches!(out, NewSecretAction::ClearHint),
            "expected ClearHint, got {out:?}"
        );
        assert_eq!(view.step(), Step::Value);
        assert!(view.status().unwrap().contains("value"));
    }

    #[test]
    fn confirm_dialog_right_cycles_focused_button() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "x");
        view.on_key(press(KeyCode::Esc), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::KeepEditing));
        view.on_key(press(KeyCode::Right), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::Save));
        view.on_key(press(KeyCode::Right), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::Discard));
    }

    #[test]
    fn confirm_dialog_left_reverses() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "x");
        view.on_key(press(KeyCode::Esc), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::KeepEditing));
        view.on_key(press(KeyCode::Left), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::Discard));
        view.on_key(press(KeyCode::Left), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::Save));
    }

    #[test]
    fn confirm_dialog_enter_on_discard_emits_cancel() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "x");
        view.on_key(press(KeyCode::Esc), &km);
        // KeepEditing → Save → Discard
        view.on_key(press(KeyCode::Right), &km);
        view.on_key(press(KeyCode::Right), &km);
        assert_eq!(view.confirm_exit(), Some(ConfirmButton::Discard));
        let out = view.on_key(press(KeyCode::Enter), &km);
        assert!(matches!(out, NewSecretAction::Cancel));
    }

    #[test]
    fn confirm_dialog_esc_returns_to_form() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "x");
        view.on_key(press(KeyCode::Esc), &km);
        assert!(view.confirm_exit().is_some());
        let out = view.on_key(press(KeyCode::Esc), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert!(view.confirm_exit().is_none());
        // The form is still editable: the buffer is intact.
        assert_eq!(view.path(), "x");
    }

    #[test]
    fn full_metadata_roundtrip_populates_secret_value() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/API_KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "hunter2");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "the prod api key");
        view.on_key(press(KeyCode::Tab), &km); // -> tags
        typ(&mut view, "pci,stripe");
        view.on_key(press(KeyCode::Tab), &km); // -> url
        typ(&mut view, "https://api.example.com");
        view.on_key(press(KeyCode::Tab), &km); // -> more options
        // Expand the advanced section.
        view.on_key(press(KeyCode::Enter), &km);
        // Enter toggles but stays on MoreOptions; Tab to advance to Totp.
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "API_KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "30d");

        let sv = view.build_secret_value().expect("valid build");
        assert_eq!(sv.data, b"hunter2");
        assert_eq!(sv.description, "the prod api key");
        assert_eq!(sv.tags, vec!["pci".to_string(), "stripe".to_string()]);
        assert_eq!(sv.url, "https://api.example.com");
        assert_eq!(sv.totp, "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP");
        assert_eq!(sv.env_key, "API_KEY");
        assert!(sv.expires_at.is_some());
    }

    #[test]
    fn empty_optional_fields_stay_empty_in_secret_value() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");

        let sv = view.build_secret_value().expect("valid build");
        assert_eq!(sv.description, "");
        assert!(sv.tags.is_empty());
        assert_eq!(sv.url, "");
        assert_eq!(sv.totp, "");
        assert_eq!(sv.env_key, "");
        assert!(sv.expires_at.is_none());
    }

    #[test]
    fn invalid_totp_blocks_submit_and_keeps_focus() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");
        // Walk to the TOTP field: value→desc→tags→url→more options
        view.on_key(press(KeyCode::Tab), &km); // value -> description
        view.on_key(press(KeyCode::Tab), &km); // -> tags
        view.on_key(press(KeyCode::Tab), &km); // -> url
        view.on_key(press(KeyCode::Tab), &km); // -> more options
        // Expand and advance to Totp.
        view.on_key(press(KeyCode::Enter), &km);
        view.on_key(press(KeyCode::Tab), &km); // MoreOptions -> Totp
        assert_eq!(view.step(), Step::Totp);
        typ(&mut view, "short!!!");
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::Totp);
        assert!(view.status().is_some());
    }

    #[test]
    fn invalid_env_key_blocks_submit_and_keeps_focus() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");
        view.on_key(press(KeyCode::Tab), &km); // -> description
        view.on_key(press(KeyCode::Tab), &km); // -> tags
        view.on_key(press(KeyCode::Tab), &km); // -> url
        view.on_key(press(KeyCode::Tab), &km); // -> more options
        view.on_key(press(KeyCode::Enter), &km); // expand
        view.on_key(press(KeyCode::Tab), &km); // -> totp
        view.on_key(press(KeyCode::Tab), &km); // -> env_key
        assert_eq!(view.step(), Step::EnvKey);
        typ(&mut view, "1BAD");
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::EnvKey);
        assert!(view.status().unwrap().contains("letter or underscore"));
    }

    #[test]
    fn invalid_expires_at_blocks_submit_and_keeps_focus() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");
        view.on_key(press(KeyCode::Tab), &km); // -> description
        view.on_key(press(KeyCode::Tab), &km); // -> tags
        view.on_key(press(KeyCode::Tab), &km); // -> url
        view.on_key(press(KeyCode::Tab), &km); // -> more options
        view.on_key(press(KeyCode::Enter), &km); // expand
        view.on_key(press(KeyCode::Tab), &km); // -> totp
        view.on_key(press(KeyCode::Tab), &km); // -> env_key
        view.on_key(press(KeyCode::Tab), &km); // -> expires_at
        assert_eq!(view.step(), Step::ExpiresAt);
        typ(&mut view, "not-a-duration");
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::ExpiresAt);
        assert!(view.status().is_some());
    }

    #[test]
    fn expires_at_never_keyword_clears_to_none() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");
        view.on_key(press(KeyCode::Tab), &km); // description
        view.on_key(press(KeyCode::Tab), &km); // tags
        view.on_key(press(KeyCode::Tab), &km); // url
        view.on_key(press(KeyCode::Tab), &km); // more options
        view.on_key(press(KeyCode::Enter), &km); // expand
        view.on_key(press(KeyCode::Tab), &km); // totp
        view.on_key(press(KeyCode::Tab), &km); // env_key
        view.on_key(press(KeyCode::Tab), &km); // expires_at
        typ(&mut view, "never");
        let sv = view.build_secret_value().expect("valid build");
        assert!(sv.expires_at.is_none());
    }

    // ── MoreOptions toggle ──────────────────────────────────────────────

    #[test]
    fn more_options_enter_toggles_expanded_state() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        // Walk to MoreOptions (Path→Value→Desc→Tags→Url→MoreOptions).
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        assert_eq!(view.step(), Step::MoreOptions);
        assert!(!view.more_options_open);
        // Expand.
        view.on_key(press(KeyCode::Enter), &km);
        assert!(view.more_options_open);
        // Collapse.
        view.on_key(press(KeyCode::Enter), &km);
        assert!(!view.more_options_open);
    }

    #[test]
    fn more_options_space_also_toggles() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        assert_eq!(view.step(), Step::MoreOptions);
        let space = KeyCode::Char(' ');
        view.on_key(press(space), &km);
        assert!(view.more_options_open);
    }

    #[test]
    fn collapsed_tab_skips_advanced_fields() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        // Tab through collapsed: Path→Value→Desc→Tags→Url→MoreOptions→Submit.
        for expected in [
            Step::Value,
            Step::Description,
            Step::Tags,
            Step::Url,
            Step::MoreOptions,
            Step::Submit,
        ] {
            view.on_key(press(KeyCode::Tab), &km);
            assert_eq!(view.step(), expected);
        }
    }

    #[test]
    fn expanded_tab_visits_advanced_fields() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        // Walk to MoreOptions and expand.
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Enter), &km);
        // Now Tab visits Totp→EnvKey→ExpiresAt→Submit.
        for expected in [Step::Totp, Step::EnvKey, Step::ExpiresAt, Step::Submit] {
            view.on_key(press(KeyCode::Tab), &km);
            assert_eq!(view.step(), expected);
        }
    }

    #[test]
    fn collapsing_while_on_advanced_field_snaps_to_more_options() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Enter), &km); // expand
        view.on_key(press(KeyCode::Tab), &km); // -> Totp
        view.on_key(press(KeyCode::Tab), &km); // -> EnvKey
        assert_eq!(view.step(), Step::EnvKey);
        // Collapse via Enter on MoreOptions — but we're on EnvKey.
        // Shift-Tab back to MoreOptions, then collapse.
        view.on_key(back_tab(), &km); // EnvKey -> Totp
        view.on_key(back_tab(), &km); // Totp -> MoreOptions
        assert_eq!(view.step(), Step::MoreOptions);
        view.on_key(press(KeyCode::Enter), &km); // collapse
        assert!(!view.more_options_open);
        // Focus stays on MoreOptions after collapse.
        assert_eq!(view.step(), Step::MoreOptions);
    }

    #[test]
    fn validate_all_auto_expands_on_advanced_field_error() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "value");
        // Write an invalid totp directly (bypassing typing filter) while collapsed.
        view.totp = "short!!!".to_string();
        assert!(!view.more_options_open);
        // Submit should auto-expand and focus Totp.
        let out = view.on_key(ctrl('s'), &km);
        assert!(matches!(out, NewSecretAction::None));
        assert!(view.more_options_open);
        assert_eq!(view.step(), Step::Totp);
    }

    #[test]
    fn more_options_rejects_char_input() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        view.on_key(press(KeyCode::Tab), &km);
        assert_eq!(view.step(), Step::MoreOptions);
        // Typing a char on MoreOptions should not change any buffer.
        view.on_key(press(KeyCode::Char('x')), &km);
        assert_eq!(view.step(), Step::MoreOptions);
        // No buffer to inspect directly, but step stays and no crash.
    }

    // ── Tags step ───────────────────────────────────────────────────────

    #[test]
    fn parse_tags_input_splits_simple_csv() {
        assert_eq!(
            parse_tags_input("a,b,c").unwrap(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn parse_tags_input_trims_whitespace_around_each_piece() {
        assert_eq!(
            parse_tags_input(" a , b ").unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn parse_tags_input_drops_empty_pieces() {
        assert_eq!(
            parse_tags_input("a,,b").unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn parse_tags_input_rejects_invalid_tag_in_list() {
        // Belt-and-braces against pasted/injected input that bypasses the
        // typing-time filter.
        let err = parse_tags_input("a,bad tag,b").unwrap_err();
        assert!(
            err.contains("bad tag"),
            "error mentions offending tag: {err}"
        );
    }

    #[test]
    fn parse_tags_input_empty_string_yields_empty_vec() {
        assert_eq!(parse_tags_input("").unwrap(), Vec::<String>::new());
    }

    // ── hm-isi: ambient hints follow step focus ───────────────────────

    #[test]
    fn tab_off_path_emits_clear_hint_for_step_without_tip() {
        // Path → Value: Path has a tip, Value has none. Leaving a tipped
        // step for a tipless one must emit ClearHint so the router drops
        // the stale tip.
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        let action = view.on_key(press(KeyCode::Tab), &km);
        assert!(
            matches!(action, NewSecretAction::ClearHint),
            "expected ClearHint on Path → Value, got {action:?}"
        );
        assert_eq!(view.step(), Step::Value);
    }

    #[test]
    fn shift_tab_to_submit_emits_clear_hint() {
        // Shift-Tab from initial Path wraps backward to Submit (no tip),
        // so the router should clear any leftover hint.
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        let action = view.on_key(back_tab(), &km);
        match action {
            NewSecretAction::ClearHint => {}
            other => panic!("expected ClearHint, got {other:?}"),
        }
        assert_eq!(view.step(), Step::Submit);
    }

    #[test]
    fn typing_within_a_step_does_not_emit_hint_actions() {
        // Plain character input must not churn the hint surface; only
        // step transitions do.
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        let action = view.on_key(press(KeyCode::Char('p')), &km);
        assert!(matches!(action, NewSecretAction::None));
    }

    #[test]
    fn hint_for_step_covers_path_tags_and_expires_at() {
        assert!(NewSecretView::hint_for_step(Step::Path).is_some());
        assert!(NewSecretView::hint_for_step(Step::Tags).is_some());
        assert!(NewSecretView::hint_for_step(Step::ExpiresAt).is_some());
        assert!(NewSecretView::hint_for_step(Step::Value).is_none());
        assert!(NewSecretView::hint_for_step(Step::Submit).is_none());
    }

    #[test]
    fn tags_step_filters_disallowed_characters_at_typing_time() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        // Walk to the Tags step.
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km); // -> value
        typ(&mut view, "v");
        view.on_key(press(KeyCode::Tab), &km); // -> description
        view.on_key(press(KeyCode::Tab), &km); // -> tags
        assert_eq!(view.step(), Step::Tags);
        // Space, "!", ":", "/" must not land in the buffer.
        typ(&mut view, "pci, stripe!:/");
        let sv = view.build_secret_value().expect("valid build");
        assert_eq!(sv.tags, vec!["pci".to_string(), "stripe".to_string()]);
    }

    #[test]
    fn invalid_tags_block_submit_and_refocus_tags_step() {
        let km = KeyMap::default();
        let mut view = NewSecretView::new(&empty_ctx());
        typ(&mut view, "prod/KEY");
        view.on_key(press(KeyCode::Tab), &km);
        typ(&mut view, "v");
        // A 65-char tag exceeds MAX_TAG_LEN. Bypassing the typing-time
        // filter by writing straight to the buffer simulates a paste.
        view.tags = "a".repeat(65);
        let out = view.on_key(ctrl('s'), &km);
        // Submit refocuses Tags (validation error); the step transition
        // currently doesn't trigger a hint swap because Ctrl+S routes
        // through `dispatch_action` (router-level intent) rather than
        // navigation. The action here is the original `None` from submit().
        assert!(matches!(out, NewSecretAction::None));
        assert_eq!(view.step(), Step::Tags);
        assert!(view.status().is_some());
    }
}
