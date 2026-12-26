# F-058 working review, pass 1 (DeepSeek)

Scope: the complete F-058 working diff on `sprint/s11`, reviewed from the working tree because no story commit was made. The diff adds `src/terminal.rs` and changes `src/cli.rs`, `src/main.rs`, `src/tests.rs`, `src/tui.rs`, `src/ui.rs`, `tests/tui.rs`, `tests/tui_lifecycle.rs`, `README.md`, `docs/agents.md`, `docs/experience.md` and `docs/hld/16-development-backlog.md`. No committed migration was edited: server 001-015 and local 001-019 stay byte-identical (S11-R2), and no environment-gated test hook was added (R1). No `docs/sprints/as-built/` file, sprint ledger or `.claude/plans` file was changed. All terminal state is synthetic and disposable; no real Desktop/legacy share, keyring, credential, network, release host or coding host was used (S11-O1).

## Findings fixed before this pass recorded clean

### 1. Medium: server-named confirmations were falsely refused when the local binding name differed

**File:** `src/tui.rs:4920` (`pinned_channel_error`), `src/tui.rs:4945` (`submit_coord_form`).

**Reproducer.** A remote channel can have a local binding name different from its server channel name. A Grant or Transfer form is built from the coordination read, so its `channel_id` is the immutable local ID but its `channel_name` is the server name. The first pin check compared the form name with the local snapshot name and refused every such confirmation as `Channel identity changed`.

**Fix.** The check still requires the immutable local ID to exist in the snapshot. When a fresh coordination read matches both that local ID and the form's server name, the local display name is not compared; a vanished local row, a changed local name for a local form, or a changed server name still refuses. Added `src/tui.rs:8383` `a_server_named_confirmation_stays_pinned_to_the_local_id`, which proves a Grant form with local name `local-binding` and server name `remote` submits `CoordinationGrant { channel: "remote", profile: "ops" }`.

### 2. Medium: `TERM=dumb` could not initialize the inline viewport

**File:** `src/terminal.rs:298` (`run`), `src/cli.rs:4630` (`terminal_inline_query`), `src/cli.rs:4640` (`terminal_alternate`).

**Reproducer.** Ratatui's `Viewport::Inline` asks the terminal for its cursor position during `Terminal::with_options`. A genuinely dumb terminal cannot answer, so the first implementation would fail after the cursor-query timeout even though the design requires a dumb/unset `TERM` to use inline rendering. The PTY harness had answered the query, which masked the gap.

**Fix.** The CLI now passes whether the terminal can answer the cursor query. When it cannot, the guard uses the normal screen without the alternate screen and without an inline anchor; if an inline initialization still fails, it falls back to the same normal-screen viewport. The PTY resize test now asserts that a `TERM=dumb` session emits no `\x1b[6n` query and still renders and exits with raw mode restored.

### 3. Low: the Unix signal self-pipe install was not retryable

**File:** `src/terminal.rs:403` (`signals::install`).

**Reproducer.** A failed first install (pipe or `sigaction` failure) was recorded by `Once` as complete, so a later TUI run silently succeeded without signal handlers. A failed `sigaction` also leaked the pipe descriptors.

**Fix.** Installation now uses a retryable `AtomicBool`, closes both pipe descriptors on any failure, resets the stored descriptors to `-1`, and only marks the module installed after every handler is in place. The normal path is unchanged.

### 4. Low: raw mode was recorded after cursor hiding and alternate-screen entry

**File:** `src/terminal.rs:189` (`TerminalGuard::enter`).

**Reproducer.** A panic in `hide_cursor` or `enter_alternate` would run the panic hook before the global raw-mode flag was set, leaving the terminal in raw mode.

**Fix.** `RAW_ACTIVE` is stored immediately after `raw.enable()` succeeds, before the next setup step; cursor and alternate flags are stored after each step succeeds.

### 5. Low: plain mode left two non-ASCII chrome glyphs

**File:** `src/ui.rs:44` (`ascii_cells`).

**Reproducer.** `▸` (selection marker) and `▏` (bar) were not in the ASCII map, so `--plain` could still emit non-ASCII chrome.

**Fix.** Both map to `>` and `|`; the plain unit test now checks them alongside the box-drawing and brand glyphs.

### 6. Low: the one-pane and compact-key thresholds did not match the design

**File:** `src/ui.rs:257` (one-pane branch), `src/ui.rs:275` (`wide_keys`), `src/tui.rs` `plain_mode_and_one_pane_layout_keep_widths_and_key_bars_distinct`.

**Reproducer.** The design says one pane at a time between 64×20 and 86 columns with the compact key bar, but the working tree used 80×24 and left `wide_keys` at 80×24. At 80×24 the compact/full distinction was therefore not the documented one.

**Fix.** One pane is used below 86 columns or below 24 rows, and the full key bar starts at 86×24. The unit test now checks 64×20 and 80×24 as compact and 100×30 as full. `docs/experience.md` and the F-058 HLD evidence state the same thresholds.

### 7. Low: the message-scroll expectation was tied to the old two-pane height

**File:** `src/tui.rs` `messages_scroll_and_the_reading_position_survives_refresh`.

**Reproducer.** After the one-pane layout was enabled at 80×24, `scroll_messages(12)` exposed `message-body-04` rather than the previously asserted `message-body-03`. The test was asserting a layout artifact, not the reading-position contract.

**Fix.** The test asserts the later visible body (`message-body-04`) and still asserts `message_scroll == 12` before and after a refresh.

## Acceptance trace

- **Small terminals:** `tests/tui.rs:1883` `resize_across_the_floor_and_inline_ssh_sessions` resizes a real PTY from 100×30 to 64×20, opens and closes `?` help, resizes to 40×12, proves the resize hint and the unchanged 60×16 mutation gate, sends a blind `nb`, proves no channel was created and no form rendered, then resizes back to 100×30 and quits with raw mode restored. Unit tests cover the 64×20 compact bar and the 100×30 full bar.
- **Unicode and cell widths:** `tests/tui.rs:1969` `unicode_and_ascii_widths_keep_the_action_bar_in_place` renames a channel to `東京e\u{301}` in a stopped fixture, renders it through a real PTY and asserts the action bar still starts at column 2. The plain unit test keeps the wide and combining name and checks the ASCII chrome.
- **SSH:** `tests/tui.rs:1883` proves `--no-alt-screen` never emits `?1049h`; `tests/tui_lifecycle.rs` runs the typed lifecycle flow in an inline `--no-alt-screen` session; `TERM=dumb` is proven not to enter the alternate screen and not to ask for a cursor position it cannot answer.
- **Ctrl-C and signals:** `tests/tui.rs:1823` `ctrl_c_restores_the_terminal_and_keeps_the_service` sends `0x03`, asserts exit 0, raw mode off, alternate-screen leave and cursor show, and the service still answers `service status`. `tests/tui.rs:1853` `sigterm_and_sighup_restore_the_terminal` sends `SIGTERM` and `SIGHUP` to the child, asserts 143/129 and restoration for both. `src/terminal.rs` unit tests cover restore order/idempotence, failed alternate enter fallback, raw-mode refusal and the Unix signal exit mapping.
- **Confirmations pinned to IDs:** `src/tui.rs` `confirmation_pinned_across_refresh` reorders and renames a channel, proves the form keeps `channel_id`, original name and typed `DETACH`, refuses the renamed target, refuses a vanished target, and still submits the unchanged target. `tests/tui.rs:2014` `bind_form_stays_pinned_to_the_channel_id_across_a_rename` proves the real PTY bind form refuses a rename before writing a binding. `src/tui.rs:8383` proves the server-named Grant path uses the local immutable ID.
- **Help overlay:** `src/tui.rs` `help_overlay_is_text_only_and_suppresses_global_keys_in_forms` proves `?` opens, `Q` is suppressed, the key and phrase map is rendered at 64×20, no content is rendered, `Esc` closes, and `?` is typed literally in a form. `tests/tui.rs:1743` proves the same through a real plain PTY, including `TRANSFER`, `LEAVE`, `DETACH` and `ARCHIVE <name> <id8>`.
- **Plain and colour-free:** `src/tui.rs` plain unit test checks `(*)`, wide/combining text, no box glyphs, no `▸`/`▏`, and distinct compact/full bars. `tests/tui.rs:1743` scans the real PTY output for box glyphs, `◈` and truecolor under `--plain`, `--no-color` and `NO_COLOR`.
- **Flags and exits:** `src/cli.rs` `terminal_flags_are_parsed_and_conflicting_duplicates_are_refused` covers `tui` and `demo`, repeated flags as `invalid_request`, and unknown flags or demo `--no-alt-screen` as `unsupported_command`. `postquay --help` lists the flags, `?`, Ctrl-C/SIGTERM/SIGHUP exits and the 64×20/60×16 layout split.
- **No migration / no hook:** no schema file changed; `git status` shows no `Cargo.toml`/`Cargo.lock` change and no migration; no environment-gated hook was added.

## Retests

- `cargo test --locked --bin postquay`: 1091 passed, 0 failed.
- `cargo test --locked --test tui`: 18 passed, 0 failed.
- `cargo test --locked --test tui_lifecycle`: 1 passed, 0 failed.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings`: clean.
- `python3 scripts/verify.py`: exit 0. The run reported 1,091 unit tests, 18 real-PTY tests in `tests/tui.rs`, the lifecycle acceptance test, and every other integration suite passing; `git diff --check` and `git diff --cached --check` were clean.

## Platform limits

Linux native terminal acceptance is real through the existing pseudo-terminal harness. macOS and Windows are strict cross-Clippy only; native macOS and Windows keyboard/terminal acceptance remains deferred to F-065. The Windows signal module is a cfg-gated no-op and the Unix signal-exit unit test is cfg-gated to Unix. No real coding host, credential, keyring, network or release host was used.

## Informational

- Plain mode is implemented as a final cell-wise transliteration of known chrome glyphs. A user text cell that happens to contain one of those glyphs (for example a channel name containing `─`) is displayed in its ASCII form in plain mode; data values, selection and confirmation phrases are unchanged.
- The non-Channels `view_keys` strings are still the full-width versions; at 64×20 they can clip at the right edge. The `?` overlay always carries the full key map, and the Channels view has the compact bar.
- `demo` keeps its existing preview failure style (exit 1 with a message) if raw mode cannot be enabled; the live `tui` returns `tui_required` exit 2.
- The panic hook and draw-error restore paths are implemented but are not exercised by a destructive panic test; the guard restore order and idempotence are unit-tested.
- `docs/sprints/as-built/S11/F-058.md` was not written because this task's binding instruction forbids touching `docs/sprints/as-built/`; the same evidence is recorded in `docs/hld/16-development-backlog.md` and this review.

Verdict: clean
