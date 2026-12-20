"""#29: real browser lifecycle on a disposable authenticated X server."""

import argparse
from contextlib import ExitStack, suppress
import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import select
import signal
import socket
import stat
import struct
import subprocess as sp
import sys
import tempfile
import time

from Xlib import X, XK, display, error
from Xlib.ext import xtest
from Xlib.protocol import request


def wait(label, probe, *, samples=1, timeout=12):
    deadline = time.monotonic() + timeout
    previous = None
    count = 0
    while time.monotonic() < deadline:
        result = probe()
        count = count + 1 if result and result == previous else 1
        previous = result
        if result and count >= samples:
            print(label, flush=True)
            return result
        time.sleep(0.05)
    raise RuntimeError(f"timeout: {label}")


def stop(child):
    child.terminate()
    try:
        child.wait(timeout=5)
    except sp.TimeoutExpired:
        child.kill()
        child.wait(timeout=3)
    # Each child leads a private session. Only clean up surviving helpers
    # after the leader's normal shutdown (or the completed watchdog test).
    try:
        os.killpg(child.pid, signal.SIGTERM)
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            os.killpg(child.pid, 0)
            time.sleep(0.05)
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def start(stack, *args, **kwargs):
    child = sp.Popen(args, start_new_session=True, **kwargs)
    if child.stdout is not None:
        stack.callback(child.stdout.close)
    stack.callback(stop, child)
    return child


def ready(child):
    # Sole reader of each startup pipe. Read only available bytes: a readable
    # pipe need not contain a newline, and fragments share one deadline.
    deadline = time.monotonic() + 5
    limit = 4096
    fd = child.stdout.fileno()
    line = bytearray()
    while len(line) <= limit:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise RuntimeError("server startup timeout")
        chunk = os.read(fd, limit + 1 - len(line))
        if time.monotonic() >= deadline:
            raise RuntimeError("server startup timeout")
        if not chunk:
            raise RuntimeError("server startup failed")
        data, newline, _ = chunk.partition(b"\n")
        line.extend(data)
        if newline:
            value = line.decode().strip()
            if not value:
                raise RuntimeError("server startup failed")
            return value
    raise RuntimeError("server startup too long")


def check_rejection(x):
    # python-xlib leaves its socket open when Display construction fails.
    # Connect to the authenticated display's Unix peer without sending a cookie.
    with socket.fromfd(x.fileno(), socket.AF_UNIX, socket.SOCK_STREAM) as authenticated:
        peer = authenticated.getpeername()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
        probe.settimeout(3)
        probe.connect(peer)
        # X11 little-endian setup, version 11.0, empty auth name and data.
        probe.sendall(struct.pack("<cxHHHHxx", b"l", 11, 0, 0, 0))
        with probe.makefile("rb") as reply:
            header = reply.read(8)
            if len(header) != 8:
                raise RuntimeError("incomplete Xvfb setup reply")
            status, size, major, minor, words = struct.unpack("<BBHHH", header)
            if status == 1:
                raise RuntimeError("Xvfb accepts unauthenticated clients")
            if (status, major, minor, words) != (0, 11, 0, (size + 3) // 4):
                raise RuntimeError("unexpected Xvfb setup reply")
            reason = reply.read(words * 4)
            if len(reason) != words * 4 or reason[:size].strip() not in (
                    b"Authorization required, but no authorization protocol specified",
                    b"No protocol specified"):
                raise RuntimeError("expected Xvfb authorization rejection")


def isolate(stack, home):
    # Keep only paths needed for user-extracted Debian libraries and fonts.
    paths = {key: os.environ[key] for key in (
        "PATH", "LD_LIBRARY_PATH", "FONTCONFIG_FILE", "XDG_DATA_DIRS",
        "GSETTINGS_SCHEMA_DIR", "GDK_PIXBUF_MODULE_FILE"
    ) if key in os.environ}
    os.environ.clear()
    os.environ.update(paths, HOME=str(home), XDG_RUNTIME_DIR=str(home),
                      LANG="C.UTF-8", GDK_BACKEND="x11", NO_AT_BRIDGE="1",
                      TMPDIR=str(home), XAUTHORITY=str(home / ".Xauthority"))
    os.chdir(home)
    cookie = secrets.token_hex(16)

    def authorize(name):
        sp.run(["xauth", "-q"], input=f"add {name} . {cookie}\n",
               text=True, check=True, timeout=3)

    # Xvfb loads cookies irrespective of display number; add the client
    # record for the allocated number only after -displayfd reports it.
    authorize(":0")
    server = start(stack, "Xvfb", "-displayfd", "1", "-auth", os.environ["XAUTHORITY"],
                   "-screen", "0", "1920x1080x24", "-nolisten", "tcp", "-noreset",
                   stdout=sp.PIPE)
    name = f":{int(ready(server))}"
    os.environ["DISPLAY"] = name
    authorize(name)
    x = display.Display()
    stack.callback(x.close)
    check_rejection(x)
    bus = start(stack, "dbus-daemon", "--session", "--nofork", "--print-address=1",
                stdout=sp.PIPE)
    os.environ["DBUS_SESSION_BUS_ADDRESS"] = ready(bus)
    return x


def chromium_flags(profile, mode):
    flags = ["--ozone-platform=x11", f"--user-data-dir={profile}", "--no-first-run",
             "--no-default-browser-check", "--disable-background-networking",
             "--proxy-server=127.0.0.1:1", "--disable-sync", "--password-store=basic"]
    if mode == "direct-short" and profile.name == "blank-A":
        flags.append("--animation-duration-scale=0.25")
    return flags


def lifecycle_channel(stack):
    # Anonymous, fixed-capacity stderr for A only. No pipe backpressure,
    # persistent file, reader thread or dependence on EOF from helpers.
    limit = 256 * 1024
    fd = os.memfd_create("fixture", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
    writer = stack.enter_context(os.fdopen(fd, "wb", buffering=0))
    os.ftruncate(fd, limit)
    fcntl.fcntl(fd, fcntl.F_ADD_SEALS, fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK)
    tag = secrets.token_hex(16)
    record = re.compile(
        rb'\[[^]\n]{1,128}:CONSOLE(?:\([0-9]+\)|:[0-9]+)\] "' + tag.encode()
        + rb' (original|merge) (start|frame1|frame2|visible|hidden|focus|blur|pagehide)'
          rb' ([0-9]{1,6})", source: [^\n]{1,1024}')

    def report():
        # Registered before start(): stop Chrome first, then take one bounded
        # snapshot. Never echo raw stderr, even on a malformed or partial line.
        events = []
        full = False
        with suppress(OSError):
            size = writer.tell()
            full = size >= limit
            data = os.pread(fd, min(size, limit), 0)
            for line in data.split(b"\n")[:-1]:
                if match := record.fullmatch(line):
                    events.append([match[1].decode(), match[2].decode(), int(match[3])])
                    if len(events) == 64:
                        full = True
                        break
        with suppress(OSError, ValueError):
            status = "capped" if full else "sampled" if events else "unavailable"
            print("document lifecycle", json.dumps(dict(status=status, events=events),
                                                   separators=(",", ":")))

    stack.callback(report)
    return writer, tag


def lifecycle_script(tag, role):
    # Times are relative to each document, including each separate merge load.
    return f"""<script>
(() => {{
  let remaining = 24;
  const record = event => {{
    if (remaining > 0) {{
      --remaining;
      console.log('{tag} {role} ' + event + ' ' + Math.round(performance.now()));
    }}
  }};
  const visibility = () => record(document.hidden ? 'hidden' : 'visible');
  record('start');
  visibility();
  record(document.hasFocus() ? 'focus' : 'blur');
  document.addEventListener('visibilitychange', visibility);
  for (const event of ['focus', 'blur', 'pagehide'])
    window.addEventListener(event, () => record(event));
  requestAnimationFrame(() => {{
    record('frame1');
    requestAnimationFrame(() => record('frame2'));
  }});
}})();
</script>"""


def launch(stack, args, profile):
    profile.mkdir()
    stderr = None
    page = profile / "blank.html"
    content = f"<!doctype html><title>{profile.name}</title>"
    if profile.name == "cold":
        content = """<!doctype html><title>loading</title><script>
requestAnimationFrame(() => requestAnimationFrame(() => document.title = 'fixture-rendered'));
</script>"""
    if profile.name == "blank-A":
        content += """<script>
addEventListener('keydown', e => {
  if (e.isTrusted && !e.repeat && e.key === 'm' && !e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey)
    window.open('merge.html', '_blank', 'noopener');
});
</script>"""
        # A fresh document load (including a URL drop) cannot reproduce this title.
        document = """<!doctype html><script>
document.title = 'merge-' + crypto.getRandomValues(new Uint32Array(4)).join('-');
</script>"""
        if getattr(args, "caption_swap", False):
            document += """<script>
const original = document.title;
addEventListener('click', e => {
  if (e.isTrusted && e.button === 0) document.title = original + '-clicked';
});
addEventListener('keydown', e => {
  if (e.isTrusted && e.key === 'r') document.title = original;
});
</script>"""
        if args.browser == "chromium" and args.merge_source == "direct":
            stderr, tag = lifecycle_channel(stack)
            content += lifecycle_script(tag, "original")
            document += lifecycle_script(tag, "merge")
        (profile / "merge.html").write_text(document)
    page.write_text(content)
    if args.browser == "firefox":
        prefs = {
            "ui.prefersReducedMotion": 1, "browser.tabs.allowTabDetach": True,
            "browser.startup.homepage_override.mstone": "ignore",
            "browser.startup.page": 0, "browser.newtabpage.enabled": False,
            "browser.shell.checkDefaultBrowser": False, "browser.aboutwelcome.enabled": False,
            "browser.startup.firstrunSkipsHomepage": True,
            "datareporting.policy.dataSubmissionEnabled": False,
            "network.proxy.type": 1, "network.proxy.http": "127.0.0.1",
            "network.proxy.http_port": 1, "network.proxy.ssl": "127.0.0.1",
            "network.proxy.ssl_port": 1, "widget.use-xdg-desktop-portal.file-picker": 0,
        }
        (profile / "user.js").write_text("".join(
            f'user_pref("{key}", {json.dumps(value)});\n' for key, value in prefs.items()))
        flags = ["--no-remote", "--profile", profile]
    else:
        flags = chromium_flags(profile, args.merge_source)
    if stderr is not None:
        flags.append("--enable-logging=stderr")
        return start(stack, args.binary, *flags, page.as_uri(), stderr=stderr, stdout=sp.DEVNULL)
    return start(stack, args.binary, *flags, page.as_uri())


def renderer_form(cmdline):
    argv = cmdline.rstrip(b"\0").split(b"\0")
    if b"--type=renderer" in argv:
        return "argv"
    # Chromium's Linux zygote uses setproctitle: one space-joined string,
    # with the process type first. Never split spaces inside ordinary argv.
    if len(argv) == 1:
        head = argv[0].split(b" ", 2)
        if (len(head) >= 2 and head[0] in (b"/usr/lib/chromium/chromium", b"/proc/self/exe")
                and head[1] == b"--type=renderer"):
            return "title"
    return None


def renderer_sandbox(browser, counts):
    """Sample the private procfs after the fixture has rendered, before gestures."""
    def identity(pid):
        fields = Path(f"/proc/{pid}/stat").read_bytes().rsplit(b")", 1)[1].split()
        return int(fields[1]), int(fields[19])  # parent and start ticks

    def status(pid):
        lines = Path(f"/proc/{pid}/status").read_text().splitlines()
        return dict(line.split(":", 1) for line in lines)

    def snapshot():
        return {int(p.name): identity(p.name) for p in Path("/proc").glob("[0-9]*")}

    counts.update(descendants=0, markers=0, argv=0, title=0, verified=0, stable=False)
    if browser.poll() is not None:
        raise RuntimeError("browser exited during sandbox check")
    try:
        tree = snapshot()
        baseline = status(browser.pid)
        renderers = []
        for pid in tree:
            ancestor = pid
            while ancestor and ancestor != browser.pid:
                parent, birth = tree[ancestor]
                if parent and (parent not in tree or tree[parent][1] > birth):
                    return None
                ancestor = parent
            if not ancestor or pid == browser.pid:
                continue
            counts["descendants"] += 1
            cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
            # An ambiguous marker cannot prove isolation or be silently
            # omitted when another renderer passes the kernel checks.
            marker = re.search(rb"(?:^|[\0\s])--type=renderer(?=$|[\0\s])", cmdline)
            counts["markers"] += int(marker is not None)
            form = renderer_form(cmdline)
            if not form:
                if marker:
                    raise RuntimeError("unrecognized renderer command line")
                continue
            counts[form] += 1
            info = status(pid)
            if not (len(info["NSpid"].split()) > len(baseline["NSpid"].split())
                    and int(info["NoNewPrivs"]) == 1 and int(info["CapEff"], 16) == 0
                    and int(info["Seccomp"]) == 2
                    and int(info["Seccomp_filters"]) > int(baseline["Seccomp_filters"])):
                raise RuntimeError("renderer lacks sandbox evidence")
            counts["verified"] += 1
            renderers.append((pid, tree[pid][1]))
        # Reject PID reuse, reparenting and partial observations during startup.
        if tree != snapshot():
            return None
        counts["stable"] = True
        return tuple(sorted(renderers))
    except (ProcessLookupError, FileNotFoundError):
        return None
    except OSError:
        raise RuntimeError("renderer procfs unavailable") from None


def property_snapshot(window, atom):
    # GetProperty lengths are in 32-bit units, even for 8-bit titles.
    # A second request could read a different value or start past its end.
    reply = window.get_property(atom, X.AnyPropertyType, 0, 65536 // 4)
    if reply is None:
        return []
    if reply.bytes_after:
        raise RuntimeError(f"oversized property XID={window.id} atom={atom} "
                           f"bytes_after={reply.bytes_after}")
    return list(reply.value)


def remap_wal(path, daemon, targets, births):
    """Describe identities, never copy arbitrary recovery data into the log."""
    try:
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
            if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                return "not regular"
            data = f.read(65537)
        if len(data) > 65536:
            return "oversized"
        doc = json.loads(data)
        entries = doc["entries"]
        if type(doc["daemon_pid"]) is not int or not isinstance(entries, list):
            return "invalid"
        for entry in entries:
            if not isinstance(entry, dict) or any(type(entry.get(k)) is not int
                    for k in ("handle", "pid", "process_start_time")):
                return "invalid"
            method = entry.get("hide_method")
            if isinstance(method, dict) and "X11UnmapMarked" in method:
                words = method["X11UnmapMarked"]
                if (not isinstance(words, list) or len(words) != 4
                        or any(type(v) is not int or not 0 <= v < 2**32 for v in words)):
                    return "invalid"
        result = {"daemon": doc["daemon_pid"] == daemon, "entries": len(entries)}
        for label, (xid, pid, marker) in targets.items():
            matches = [e for e in entries if e["handle"] == xid]
            result[label] = {"handles": len(matches), "identity": any(
                e["pid"] == pid and e["process_start_time"] == births[label]
                and e.get("hide_method") == {"X11UnmapMarked": marker} for e in matches)}
        return result
    except FileNotFoundError:
        return "absent"
    except OSError:
        return "unreadable"
    except (KeyError, TypeError, ValueError, RecursionError):
        return "invalid"


def remap_snapshot():
    """Failure-only child: use a new X connection, not the harness socket."""
    path, daemon, targets = json.load(sys.stdin)
    births = {}
    report = {}
    for label, (_, pid, _) in targets.items():
        try:
            fields = Path(f"/proc/{pid}/stat").read_bytes().rsplit(b")", 1)[1].split()
            births[label] = int(fields[19])
            report[label] = {"stopped": fields[0] in (b"T", b"t")}
        except OSError:
            births[label] = None
            report[label] = {"process": "unavailable"}
    report["wal"] = remap_wal(path, daemon, targets, births)
    x = display.Display()
    root = x.screen().root

    def prop(w, name):
        return property_snapshot(w, x.intern_atom(name))

    def scalar(w, key):
        value = prop(w, key)
        return value[0] if len(value) == 1 else None

    def input_owner():
        focus = x.get_input_focus().focus
        for _ in range(32):
            if focus in (X.NONE, X.PointerRoot, root):
                return {X.NONE: "none", X.PointerRoot: "pointer"}.get(focus, "root")
            for label, (xid, _, _) in targets.items():
                if focus.id == xid:
                    return label
            try:
                focus = focus.query_tree().parent
            except error.BadWindow:
                return "vanished"
            if focus == root:
                return "other"
        return "truncated"

    managed = prop(root, "_NET_CLIENT_LIST")
    active = prop(root, "_NET_ACTIVE_WINDOW")
    report.update(clients=len(managed), desktop=scalar(root, "_NET_CURRENT_DESKTOP"),
                  input=input_owner())
    for label, (xid, pid, marker) in targets.items():
        w = x.create_resource_object("window", xid)
        item = report[label]
        item.update(managed=xid in managed, active=active == [xid])
        try:
            item.update(mapped=w.get_attributes().map_state,
                        lifetime=prop(w, "_AEROGRID_WINDOW_LIFETIME") == marker,
                        pid=prop(w, "_NET_WM_PID") == [pid],
                        desktop=scalar(w, "_NET_WM_DESKTOP"),
                        wm_state=next(iter(prop(w, "WM_STATE")), None),
                        hidden=x.intern_atom("_NET_WM_STATE_HIDDEN") in prop(w, "_NET_WM_STATE"))
            g = w.get_geometry()
            l, r, t, b = prop(w, "_GTK_FRAME_EXTENTS") or [0] * 4
            item["frame"] = [g.x + l, g.y + t, g.width - l - r, g.height - t - b]
        except (error.BadWindow, error.BadDrawable):
            item["window"] = "vanished"
        except (ValueError, RuntimeError):
            item["window"] = "invalid"
    return report


# Strict subset of the X11 WAL evidence grammar (#215, #247). The Debian
# fixture is staged alone. Never search arbitrary window text for matches.
NUMBER = r"[0-9]{1,20}"
STAMP = rf"(?:None|Some\({NUMBER}\))"
BOOL = r"(?:true|false)"


def attempt_result(values):
    return rf"(?:None|Some\(\({NUMBER}, (?:{values})\)\))"


WRITER = attempt_result('"ok"|"cancelled"|"prepare_error"|"write_error"')
VERDICT = attempt_result('"ack"|"superseded"|"write_error"|"join_error"|"deadline"')
RETRY = (rf"(?:None|Some\((?:Exhausted|(?:Final)?Dispatched|"
         rf"(?:Timeout)?Scheduled\(SimInstant\({NUMBER}\)\))\))")
SCHED = (
    rf" sched=(?:incomplete|complete pre_ns={NUMBER} post_ns={NUMBER} bracket_ns={NUMBER} "
    rf"(?:schedstat=unavailable|cpu_ns={NUMBER} rq_ns={NUMBER} slices={NUMBER}) "
    rf"(?:switches=unavailable|voluntary={NUMBER} involuntary={NUMBER}))"
)
TIMING = (
    rf"x11_wal_us: plan={NUMBER} seq={NUMBER} in_first32={BOOL}(?: reused={BOOL})? queue={STAMP} "
    rf"locked={STAMP} rename={STAMP} renamed={attempt_result(BOOL)} returned={WRITER} "
    rf"wait={STAMP} verdict={VERDICT} hide_dispatch={STAMP}(?:{SCHED})?"
)
TRACE = re.compile(
    rf"(?P<worker>x11_worker: hide_gen={NUMBER} hide_result=(?:none|unverified|already-hidden|"
    rf"property-failed|unmap-failed|unmapped|minimized) verified_show={STAMP})\n"
    r"(?:manageability: [^\n]*\n)?(?:geometry_fsm: [^\n]*\n)?"
    r"(?:x11_session: (?:locked|grace)\n)?"
    rf"(?P<brain>(?:x11_wal_us: busy\n|(?:{TIMING}\n){{0,6}})"
    rf"x11_plan: {STAMP} pending_hide={attempt_result(BOOL)} retry={RETRY}"
    rf"(?:\nx11_last_wal_error: plan={NUMBER} seq={NUMBER} failure=(?:Deadline|Write|Worker))?)\n?"
)


def trace_rows(data, xid):
    if not data.startswith(f"x11_window: 0x{xid:08x}\n".encode()):
        return []
    # Titles may contain newlines, forged rows and non-ASCII text.
    _, marker, tail = data.rpartition(b"\nsize_hints: ")
    if not marker:
        return []
    match = TRACE.fullmatch(tail.partition(b"\n")[2].decode("ascii", errors="replace"))
    return [match["worker"], *match["brain"].split("\n")] if match else []


def cli_output(cli, sock, deadline, *args):
    def remaining():
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError
        return left

    remaining()
    child = sp.Popen([cli, *args], env=dict(os.environ, AEROSPACE_SOCKET=str(sock)),
                     stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.DEVNULL)
    try:
        data = bytearray()
        while len(data) <= 65536:
            if not select.select([child.stdout], [], [], remaining())[0]:
                raise TimeoutError
            chunk = os.read(child.stdout.fileno(), 65537 - len(data))
            if not chunk:
                if child.wait(timeout=remaining()) != 0:
                    raise ValueError
                return bytes(data)
            data.extend(chunk)
        raise ValueError
    finally:
        child.stdout.close()
        if child.poll() is None:
            child.kill()
            child.wait(timeout=0.2)


def workspace_trace(stage, targets, cli, sock):
    deadline = time.monotonic() + 2
    listing = cli_output(cli, sock, deadline, "list-windows", "--all", "--format",
                         "%{window-id} %{window-id-native}")
    ids = {}
    seen = set()
    for row in listing.splitlines():
        if not re.fullmatch(rb"[0-9]{1,20} +[0-9]{1,10}", row):
            raise ValueError
        internal, native = map(int, row.split())
        if native in ids or internal in seen:
            raise ValueError
        ids[native] = internal
        seen.add(internal)
    # Ask about the intended hide first, before another RPC can change state.
    for label in ("AB" if stage == "remap B" else "BA"):
        xid = targets[label][0]
        rows = []
        if xid in ids:
            data = cli_output(cli, sock, deadline, "debug-windows", "--window-id", str(ids[xid]))
            rows = trace_rows(data, xid)
        for row in rows or ["unavailable"]:
            print(stage, "trace", label, row, flush=True)


def wait_for_workspace(stage, probe, wal, daemon, targets, *, diagnostic=None, **options):
    try:
        return wait(stage, probe, **options)
    except Exception:
        # A server grab can block even GetInputFocus. Bound the entire sample,
        # including connection setup, without interrupting the harness display.
        try:
            command = ("import sys; sys.stdout = sys.stderr; import browser, json; "
                       "print(json.dumps(browser.remap_snapshot()), file=sys.__stdout__)")
            # isolate() clears PYTHONPATH; reuse just the loaded Xlib's package root.
            env = dict(os.environ, PYTHONPATH=str(Path(X.__file__).resolve().parents[1]))
            sample = sp.run([sys.executable, "-B", "-c", command], cwd=Path(__file__).parent, env=env,
                            input=json.dumps([str(wal), daemon.pid, targets]), text=True,
                            stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=2, check=True)
            summary = sample.stdout.strip()
        except sp.TimeoutExpired:
            summary = "timeout"
        except Exception:
            summary = "unavailable"
        try:
            print(stage, "snapshot daemon alive", daemon.poll() is None, summary, flush=True)
        except Exception:
            pass  # Diagnostic failures must not replace the original failure.
        if diagnostic:
            try:
                workspace_trace(stage, targets, *diagnostic)
            except Exception as exc:
                status = "timeout" if isinstance(exc, (TimeoutError, sp.TimeoutExpired)) else "unavailable"
                with suppress(Exception):
                    print(stage, "trace", status, flush=True)
        raise


def document_token(name):
    match = re.search(rb"\bmerge-(?:[0-9]{1,10}-){3}[0-9]{1,10}\b", name)
    return match[0] if match else None


def selection_press(x, root):
    xtest.fake_input(x, X.ButtonPress, 1)
    try:
        try:
            # Queue release before waiting for the held snapshot.
            pointer = request.QueryPointer(display=root.display, window=root.id, defer=True)
        finally:
            xtest.fake_input(x, X.ButtonRelease, 1, time=40)
            x.flush()
        pointer.reply()
        return pointer
    except BaseException:
        # Finish the delayed release before teardown, preserving the query error.
        with suppress(Exception):
            x.sync()
        raise


def selection_click(x, target, px, py, first_title, new_title, sample, *, timeout=12):
    root = x.screen().root
    expected = document_token(new_title)
    states = []
    trace = {"states": states, "omitted": 0}
    start = time.monotonic()

    def ms():
        return round(1000 * (time.monotonic() - start))

    def selected():
        pair, native, active, name = sample()
        nonce = document_token(name)
        flags = dict(pair=pair, input=native, active=active, first=name == first_title,
                     new=name == new_title, nonce_present=bool(nonce),
                     nonce_match=bool(nonce) and nonce == expected)
        if not states or any(states[-1][k] != v for k, v in flags.items()):
            if len(states) == 8:  # Keep the first seven transitions and the latest.
                states.pop()
                trace["omitted"] += 1
            states.append(dict(ms=ms(), **flags))
        return pair and native and active and flags["new"]

    try:
        p = selection_press(x, root)
        trace.update(held_ms=ms(), held=p.mask == X.Button1Mask, child_match=p.child == target,
                     point_match=(p.root_x, p.root_y) == (px, py))
        released = root.query_pointer()
        trace.update(released_ms=ms(), released=released.mask == 0,
                     release_point_match=(released.root_x, released.root_y) == (px, py))
        if not (trace["held"] and trace["child_match"] and trace["point_match"]):
            raise RuntimeError("unexpected held pointer during second-tab click")
        if not (trace["released"] and trace["release_point_match"]):
            raise RuntimeError("unexpected pointer after second-tab release")
        wait("click selected second tab", selected, samples=4, timeout=timeout)
    finally:
        trace["end_ms"] = ms()
        try:
            print("selection click", json.dumps(trace, separators=(",", ":")))
        except (OSError, ValueError):
            pass  # A closed log stream must not replace the selection failure.


def merge_motion(sx, sy, ex, ey, steps, first_delay=16):
    for i in range(1, steps + 1):
        yield dict(event_type=X.MotionNotify, x=sx + (ex - sx) * i // steps,
                   y=sy + (ey - sy) * i // steps, time=first_delay if i == 1 else 16)


MERGE_DELAYS = {
    "single": (80, 16),
    "multi": (80, 16),
    "direct": (80, 16),
    "direct-short": (80, 16),
    "early-held": (80, 240),
    "late-press": (320, 0),
}


def merge_start(mode, sx, sy):
    # XTEST delays are relative. Move the same 240 ms across the press,
    # not across the first motion or any later point of the trajectory.
    press, first_delay = MERGE_DELAYS[mode]
    yield dict(event_type=X.ButtonPress, detail=1, time=press)
    yield from merge_motion(sx, sy, sx - 24, sy, 6, first_delay)


def verify_caption_trace(events, held_count, move, tiles, press, control_bounds, watched, source_y):
    """Check the full root stream, including events omitted from the log."""
    a, b, source = tiles
    sx, sy = press
    requested = moved = False
    for index, event in enumerate(events):
        if event.type == X.ClientMessage and event.client_type == move:
            data = list(event.data[1])
            if (requested or index >= held_count or event.window != source or not event.send_event
                    or event.data[0] != 32 or len(data) != 5 or data[2] != 8
                    or data[3] not in (0, 1) or data[4] not in (0, 1)
                    or data[0] not in range(sx, sx - 25, -4) or data[1] != sy):
                raise RuntimeError("invalid, late or conflicting caption request")
            requested = True
        elif event.type in (X.MapNotify, X.UnmapNotify, X.DestroyNotify) and event.window in tiles:
            raise RuntimeError("caption client remapped or destroyed")
        elif event.type == X.ConfigureNotify:
            bounds = (event.x, event.y, event.width, event.height)
            if event.window == b and bounds != control_bounds:
                raise RuntimeError("caption control moved")
            if (event.window == source and index < held_count and requested
                    and not event.send_event and event.y > source_y):
                moved = True
        elif (event.type == X.FocusIn and event.window == b
              or event.type == X.PropertyNotify and event.window == b and event.atom in watched):
            raise RuntimeError("caption control disturbed")
    if not moved:
        raise RuntimeError("missing native caption request followed by live movement")


def exercise(stack, args, home, x, *, fixture=None):
    managed_caption = fixture is None and args.caption_swap
    cfg = home / ".aerospace.toml"
    cfg.write_text("""config-version = 2
[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
alt-h = 'focus left'
alt-l = 'focus right'
alt-shift-2 = 'move-node-to-workspace 2'
""" + ("alt-shift-h = 'move left'\n" if managed_caption else ""))
    wal = home / "state/recovery.json"
    if fixture is None:
        sock = home / "run/s.sock"
        diagnostic = (args.diagnostic_cli, sock) if args.diagnostic_cli else None
        env = dict(os.environ, AEROGRID_X11_WAL_TIMINGS="1") if diagnostic else None
        daemon = start(stack, args.daemon, "--backend", "x11", "--display", os.environ["DISPLAY"],
                       "--config-path", cfg, "--socket", sock, "--wal-path", wal, env=env)
    lifetime_key = fixture.marker if fixture else "_AEROGRID_WINDOW_LIFETIME"
    root = x.screen().root
    atom = x.intern_atom

    def prop(w, key):
        return property_snapshot(w, atom(key))

    def clients():
        if fixture:
            return fixture.clients()
        return [x.create_resource_object("window", i) for i in prop(root, "_NET_CLIENT_LIST")]

    def discover(matches):
        for w in clients():
            try:
                if matches(w):
                    return w
            except error.BadWindow:
                # The client list can lag transient destruction. Never mask
                # errors on an established client outside discovery.
                continue
        return None

    def raw(w):
        g = w.get_geometry()
        return g.x, g.y, g.width, g.height

    def frame(w):
        left, top, width, height = raw(w)
        l, r, t, b = prop(w, "_GTK_FRAME_EXTENTS") or [0] * 4
        return left + l, top + t, width - l - r, height - t - b

    def visible(w, show=True):
        return (w.get_attributes().map_state == (X.IsViewable if show else X.IsUnmapped)
                and prop(w, "WM_STATE")[:1] == [1 if show else 3]
                and (atom("_NET_WM_STATE_HIDDEN") in prop(w, "_NET_WM_STATE")) != show)

    def has_input(w):
        f = x.get_input_focus().focus
        while f not in (root, X.NONE, X.PointerRoot):
            if f == w:
                return True
            try:
                f = f.query_tree().parent
            except error.BadWindow:
                # Focus can still point into a closing tab during Ctrl+W.
                return False
        return False

    def focused(w):
        return has_input(w) and prop(root, "_NET_ACTIVE_WINDOW") == [w.id] and visible(w)

    def key(*names):
        codes = [x.keysym_to_keycode(XK.string_to_keysym(name)) for name in names]
        if not all(codes):
            raise RuntimeError(names)
        for code in codes:
            xtest.fake_input(x, X.KeyPress, code)
        for code in reversed(codes):
            xtest.fake_input(x, X.KeyRelease, code)
        x.sync()

    def open_window(label):
        started = time.monotonic()
        child = launch(stack, args, home / label)

        def running():
            if child.poll() is not None:
                raise RuntimeError(f"browser exited: {child.returncode}")
            return True

        # Cold process startup is separate from native title/focus convergence.
        def owned(w):
            return prop(w, "_NET_WM_PID") == [child.pid]

        candidate = wait(f"{label} first managed client", lambda: running() and discover(owned),
                         timeout=45)
        if fixture:
            windows = [candidate] if label == "blank-A" else [a, candidate]
            fixture.place(windows, candidate)
            fixture.settle(windows, candidate, frame, focused)
        print("launch to adoption seconds", round(time.monotonic() - started, 3))
        ready_title = b"fixture-rendered" if label == "cold" else label.encode()
        window = wait(label, lambda: running() and discover(
            lambda w: owned(w) and ready_title in bytes(prop(w, "_NET_WM_NAME")) and focused(w)))
        if args.require_renderer_sandbox:
            counts = {}
            try:
                wait("renderer sandbox", lambda: renderer_sandbox(child, counts), samples=2)
            finally:
                print(label, "renderer sandbox last sample", counts, flush=True)
        return child, window

    full = (0, 0, 1920, 1080)
    wait("fixture ready" if fixture else "WM ready", lambda: prop(root, "_NET_SUPPORTING_WM_CHECK"))
    if args.adoption_only:
        child, window = open_window("cold")

        def adopted():
            lifetime = prop(window, "_AEROGRID_WINDOW_LIFETIME")
            return (child.poll() is None and clients() == [window] and focused(window)
                    and prop(window, "_NET_WM_PID") == [child.pid] and frame(window) == full
                    and b"fixture-rendered" in bytes(prop(window, "_NET_WM_NAME"))
                    and len(lifetime) == 4 and lifetime)

        wait("cold rendered, focused and full", adopted, samples=4)
        key("Control_L", "w")
        if child.wait(timeout=12) != 0:
            raise RuntimeError(f"cold browser exit: {child.returncode}")

        def cleared():
            if daemon.poll() is not None or clients():
                return False
            for w in root.query_tree().children:
                try:
                    attrs = w.get_attributes()
                except error.BadWindow:
                    return False
                # The WM keeps an InputOnly focus window on an empty desktop.
                if attrs.win_class != X.InputOnly and attrs.map_state == X.IsViewable:
                    return False
            return True

        wait("cold browser exited, desktop clear", cleared, samples=4)
        return

    first, a = open_window("blank-A")
    wait("A full", lambda: frame(a) == full)
    second, b = open_window("blank-B")

    def split():
        return frame(a) == (0, 0, 960, 1080) and frame(b) == (960, 0, 960, 1080)

    wait("split", split)
    marker = prop(a, lifetime_key)
    control = prop(b, lifetime_key)

    def same_clients():
        return (len(marker) == len(control) == 4 and marker != control
                and prop(a, lifetime_key) == marker
                and prop(b, lifetime_key) == control)

    if fixture:
        fixture.focus(a)
    else:
        key("Alt_L", "h")
    wait("focus A", lambda: focused(a))

    def title(w):
        return bytes(prop(w, "_NET_WM_NAME"))

    def pair_layout():
        return (sorted(w.id for w in clients()) == sorted((a.id, b.id))
                and same_clients() and split() and visible(b))

    def original_pair():
        return pair_layout() and focused(a)

    def pointer_at(px, py, held=False, *, target=None):
        pointer = root.query_pointer()
        if ((pointer.root_x, pointer.root_y) != (px, py)
                or pointer.mask != (X.Button1Mask if held else 0)):
            raise RuntimeError(f"unexpected pointer: {pointer.root_x},{pointer.root_y} "
                               f"mask={pointer.mask}")
        if target is not None:
            child = pointer.child
            if child:
                try:
                    print("pointer child", child.id, "expected", target.id, "bounds", raw(child),
                          "override", bool(child.get_attributes().override_redirect))
                except (error.BadWindow, error.BadDrawable):
                    print("vanished pointer child", child.id)
            if child != target:
                raise RuntimeError("unexpected pointer child before press")

    def selection_report(first_title, new_title, previous):
        # One bounded snapshot, even if a window vanished during the wait.
        windows = clients()
        active = prop(root, "_NET_ACTIVE_WINDOW")
        expected = document_token(new_title or b"")
        print("selection client count", len(windows))
        for w in (a, b):
            try:
                name = title(w)
                observed = document_token(name)
                print("selection XID", w.id, "managed", w in windows, "frame", frame(w),
                      "visible", visible(w), "input", has_input(w), "active", active == [w.id],
                      "first title", name == first_title,
                      "new title", name == new_title if new_title else "unknown",
                      "nonce match", observed == expected if expected else "unknown",
                      "nonce present", bool(observed),
                      "matches previous", observed == previous if previous else "unknown")
            except (error.BadWindow, error.BadDrawable):
                print("vanished selection XID", w.id)

    def select_drag_target(first_title, new_title):
        # Firefox on Linux uses Alt+1, which the WM owns in this fixture.
        key("Control_L", "1" if args.browser == "chromium" else "Page_Up")
        wait("first tab selected", lambda: original_pair() and title(a) == first_title, samples=8)
        # One candidate on the verified 960px horizontal strip at 1x. Prove
        # selection by native title and neighbors, never by theme or paint.
        left, top, _, _ = frame(a)
        px = left + (395 if args.browser == "chromium" else 382)
        py = top + 21
        print("second tab candidate", px, py)
        xtest.fake_input(x, X.MotionNotify, x=px, y=py)
        if not original_pair() or title(a) != first_title:
            raise RuntimeError("original pair changed before click")
        pointer_at(px, py, target=a)

        def sample():
            return (pair_layout() and visible(a), has_input(a),
                    prop(root, "_NET_ACTIVE_WINDOW") == [a.id], title(a))

        selection_click(x, a, px, py, first_title, new_title, sample)
        # Check adjacency independently of the exact clicked title.
        key("Control_L", "Page_Up")
        wait("previous tab is blank-A", lambda: original_pair() and title(a) == first_title,
             samples=4)
        key("Control_L", "Page_Down")
        # Require a stable selection through the double-click interval before
        # pressing again at the exact point proven by the click.
        wait("second tab settled", lambda: original_pair() and title(a) == new_title,
             samples=20)
        return px, py

    def open_drag_document(previous=None):
        first_title = wait("original before local tab", lambda: original_pair()
                           and (name := title(a)) and b"blank-A" in name and name, samples=3)
        key("m")

        def fresh():
            name = title(a)
            token = document_token(name)
            if token and token != previous and original_pair():
                return name, token

        new_title = None
        try:
            new_title, token = wait("fresh local drag document", fresh, samples=6)
            px, py = select_drag_target(first_title, new_title)
        except (RuntimeError, error.BadWindow, error.BadDrawable):
            selection_report(first_title, new_title, previous)
            raise
        return new_title, token, drag_tab(px, py, new_title)

    def drag_tab(px, py, new_title):
        # Cross the horizontal drag threshold, then pull down off the strip.
        source = None
        pointer_at(px, py, target=a)
        xtest.fake_input(x, X.ButtonPress, 1, time=80)
        try:
            pointer_at(px, py, held=True)
            for dx in range(4, 25, 4):
                xtest.fake_input(x, X.MotionNotify, x=px + dx, y=py, time=20)
            px += 24
            pointer_at(px, py, held=True)
            for dy in range(8, 577, 8):
                xtest.fake_input(x, X.MotionNotify, x=px, y=py + dy, time=16)
                if dy in (96, 288, 576):
                    pointer_at(px, py + dy, held=True)
                    print("drag held", px, py + dy, "A original", b"blank-A" in title(a),
                          "clients", [w.id for w in clients()])
                    if fixture and source is None:
                        source = discover(lambda w: w not in (a, b) and
                                          prop(w, "_NET_WM_PID") == [first.pid] and title(w) == new_title)
                        if source:
                            print("independent held source before placement", source.id, frame(source))
                            fixture.place([a, b, source], source)
            if fixture:
                if not source:
                    raise RuntimeError("no detached source before release")
                if frame(source)[2:] != (640, 1080):
                    raise RuntimeError("unexpected held source size")
                pointer_at(px, py + 576, held=True)
        finally:
            xtest.fake_input(x, X.ButtonRelease, 1)
            x.sync()

        if fixture:
            fixture.released = time.monotonic()
            fixture.position_released(source)
            print("release sync to position ms", round(1000 * (time.monotonic() - fixture.released)))

        def detached():
            windows = clients()
            if len(windows) != 3 or a not in windows or b not in windows:
                return None
            tab = next(w for w in windows if w not in (a, b))
            if not (same_clients() and visible(a) and visible(b) and b"blank-A" in title(a)):
                return None
            try:
                token = prop(tab, lifetime_key)
                if not (len(token) == 4 and token not in (marker, control)
                        and prop(tab, "_NET_WM_PID") == [first.pid] and title(tab) == new_title):
                    return None
                if fixture and tab != source:
                    return None
                frames = list(map(frame, (a, b, tab))) if fixture else sorted(map(frame, windows))
                if frames == [(i * 640, 0, 640, 1080) for i in range(3)] and focused(tab):
                    return tab, token
            except (error.BadWindow, error.BadDrawable):
                # A temporary drag surface can disappear during discovery.
                return None
            return None

        try:
            tab, token = wait("detached tab: focused, three 640x1080 tiles", detached, samples=3)
        except RuntimeError:
            for w in clients():
                try:
                    print("drag client", w.id, frame(w), "focused", focused(w),
                          "new title", title(w) == new_title, "A title", b"blank-A" in title(w),
                          "lifetime", prop(w, lifetime_key))
                except (error.BadWindow, error.BadDrawable):
                    print("vanished drag client", w.id)
            raise
        print("detached XID", tab.id, "frames", sorted(map(frame, (a, b, tab))))
        if detached() != (tab, token):
            raise RuntimeError("detached client changed before next gesture")
        return tab, token

    def merge_trace(tab):
        # Observe (never redirect) root events during the gesture only. A WM
        # request and a resulting ConfigureNotify are different evidence.
        root.change_attributes(event_mask=0)
        if managed_caption:
            b.change_attributes(event_mask=0)
        x.sync()
        move = atom("_NET_WM_MOVERESIZE")
        events = []
        observed = [x.next_event() for _ in range(x.pending_events())]
        for event in observed:
            if event.type == X.ClientMessage and event.client_type == move and event.data[0] == 32:
                events.append(("WM moveresize", event.window.id, list(event.data[1])))
            elif event.type in (X.MapNotify, X.UnmapNotify, X.DestroyNotify, X.ConfigureNotify):
                if event.type == X.ConfigureNotify and event.window not in (a, b, tab):
                    continue  # Skip the drag thumbnail's frame-by-frame motion.
                bounds = ((event.x, event.y, event.width, event.height)
                          if event.type == X.ConfigureNotify else ())
                events.append((type(event).__name__, event.window.id, bounds))
        print("merge event count", len(events))
        for i, event in enumerate(events):
            if i < 8 or i >= len(events) - 12 or event[0] == "WM moveresize":
                print("merge event", i, *event)
        return observed

    def close_spare(tab, spare, source_alive, nonce, control_title, tiles):
        # A surviving source can keep focus (Firefox). Prove the transfer
        # before any focus command, then explicitly visit both windows.
        ids = sorted(w.id for w in tiles)

        def transferred():
            return (same_clients() and source_alive() and visible(a) and title(a) == nonce
                    and title(tab) == spare and visible(b) and title(b) == control_title
                    and sorted(w.id for w in clients()) == ids and list(map(frame, tiles)) ==
                    [(i * 640, 0, 640, 1080) for i in range(3)])

        def owner():
            if transferred():
                return next((w for w in (a, tab) if focused(w)), None)
            return None

        current = wait("transferred tab with spare source intact", owner, samples=4)
        print("post-transfer focus XID", current.id)
        for destination in (a, tab):
            while current != destination:
                index = tiles.index(current)
                step = 1 if tiles.index(destination) > index else -1
                current = tiles[index + step]
                key("Alt_L", "l" if step == 1 else "h")
                wait(f"focus XID {current.id}", lambda: focused(current) and transferred())
        if not (transferred() and focused(tab)):
            raise RuntimeError("spare source changed before close")
        key("Control_L", "w")
        wait("spare source closed", lambda: tab not in clients() and split()
             and (focused(a) or focused(b)))
        if focused(b):
            key("Alt_L", "h")

    def merge_back(previous, previous_document):
        control_title = title(b)
        original_title = title(a)
        nonce, document, (tab, token) = open_drag_document(previous_document)
        detached_at = time.monotonic()
        if tab == previous[0] or token == previous[1]:
            raise RuntimeError("detached identity reused across cycles")
        source, target = frame(tab), frame(a)
        caption = managed_caption or (fixture and args.mode == "caption")
        sx, sy = source[0] + (430 if caption else 150), source[1] + 21
        start_point = sx, sy
        multi = args.merge_source == "multi"
        print("merge source mode", "caption" if caption else args.merge_source)

        def source_alive():
            return (prop(tab, lifetime_key) == token
                    and prop(tab, "_NET_WM_PID") == [first.pid] and visible(tab))

        # Only the preflight modes interact with a spare before drag-back.
        if args.merge_source in ("single", "multi"):
            key("Control_L", "t")
            spare = wait("source spare tab", lambda: focused(tab) and (name := title(tab))
                         and name != nonce and name, samples=6)
            xtest.fake_input(x, X.MotionNotify, x=sx, y=sy)
            pointer_at(sx, sy, target=tab)
            xtest.fake_input(x, X.ButtonPress, 1)
            xtest.fake_input(x, X.ButtonRelease, 1, time=40)
            wait("source click selected merge document", lambda: focused(tab) and title(tab) == nonce,
                 samples=4)
            if not multi:
                key("Control_L", "Page_Down")
                wait("source spare selected", lambda: focused(tab) and title(tab) == spare)
                key("Control_L", "w")
            wait("source settled", lambda: focused(tab) and source_alive() and title(tab) == nonce,
                 samples=20)
        if not (same_clients() and focused(tab) and title(tab) == nonce
                and visible(a) and visible(b) and b"blank-A" in title(a)
                and prop(tab, lifetime_key) == token
                and frame(tab) == source and frame(a) == target and title(b) == control_title
                and sorted((source, target, frame(b))) == [(i * 640, 0, 640, 1080) for i in range(3)]):
            raise RuntimeError("merge source changed")
        tiles = sorted((a, b, tab), key=frame)
        if (fixture or managed_caption) and tiles != [a, b, tab]:
            raise RuntimeError("unexpected initial tile order")
        if managed_caption:
            def preserved(expected):
                return (same_clients() and source_alive() and focused(tab) and visible(a) and visible(b)
                        and prop(a, "_NET_WM_PID") == [first.pid] and prop(b, "_NET_WM_PID") == [second.pid]
                        and title(a) == original_title and title(b) == control_title and title(tab) == expected
                        and sorted(w.id for w in clients()) == sorted(w.id for w in tiles))

            thirds = [(i * 640, 0, 640, 1080) for i in range(3)]
            if not (preserved(nonce) and list(map(frame, tiles)) == thirds):
                raise RuntimeError("caption requires exact A/B/source tiles")
            control_bounds = raw(b)
            source_y = raw(tab)[1]
            held_count = None
            watched = {atom(name) for name in ("WM_STATE", "_NET_WM_STATE", "_NET_WM_NAME",
                                               "_NET_WM_PID", lifetime_key)}
            b.change_attributes(event_mask=X.FocusChangeMask | X.PropertyChangeMask)
            live_motion = False
        print("merge XID", tab.id, "source", source, "target", a.id, target, "control", b.id)
        root.change_attributes(event_mask=X.SubstructureNotifyMask)
        x.sync()
        for _ in range(x.pending_events()):
            x.next_event()
        xtest.fake_input(x, X.MotionNotify, x=sx, y=sy)
        pointer_at(sx, sy, target=tab)
        press, *initial = merge_start(args.merge_source, sx, sy)
        xtest.fake_input(x, **press)
        try:
            pointer_at(sx, sy, held=True)
            held_ms = round(1000 * (time.monotonic() - detached_at))
            # The control may be between these tiles. Cross below the tab
            # strips and only approach the original browser's strip from below.
            def move(motions):
                nonlocal sx, sy, live_motion
                for motion in motions:
                    xtest.fake_input(x, **motion)
                    sx, sy = motion["x"], motion["y"]
                pointer_at(sx, sy, held=True)
                elapsed = round(1000 * (time.monotonic() - detached_at))
                if managed_caption:
                    moving = frame(tab)
                    print("caption held source", moving)
                    if (not preserved(nonce) or frame(b) != thirds[1] or frame(a) != thirds[0]
                            or moving[2:] != (640, 1080)):
                        raise RuntimeError("caption clients changed while held")
                    live_motion |= moving[1] > 0
                print("merge held", sx, sy, "A frame", frame(a), "clients", [w.id for w in clients()])
                return elapsed

            leg_ms = None
            try:
                leg_ms = move(initial)
            finally:
                print("detached verification to held press ms", held_ms,
                      "first leg complete ms", leg_ms)
                if fixture:
                    verified_ms = round(1000 * (detached_at - fixture.released))
                    print("release sync to verified ms", verified_ms, "to press ms", verified_ms + held_ms)
            move(merge_motion(sx, sy, sx, 160, 16))
            # Chrome can provision a fourth tile during multi-tab extraction.
            move(merge_motion(sx, sy, frame(a)[0] + 210, 160, 64))
            live = frame(a)
            move(merge_motion(sx, sy, live[0] + 210, live[1] + 21, 24))
            if managed_caption:
                x.sync()
                held_count = x.pending_events()
        finally:
            xtest.fake_input(x, X.ButtonRelease, 1)
            x.sync()
            if managed_caption and held_count is None:
                merge_trace(tab)

        def merged():
            return original_pair() and title(b) == control_title and title(a) == nonce

        def original():
            return original_pair() and title(b) == control_title and b"blank-A" in title(a)

        def swapped(expected):
            return (preserved(expected) and list(map(frame, (tab, b, a))) == thirds
                    and root.query_pointer().mask == 0)

        def close_moved_source():
            # The verified swap leaves B/A in that order after closing the leftmost tile.
            key("Control_L", "w")
            wait("moved source closed, exact B/A split", lambda: same_clients()
                 and sorted(w.id for w in clients()) == sorted((a.id, b.id))
                 and tab not in root.query_tree().children and visible(a) and visible(b)
                 and title(a) == original_title and title(b) == control_title
                 and frame(b) == (0, 0, 960, 1080) and frame(a) == (960, 0, 960, 1080)
                 and (focused(a) or focused(b)), samples=4)
            if focused(b):
                key("Alt_L", "l")
            wait("focus surviving A", lambda: focused(a))
            key("Alt_L", "Shift_L", "h")
            wait("restored A/B after caption", lambda: original() and title(a) == original_title,
                 samples=4)

        def independent_move():
            outcome = fixture.outcome(tab, *start_point)
            root.change_attributes(event_mask=0)
            if outcome == "move":
                if not (same_clients() and source_alive() and focused(tab) and title(tab) == nonce
                        and b"blank-A" in title(a) and title(b) == control_title
                        and set(clients()) == set(tiles) and list(map(frame, tiles)) ==
                        [(i * 640, 0, 640, 1080) for i in range(3)]):
                    raise RuntimeError("move did not preserve source and static tiles")
                if args.mode == "late-press":
                    raise RuntimeError("late document-transfer control requested a move")
                print("independent result", args.mode, "native move, document stayed on source")
                return True
            if caption:
                raise RuntimeError("caption control did not request a move")
            # Prove transfer before the fixture changes focus or restores the split.
            wait("unassisted document transfer", lambda: same_clients() and set(clients()) == {a, b}
                 and title(a) == nonce and title(b) == control_title, samples=3)
            fixture.place([a, b], a)
            return False

        try:
            if fixture and independent_move():
                return
            if managed_caption:
                if not live_motion:
                    raise RuntimeError("no live source motion while held")
                wait("caption released, focused source/B/A", lambda: swapped(nonce), samples=4)
                # A stale active grab can survive a zero button mask. Prove delivery to the document.
                xtest.fake_input(x, X.MotionNotify, x=320, y=540)
                pointer_at(320, 540, target=tab)
                xtest.fake_input(x, X.ButtonPress, 1)
                xtest.fake_input(x, X.ButtonRelease, 1, time=40)
                pointer_at(320, 540)
                clicked = nonce.replace(document, document + b"-clicked", 1)
                wait("moved document received click", lambda: swapped(clicked), samples=3)
                key("r")
                wait("moved document received key", lambda: swapped(nonce), samples=3)
            else:
                if multi:
                    close_spare(tab, spare, source_alive, nonce, control_title, tiles)
                wait("merged tab focused on original A, split restored", merged, samples=4)
        except RuntimeError:
            for w in clients():
                try:
                    print("merge client", w.id, frame(w), "focused", focused(w),
                          "merged title", title(w) == nonce, "A title", b"blank-A" in title(w))
                except (error.BadWindow, error.BadDrawable):
                    print("vanished merge client", w.id)
            raise
        finally:
            if not fixture:
                observed = merge_trace(tab)
        if managed_caption:
            verify_caption_trace(observed, held_count, atom("_NET_WM_MOVERESIZE"), tiles,
                                 start_point, control_bounds, watched, source_y)
            close_moved_source()
            return
        key("Control_L", "Page_Up")
        wait("original tab beside merged tab", original, samples=3)
        key("Control_L", "Page_Down")
        wait("merged document title round trip", merged, samples=3)
        key("Control_L", "w")
        wait("merged tab closed, original pair intact", original, samples=3)
        if fixture:
            print("independent result", args.mode, "document transferred and verified")

    def tabs():
        key("Control_L", "t")
        wait("new tab", lambda: focused(a) and (name := title(a)) and b"blank-A" not in name)
        key("Control_L", "w")
        wait("original tab", lambda: focused(a) and b"blank-A" in title(a))

    tabs()
    _, first_document, closed = open_drag_document()
    key("Control_L", "w")
    if fixture:
        wait("first source destroyed", lambda: closed[0] not in root.query_tree().children)
        fixture.place([a, b], a)
    wait("detached window closed", lambda: original_pair() and b"blank-A" in title(a))
    merge_back(closed, first_document)
    if fixture:
        return
    key("Control_L", "o")
    dialog = wait("file chooser", lambda: split() and discover(
        lambda w: prop(w, "WM_TRANSIENT_FOR") == [a.id] and focused(w)))
    print("dialog frame", frame(dialog))
    key("Escape")
    wait("dismiss", lambda: dialog not in clients() and focused(a))
    # Signal only our unreaped Popen child, never an X property-derived PID.
    try:
        first.send_signal(signal.SIGSTOP)
        wait("A stopped", lambda: "\nState:\tT" in Path(f"/proc/{first.pid}/status").read_text())
        key("Alt_L", "l")
        wait("focus B during stall", lambda: focused(b))
    finally:
        first.send_signal(signal.SIGCONT)
    targets = {"A": (a.id, first.pid, marker), "B": (b.id, second.pid, control)}
    key("Alt_L", "Shift_L", "2")
    wait_for_workspace("move B", lambda: same_clients() and focused(a) and frame(a) == full
                       and visible(b, False), wal, daemon, targets, diagnostic=diagnostic)
    key("Alt_L", "2")
    wait_for_workspace("remap B", lambda: same_clients() and focused(b) and frame(b) == full
                       and visible(a, False), wal, daemon, targets, diagnostic=diagnostic)
    key("Alt_L", "1")
    wait_for_workspace("remap A", lambda: same_clients() and focused(a) and frame(a) == full
                       and visible(b, False), wal, daemon, targets, diagnostic=diagnostic)
    tabs()
    key("Alt_L", "2")
    # /proc field 22, counting from the state after the parenthesized command.
    birth = int(Path(f"/proc/{first.pid}/stat").read_text().rsplit(")", 1)[1].split()[19])

    def journaled():
        if not (focused(b) and visible(a, False) and frame(a) == frame(b) == full
                and same_clients()):
            return False
        try:
            doc = json.loads(wal.read_text())
        except FileNotFoundError:
            return False
        entries = doc["entries"]
        return (doc["daemon_pid"] == daemon.pid and len(entries) == 1
                and entries[0]["handle"] == a.id and entries[0]["pid"] == first.pid
                and entries[0]["process_start_time"] == birth
                and entries[0]["hide_method"] == {"X11UnmapMarked": marker})

    wait("A hidden and journaled", journaled)
    baseline = raw(b)
    b.change_attributes(event_mask=X.StructureNotifyMask | X.PropertyChangeMask)
    x.sync()
    daemon.kill()
    if daemon.wait(timeout=3) != -signal.SIGKILL:
        raise RuntimeError("daemon was not killed")
    wait("watchdog restore", lambda: not wal.exists() and visible(a) and visible(b)
         and first.poll() is None and second.poll() is None
         and same_clients() and frame(a) == frame(b) == full)
    while x.pending_events():
        event = x.next_event()
        if (event.type == X.UnmapNotify
                or (event.type == X.PropertyNotify and event.atom in
                    (atom("WM_STATE"), atom("_NET_WM_STATE")))
                or (event.type == X.ConfigureNotify and
                    (event.x, event.y, event.width, event.height) != baseline)):
            raise RuntimeError("visible control disturbed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("browser", choices=("firefox", "chromium"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("daemon", type=Path)
    parser.add_argument("--diagnostic-cli", type=Path,
                        help="matching aerospace binary for bounded workspace failure traces")
    parser.add_argument("--require-renderer-sandbox", action="store_true",
                        help="require Chromium renderer isolation in a private PID namespace")
    scenario = parser.add_mutually_exclusive_group()
    scenario.add_argument("--adoption-only", action="store_true")
    scenario.add_argument("--caption-swap", action="store_true")
    scenario.add_argument("--merge-source", default="single", choices=tuple(MERGE_DELAYS))
    options = parser.parse_args()
    if options.caption_swap:
        if options.browser != "chromium":
            parser.error("caption swap requires Chromium")
        options.merge_source = "late-press"
    if options.merge_source == "direct-short" and options.browser != "chromium":
        parser.error("direct-short requires Chromium animation scaling")
    if options.require_renderer_sandbox and options.browser != "chromium":
        parser.error("renderer sandbox check requires Chromium")
    options.binary = options.binary.absolute()
    options.daemon = options.daemon.absolute()
    if options.diagnostic_cli:
        options.diagnostic_cli = options.diagnostic_cli.absolute()
    if not os.getuid():
        parser.error("requires a non-root account")
    with tempfile.TemporaryDirectory() as directory, ExitStack() as resources:
        base = Path(directory)
        exercise(resources, options, base, isolate(resources, base))
