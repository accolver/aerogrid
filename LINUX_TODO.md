# Linux release gates

Keep issues open until native acceptance evidence exists. See
[validation results](LINUX_NATIVE_VALIDATION.md) and [operator sessions B–D](MANUAL_VALIDATION.md).

| Priority | Issue | Remaining gate |
|---|---|---|
| P0 | [#48](https://github.com/accolver/aerogrid/issues/48), [#50](https://github.com/accolver/aerogrid/issues/50) | Correlate hosted churn and fullscreen failures with worker and WAL diagnostics; delayed acknowledgement reproduced locally, original empty journal unexplained |
| P0 | [#49](https://github.com/accolver/aerogrid/issues/49), [#73](https://github.com/accolver/aerogrid/issues/73) | Repeat hosted [reversal](https://github.com/accolver/aerogrid/pull/77) and [click-focus](https://github.com/accolver/aerogrid/pull/81) checks on the release candidate |
| P0 | [#46](https://github.com/accolver/aerogrid/issues/46), [#35](https://github.com/accolver/aerogrid/issues/35) | Review [#84](https://github.com/accolver/aerogrid/pull/84) and repeat six verified crash and marker-refusal cases on the release candidate |
| P1 | [#42](https://github.com/accolver/aerogrid/issues/42), [#38](https://github.com/accolver/aerogrid/issues/38), [#43](https://github.com/accolver/aerogrid/issues/43) | Validate [gesture pairing](https://github.com/accolver/aerogrid/pull/78) with live modifier and abort events; keep plain Plasma swap without causal evidence |
| P1 | [#30](https://github.com/accolver/aerogrid/issues/30), [#31](https://github.com/accolver/aerogrid/issues/31) | Compositor version matrix, restarts, disposable login lock/wake |
| P1 | [#67](https://github.com/accolver/aerogrid/issues/67), [#71](https://github.com/accolver/aerogrid/issues/71), [#75](https://github.com/accolver/aerogrid/issues/75), [#83](https://github.com/accolver/aerogrid/issues/83), [#86](https://github.com/accolver/aerogrid/issues/86) | Native script restart with [KWin delivery fixes](https://github.com/accolver/aerogrid/pull/88); GNOME queue overflow recovery |
| P1 | [#29](https://github.com/accolver/aerogrid/issues/29), [#28](https://github.com/accolver/aerogrid/issues/28), [#85](https://github.com/accolver/aerogrid/issues/85) | IDEs, Debian Chromium, physical input and connector removal beyond [virtual outputs](https://github.com/accolver/aerogrid/pull/80) |
| Release | [#32](https://github.com/accolver/aerogrid/issues/32), [#33](https://github.com/accolver/aerogrid/issues/33), [#70](https://github.com/accolver/aerogrid/issues/70) | Reconcile [loaded CLI latency](https://github.com/accolver/aerogrid/pull/76) variance, 24-hour campaigns and final crash checks per backend |
| Release | [#34](https://github.com/accolver/aerogrid/issues/34), [#44](https://github.com/accolver/aerogrid/issues/44), [#82](https://github.com/accolver/aerogrid/issues/82) | Verify release archives, desktop opt-in activation and real-account migration beyond [disposable builds](https://github.com/accolver/aerogrid/pull/74) |
| Release | [#37](https://github.com/accolver/aerogrid/issues/37) | Repeat [release checks](https://github.com/accolver/aerogrid/pull/72) on candidate and verify cross-UID rejection |
