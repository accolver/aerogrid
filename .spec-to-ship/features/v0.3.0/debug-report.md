# Ubuntu recovery test failure

Full release investigation for [#330](https://github.com/accolver/aerogrid/issues/330).
Candidate 223867b, Linux x86-64. No production or test changes.

## Reproduction

In the [Ubuntu job](https://github.com/accolver/aerogrid/actions/runs/51414061605/job/158865430332)
with Rust 1.100.1, `cargo test --locked --workspace --all-targets` passed.
Adding `--all-features` failed once at
`crates/aero-daemon/tests/l4_kwin_configure.rs:594`. The test
`kwin_late_acks_need_one_final_fresh_authorization` expected the fourth
write to authorize hides. It got `WalFailed` for plan 4, sequence 4,
with a 50 ms deadline. GitHub declined a job rerun while CI was active.

## Investigation

The test deliberately times out writes 2 and 3 using paused Tokio time.
The clock resumes before the fourth real write. The timeout is confirmed.
The cause of the delay remains unknown.

1. Disk latency or a delayed worker could consume the real deadline. No
   per-write or scheduling trace was available in the failed run.
2. A coordinator ordering issue could delay handling a completed write.
   The assertion alone cannot distinguish this from a slow write.
3. A deterministic all-features failure is less likely. On disposable
   Debian amd64 with Rust 1.99.1, `cargo test --locked --offline
   --all-features -p aero-daemon --test l4_kwin_configure` passed all 22
   tests. Filtering to the named test passed another 20 consecutive runs.

## Remaining work

Recheck both suites on Ubuntu and capture timing at the write and
acknowledgment boundaries if the failure repeats. Keep the 50 ms deadline
and require fresh authorization before hiding. Local repeats do not clear
the failed hosted run. There is no evidence here that an unauthorized
hide reached KWin.

## Separate GNOME test clock failure

On Debian amd64, the all-features workspace run and an isolated repeat of
`cargo test --locked --offline -p aero-daemon --all-features --test l4_adversarial`
both failed 2 of 231 tests at default concurrency. The two late mode
acknowledgment tests in [#331](https://github.com/accolver/aerogrid/issues/331)
passed at four threads.

The real bridge timestamps replies from its monotonic origin. Brain
advances to those times. The test clock started at 10 ms and did not
follow, so its 1600 ms jump could fall short of a 1500 ms RPC deadline.
In a disposable checkout only, setting the private GNOME backend's
`cfg.clock_origin` to `Some(std::time::Instant::now() - Duration::from_secs(1))`
before startup reproduced both failures plus the admitted mode expiry
failure even with a single thread. The local test change advances SimClock
to at least the timestamp of each reduced RPC reply. It retains the real
wire, original timeouts and all exit, binding and recovery assertions.

With that same one-second offset, all 11 passed using
`cargo test --offline --locked --all-features -p aero-daemon --test l4_adversarial gnome_mode:: -- --test-threads=1`.
The final workspace run uses the original backend origin. This finding
does not explain the independent KWin disk deadline.

The reduced-concurrency run also uncovered a missing Git executable in
the disposable image. With Git available, all 34 xtask tests passed.
After restoring the original bridge origin, the corrected fixture passed
`cargo test --locked --offline --workspace --all-targets --all-features -j 6 --no-fail-fast`
at default test concurrency, including 231 adversarial tests and the KWin
case. Independent review found no blockers. A future test starting a
timeout directly after a tray event should also account for its timestamp.
