# Installation and self-update requirements

**Planned for S11.** F-061 covers first install and F-062 covers updates. The current preview runs from source. The proposed host `get.postquay.dev` has no verified ownership or live installer in this project. Do not run scripts from that address. Before launch, confirm project control of DNS, HTTPS and the release pipeline, or choose a controlled replacement and update all examples together.

## F-061 · Install from a stable URL

Follow the [rustup installation experience](https://rustup.rs/). A user should be able to install a prebuilt Postquay client in one terminal command without Git, Cargo, Python or an administrator account.

| Platform | Proposed HTTPS endpoint | Expected experience |
|---|---|---|
| macOS and Linux | `https://get.postquay.dev` | Download a POSIX shell installer over HTTPS and run it with sh. |
| Windows | `https://get.postquay.dev/install.ps1` | Download and run a signed PowerShell installer under the existing execution policy. |

- Publish copyable one-line commands only after the endpoints and release assets pass production smoke tests. Provide a download, inspect and verify alternative for both installers. Serve versioned copies for pinned or offline use. Identify the bootstrap script as a trust boundary. A checksum fetched alongside an unverified script is insufficient.
- Detect OS, CPU and Linux runtime compatibility. Cover macOS Intel and Apple Silicon, Windows x64 and arm64, and Linux x86-64 and arm64. Refuse unsupported targets before writing files. Use stable by default with explicit version selection. Reject unavailable versions without silently installing another.
- Resolve a signed release manifest to immutable, versioned assets. [GitHub release links](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases) can provide distribution when assets are accessible to the intended audience. If the source repository is private, supply an authorised distribution channel. Never put a token in a command or URL.
- Preview the version, target and destination. Install per user, allow a custom directory, and make PATH edits reversible and optional. Provide a noninteractive mode that fails on conflicts. Detect existing managed installs and direct users to their package manager. Repeated installs must preserve configuration, memberships, credentials and local data.
- Finish with `postquay --version` and `postquay doctor`. Explain how to start the client. Require separate consent for login startup, server setup and skill installation. Uninstall removes only owned files unless the user explicitly elects to delete data.

F-050 implements skill installation as a separate, project-local consent: `postquay skills install` writes only into the named project's host roots and records each file's SHA-256 in `.postquay/skills.json`. It never installs into a user-global host directory and is independent of login startup, server setup and the client installer. `postquay skills uninstall` removes only files whose digest still matches that manifest and preserves an edited or unmanaged file, so a client or host uninstall never deletes a user edit. The client installer must not run `skills install` on the user's behalf.

`postquay doctor` is the client-install diagnostic defined by this section; it checks the installed client, its daemon and local state. The server has a separate read-only diagnostic, `postquay serve --config PATH --check-config` (F-031), which validates the server configuration and data directory without binding, locking or migrating. The client installer must not run the server diagnostic, and the server diagnostic is not a client health check.

## F-062 · Update an installed client

Use the [rustup self-update convention](https://rust-lang.github.io/rustup/basics.html). Provide equivalent actions in the TUI under Settings → Updates.

| Proposed command | Required behaviour |
|---|---|
| `postquay self update --check` | Report current and available versions, compatibility and release notes without installing or stopping anything. Support machine-readable output. |
| `postquay self update` | Confirm and install the latest compatible stable release. Return success without changes when current. |
| `postquay self update --version VERSION` | Select a specific supported release. Respect version pins and refuse unapproved downgrades. |
| `postquay self rollback` | Restore the previous verified binary and compatible local state after an explicit impact preview. |

The default is an operator-initiated update. Allow opt-in periodic checks and quiet notifications. Never replace the executable merely because a client starts or an agent sends a message. A package-managed installation reports the correct upgrade command. A client update must never upgrade a remote server.

1. Check release compatibility with the daemon, local schema and connected servers. Use a maintained signed metadata verifier with pinned trust, key rotation, expiry and replay protection. Test against the [TUF security model](https://theupdateframework.io/docs/security/). Verify the target, size, hash and platform signature before activation. Fail closed without disturbing the current install.
2. Take a single updater lock, stage on the destination filesystem and check free space. Record the daemon's prior running state and each channel's switch. Drain transfers or defer the update. Preserve queued operations, held drafts, cursors, leases and uncertain receipts. Coordinate all local clients, including Windows processes holding executable handles.
3. Snapshot the database before migration. Use a recoverable executable replacement with a restart journal and a Windows helper where required. Verify the CLI version, service handshake, schema and a local health check before releasing the queue. Restart only previously running services. A stopped channel stays stopped.
4. On failure restore the previous verified version and compatible snapshot before accepting writes. After new writes, refuse rollback if it would lose data. Report recovery steps instead. Keep an explicit rollback distinct from accepting stale update metadata.

## Release evidence

Run clean install, repeat install, pinned install, noninteractive install, update from the previous supported version, no-op, uninstall and rollback on every advertised platform and architecture. Test invalid signatures, wrong targets, interrupted downloads, expired metadata, low disk, a locked executable, concurrent updaters and a failed migration. Verify PATH, channel states and unsent messages after each recovery. Record exact versions and results. F-060 requires these results and a tested public or authorised install URL.
