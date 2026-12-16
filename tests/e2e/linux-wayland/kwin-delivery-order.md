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
