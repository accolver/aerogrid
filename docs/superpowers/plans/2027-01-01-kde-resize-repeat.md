# KDE held resize and gaps

Use native KGlobalAccel repeats, not a timer. Keep first presses unchanged.

- [x] Add failing KDE config and real D-Bus tests for relative resize and gaps, excluding absolute, compound and unrelated commands.
- [x] Reuse `is_relative_resize` in aero-config. Carry eligibility with the registered action in aero-backend-linux-wayland. Apply the existing sender, path and component checks to both signals. Document in TDD.md.
- [x] Run targeted tests, `cargo xtask check`, built-in security checks, `cargo machete`, headless Wayland E2E and independent review.
- [x] Verify `binding-triggered` events in isolated Plasma 6.6.4 with Xvfb autorepeat disabled. A 1.3 s hold produced 19 resize steps in each direction, 20 inner and outer gap steps each and one focus event. Release stopped all five and each tap produced one event.
- [ ] Verify hold, release and single press with tiled windows on Bazzite [#349](https://github.com/accolver/aerogrid/issues/349). Track external scanners in [#350](https://github.com/accolver/aerogrid/issues/350) and macOS L3 in [#26](https://github.com/accolver/aerogrid/issues/26).
