# Linux release checks for [#37](https://github.com/accolver/aerogrid/issues/37)

Scope: TDD §13.1, v0.8.0, Linux security controls in §§5, 8 and 10.
Base `2c2512c44186cb22370fc915bf496c87fa534e90` plus the Linux WAL test
assertions in this change. The tests use temporary files, local Unix sockets
and private D-Bus daemons. Keep #37 open for release sign-off.

## Evidence

**PASS — `cargo xtask check`** on Linux with `CARGO_NET_OFFLINE=true`,
`CARGO_BUILD_JOBS=4` and `DISPLAY`, `WAYLAND_DISPLAY` and
`DBUS_SESSION_BUS_ADDRESS` unset. Formatting, both Clippy configurations,
dependency isolation and built-in SAST passed. The test summaries totalled
728 passed, 0 failed and 0 ignored across default, all-feature and doc runs
(repeated executions count separately). The rows below identify passing tests.

| Control | Local result and boundary |
| --- | --- |
| Peer identity and socket override | `aero-ipc` client and server call `verify_peer_uid` (`unix_sec.rs`, Linux `SO_PEERCRED`). `cli_ipc_e2e` exercises a valid `AEROSPACE_SOCKET` override. Same-UID round trips do not demonstrate different-UID rejection. |
| Token and socket permissions | `uds_integration::hardened_socket_permissions_flock_and_v2_roundtrip` checks `0700` directory, `0600` socket and token, exclusive binding, v2 sibling-token loading, wrong-token rejection, v1 refusal and incompatible `--compat-tmp-socket`. |
| Read-only commands | `l4_adversarial::read_only_forbids_secrets_and_shutdown_restores_hidden_windows` exercises the Linux X11 Brain with simulated windows. Environment listing, binding, callback, eval and workspace changes return 2. Both `exec` and `exec.env-vars` are redacted; window listing and binding-key queries succeed. This is sampled policy coverage, not a full CLI-to-daemon allowlist sweep. |
| WAL permissions | `disk_wal_atomic_roundtrip_and_blake3_tamper_detection` checks effective UID ownership and `0700` directory / `0600` published `recovery.json`, verified round-trip and checksum failure. Companion disk tests reject a `0755` directory and symlink read and preserve files on exclusive-create failure. These tests do not establish restoration after desktop crashes. |
| Wayland bridges | `dbus_integration` exercises GNOME socket mode and PID checks, reconnect and recovery; KWin polling, event batches and scripting recovery; KGlobalAccel owner filtering, four-int sequences, flags and cleanup. The KWin different-PID assertion is conditional on launching `dbus-send`; the binary was present. The GNOME fixture uses a test bus name, so it does not cover production self-PID rejection. These fixtures do not run a compositor. |

## CI and supply chain

Local inspection of `.github/workflows/*.yml` found full 40-hex revisions on
all 33 `uses:` references (15 CI, 6 desktop, 12 security). `security.yml`
defaults to `permissions: {}`, sets job permissions, disables checkout
credential persistence and checks SHA-256 before running downloaded scanners.
`sha256sum /tmp/opencode/opengrep` matched the workflow's v2.1.0 digest
`d6a68a84c01a3d8ee933f60847decf1b4d0fd7791a26833b32b95922baf28974`.
Pin format and local digest checks do not verify hosted execution.

The following commands ran separately with `PATH=/tmp/opencode:$PATH`
and offline Cargo. `cargo xtask security` invokes cargo-deny without
`--offline`, so the aggregate command was not run.

| Command | Linux result |
| --- | --- |
| `cargo deny --offline --locked check` | PASS with dependency warnings; advisories (cached database only), bans, licenses and sources all reported OK. |
| `cargo machete` | PASS, no unused dependencies. |
| `opengrep scan --config .semgrep/aerospace-security.yml --strict --error .` | PASS, 25 rules, 345 tracked files, no findings. Nine directories excluded by ignore patterns. |
| `node --test bridges/gnome-shell/test/protocol_and_compat.test.mjs` | PASS 9/9, including bounded framing, UTF-8 and compatibility checks. |
| `/tmp/opencode/aero-lint/node_modules/.bin/eslint --config tests/e2e/linux-wayland/eslint.config.mjs bridges/gnome-shell` | PASS, exit 0. |

[Hosted security.yml on `2c2512c`](https://github.com/accolver/aerogrid/actions/runs/49816829111)
passed all six jobs: RustSec and built-in checks, Opengrep, CodeQL
(Rust, JavaScript/TypeScript and Actions), Gitleaks and zizmor. This is
baseline evidence; repeat it on the release candidate. `cargo-audit`,
Gitleaks and zizmor were unavailable locally. Independent review found no
issues with the WAL assertions or the scope of the test evidence.
