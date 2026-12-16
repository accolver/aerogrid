# Browser lifecycle on private X11 (#29)

Run as a non-root user with Python 3, python3-xlib, Xvfb, xauth, dbus-daemon,
GTK, fonts and a working sandbox-capable browser. Pass the actual executable,
not a launcher that forks and exits. The harness creates its own authenticated
display, session bus, HOME, runtime directory and profiles. It uses local
blank HTML fixtures and browser new tabs. Use the default horizontal
tab strip at 1×; the drag coordinates target the second horizontal tab.

```sh
cargo build --locked --bin aerospaced --bin aerospace
python3 tests/e2e/linux-x11/browser.py firefox /usr/lib/firefox-esr/firefox-esr target/debug/aerospaced
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerospaced
```

## Hosted smoke (#85)

`x11-chrome.yml` runs on selected X11 pull-request paths or manual dispatch.
It passes Ubuntu's preinstalled **Google Chrome** executable to the harness's
`chromium` mode. The job fails if Chrome cannot start with its normal sandbox.
Record the logged revision, Chrome version and successful job URL in #85;
the final control-window assertions run after the watchdog message.
This exercises the Chromium engine, not Debian Chromium packaging.

**Hosted baseline:** [run 49836545338](https://github.com/accolver/aerogrid/actions/runs/49836545338)
passed on Ubuntu 24.04 with Google Chrome 158.0.8127.88 at
`48c21a15b2737651d87c5b4a8d7cbe81adf89339`. It covered tab open/close,
the focused chooser `(0,0,1124,822)`, focus during a stopped UI process,
workspace remaps and watchdog restoration. It predates Chrome tab detachment.

The additional XTEST drag must produce a focused third XID from A's process
with the new tab's title and a distinct lifetime. Three consecutive observations
must agree on that client, the restored title of A and three 640×1080 tiles.
Ctrl+W must restore the original pair, split and focus on A. Record the
extended hosted result separately from the baseline.

**First Chrome drag attempt:** [job 153564375443](https://github.com/accolver/aerogrid/actions/runs/49838224330/job/153564375443)
at `c4bb335` timed out with the original pair still tiled and A focused on
the new tab. That run did not establish whether the fixed point hit the tab
or a detachment was canceled. The revised harness compares two 640×32 strips
in memory on the private display, switches back to A's first tab, and requires
a pointer click to reselect the new tab by title. It starts the drag with
horizontal motion, then logs the pointer, title match and managed XIDs while
held. Some browsers only map the new client on release; the three-window
checks run after release. No screenshots or raw titles are retained.

**Hosted detachment:** [run 49840030622](https://github.com/accolver/aerogrid/actions/runs/49840030622)
passed with Google Chrome 158.0.8127.88 at `77891ae`. A click at `(395,21)`
selected the second tab. Three 640×1080 tiles appeared at x=0,640,1280;
Ctrl+W restored the split and the watchdog checks passed. This run predates
merge-back coverage.

## Separate merge-back cycle (#29)

After the detach-and-close cycle, an XTEST `m` on A opens a sibling local
file in a new tab. Its script generates a random title on each document load.
The second detachment must produce a different XID and lifetime from the first.
The harness drags the sole tab back to A, crossing below B's tab strip.
It checks the exact original pair and split, A's focus and the same document
title, then switches to the original tab and back before closing the merged
tab. A dropped URL that reloads the page would generate a different title.
The chooser, stalled-process, workspace and WAL checks follow this cycle.

Local Firefox ESR 153.5.1 passed three consecutive full runs on the private
display. The merge source at `(1280,0,640,1080)` returned its tab to A at
`(0,0,640,1080)` across the intervening control. A negative control reloaded
the merged document before switching tabs and failed the title round trip.
The distinct-XID requirement is deliberately strict: a browser that recycles
an XID even with a new lifetime will fail this scenario. Hosted Chrome
merge-back requires a separate run from the detachment evidence above.

## Observations, 2026-12-16

Daemon revision `2c2512c44186cb22370fc915bf496c87fa534e90`, Debian 13 amd64,
1920×1080×24 Xvfb. Debian trixie `InRelease` verified with `sqv`; package index
and downloads checked against SHA-256. Used `dpkg-deb -x` into a disposable
user directory, including runtime dependencies. With extracted libraries, put
Firefox's own NSS directory first for Firefox only. Set `XDG_DATA_DIRS` to
include the extracted `usr/share`, run `glib-compile-schemas` on its
`glib-2.0/schemas` and `update-mime-database` on its `mime` directory, and
point `FONTCONFIG_FILE` to the extracted fonts. Before the MIME cache was
built, GTK aborted loading an icon on Ctrl+O.

**Firefox ESR 153.5.1esr-1~deb13u1:** four consecutive passes. Firefox logged
`CanCreateUserNamespace() ... EPERM`; no sandbox override was used. Focus
checks require both native X input focus (including descendants) and EWMH
active window. Frames below are root-relative with GTK shadow extents removed.

- A filled `(0,0,1920,1080)`; B took focus at `(960,0,960,1080)` with A at
  `(0,0,960,1080)`. Alt+H focused A. Ctrl+T and dragging the second tab out
  produced a focused third client from A's PID. Frames were 640×1080 at
  x=0,640,1280 and y=0. Ctrl+W removed that client and restored the split.
- Ctrl+O focused a managed transient of A at `(0,129,1124,822)` without
  retiling either browser. Escape restored focus to A. With A's UI process
  confirmed stopped, Alt+L focused B. A resumed before moving B to workspace 2.
- Alt+Shift+2 left A full and focused. Alt+2, Alt+1 and Alt+2 remapped and
  focused the incoming window and hid the other. A handled Ctrl+T/Ctrl+W
  again after resume and remap.
- Before SIGKILL, A was unmapped, iconic and hidden, with its XID, PID,
  process start time and lifetime token matched to the sole journal entry.
  The watchdog retired the journal and restored A without daemon restart.
  Both original clients were viewable, normal and full-screen-sized; B had
  no unmap, state-property write or frame displacement during recovery.

**Chromium 156.0.8078.79-1~deb13u1:** exited 1 before adoption, “No usable
sandbox!” Unprivileged user namespaces were unavailable and a user extraction
cannot supply a root-owned setuid helper. Rerun on a sandbox-capable host
([#85](https://github.com/accolver/aerogrid/issues/85)).
Physical desktops, hardware shortcuts and IDE coverage remain open in #29.
