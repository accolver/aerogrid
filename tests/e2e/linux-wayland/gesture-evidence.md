# Wayland gesture ordering (#43, #42, #38)

Base `2c2512c`, Linux. With the regression cases applied before the fix,
`dbus-run-session -- cargo test -p aero-backend-linux-wayland --test dbus_integration bridge_`
forwarded the stale GNOME x=1 and KWin x=4 drops instead of x=77.
`node --test tests/e2e/linux-wayland/gestures.test.mjs` also failed both
cases: unpaired repeated ends were sent and the IDs were missing.

The Node tests execute the bridge handlers against synthetic compositor
signals. GNOME moves sample MOD1 on begin, including unconstrained moves;
releasing it early preserves the initial frame, pressing it late does not.
Resize and an unrelated modifier carry no Alt evidence. KWin emits ordinary
brackets for both windows. Run `bash tests/e2e/linux-wayland/run-headless-wayland-e2e.sh`
for those tests plus private D-Bus and UDS transport coverage, including
reader replacement, stale drops, retries and reuse of IDs by a new script.
Run `cargo test -p aero-daemon --test l4_adversarial same_tick_bridge_replacement`
for the simulated equal-time swap versus floating geometry check.

Local result: 11 Node tests and all 6 private-bus tests passed, as did the
equal-time Brain geometry test, ESLint, shexli, binary link check,
`cargo xtask check`, `cargo xtask security` (cargo-deny and Opengrep)
and `cargo machete`. `qmllint`, cargo-audit, Gitleaks and zizmor were
unavailable. No live desktop was used. Independent review exposed an
unknown-UUID replay gap: a red D-Bus case emitted an extra cancel/start
instead of the drop. Fencing unknown IDs fixed that case.

An acknowledged snapshot is always a reconciliation boundary. If its
reply is lost, retrying a batch containing that snapshot may abort the
grab again. Distinguishing that retry from a genuine snapshot requires
transport-level deduplication ([#75](https://github.com/accolver/aerogrid/issues/75)).

## Native verification still needed

- [#42](https://github.com/accolver/aerogrid/issues/42): Synthetic signals
  cannot establish Mutter's actual MOD1 mask, Escape frame, or physical
  Button1 behavior. On GNOME 46 and current stable in disposable sessions,
  record Shell version, revision, start/end frames and visible windows for
  plain swap, Alt move with early release, Escape, resize and disabling the
  extension during a grab. Verify no detached tile after abort or resize.
- [#38](https://github.com/accolver/aerogrid/issues/38): Plasma 6.6
  [`Window` signals](https://github.com/KDE/kwin/blob/70838cd0d2324f7b688b14bc18559b666b7e3347/src/window.h#L1507-L1509)
  take no arguments. The internal modifier setter is not a QML event
  property. [`Workspace.cursorPos`](https://github.com/KDE/kwin/blob/70838cd0d2324f7b688b14bc18559b666b7e3347/src/scripting/workspace_wrapper.h#L71)
  supplies a point, not initiating modifiers. An independent key-state
  sample can race release. Keep ordinary swaps until a supported event-bound
  source distinguishes Alt from AltGr, resizing and cancellation, including
  early release, in a native Plasma session.
