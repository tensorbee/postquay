# F-019 working review, pass 3 (owner deepseek)

I reviewed the uncommitted F-019 working tree over `03d2e54` against the approved
[F-019 plan](../plans/F-019-design.md), rulings R1, R4, R5, R8, R9 and R10, and the
three findings in [pass 2](F-019-working-pass-2.md). I read these files in full or by
path:

- `src/server/auth/{oidc,tokens}.rs`, `src/server/http.rs`, `src/server/schema/002_auth.sql`
- `src/client/{mod,http,oidc}.rs`, `src/cli.rs`, `src/service.rs`, `src/profiles.rs`
- `tests/{auth,credential_store,service}.rs`, `tests/support/oidc.rs`
- `README.md`, `docs/{system,digitalocean,experience,agents}.md`

The ledger edits in `docs/sprints/` are the coordinator's and are outside this review.

## Findings resolved

1. **Medium, ID-token replay is now keyed on the JWS signing input.** `validate_id_token`
   hashes `base64url(header) "." base64url(payload)` through `signing_input` instead of
   the compact token, so an ES256 signature re-encoded as `(r, n - s)` maps to the same
   replay row. The hash is computed only after signature verification and still lands in
   the same `BEGIN IMMEDIATE` exchange transaction before any credential write.
   - Unit test `refuses_a_replay_after_es256_signature_malleability` signs a token,
     re-encodes the complementary signature, proves both forms verify with the same
     `token_hash`, exchanges once, then gets `id_token_replayed` on the second exchange;
     every auth table still holds one row.
   - Real-HTTP test `replay_of_a_malleated_signature_is_refused_without_writing_credentials`
     exchanges a token, re-encodes its signature, gets 401 `id_token_replayed`, and
     asserts exactly one `accounts`, `devices`, `refresh_credentials`, `access_tokens`
     and `exchanged_id_tokens` row. The original compact-token replay test still passes.

2. **Medium, re-enrolment reuses the previous device.** `login_preflight` returns the
   stored `device_id` only for a signed-out row with the same profile name and the same
   normalised origin; a different origin never returns it. `cli::login` sends it as
   `device.device_id`. The server's existing `resolve_device` reuses it only when it
   belongs to the verified account and is not revoked; otherwise it creates a new row.
   The daemon records the `device_id` from the exchange response.
   - Unit test `login_preflight_offers_the_previous_device_only_for_the_same_origin`
     covers no previous device, a completed login, logout, same-origin reuse and a
     different origin with no device id.
   - Real-HTTP test `reenrolment_reuses_a_presented_device_and_replaces_a_revoked_one`
     proves login, logout, login returns the same device, then a server-side device
     revocation causes a new device.
   - The disposable Secret Service test now asserts that the journal device id is the
     same after login, restart, logout and re-login.

3. **Low, `profiles.subject` is recorded.** The exchange response's account block now
   carries the verified `subject` and `issuer`; the client parses both. `LoginCompletion`
   carries the subject, the daemon requires a bounded, control-free subject, and
   `login_complete` writes it to `profiles.subject` and echoes it. Refresh responses
   also carry the joined account's subject and issuer.
   - The exchange integration test asserts `account.subject` and `account.issuer`.
   - The service unit test asserts the persisted profile subject.
   - The disposable Secret Service test asserts the journal subject.

Documentation was updated in `README.md` and `docs/{system,digitalocean,experience}.md`
for the signing-input replay key, exchange response subject/issuer, same-origin device
reuse and the profile subject.

## Retests (Linux)

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 341 distinct tests, 342 executions, 0 failed (245 unit,
  14 auth, 10 cli, 1 credential_store executed twice as parent and disposable child,
  2 journal_schema, 10 lifecycle, 12 server, 27 service, 13 session, 7 tui).
- `python3 scripts/verify.py`: exit 0 (ledger check, skill drift, Python workflow and
  preview tests, formatting, strict Clippy, build, full tests and diff checks).
- Cross-target strict Clippy with `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`:
  - `x86_64-pc-windows-gnu`: pass using Zig 0.13 `zig cc -target x86_64-windows-gnu`
    through cc/ar wrappers. No native `x86_64-w64-mingw32-gcc` is installed in this
    environment, so this is a static cross-check, not native Windows evidence.
  - `aarch64-apple-darwin`: pass using Zig 0.13 `zig cc -target aarch64-macos` through
    cc/ar wrappers. No native clang/Darwin SDK is installed, so this is a static
    cross-check, not native macOS evidence.
- The disposable Secret Service test ran natively here (`dbus-run-session` and
  `gnome-keyring-daemon`) and passed, including the re-login device assertion.

## Microscope notes

- **Replay:** the signing-input hash is derived after verification, the replay lookup
  and insert share the exchange transaction, and the row still expires at the token's
  `exp` with cleanup delayed by the maximum clock skew. Signature malleability no longer
  creates a distinct key.
- **Device reuse:** origin scoping is client-side and the server still enforces account
  ownership and revocation. A revoked device gets a fresh row; the daemon stores the
  device id the server returns rather than assuming reuse.
- **Subject:** the subject is bounded and control-free at the daemon boundary and stored
  as metadata, not a credential. No token, code, verifier, state or nonce is logged;
  subject and issuer are non-secret identity metadata.
- **No test seams:** no environment-gated hook was added to production code; the
  malleated-signature tests use the synthetic in-test ES256 key and synthetic issuer.
- **Docs:** the wire contract, schema description and first-launch notes match the
  implemented behaviour.

Pass 1 and pass 2 residual limits stand as recorded: no zeroisation of transient JSON
or HTTP copies, `profile logout` cannot revoke a grant whose credential is missing,
F-020 drops org-less grants, refresh-on-401 is deferred to F-023, and native
macOS/Windows server, Keychain/Credential Manager and browser acceptance remains F-065.

Verdict: clean
