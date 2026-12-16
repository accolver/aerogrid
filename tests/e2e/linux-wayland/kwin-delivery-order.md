# KWin reconnect ordering (#67, transport portion of #30)

Linux, base `2c2512c`. Each test launches its own `dbus-daemon` on a temporary
socket. Two real zbus connections exercise the exported service and caller
authentication. Test-only gates in the library build make the ordering explicit.

```sh
cargo test --locked -p aero-backend-linux-wayland --lib delivery_tests
cargo test --locked -p aero-backend-linux-wayland --test dbus_integration
```

Before the fix, two of four interleavings failed:

- After a same-ID snapshot replaced an awakened poll, the old reply had
  `superseded: false`, sequence 4, runtime config and refresh 42.
- A poll acknowledging one sequence beyond the current head consumed refresh
  73 without delivering it.

The replacement tests pause the waiter **after** a command wakes it, admit a
snapshot, enqueue refresh 42, then release the waiter. For both reused and
changed IDs the old reply must be superseded and empty; the replacement must
receive exactly refresh 42. A separate case verifies future acknowledgements
cannot consume commands issued while parked.

The sink test stalls the first focus outcome until an authenticated snapshot
encounters the busy publication lock. Required order: first snapshot, focus
1, focus 2, second snapshot. The integration suite separately exercises stale
epoch and retired-ID rejection and current batch acceptance.

After the fix all four ordering cases and all six integration tests passed.
The local isolated `run-compositor.sh kde` stopped before adoption because
`kwin_wayland` was unavailable. Hosted compositor verification is pending.

This covers transport ordering. The wire identity for batches remains the
script ID and daemon epoch. Native KWin adoption and crash restoration require
the two `run-compositor.sh kde` scenarios described in [README](README.md).

## Unseen acknowledgements (#71)

On `c90504f`, both `unseen_ack` cases parked after discarding every unseen
command: a single refresh and a 257-refresh overflow. With the offered-sequence
cap, the same commands above passed 6/6 ordering and 6/6 integration tests.
The overflow reply required resync and exactly refreshes 2–257. Both cases
also checked lost-reply replay, acknowledgement after a delayed reply, and a
same-ID snapshot followed by a new refresh. An offer means the service has
prepared the reply, not that D-Bus has confirmed receipt.

## Lost event-batch replies (#75)

On `d8c17e2`, replaying the same numbered snapshot, drag start and hotkey
over the private bus published all three twice. A script could also fall
back to unnumbered delivery after opting in. With the sequence fence,
both calls return success but only one snapshot, start and hotkey reach
the sink, followed by one matching drop. A later snapshot removing the
window prevents delivery of its late drop. Reconnect tests cover stale
floors, delayed calls, downgrade rejection and fresh script IDs.

Combined check: in an isolated build copy, overlay the Wayland Rust gesture
changes from `9ef28f8` (#43), keeping the gesture reset inside ID replacement
and reconciliation after floor validation. In `lost_batch_reply_does_not_reconcile_a_drag_twice`,
send the original live-window snapshot at sequence 4 instead of an empty one
and require one live window in the final reconnect. All 8 delivery tests
passed, including suppression of the late end with the window still present.
The standalone branch tests window removal because it predates #43.

`node --test tests/e2e/linux-wayland/kwin-retry.test.mjs` executes the QML
JavaScript against a captured D-Bus call boundary. The headless suite runs
this alongside the private bus tests. For the parser smoke test:

```sh
cargo +nightly fuzz run --target x86_64-unknown-linux-gnu --dev fuzz_kwin_batch -- -runs=1000
```

The 1,000-run smoke, four JavaScript cases, 19 Wayland library tests and
six private-bus integration cases passed. ESLint, shexli and the dynamic-link
audit passed. `qmllint` and `kwin_wayland` were unavailable locally; native
adoption and SIGKILL restoration still require the hosted KWin scenarios.
