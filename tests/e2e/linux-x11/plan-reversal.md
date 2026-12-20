# X11 delayed workspace shows (#49)

Run from the repository root on Linux with Xvfb and XTEST:

```sh
cargo test --release -p aero-daemon --test l5_linux_x11_e2e plan_reversal
```

Each case owns a fresh Xvfb display, daemon, watchdog, socket and journal.
The client grabs the server while two tiles are hidden on workspace 1 and
a control fills workspace 2. It requests workspace 1 over IPC, then waits
for a verified journal containing all three clients. This fences native
execution while leaving the coordinator and disk writer live. The L4
async tests cover cancellation before dispatch; this test does not infer
worker dispatch order from the journal.

Before releasing X, the client issues a focus change, pointer warp,
reverse switch, checked destruction, ICCCM minimize request or disable.
The minimize case checks convergence regardless of whether the worker
processes the client request before or after its show. The reversal case
requires a subsequent observed pointer warp and the exact two-entry journal
so an unchanged initial desktop cannot satisfy the test.

After release, assertions cover ICCCM and EWMH visibility, X input focus
and active window where applicable, geometry, pointer coordinates and exact
WAL membership. `_NET_CLIENT_LIST` distinguishes a managed minimized window from a
destroyed client. Each case sends SIGKILL and requires the watchdog to
remove the journal, restore hidden survivors and leave native minimization
intact.

## Linux verification, 2026-12-16

On `2c2512c` plus the test module, `cargo xtask check`, `cargo xtask security`
and `cargo machete` passed. Security ran cargo-deny and Opengrep; cargo-audit,
Gitleaks and zizmor were unavailable locally. The full release command above
without the filter passed 33/33, including the dynamic-link audit. Ten further
filtered release runs passed 60/60. No production failure reproduced.
