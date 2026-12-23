# KWin 6.3.6 cross-output GTK regression (#258)

Run only through the disposable compositor harness. In addition to the
occupied-output dependencies, install `gir1.2-gtklayershell-0.1` and
`dbus-monitor`. Build `aerogrid-daemon` and `aerogrid` in `target/debug`.

```bash
AEROGRID_KWIN_OCCUPIED=equal AEROGRID_KWIN_DELTA=18 AEROGRID_KWIN_DRAW=1 \
  bash tests/e2e/linux-wayland/run-compositor.sh kde
```

Repeat with `AEROGRID_KWIN_DELTA` set to 0, 1, 2 and 19. Use
`AEROGRID_KWIN_REVERSE=1` to test the return independently, or
`AEROGRID_KWIN_DRAW=0` for the ordinary GTK control. The drawing variant
requests redraws on the migrant's frame clock only. It does not animate
the destination panel. Check `pending` at configure time: without an
outstanding callback a successful move need not exercise the stall.

Both outputs stay at 1280×800, 1×. A static non-keyboard layer surface
reserves `636 − delta` pixels on the secondary's right edge. With 8 px
gaps this makes the **offered** destination `(1288,8,628+delta,784)`.
The primary control expands to `(8,8,1264,784)`. For reverse tests the
control first grows by 64 px, making the initial outbound move eligible
for staging. The measured return is to `(644,8,628,784)`.

The probe checks offer generations and actual `FrameApplied` and
`WindowGeometryObserved` inputs on the private bus, including whether
any nonexact frame could satisfy the GTK tolerance. These are not
internal Brain outcome counters. It independently checks GTK configure
serials, ACKs, buffer attachments and commits with matching client
geometry, CLI membership, and consecutive KWin observer frames and focus.
A same-size move can finish without any resize configure. A timeout keeps
`run/gtk`, `run/bus` and `run/shell.log` in the diagnostic directory.
