# Linux release implementation

Use subagent-driven development. Base c1360e0. Keep the live session and primary tree untouched. Each owner reproduces a failure, adds a regression, fixes and reruns it or documents the outstanding gate. No speculative changes.

- [ ] GNOME: isolate the Desktop collision failure in tests/e2e and compare native and writer evidence. Run targeted fixtures.
- [ ] Recovery: exercise stale callback/session replacement in bridges/kwin-plasma6 and bridge tests. Verify current retries survive.
- [ ] KDE/displays: run private KWin replacement and mixed-scale tests in tests/e2e; verify focus, frames and restoration.
- [ ] X11/apps: use disposable Xvfb with tests/e2e/linux-x11; check remap and focus, separate unavailable fixtures.
- [ ] Performance: inspect writer timing and 50-window benchmarks, capture latency failures without changing thresholds.
- [ ] Release: reconcile LINUX_TODO.md with issue evidence. Verify formatting, workspace, packages, linkage and review diff. Record manual gates in LINUX_NATIVE_VALIDATION.md.
