//! End-to-end integration-test harness for the TUI `App`.
//!
//! This module is `#[cfg(test)]`-only. It wraps [`crate::tui::app::App`]
//! together with a [`ratatui::backend::TestBackend`]-backed `Terminal` so
//! tests can drive the full router with real `crossterm::event::KeyEvent`s
//! and then assert against the rendered buffer.
//!
//! The goal is to exercise the same code path that the live event loop uses
//! — `App::on_key` → `App::draw` — without touching any real TTY. Unit tests
//! on individual views cover the per-view key handling in detail; this
//! harness covers the **router** (View transitions, context plumbing, status
//! messages surfaced through the search view footer) and gives future tests
//! a single place to simulate multi-step user flows.
//!
//! ## Usage
//!
//! ```ignore
//! let fx = Fixture::new();
//! let mut h = TuiHarness::new(&fx.ctx);
//! h.press_seq(&[KeyCode::Char('D'), KeyCode::Char('A'), KeyCode::Char('T')]);
//! h.press(KeyCode::Enter);
//! assert!(h.contains("DATABASE_URL"));
//! ```

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use crate::cli::Context;
use crate::tui::app::App;
use crate::tui::keymap::KeyMap;

/// Drives an [`App`] against a [`TestBackend`] terminal.
///
/// Every `press*` call runs one tick of the draw loop so the `TestBackend`
/// buffer always reflects the post-key-event state. The default terminal is
/// 120×30 — wide enough for the search view's multi-column layout but small
/// enough to keep test output readable when a buffer dump is needed.
pub struct TuiHarness {
    pub app: App,
    terminal: Terminal<TestBackend>,
}

impl TuiHarness {
    /// Build a harness around a fresh `App`, rendering the initial frame so
    /// the buffer is immediately readable.
    pub fn new(ctx: &Context) -> Self {
        Self::with_size(ctx, 120, 30)
    }

    pub fn with_size(ctx: &Context, width: u16, height: u16) -> Self {
        Self::with_keymap(ctx, width, height, KeyMap::default())
    }

    /// Build a harness with a custom [`KeyMap`] — used by integration tests
    /// that exercise user-overridden bindings.
    pub fn with_keymap(ctx: &Context, width: u16, height: u16, keymap: KeyMap) -> Self {
        let backend = TestBackend::new(width, height);
        let terminal = Terminal::new(backend).expect("TestBackend terminal construction");
        let mut h = Self {
            app: App::new(ctx, keymap, &crate::config::TuiTheme::default()),
            terminal,
        };
        h.tick();
        h
    }

    /// Feed a bare `KeyCode` (no modifiers) and redraw.
    pub fn press(&mut self, code: KeyCode) {
        self.press_event(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// Feed a sequence of bare `KeyCode`s, redrawing after every key so the
    /// intermediate buffer states are reachable for assertions if needed.
    #[expect(dead_code, reason = "kept as a reusable TUI test helper")]
    pub fn press_seq(&mut self, codes: &[KeyCode]) {
        for code in codes {
            self.press(*code);
        }
    }

    /// Feed `KeyCode::Char(ch) + CONTROL` — the common chord form used by
    /// all the TUI bindings (Ctrl+N, Ctrl+S, Ctrl+W, …).
    pub fn press_ctrl(&mut self, ch: char) {
        self.press_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
    }

    /// Type a UTF-8 string as a sequence of `KeyCode::Char` presses.
    pub fn type_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.press(KeyCode::Char(ch));
        }
    }

    /// Flush the search debounce timer, forcing an immediate search refresh.
    /// The live event loop debounces search-affecting keystrokes by 150 ms;
    /// in tests we call this after typing to get immediate results.
    pub fn flush_search(&mut self) {
        self.app.refresh_search();
        self.tick();
    }

    /// Feed a pre-built `KeyEvent` and run one draw tick.
    pub fn press_event(&mut self, key: KeyEvent) {
        // We ignore AppIntent here: none of the flows exercised by the
        // integration tests trip the editor-suspension path, and tests that
        // *do* need it should assert the intent themselves via `App::on_key`
        // directly before falling back into the harness.
        let _ = self.app.on_key(key);
        self.tick();
    }

    /// Run one draw tick plus chord-timeout housekeeping — for tests that
    /// need to advance time without injecting a key event.
    #[cfg(test)]
    pub fn run_tick(&mut self) {
        self.tick();
    }

    fn tick(&mut self) {
        self.app.tick_chord_timeout();
        self.terminal
            .draw(|frame| self.app.draw(frame))
            .expect("draw tick");
    }

    /// Clone the current `TestBackend` buffer. Cloned rather than borrowed so
    /// callers can hold it across further `press` calls without fighting the
    /// borrow checker.
    #[expect(dead_code, reason = "kept as a reusable TUI test helper")]
    pub fn buffer(&self) -> Buffer {
        self.terminal.backend().buffer().clone()
    }

    /// Render the current buffer to a newline-delimited string for substring
    /// assertions and human-readable error output.
    pub fn rendered(&self) -> String {
        let buf = self.terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Does the current rendered buffer contain `needle`? Stripping cells
    /// row by row means the substring must appear contiguously on a single
    /// line, which matches how a user would read the screen.
    pub fn contains(&self, needle: &str) -> bool {
        let buf = self.terminal.backend().buffer();
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            if row.contains(needle) {
                return true;
            }
        }
        false
    }
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use tempfile::TempDir;

    use age::x25519::Identity;
    use secrecy::ExposeSecret;

    use crate::cli::Context;
    use crate::crypto::{age as hage, secret_value};
    use crate::proto::SecretValue;
    use crate::remote::store;

    /// Seeded filesystem layout used by every integration test below.
    ///
    /// ```text
    /// <tmp>/data/key                 (age identity)
    /// <tmp>/state/stores/acme/alpha/.himitsu/recipients/me.pub
    /// <tmp>/state/stores/acme/alpha/.himitsu/secrets/prod/API_KEY.yaml
    /// <tmp>/state/stores/acme/alpha/.himitsu/secrets/prod/DATABASE_URL.yaml
    /// <tmp>/state/stores/acme/beta/.himitsu/recipients/me.pub
    /// <tmp>/state/stores/acme/beta/.himitsu/secrets/prod/BETA_ONLY.yaml
    /// ```
    ///
    /// Both stores encrypt to the same identity so the viewer can decrypt
    /// either one without re-keying. `ctx.store` starts on `alpha`.
    struct Fixture {
        _tmp: TempDir,
        pub ctx: Context,
        pub alpha_path: PathBuf,
        pub beta_path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_tags(&[], &[], &[])
        }

        fn tagged() -> Self {
            Self::with_tags(
                &["stripe", "pci", "staging", "pci"],
                &["stripe", "Stripe", "postgres"],
                &["beta-only", "pci"],
            )
        }

        fn with_tags(api_tags: &[&str], db_tags: &[&str], beta_tags: &[&str]) -> Self {
            let tmp = TempDir::new().expect("tempdir");
            let data_dir = tmp.path().join("data");
            let state_dir = tmp.path().join("state");
            let stores = state_dir.join("stores");
            let alpha = stores.join("acme/alpha");
            let beta = stores.join("acme/beta");

            std::fs::create_dir_all(&data_dir).unwrap();
            std::fs::create_dir_all(alpha.join(".himitsu/recipients")).unwrap();
            std::fs::create_dir_all(alpha.join(".himitsu/secrets")).unwrap();
            std::fs::create_dir_all(beta.join(".himitsu/recipients")).unwrap();
            std::fs::create_dir_all(beta.join(".himitsu/secrets")).unwrap();

            // One age identity, reused across both stores so either can be
            // decrypted from the same `ctx.data_dir/key`.
            let identity = Identity::generate();
            let pubkey = identity.to_public().to_string();
            let secret_key = identity.to_string().expose_secret().to_string();
            std::fs::write(data_dir.join("key"), &secret_key).unwrap();
            std::fs::write(data_dir.join("key.pub"), format!("{pubkey}\n")).unwrap();
            std::fs::write(
                alpha.join(".himitsu/recipients/me.pub"),
                format!("{pubkey}\n"),
            )
            .unwrap();
            std::fs::write(
                beta.join(".himitsu/recipients/me.pub"),
                format!("{pubkey}\n"),
            )
            .unwrap();

            // Seed alpha with two real encrypted secrets.
            let recipients = hage::collect_recipients(&alpha, None).unwrap();
            write_encrypted_secret(&alpha, "prod/API_KEY", b"alpha-api", api_tags, &recipients);
            write_encrypted_secret(
                &alpha,
                "prod/DATABASE_URL",
                b"postgres://alpha-db",
                db_tags,
                &recipients,
            );

            // Seed beta with a unique secret so we can detect a store switch.
            let beta_recipients = hage::collect_recipients(&beta, None).unwrap();
            write_encrypted_secret(
                &beta,
                "prod/BETA_ONLY",
                b"beta-value",
                beta_tags,
                &beta_recipients,
            );

            let ctx = Context {
                data_dir,
                state_dir,
                store: alpha.clone(),
                recipients_path: None,
                key_provider: crate::config::KeyProvider::default(),
                project_root: None,
                git: std::sync::Arc::new(crate::git::CliGitAdapter),
                project_config_cell: Default::default(),
            };

            Self {
                _tmp: tmp,
                ctx,
                alpha_path: alpha,
                beta_path: beta,
            }
        }
    }

    fn write_encrypted_secret(
        store_path: &std::path::Path,
        path: &str,
        data: &[u8],
        tags: &[&str],
        recipients: &[::age::x25519::Recipient],
    ) {
        let sv = SecretValue {
            data: data.to_vec(),
            content_type: String::new(),
            annotations: Default::default(),
            totp: String::new(),
            url: String::new(),
            expires_at: None,
            description: String::new(),
            env_key: String::new(),
            tags: tags.iter().map(|&tag| tag.to_owned()).collect(),
        };
        let wire = secret_value::encode(&sv);
        let ct = hage::encrypt(&wire, recipients).unwrap();
        store::write_secret(store_path, path, &ct, recipients, None).unwrap();
    }

    // ── Flow 1: search → filter → Enter → viewer ──────────────────────

    #[test]
    fn search_filter_enter_opens_secret_viewer_with_decrypted_value() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);

        // Initial search view should be showing both alpha secrets.
        assert_eq!(h.app.current_view(), "search");
        assert!(
            h.contains("API_KEY") && h.contains("DATABASE_URL"),
            "seeded secrets missing from initial search view:\n{}",
            h.rendered()
        );

        // Type "DAT" to narrow down to DATABASE_URL, then open it.
        h.type_str("DAT");
        h.flush_search();
        assert!(h.contains("DATABASE_URL"));
        assert!(
            !h.contains("API_KEY"),
            "filter 'DAT' should hide API_KEY:\n{}",
            h.rendered()
        );

        h.press(KeyCode::Enter);
        assert_eq!(h.app.current_view(), "secret_viewer");

        // Viewer defaults to Hidden — press 'r' to reveal the decrypted value.
        assert!(
            h.contains("press r to reveal"),
            "expected hidden placeholder:\n{}",
            h.rendered()
        );
        h.press(KeyCode::Char('r'));
        assert!(
            h.contains("postgres://alpha-db"),
            "decrypted value missing after reveal:\n{}",
            h.rendered()
        );
    }

    // ── Flow 2: Ctrl+N → fill form → Ctrl+W → search refresh ─────────

    #[test]
    fn ctrl_n_fill_and_save_returns_to_search_with_new_secret_listed() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);

        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");
        assert!(
            h.contains("new secret"),
            "new secret header missing:\n{}",
            h.rendered()
        );

        // Path field is focused first; tab advances to the value field.
        h.type_str("prod/NEW_KEY");
        h.press(KeyCode::Tab);
        h.type_str("fresh-value");

        // Ctrl+W is the tmux-safe save chord. Successful submit bounces the
        // router back to the search view with a "created …" status line.
        h.press_ctrl('w');
        assert_eq!(h.app.current_view(), "search");
        assert!(
            h.contains("created prod/NEW_KEY"),
            "status line missing after save:\n{}",
            h.rendered()
        );
        assert!(
            h.contains("NEW_KEY"),
            "new secret not rendered in search results:\n{}",
            h.rendered()
        );
    }

    // ── hm-isi: ambient bottom-left hint follows field focus ─────────
    //
    // Opening the new-secret form should seed the bottom-left hint with the
    // tip for the path field, then swap to the tags / expires_at tip as the
    // user tabs through, and clear the hint when the form closes (Esc /
    // Cancel). The hint sits in the left third of the bottom strip.

    #[test]
    fn ambient_hint_tracks_focus_and_clears_on_cancel() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);

        // No hint on the search view by default.
        assert!(h.app.hint().is_none(), "search view should not set a hint");

        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");
        let hint = h
            .app
            .hint()
            .expect("opening new-secret should seed the path hint");
        assert!(
            hint.message.contains("slashes"),
            "expected slashes tip on path step, got {:?}",
            hint.message
        );

        // Tab forward through Path → Value → Description → Tags. Tags has
        // its own hint so the router should swap.
        h.type_str("prod/KEY");
        h.press(KeyCode::Tab); // value
        h.type_str("v");
        h.press(KeyCode::Tab); // description
        h.press(KeyCode::Tab); // tags
        let hint = h.app.hint().expect("tags step should swap in its hint");
        assert!(
            hint.message.contains("comma-separated"),
            "expected tags tip, got {:?}",
            hint.message
        );

        // Cancelling the form pushes a toast; toast visually suppresses
        // the hint, but the underlying hint state should also be cleared
        // so the search view starts hint-free.
        h.press(KeyCode::Esc);
        // The first Esc opens the unsaved-changes modal (path field has
        // content). Confirm-button cycles to Discard (Right twice past
        // KeepEditing → Save → Discard) then Enter discards.
        h.press(KeyCode::Right);
        h.press(KeyCode::Right);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.current_view(), "search");
        assert!(
            h.app.hint().is_none(),
            "hint should be cleared after cancelling new-secret"
        );
    }

    // ── Flow 4: Ctrl+Y in search → toast visible in rendered buffer ──
    //
    // Exercises the global toast surface (hm-o15). On headless CI the
    // clipboard backend may be unavailable, so either the success toast
    // (`copied prod/API_KEY`) or the error toast (`clipboard unavailable`
    // / `decrypt failed`) is acceptable — the router guarantees one of
    // them is pushed whenever Ctrl+Y is pressed on a valid selection.

    #[test]
    fn ctrl_y_in_search_pushes_a_toast_visible_in_buffer() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);

        // Narrow to API_KEY so the selection is deterministic.
        h.type_str("API");
        assert!(h.contains("API_KEY"));

        h.press_ctrl('y');

        // The App should have stashed a toast regardless of clipboard
        // backend health.
        let toast = h.app.toast().expect("ctrl-y should push a toast");
        match toast.kind {
            crate::tui::app::ToastKind::Success => {
                assert!(
                    toast.message.contains("copied"),
                    "success toast message: {}",
                    toast.message
                );
                assert!(
                    h.contains("copied"),
                    "success toast missing from render:\n{}",
                    h.rendered()
                );
            }
            crate::tui::app::ToastKind::Error => {
                // Headless path — still rendered, still visible.
                assert!(
                    h.contains("[err]"),
                    "error toast missing from render:\n{}",
                    h.rendered()
                );
            }
            crate::tui::app::ToastKind::Info => {
                panic!("ctrl-y should never produce an Info toast");
            }
        }
    }

    // ── Flow 5: toast expires and clears on next draw ────────────────
    //
    // Uses `expire_toast_now` to simulate the 3-second TTL elapsing
    // without sleeping. After the next draw tick the toast must be gone
    // and its text must no longer appear in the rendered buffer.

    #[test]
    fn toast_expires_and_clears_on_next_draw() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);

        // Create a secret via the new-secret form so we get a deterministic
        // "created prod/TOAST_TEST" success toast.
        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");
        h.type_str("prod/TOAST_TEST");
        h.press(KeyCode::Tab);
        h.type_str("toast-value");
        h.press_ctrl('w');

        assert_eq!(h.app.current_view(), "search");
        let toast = h.app.toast().expect("save should push a toast");
        assert!(
            toast.message.contains("created prod/TOAST_TEST"),
            "unexpected toast: {}",
            toast.message
        );
        assert!(
            h.contains("created prod/TOAST_TEST"),
            "toast text missing from initial render:\n{}",
            h.rendered()
        );

        // Simulate the TTL elapsing, then drive a no-op key to force a
        // fresh draw tick so the lazy expiry sweep runs.
        h.app.expire_toast_now();
        h.press(KeyCode::Right); // ignored by search; triggers a redraw

        assert!(
            h.app.toast().is_none(),
            "toast should have been swept after expiry"
        );
        assert!(
            !h.contains("created prod/TOAST_TEST"),
            "expired toast text still on screen:\n{}",
            h.rendered()
        );
    }

    #[test]
    fn all_and_project_scope_check_the_same_recipient_directory() {
        let mut fx = Fixture::new();
        let project = fx._tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("himitsu.yaml"),
            "default_store: acme/alpha\nrecipients_path: team\n",
        )
        .unwrap();
        fx.ctx.project_root = Some(project);
        std::fs::rename(
            fx.alpha_path.join(".himitsu/recipients"),
            fx.alpha_path.join("team"),
        )
        .unwrap();
        let mut h = TuiHarness::new(&fx.ctx);
        assert!(h.contains("▸ All"));
        assert!(!h.contains("Join now?"));
        h.press_ctrl('i');
        assert!(h.contains("▸ acme/alpha"));
        assert!(!h.contains("Join now?"));
    }

    #[test]
    fn join_prompt_only_registers_the_confirmed_store() {
        let fx = Fixture::new();
        let alpha_recipient = fx.alpha_path.join(".himitsu/recipients/me.pub");
        let other_key = Identity::generate().to_public().to_string();
        std::fs::write(&alpha_recipient, &other_key).unwrap();
        // An empty recipient list is also a known non-membership.
        std::fs::remove_file(fx.beta_path.join(".himitsu/recipients/me.pub")).unwrap();

        let mut h = TuiHarness::new(&fx.ctx);
        assert!(h.contains("You are not a recipient of this store."));
        h.press_ctrl('i');
        assert!(h.contains("Join now?"));
        h.press(KeyCode::Esc);
        assert!(!h.app.should_quit);
        assert!(!h.contains("Join now?"));
        h.press_ctrl('i'); // All → alpha, already declined
        assert!(!h.contains("Join now?"));
        h.press_ctrl('i'); // alpha → beta
        assert!(h.contains("Join now?"));
        assert_eq!(h.app.active_store(), fx.beta_path);
        assert!(
            hage::collect_recipients(&fx.beta_path, None)
                .unwrap()
                .is_empty()
        );

        h.press(KeyCode::Char('y'));
        assert!(
            h.contains("Join now?"),
            "query text must never confirm a join"
        );
        h.press_ctrl('y');
        assert!(!h.contains("Join now?"));
        assert!(h.contains("joined as recipient"));
        let own = std::fs::read_to_string(fx.ctx.data_dir.join("key.pub")).unwrap();
        let beta = hage::collect_recipients(&fx.beta_path, None).unwrap();
        assert_eq!(beta.len(), 1);
        assert_eq!(beta[0].to_string(), own.trim());
        let alpha = hage::collect_recipients(&fx.alpha_path, None).unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].to_string(), other_key);
    }

    // ── Flow 3: Ctrl+S → Down → Enter → store switch ─────────────────

    #[test]
    fn ctrl_s_picker_down_enter_switches_active_store() {
        let fx = Fixture::new();
        let mut h = TuiHarness::new(&fx.ctx);
        assert_eq!(h.app.active_store(), fx.alpha_path.as_path());

        // Open the store picker. The picker lists alpha (index 0) and beta
        // (index 1) alphabetically, with the cursor starting on the current
        // store (alpha).
        h.press_ctrl('x');
        h.press_ctrl('s');
        assert!(
            h.contains("acme/beta"),
            "store picker should list beta:\n{}",
            h.rendered()
        );

        // Down → Enter picks beta.
        h.press(KeyCode::Down);
        h.press(KeyCode::Enter);

        // Router updated ctx.store and rebuilt the search view on beta.
        assert_eq!(h.app.current_view(), "search");
        assert_eq!(
            h.app.active_store(),
            fx.beta_path.as_path(),
            "active store should have switched to beta"
        );
        // Beta's unique secret is now visible (it was listed before too
        // because search aggregates all stores, but the active store is
        // what matters for Ctrl+N / decrypt routing).
        assert!(
            h.contains("BETA_ONLY"),
            "beta secret missing after store switch:\n{}",
            h.rendered()
        );
    }

    fn git(args: &[&str], cwd: &std::path::Path) {
        crate::git::run(args, cwd).unwrap();
    }

    /// Put the alpha store on a remote and check it out a second time, the way
    /// another machine would.
    fn share_alpha(fx: &Fixture) -> std::path::PathBuf {
        let alpha = fx.alpha_path.as_path();
        let remote = fx._tmp.path().join("remote.git");
        let remote = remote.to_str().unwrap();
        let other = fx._tmp.path().join("other");
        let configure = |cwd: &std::path::Path| {
            // With `pull.rebase`, a plain `git pull` would stop on a conflict
            // and leave the store in the middle of a rebase.
            let settings = [
                ("user.email", "t@t"),
                ("user.name", "t"),
                ("pull.rebase", "true"),
            ];
            for (key, value) in settings {
                git(&["config", key, value], cwd);
            }
        };
        git(&["init", "--bare", "-b", "main", remote], alpha);
        git(&["init", "-b", "main"], alpha);
        configure(alpha);
        git(&["add", "."], alpha);
        git(&["commit", "-m", "seed"], alpha);
        git(&["remote", "add", "origin", remote], alpha);
        git(&["push", "-u", "origin", "main"], alpha);
        git(&["clone", remote, other.to_str().unwrap()], alpha);
        configure(&other);
        other
    }

    fn run_sync_command(h: &mut TuiHarness) {
        h.press_ctrl('p');
        h.type_str("sync");
        h.press(KeyCode::Enter);
    }

    #[test]
    fn sync_command_keeps_an_edit_made_before_pulling_a_rekey() {
        let fx = Fixture::new();
        let alpha = fx.alpha_path.as_path();
        let other = share_alpha(&fx);

        // Another machine re-encrypts the secret while this one changes it.
        let recipients = hage::collect_recipients(alpha, None).unwrap();
        write_encrypted_secret(&other, "prod/API_KEY", b"alpha-api", &[], &recipients);
        git(&["commit", "-am", "rekey"], &other);
        git(&["push"], &other);
        write_encrypted_secret(alpha, "prod/API_KEY", b"edited", &[], &recipients);
        git(&["commit", "-am", "edit"], alpha);
        git(&["fetch"], alpha);

        let mut h = TuiHarness::new(&fx.ctx);
        assert!(h.contains("1 behind + 1 not pushed"), "{}", h.rendered());
        run_sync_command(&mut h);
        assert!(
            h.contains("re-applied 1 local commit(s)"),
            "{}",
            h.rendered()
        );

        git(&["pull"], &other);
        let ctx = Context {
            store: other,
            ..fx.ctx.clone()
        };
        let value = crate::cli::resolver::SecretResolver::resolve(&ctx, "prod/API_KEY").unwrap();
        assert_eq!(value.data, b"edited");
    }

    #[test]
    fn sync_command_keeps_a_project_secret_to_the_project() {
        let mut fx = Fixture::new();
        let project = fx._tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("himitsu.yaml"),
            "default_store: acme/alpha\nrecipients_path: team\n",
        )
        .unwrap();
        fx.ctx.project_root = Some(project);
        std::fs::create_dir(fx.alpha_path.join("team")).unwrap();
        let me = fx.alpha_path.join(".himitsu/recipients/me.pub");
        std::fs::copy(me, fx.alpha_path.join("team/me.pub")).unwrap();
        let in_project = Context {
            recipients_path: Some("team".into()),
            ..fx.ctx.clone()
        };
        let value = SecretValue::default();
        crate::cli::store_ops::set_secret(&in_project, "prod/TEAM", &value).unwrap();

        // Another machine lets someone into the store.
        let other = share_alpha(&fx);
        let newcomer = Identity::generate().to_public().to_string();
        std::fs::write(other.join(".himitsu/recipients/new.pub"), &newcomer).unwrap();
        git(&["add", "."], &other);
        git(&["commit", "-m", "recipient add new"], &other);
        git(&["push"], &other);

        let mut h = TuiHarness::new(&fx.ctx);
        run_sync_command(&mut h);
        assert!(h.contains("2 secret(s) rekeyed"), "{}", h.rendered());
        let lets_in = |path: &str| {
            let meta = store::read_secret_meta(&fx.alpha_path, path).unwrap();
            meta.recipients.contains(&newcomer)
        };
        assert!(lets_in("prod/API_KEY"));
        assert!(!lets_in("prod/TEAM"));
    }

    // ── Flow 4: configurable keybindings (hm-3cm) ──────────────────────

    /// The default keymap must preserve the historical behaviour: Ctrl+N
    /// opens the new-secret form from the search view. This is the "no
    /// regression" guardrail for every unspecified user config.
    #[test]
    fn default_keymap_ctrl_n_opens_new_secret_form() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, KeyMap::default());
        assert_eq!(h.app.current_view(), "search");

        h.press_ctrl('n');

        assert_eq!(h.app.current_view(), "new_secret");
        assert!(
            h.contains("new secret"),
            "new-secret header missing:\n{}",
            h.rendered()
        );
    }

    #[track_caller]
    fn assert_only_step(h: &TuiHarness, label: &str) {
        let screen = h.rendered();
        assert!(screen.contains(label), "missing {label}:\n{screen}");
        assert_eq!(
            screen.matches('┌').count(),
            1,
            "expected one step:\n{screen}"
        );
    }

    #[track_caller]
    fn assert_rail(screen: &str, expected: &str) {
        let rail = screen.lines().find(|row| row.contains('◆'));
        assert_eq!(rail.map(str::trim), Some(expected), "{screen}");
        assert!(!screen.contains("Step "), "{screen}");
    }

    #[test]
    fn new_secret_compact_filters_active_store_paths_as_you_type() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 24);
        h.press_ctrl('n');
        let screen = h.rendered();
        assert_rail(&screen, "◆─◇─◇─◇─◇─◇─◇");
        assert!(screen.contains("Existing paths"), "{screen}");
        assert!(screen.contains("prod/API_KEY"), "{screen}");
        assert!(screen.contains("prod/DATABASE_URL"), "{screen}");
        assert!(!screen.contains("prod/BETA_ONLY"), "{screen}");

        h.type_str("api");
        let screen = h.rendered();
        let mut editor = screen.lines().skip_while(|row| !row.contains("┌ path"));
        assert!(editor.nth(1).unwrap().contains("api_"), "{screen}");
        assert!(editor.next().unwrap().contains('└'), "{screen}");
        assert!(screen.contains("prod/API_KEY"), "{screen}");
        assert!(!screen.contains("prod/DATABASE_URL"), "{screen}");
        assert!(!screen.contains("prod/BETA_ONLY"), "{screen}");

        // A dot is literal, not a wildcard for the underscore in API_KEY.
        h.press(KeyCode::Char('.'));
        let screen = h.rendered();
        assert!(screen.contains("No matching paths"), "{screen}");
        assert!(!screen.contains("prod/API_KEY"), "{screen}");

        h.press(KeyCode::Backspace);
        let screen = h.rendered();
        assert!(screen.contains("prod/API_KEY"), "{screen}");
        assert!(!screen.contains("No matching paths"), "{screen}");
        h.press(KeyCode::Char(' '));
        assert!(h.contains("prod/API_KEY"), "{}", h.rendered());
    }

    fn open_new_secret_tags(h: &mut TuiHarness) {
        h.press_ctrl('n');
        h.type_str("prod/DRAFT");
        h.press(KeyCode::Tab);
        h.type_str("value");
        h.press(KeyCode::Tab);
        h.press(KeyCode::Tab);
    }

    #[track_caller]
    fn assert_tag_rows(h: &TuiHarness, expected: &[&str]) {
        const TAG_RAIL: &str = "●─●─●─◆─◇─◇─◇";
        let screen = h.rendered();
        assert_rail(&screen, TAG_RAIL);
        let Some((rows, _)) = screen
            .split_once("Existing tags")
            .and_then(|(_, below)| below.split_once(TAG_RAIL))
        else {
            panic!("missing tag heading or progress:\n{screen}");
        };
        let actual: Vec<_> = rows.trim().lines().map(str::trim).collect();
        assert_eq!(actual, expected, "{screen}");
    }

    #[test]
    fn new_secret_compact_ranks_tags_from_the_whole_active_store() {
        let fx = Fixture::tagged();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 24);
        h.type_str("DAT");
        h.flush_search();
        assert!(h.contains("DATABASE_URL") && !h.contains("API_KEY"));
        open_new_secret_tags(&mut h);
        assert_only_step(&h, "┌ tags");
        // API_KEY still counts, but its repeated pci and beta's pci must not.
        assert_tag_rows(
            &h,
            &["2 stripe", "1 Stripe", "1 pci", "1 postgres", "1 staging"],
        );

        let mut h = TuiHarness::with_size(&fx.ctx, 80, 24);
        h.press_ctrl('x');
        h.press_ctrl('s');
        h.press(KeyCode::Down);
        h.press(KeyCode::Enter);
        open_new_secret_tags(&mut h);
        assert_tag_rows(&h, &["1 beta-only", "1 pci"]);
    }

    #[test]
    fn new_secret_compact_filters_tags_and_preserves_the_draft_across_steps() {
        let fx = Fixture::tagged();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 24);
        open_new_secret_tags(&mut h);
        h.type_str("stripe");
        assert_tag_rows(&h, &["2 stripe", "1 Stripe"]);
        h.type_str(",pci,");
        assert_tag_rows(&h, &["1 Stripe", "1 postgres", "1 staging"]);
        h.type_str("Ri");
        assert_tag_rows(&h, &["1 Stripe"]);
        // A literal dot must not match the 'p' in Stripe.
        h.press(KeyCode::Char('.'));
        assert_tag_rows(&h, &["No matching tags"]);
        h.press(KeyCode::Backspace);
        assert_tag_rows(&h, &["1 Stripe"]);

        h.press(KeyCode::Tab);
        assert_only_step(&h, "┌ url");
        assert!(!h.contains("Existing tags"), "{}", h.rendered());
        h.press_event(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(h.contains("stripe,pci,Ri_"), "{}", h.rendered());
        assert_tag_rows(&h, &["1 Stripe"]);
    }

    #[test]
    fn new_secret_tiny_and_full_forms_keep_tags_editable_without_suggestions() {
        let fx = Fixture::tagged();
        for (width, height) in [(80, 2), (120, 31)] {
            let mut h = TuiHarness::with_size(&fx.ctx, width, height);
            open_new_secret_tags(&mut h);
            h.type_str("str");
            let screen = h.rendered();
            assert!(screen.contains("tags"), "{screen}");
            assert!(screen.contains("str_"), "{screen}");
            assert!(!screen.contains("Existing tags"), "{screen}");
            assert!(!screen.contains("2 stripe"), "{screen}");
            assert!(!screen.contains('◆'), "{screen}");
            if height > 2 {
                assert!(screen.contains("[ submit ]"), "{screen}");
            }
        }
    }

    #[test]
    fn new_secret_compact_tab_and_shift_tab_retain_both_inputs() {
        let fx = Fixture::new();
        // One row below the collapsed threshold, and a smaller terminal.
        for (width, height) in [(120, 30), (80, 24)] {
            let mut h = TuiHarness::with_size(&fx.ctx, width, height);
            h.press_ctrl('n');
            h.type_str("prod/DRAFT");
            assert_only_step(&h, "┌ path");
            assert!(h.contains("prod/DRAFT_"), "{}", h.rendered());

            h.press(KeyCode::Tab);
            h.type_str("draft-value");
            assert_only_step(&h, "┌ value");
            let screen = h.rendered();
            assert!(!screen.contains('◆'), "{screen}");
            assert!(
                screen.contains("draft-value_") && !screen.contains("prod/DRAFT"),
                "{screen}"
            );

            h.press_event(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
            assert_only_step(&h, "┌ path");
            let screen = h.rendered();
            assert!(
                screen.contains("prod/DRAFT_") && !screen.contains("draft-value"),
                "{screen}"
            );
            h.press(KeyCode::Tab);
            assert!(h.contains("draft-value_"), "{}", h.rendered());

            h.press(KeyCode::Tab);
            assert_only_step(&h, "┌ description");
            let screen = h.rendered();
            assert_rail(&screen, "●─●─◆─◇─◇─◇─◇");
            assert!(!screen.contains("draft-value"), "{screen}");
            assert!(!screen.contains("prod/DRAFT"), "{screen}");
            assert!(!screen.contains("No matching paths"), "{screen}");
        }
    }

    #[test]
    fn new_secret_two_rows_keep_label_and_input_readable_with_active_hint() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 2);
        h.press_ctrl('n');
        h.type_str("prod/TINY");
        assert!(h.app.hint().is_some());
        let screen = h.rendered();
        let mut rows = screen.lines();
        assert!(rows.next().unwrap().contains("path"), "{screen}");
        assert!(rows.next().unwrap().contains("prod/TINY_"), "{screen}");
        assert!(!screen.contains('◆'), "{screen}");
        assert!(!screen.contains("Existing paths"), "{screen}");

        h.press(KeyCode::Tab);
        h.type_str("tiny-text");
        let screen = h.rendered();
        assert!(
            screen.contains("value") && screen.contains("tiny-text_"),
            "{screen}"
        );
        h.press(KeyCode::BackTab);
        assert!(h.contains("prod/TINY_"), "{}", h.rendered());
        assert!(!h.contains("tiny-text"), "{}", h.rendered());
    }

    #[test]
    fn new_secret_compact_rail_fits_one_spare_row_as_the_terminal_narrows() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 6);
        h.press_ctrl('n');

        // Header, three editor rows, one progress row, then shortcuts.
        let check = |h: &mut TuiHarness, width, expected| {
            h.terminal.backend_mut().resize(width, 6);
            h.run_tick();
            let screen = h.rendered();
            assert_eq!(
                screen.lines().nth(4).unwrap().trim_end(),
                expected,
                "{screen}"
            );
        };
        check(&mut h, 6, " ◆◇◇◇◇");
        h.type_str("prod/DRAFT");
        h.press(KeyCode::Tab);
        h.type_str("value");
        h.press(KeyCode::Tab);
        h.press(KeyCode::Tab);

        // The left inset costs one cell except on one- and two-cell screens.
        check(&mut h, 14, " ●─●─●─◆─◇─◇─◇");
        check(&mut h, 13, " ●●●◆◇◇◇");
        check(&mut h, 8, " ●●●◆◇◇◇");
        check(&mut h, 6, " ●●◆◇◇");
        check(&mut h, 1, "◆");

        for _ in 0..3 {
            h.press(KeyCode::Tab);
        }
        check(&mut h, 6, " ●●●●◆");
    }

    const BASIC_INPUTS: [&str; 5] = [
        "prod/DEMO",
        "test-data",
        "demo note",
        "dev,local",
        "https://demo.test",
    ];

    fn fill_basic_fields(h: &mut TuiHarness) {
        h.press_ctrl('n');
        for text in BASIC_INPUTS {
            h.type_str(text);
            assert!(h.contains(text), "missing {text}:\n{}", h.rendered());
            h.press(KeyCode::Tab);
        }
        assert!(h.contains("more options"), "{}", h.rendered());
    }

    #[test]
    fn new_secret_full_form_returns_on_collapse_at_height_thresholds() {
        let fx = Fixture::new();
        // Exactly enough rows for the basic fields, then one short of all fields.
        for height in [31, 39] {
            let mut h = TuiHarness::with_size(&fx.ctx, 120, height);
            fill_basic_fields(&mut h);
            assert!(h.contains("[ submit ]"), "{}", h.rendered());
            h.press(KeyCode::Enter);
            assert_only_step(&h, "more options");
            h.press(KeyCode::Char(' '));
            let screen = h.rendered();
            assert!(!screen.contains('◆'), "{screen}");
            assert!(screen.contains("[ submit ]"), "{screen}");
            for text in BASIC_INPUTS {
                assert!(
                    screen.contains(text),
                    "missing {text} at height {height}:\n{screen}"
                );
            }
            assert!(!screen.contains("┌ totp"), "{screen}");
        }
    }

    #[test]
    fn new_secret_compact_traverses_advanced_fields_and_skips_them_after_collapse() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_size(&fx.ctx, 80, 12);
        fill_basic_fields(&mut h);
        assert_only_step(&h, "more options");
        assert_rail(&h.rendered(), "●─●─●─●─●─◆─◇");
        h.press(KeyCode::Enter);
        assert_rail(&h.rendered(), "●─●─●─●─●─◆─◇─◇─◇─◇");
        for (progress, label) in [
            ("●─●─●─●─●─●─◆─◇─◇─◇", "┌ totp"),
            ("●─●─●─●─●─●─●─◆─◇─◇", "┌ env_key"),
            ("●─●─●─●─●─●─●─●─◆─◇", "┌ expires_at"),
            ("●─●─●─●─●─●─●─●─●─◆", "[ submit ]"),
        ] {
            h.press(KeyCode::Tab);
            assert_only_step(&h, label);
            assert_rail(&h.rendered(), progress);
        }
        for label in ["┌ expires_at", "┌ env_key", "┌ totp", "more options"] {
            h.press(KeyCode::BackTab);
            assert_only_step(&h, label);
        }
        h.press(KeyCode::Enter);
        assert_rail(&h.rendered(), "●─●─●─●─●─◆─◇");
        h.press(KeyCode::Tab);
        assert_only_step(&h, "[ submit ]");
        assert_rail(&h.rendered(), "●─●─●─●─●─●─◆");
        h.press(KeyCode::BackTab);
        assert_only_step(&h, "more options");
    }

    #[test]
    fn new_secret_invalid_submit_reopens_and_focuses_hidden_field() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_size(&fx.ctx, 120, 31);
        fill_basic_fields(&mut h);
        h.press(KeyCode::Enter);
        h.press(KeyCode::Tab); // totp
        h.press(KeyCode::Tab); // env_key
        h.type_str("1BAD");
        // Going backwards bypasses leave-time validation. Hide the error
        // behind More options before submitting the now full-sized form.
        h.press(KeyCode::BackTab);
        h.press(KeyCode::BackTab);
        h.press(KeyCode::Enter);
        let screen = h.rendered();
        assert!(
            !screen.contains("1BAD") && screen.contains("[ submit ]"),
            "{screen}"
        );
        h.press_ctrl('w');
        assert_only_step(&h, "┌ env_key");
        let screen = h.rendered();
        assert!(
            screen.contains("env-key must start") && screen.contains("1BAD_"),
            "{screen}"
        );
    }

    /// hm-agw: the new-secret form opens with the advanced fields (totp,
    /// env_key, expires_at) collapsed behind the "more options" row;
    /// they only render after the toggle is expanded.
    #[test]
    fn new_secret_form_collapses_advanced_fields_by_default() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 40, KeyMap::default());
        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");

        assert!(
            h.contains("more options"),
            "collapsed toggle row missing:\n{}",
            h.rendered()
        );
        // The toggle label names the fields, so assert on the bordered
        // block titles ("┌ <name> ") which only render when expanded.
        assert!(
            !h.contains("┌ totp") && !h.contains("┌ env_key") && !h.contains("┌ expires_at"),
            "advanced field rows should be hidden while collapsed:\n{}",
            h.rendered()
        );

        // Fill the required fields, then Tab to the toggle row
        // (path→value→desc→tags→url→more options) and expand it.
        h.type_str("prod/NEW_KEY");
        h.press(KeyCode::Tab);
        h.type_str("v");
        for _ in 0..4 {
            h.press(KeyCode::Tab);
        }
        h.press(KeyCode::Enter);
        assert!(
            h.contains("┌ totp") && h.contains("┌ env_key") && h.contains("┌ expires_at"),
            "advanced field rows should render after expanding:\n{}",
            h.rendered()
        );
        // At exactly 40 rows, titles alone do not prove that the bordered
        // fields have room for text. Check their interiors in the same frame.
        let screen = h.rendered();
        for text in [
            "prod/NEW_KEY",
            "otpauth://",
            "STRIPE_KEY",
            "never",
            "[ submit ]",
        ] {
            assert!(screen.contains(text), "missing {text}:\n{screen}");
        }
    }

    #[test]
    fn default_keymap_question_mark_opens_search_help() {
        let fx = Fixture::new();
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, KeyMap::default());
        assert_eq!(h.app.current_view(), "search");

        h.press_ctrl('x');
        h.press(KeyCode::Char('?'));

        assert!(
            h.contains("filter results"),
            "question mark should open search help, not filter text:\n{}",
            h.rendered()
        );
        assert!(
            !h.contains("no matches"),
            "question mark was treated as search input:\n{}",
            h.rendered()
        );
    }

    /// A user who rebinds `new_secret` to `F2` should be able to press F2
    /// and land in the new-secret form — and the former default (Ctrl+N)
    /// must stop working, proving the override fully replaces that action.
    #[test]
    fn custom_keymap_remaps_new_secret_to_f2() {
        let fx = Fixture::new();
        // Build a keymap where only `new_secret` is overridden; everything
        // else falls back to the defaults via `..KeyMap::default()`.
        let yaml = r#"
new_secret: ["F2"]
"#;
        let keymap: KeyMap = serde_yaml::from_str(yaml).expect("parse keymap");
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, keymap);

        // Ctrl+N no longer opens the form — it falls through to search's
        // text input, which ignores Ctrl-modified chars.
        h.press_ctrl('n');
        assert_eq!(
            h.app.current_view(),
            "search",
            "ctrl+n should no longer open the form after remap:\n{}",
            h.rendered()
        );

        // F2 opens it.
        h.press(KeyCode::F(2));
        assert_eq!(h.app.current_view(), "new_secret");
        assert!(
            h.contains("new secret"),
            "F2 should open the new-secret form:\n{}",
            h.rendered()
        );
    }

    /// Multi-step (leader-key) chords must drive their bound action through
    /// the App's chord dispatcher: press Ctrl+X, see a breadcrumb toast and
    /// pending state, then press `s` and watch the new-secret form save
    /// even though `Ctrl+S` is unbound.
    #[test]
    fn leader_key_chord_fires_save_after_completion() {
        let fx = Fixture::new();
        let yaml = r#"
save_secret: ["ctrl+x s"]
"#;
        let keymap: KeyMap = serde_yaml::from_str(yaml).expect("parse keymap");
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, keymap);

        // Open the new-secret form, type a path + value.
        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");
        h.type_str("prod/CHORD_KEY");
        h.press(KeyCode::Tab);
        h.type_str("chord-fired-value");

        // Ctrl+S must NOT save — it's no longer bound.
        h.press_ctrl('s');
        assert_eq!(
            h.app.current_view(),
            "new_secret",
            "ctrl+s should be inert under the chord-only save binding:\n{}",
            h.rendered()
        );

        // Step 1 of the leader chord: Ctrl+X enters Pending state.
        h.press_ctrl('x');
        assert_eq!(
            h.app.pending_chord_len(),
            1,
            "Ctrl+X should enter pending chord state"
        );
        assert_eq!(h.app.current_view(), "new_secret");

        // Step 2 completes the chord and submits the form.
        h.press(KeyCode::Char('s'));
        assert_eq!(
            h.app.pending_chord_len(),
            0,
            "chord buffer should clear after match"
        );
        assert_eq!(
            h.app.current_view(),
            "search",
            "chord should have triggered save (form returned to search):\n{}",
            h.rendered()
        );
        assert!(
            h.contains("CHORD_KEY"),
            "saved secret should appear in search:\n{}",
            h.rendered()
        );
    }

    /// A pending chord that doesn't continue must abort cleanly: pending
    /// buffer clears, no spurious action fires.
    #[test]
    fn leader_key_chord_aborts_on_non_continuation() {
        let fx = Fixture::new();
        let yaml = r#"
save_secret: ["ctrl+x s"]
"#;
        let keymap: KeyMap = serde_yaml::from_str(yaml).expect("parse keymap");
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, keymap);

        h.press_ctrl('n');
        assert_eq!(h.app.current_view(), "new_secret");

        // Enter pending state with Ctrl+X.
        h.press_ctrl('x');
        assert_eq!(h.app.pending_chord_len(), 1);

        // 'q' isn't a continuation of `ctrl+x` — chord aborts and the
        // key is consumed by the abort path (no view-side typing).
        h.press(KeyCode::Char('q'));
        assert_eq!(h.app.pending_chord_len(), 0);
        assert_eq!(h.app.current_view(), "new_secret");
    }

    /// A pending leader chord must cancel silently once the continuation
    /// window expires, without treating the next key as an abort.
    #[test]
    fn leader_key_chord_times_out_when_no_continuation() {
        let fx = Fixture::new();
        let yaml = r#"
save_secret: ["ctrl+x s"]
"#;
        let keymap: KeyMap = serde_yaml::from_str(yaml).expect("parse keymap");
        let mut h = TuiHarness::with_keymap(&fx.ctx, 120, 30, keymap);

        h.press_ctrl('n');
        h.press_ctrl('x');
        assert_eq!(h.app.pending_chord_len(), 1);

        h.app.expire_chord_timeout_now();
        h.run_tick();
        assert_eq!(
            h.app.pending_chord_len(),
            0,
            "expired leader chord should clear pending state"
        );

        // After timeout, `s` should type into the form — not complete a chord.
        h.press(KeyCode::Char('s'));
        assert_eq!(
            h.app.pending_chord_len(),
            0,
            "post-timeout key should not revive chord state"
        );
        assert_eq!(h.app.current_view(), "new_secret");
    }

    /// A malformed binding string must surface as a parse error at config
    /// load time, not silently ignore the user's intent.
    #[test]
    fn malformed_keybinding_returns_parse_error() {
        let yaml = r#"
new_secret: ["ctrl+ctrl+foo"]
"#;
        let err = serde_yaml::from_str::<KeyMap>(yaml)
            .expect_err("expected parse failure for malformed binding");
        let msg = err.to_string();
        assert!(
            msg.contains("ctrl+ctrl+foo"),
            "error should mention the offending binding string: {msg}"
        );
    }
}
