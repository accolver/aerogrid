# X11 delayed workspace shows (#49)

Run from the repository root on Linux with Xvfb and XTEST:

```sh
cargo test --release -p aero-daemon --test l5_linux_x11_e2e plan_reversal
```

The six workspace reversal cases each own a fresh Xvfb display, daemon,
watchdog, socket and journal.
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

## Populated workspace WAL deadline (#200)

`warp_pointer` and `minimize_incoming` each repeat on a separate Xvfb
display using the private daemon rename barrier from `fullscreen_recovers`
(`cc` and an executable temporary directory required). The second pass
holds the three-client replacement after rename. It checks all three lifetime
markers under the server grab, releases X, and verifies the coordinator entered
the wait for that sequence before issuing the successor. The writer stays
blocked. The wait may still be pending or its deadline may already be recorded
when the observer runs. Neither observation dates the WM's handling of the request.

Control must stay visible without an unmap through the deadline. After the
writer returns, its attempt must still have no dispatch. The first subsequent
hide dispatch must target Control with a newer plan, sequence and ACK.
Incoming show receipts can change coverage, so a fresh rename is valid as
well as a verified readback. The final sealed journal must contain only
Control with its current lifetime. Both passes apply the same focus, geometry,
visibility, managed-client and watchdog assertions. Run with `--nocapture`
to see logical and physical sequences and whether the dispatch used readback.

## Minimize and focus handoffs (#136, #146, #149, #155)

The additional cases use a private Xvfb display with either a daemon or a
direct backend event sink. A sibling configure proves that the worker ran a
stale show batch after a client minimized. Client and RPC crash tests block
journal pruning, kill the daemon with the watchdog disabled, and restart it
against the saved journal. Replay must restore the sibling while respecting
the new lifetime. The separate `minimize_incoming` reversal case exercises
automatic watchdog recovery. The focus test observes native event order, not just the final
focus: parking must precede the outgoing unmap. The drag test interrupts a
real move while the button remains held.

For deterministic journal failures and delayed coordinator receipts, run:

```sh
cargo test --locked -p aero-daemon --test l4_adversarial x11_retirement
```

Check that an earlier lifetime blocks only its own successor while retirement
is outstanding. A fresh solve must still pass the journal gate and respect
the retry deadlines of unrelated clients. A dropped final receipt is not
proof that the old journal entry was removed.

## Initial Linux verification, 2026-12-16

On `2c2512c` plus the test module, `cargo xtask check`, `cargo xtask security`
and `cargo machete` passed. Security ran cargo-deny and Opengrep; cargo-audit,
Gitleaks and zizmor were unavailable locally. The full release command above
without the filter passed 33/33, including the dynamic-link audit. Ten further
filtered release runs passed 60/60. No production failure reproduced.
