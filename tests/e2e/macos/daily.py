"""Everyday commands on an empty, disposable, foreground Aqua desktop."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import traceback

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from desktop import at_corner, close, near, wait
from macos.launch import AquaDaemon


CONFIG = """config-version = 2
auto-reload-config = false
persistent-workspaces = ['1', '2', '3']
default-root-container-orientation = 'horizontal'
accordion-padding = 32
[mode.main.binding]
cmd-h = []
alt-shift-s = 'mode service'
[mode.service.binding]
esc = 'mode main'
[gaps]
inner.horizontal = 8
inner.vertical = 8
outer.left = 8
outer.right = 8
outer.top = 8
outer.bottom = 8
"""


def require(condition, message):
    if not condition:
        raise AssertionError(message)


cancelled = False


def cancel(signum, frame):
    # Defer cancellation until the next checkpoint. In particular, do not
    # interrupt a launch between creating the process and registering cleanup.
    global cancelled
    cancelled = True


def daemon_stopped(daemon):
    result = subprocess.run(["/bin/ps", "-p", str(daemon.pid), "-o", "state="],
                            capture_output=True, text=True, check=True, timeout=2)
    return result.stdout.strip().startswith("T")


def foreground():
    if cancelled:
        raise InterruptedError("daily validation cancelled")
    if (sys.platform != "darwin" or os.environ.get("AEROGRID_DISPOSABLE_AQUA") != "1"
            or os.stat("/dev/console").st_uid != os.getuid()):
        raise RuntimeError("requires foreground disposable Aqua login")


def partition(area, columns, rows, gap=8):
    x, y, width, height = area
    # Split the full span first, then take half the inner gap from each
    # adjacent edge. macOS reserves one extra point at the bottom (TDD §3.3).
    def spans(origin, length, count):
        step, remainder = divmod(length - 16, count)
        for i in range(count):
            start = origin + 8 + i * step + min(i, remainder)
            before = gap // 2 if i else 0
            after = gap // 2 if i + 1 < count else 0
            yield start + before, step + int(i < remainder) - before - after

    return [[left, top, w, h] for left, w in spans(x, width, columns)
            for top, h in spans(y, height - 1, rows)]


class Session:
    def __init__(self, work, binary, fixture):
        self.work, self.binary, self.fixture = work, binary, fixture
        self.cfg = work / "aerogrid.toml"
        self.wal = work / "recovery.json"
        self.children = []
        self.reports = {}
        self.ids = {}
        self.frames = {}
        self.records = {}
        self.snapshots = {}

    def cli(self, *args, status=0):
        foreground()
        p = subprocess.run([self.binary / "aerogrid", *map(str, args)],
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=5)
        require(p.returncode == status, f"{args} exited {p.returncode}: {p.stderr.strip()}")
        return p.stdout.strip()

    def start(self):
        foreground()
        subprocess.run([self.fixture, "--empty-desktop"], check=True, timeout=5)
        rivals = subprocess.run(["pgrep", "-u", str(os.getuid()), "-ix",
                                 "AeroSpace|AeroSpaceRS|aerospaced|aerospaced-watchdog|AeroGridDaemon|aerogrid-daemon|aerogrid-watchdog|"
                                 "Amethyst|yabai|AeroGridFixture"], timeout=3)
        require(rivals.returncode == 1, "competing manager or stale test process")
        self.cfg.write_text(CONFIG)
        sock = self.work / "s.sock"
        os.environ["AEROGRID_SOCKET"] = str(sock)
        require(len(os.fsencode(sock)) <= 103, "Darwin socket path too long")
        foreground()
        daemon = AquaDaemon([self.binary / "AeroGridDaemon", "--config-path", self.cfg,
                             "--socket", sock, "--wal-path", self.wal, "--backend", "macos",
                             "--no-ax-prompt"], self.work)
        self.children.append(daemon)
        wait("private server PID", lambda: sock.exists() and daemon.peer() == daemon.pid,
             self.children)
        require(self.cli("config", "--config-path") == str(self.cfg), "wrong config")
        require(self.cli("list-windows", "--all", "--count") == "0", "desktop not empty")
        self.cli("workspace", "1")
        self.add_pair()
        self.tiles(2, 1)

    def add_pair(self):
        foreground()
        report = self.work / f"frames{len(self.reports)}.json"
        proc = subprocess.Popen([self.fixture, report])
        self.children.append(proc)
        self.reports[proc] = report

        def adopted():
            data = json.loads(report.read_text())
            native = {w["id"] for w in data["windows"] if w["pid"] == proc.pid}
            rows = self.cli("list-windows", "--workspace", "1", "--pid", proc.pid, "--format",
                            "%{window-id-native}|%{window-id}").splitlines()
            mapping = dict(tuple(map(int, row.split("|"))) for row in rows)
            if len(native) == 2 and native == mapping.keys():
                self.ids.update(mapping)
                self.area = data["area"]
                return True
            return False

        wait("adopted both native IDs for fixture PID", adopted, self.children, 8)
        return proc

    def observe(self, label, predicate, excluded=()):
        # A successful command alone cannot prove native convergence.
        previous = {p: json.loads(path.read_text())["seq"] for p, path in self.reports.items()}
        consecutive = 0

        def probe():
            nonlocal consecutive
            foreground()
            frames, keys, areas, records = {}, [], set(), {}
            for p, path in self.reports.items():
                d = json.loads(path.read_text())
                if d["seq"] <= previous[p]:
                    return False
                self.snapshots[p] = d
                areas.add(tuple(d["area"]))
                for w in d["windows"]:
                    require(w["pid"] == p.pid, "fixture PID mismatch")
                    records[w["id"]] = w
                    if w["key"]:
                        keys.append(w["id"])
                    if not w["minimized"]:
                        frames[w["id"]] = w["frame"]
                previous[p] = d["seq"]
            if len(areas) != 1:
                consecutive = 0
                return False
            area = list(areas.pop())
            if area != self.area:
                consecutive = 0
                self.area = area
            self.frames = frames
            self.keys = keys
            self.records = records
            visible = set(self.ids) - set(excluded)
            consecutive = consecutive + 1 if frames.keys() == visible and predicate() else 0
            return consecutive >= 2
        try:
            wait(label, probe, self.children, 4)
            with (self.work / "observations.jsonl").open("a") as out:
                print(json.dumps({"check": label, "area": self.area, "frames": self.frames,
                                  "key": self.keys}), file=out)
        except TimeoutError as error:
            raise AssertionError(f"{label}: {self.frames}, key={self.keys}") from error

    def tiles(self, columns, rows, gap=8):
        def matches():
            expected = partition(self.area, columns, rows, gap)
            frames = sorted(self.frames.values())
            if len(frames) != len(expected) or not all(map(near, frames, expected)):
                return False
            for i, (x, y, w, h) in enumerate(frames):
                if i % rows and y - sum(frames[i-1][1::2]) != gap:
                    return False
                if i >= rows and x - sum(frames[i-rows][::2]) != gap:
                    return False
            return True
        self.observe(f"{columns}x{rows} tiles with {gap}-point gaps", matches)
        return sorted(self.frames, key=self.frames.get)

    def focus(self, native, direction=None):
        self.cli("focus", *([direction] if direction else ["--window-id", self.ids[native]]))
        self.observe(f"native and CLI focus {direction or native}", lambda:
                     self.keys == [native] and self.cli("list-windows", "--focused", "--format",
                                                        "%{window-id-native}") == str(native))

    def layouts(self):
        def accordion():
            x, y, w, h = partition(self.area, 1, 1)[0]
            if layout == "h_accordion":
                expected = [[x, y, w-32, h], [x+32, y, w-32, h]]
            else:
                expected = [[x, y, w, h-32], [x, y+32, w, h-32]]
            return all(map(near, sorted(self.frames.values()), expected))

        for layout in ("h_accordion", "v_accordion"):
            self.cli("layout", layout)
            self.observe(layout, accordion)
        self.cli("layout", "v_tiles")
        self.tiles(1, 2)
        self.cli("layout", "h_tiles")
        self.tiles(2, 1)

    def navigation(self):
        left, right = self.tiles(2, 1)
        self.focus(left)
        self.focus(right, "right")
        self.focus(left, "left")
        self.cli("swap", "right")
        require(self.tiles(2, 1) == [right, left], "swap did not reverse IDs")
        self.cli("move", "--window-id", self.ids[left], "left")
        require(self.tiles(2, 1) == [left, right], "move did not restore IDs")
        self.cli("layout", "v_tiles")
        top, bottom = self.tiles(1, 2)
        self.focus(top)
        self.focus(bottom, "down")
        self.focus(top, "up")

    def grid(self):
        originals = self.ids.copy()
        extra = self.add_pair()
        self.cli("balance-sizes")
        a, b, c, d = self.tiles(4, 1)
        self.cli("join-with", "--window-id", self.ids[a], "right")
        self.cli("join-with", "--window-id", self.ids[c], "right")
        self.cli("balance-sizes")
        require(self.tiles(2, 2) == [a, b, c, d], "wrong grid order")
        self.grid_gaps(a, b, c, d)
        # Crossing into a column descends to its most recently focused leaf.
        self.focus(d)
        self.focus(a)
        self.focus(b, "down")
        self.focus(d, "right")
        self.focus(c, "up")
        self.focus(b, "left")
        self.cli("flatten-workspace-tree")
        self.cli("layout", "--root", "h_tiles")
        self.cli("balance-sizes")
        self.tiles(4, 1)
        close(extra)
        self.children.remove(extra)
        del self.reports[extra]
        self.ids = originals
        self.tiles(2, 1)
        require(self.cli("list-windows", "--all", "--count") == "2", "stale closed windows")

    def grid_gaps(self, a, b, c, d):
        # Keep the same four native IDs through every live reload. Compare all
        # shared edges directly, independently of the layout partition helper.
        original_area, original_frames = self.area, self.frames.copy()
        keys = ("inner.horizontal", "inner.vertical", "outer.left", "outer.top",
                "outer.right", "outer.bottom")
        for gaps in ((24, 16, 12, 14, 18, 20), (0, 0, 8, 8, 8, 8),
                     (0, 0, 0, 0, 0, 0), (8, 8, 8, 8, 8, 8)):
            config = CONFIG
            for key, value in zip(keys, gaps):
                config = config.replace(f"{key} = 8", f"{key} = {value}")
            self.cfg.write_text(config)
            self.cli("reload-config", "--no-gui")

            def matches():
                horizontal, vertical, left, top, right, bottom = gaps
                x, y, width, height = self.area
                for first, second in ((a, c), (b, d)):
                    l, r = self.frames[first], self.frames[second]
                    if (l[0] - x, r[0] - sum(l[::2]), x + width - sum(r[::2])) != (
                            left, horizontal, right):
                        return False
                # macOS reserves one bottom point independently of outer.bottom.
                for first, second in ((a, b), (c, d)):
                    u, v = self.frames[first], self.frames[second]
                    if (u[1] - y, v[1] - sum(u[1::2]), y + height - 1 - sum(v[1::2])) != (
                            top, vertical, bottom):
                        return False
                return (self.frames[a][::2] == self.frames[b][::2]
                        and self.frames[c][::2] == self.frames[d][::2]
                        and self.frames[a][1::2] == self.frames[c][1::2]
                        and self.frames[b][1::2] == self.frames[d][1::2])

            self.observe(f"exact grid gaps {gaps}", matches)
        require(self.tiles(2, 2) == [a, b, c, d], "gap reload changed grid order")
        if self.area == original_area:
            require(self.frames == original_frames, "restoring gaps changed the original grid")

    def mixed_columns(self):
        self.add_pair()
        self.cli("balance-sizes")
        a, b, c, d = self.tiles(4, 1)
        for wid in (a, c):
            self.cli("join-with", "--window-id", self.ids[wid], "right")
        self.cli("balance-sizes")
        require(self.tiles(2, 2) == [a, b, c, d], "wrong starting grid")

        def mixed():
            x, y, w, h = partition(self.area, 2, 1)[0]
            expected = [[x, y, w, h-32], [x, y+32, w, h-32]] + partition(self.area, 2, 2)[2:]
            return all(near(self.frames[n], f) for n, f in zip((a, b, c, d), expected))

        self.cli("layout", "--window-id", self.ids[a], "v_accordion")
        self.observe("left accordion beside two right tiles", mixed)
        self.focus(a)
        self.focus(b, "down")
        self.observe("sibling tiles preserved after accordion focus", mixed)
        self.cli("layout", "--window-id", self.ids[b], "v_tiles")
        require(self.tiles(2, 2) == [a, b, c, d], "lost grid after accordion")

    def nested_cells(self):
        self.add_pair()
        self.add_pair()
        self.cli("balance-sizes")
        a, b, c, d, e, f = self.tiles(6, 1)
        # Two columns, each with a two-window top cell and a single lower leaf.
        for top, extra in ((a, c), (d, f)):
            self.cli("join-with", "--window-id", self.ids[top], "right")
            self.focus(top)
            self.cli("join-with", "--window-id", self.ids[extra], "left")
            self.cli("join-with", "--window-id", self.ids[top], "down")
        self.cli("balance-sizes")

        def cells(overlap):
            tl, bl, tr, br = partition(self.area, 2, 2)
            for index, (x, y, w, h) in enumerate((tl, tr)):
                if index == 0 and overlap:
                    pair = [[x, y, w-32, h], [x+32, y, w-32, h]]
                else:
                    half = (w + 1) // 2
                    pair = [[x, y, half-4, h], [x+half+4, y, w-half-4, h]]
                ids = (a, c) if index == 0 else (d, f)
                if not all(near(self.frames[n], rect) for n, rect in zip(ids, pair)):
                    return False
            return near(self.frames[b], bl) and near(self.frames[e], br)

        self.observe("six windows in four cells", lambda: cells(False))
        self.cli("layout", "--window-id", self.ids[a], "h_accordion")
        self.observe("top-left overlapping pair only", lambda: cells(True))
        self.focus(a)
        self.focus(c, "right")
        self.observe("all other cells preserved", lambda: cells(True))
        self.cli("layout", "--window-id", self.ids[c], "h_tiles")
        self.observe("top-left pair tiled again", lambda: cells(False))

    def resize(self):
        for axis, columns, rows, layout in [(0, 2, 1, "h_tiles"), (1, 1, 2, "v_tiles")]:
            self.cli("layout", layout)
            first, second = self.tiles(columns, rows)
            expected = {k: v.copy() for k, v in self.frames.items()}
            expected[first][axis+2] += 64
            expected[second][axis] += 64
            expected[second][axis+2] -= 64
            self.cli("resize", "--window-id", self.ids[first], ("width", "height")[axis], "+64")
            self.observe("resize by 64", lambda: all(near(self.frames[k], v) for k, v in expected.items()))
            self.cli("balance-sizes")
            self.tiles(columns, rows)

    def presentation(self):
        first, other = self.tiles(2, 1)
        self.cli("fullscreen", "--window-id", self.ids[first], "on")
        self.observe("WM fullscreen", lambda: near(self.frames[first], partition(self.area, 1, 1)[0]))
        self.cli("fullscreen", "--window-id", self.ids[first], "off")
        self.tiles(2, 1)
        self.cli("layout", "--window-id", self.ids[first], "floating")
        self.observe("floating and sibling expansion", lambda:
                     near(self.frames[other], partition(self.area, 1, 1)[0]) and
                     f"{first}|floating" in self.cli("list-windows", "--all", "--format",
                                                     "%{window-id-native}|%{window-layout}").splitlines())
        self.cli("layout", "--window-id", self.ids[first], "tiling")
        self.tiles(2, 1)

    def configuration(self):
        self.cli("trigger-binding", "--mode", "main", "alt-shift-s")
        require(self.cli("list-modes", "--current") == "service", "mode entry failed")
        self.cli("trigger-binding", "--mode", "service", "esc")
        require(self.cli("list-modes", "--current") == "main", "mode exit failed")
        self.cli("trigger-binding", "--mode", "main", "cmd-h")
        self.tiles(2, 1)
        self.cfg.write_text(CONFIG.replace("inner.horizontal = 8", "inner.horizontal = 24"))
        self.cli("reload-config", "--no-gui")
        self.tiles(2, 1, 24)
        self.cfg.write_text("config-version = [")
        self.cli("reload-config", "--no-gui", status=2)
        self.tiles(2, 1, 24)
        self.cfg.write_text(CONFIG)
        self.cli("reload-config", "--no-gui")
        self.tiles(2, 1)

    def workspaces(self):
        before = self.frames.copy()
        for _ in range(3):
            self.cli("workspace", "2")
            require(self.cli("list-workspaces", "--focused", "--format", "%{workspace}") == "2",
                    "wrong focused workspace")
            require(self.cli("list-windows", "--workspace", "2", "--count") == "0", "not empty")
            self.observe("empty desktop", lambda: all(
                x + w <= self.area[0] + 1 or x >= self.area[0] + self.area[2] - 1
                for x, y, w, h in self.frames.values()))
            self.cli("workspace-back-and-forth")
            self.observe("workspace round trip", lambda: self.frames == before)
        windows = self.cli("list-workspaces", "--all", "--format", "%{workspace}").splitlines()
        require({"1", "2", "3"} <= set(windows), "lost persistent workspaces")

    def transfer(self):
        moved, left = self.tiles(2, 1)
        for name, visible, hidden in [("2", moved, left), ("1", left, moved)]:
            if name == "2":
                self.cli("move-node-to-workspace", "--window-id", self.ids[moved],
                         "--focus-follows-window", name)
            else:
                self.cli("workspace", name)
            require(self.cli("list-windows", "--workspace", name, "--format",
                             "%{window-id-native}") == str(visible), "wrong desktop membership")
            self.observe(f"workspace {name} visible owner", lambda:
                         near(self.frames[visible], partition(self.area, 1, 1)[0]) and
                         (self.frames[hidden][0] >= self.area[0]+self.area[2]-1 or
                          self.frames[hidden][0]+self.frames[hidden][2] <= self.area[0]+1))
        self.cli("move-node-to-workspace", "--window-id", self.ids[moved], "1")
        self.tiles(2, 1)

    def minimize(self):
        target, other = self.tiles(2, 1)
        self.cli("macos-native-minimize", "--window-id", self.ids[target])
        self.observe("native minimize and reflow", lambda:
                     self.records[target]["miniaturized"] and
                     near(self.frames[other], partition(self.area, 1, 1)[0]), [target])
        Path(str(next(iter(self.reports.values()))) + ".restore").touch()
        self.tiles(2, 1)
        require(not self.records[target]["miniaturized"], "restore failed")

    def close_window(self):
        target, other = self.tiles(2, 1)
        self.cli("close", "--window-id", self.ids[target])
        self.observe("native close and reflow", lambda:
                     not self.records[target]["visible"] and
                     not self.records[target]["miniaturized"] and
                     near(self.frames[other], partition(self.area, 1, 1)[0]) and
                     self.cli("list-windows", "--all", "--format",
                              "%{window-id-native}") == str(other), [target])

    def graceful(self):
        before = self.frames.copy()
        self.cli("workspace", "2")
        self.observe("parked before shutdown", lambda: self.wal.exists() and all(
            x + w <= self.area[0] + 1 or x >= self.area[0] + self.area[2] - 1
            for x, y, w, h in self.frames.values()))
        manager = self.children[0]
        manager.terminate()
        require(manager.wait(12) == 0, "graceful exit failed")
        self.children.remove(manager)
        self.observe("restored on shutdown", lambda: self.frames == before and not self.wal.exists())

    def parking(self):
        self.cli("workspace", "2")

        def matches():
            journal = json.loads(self.wal.read_text())
            entries = {e["handle"]: e for e in journal["entries"]}
            if entries.keys() == self.ids.keys():
                (self.work / "parking.json").write_text(json.dumps({
                    "positions": {k: v["parked_corner_pos"] for k, v in entries.items()},
                    "observed": self.frames, "area": self.area}))
            return entries.keys() == self.ids.keys() and all(
                at_corner(rect, self.area, entries[n]["parked_corner_pos"], self.records[n]["titleBar"])
                for n, rect in self.frames.items())
        self.observe("strict journaled corner", matches)

    def shutdown(self):
        failures = []
        for p in reversed(self.children):
            try:
                premature = p.poll() is not None
                close(p)
                if premature or (isinstance(p, AquaDaemon) and p.returncode != 0):
                    failures.append(f"{p.args[0]} exited {p.returncode}")
            except Exception as error:
                failures.append(str(error))
        require(not failures, f"unclean shutdown: {failures}")
        foreground()
        wait("clean shutdown", lambda: not self.wal.exists() and subprocess.run(
            ["pgrep", "-u", str(os.getuid()), "-ix", "AeroGridDaemon|aerogrid-watchdog|AeroGridFixture"],
            stdout=subprocess.DEVNULL, timeout=2).returncode == 1, [], 12)


def main(work, binary, fixture):
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    failures = []
    for scenario in (Session.layouts, Session.navigation, Session.resize, Session.presentation,
                     Session.grid, Session.mixed_columns, Session.nested_cells,
                     Session.configuration, Session.workspaces, Session.transfer,
                     Session.minimize, Session.close_window, Session.graceful, Session.parking):
        name = scenario.__name__
        print(f"RUN {name}", flush=True)
        folder = work / name
        folder.mkdir(mode=0o700)
        session = Session(folder, binary, fixture)
        try:
            session.start()
            scenario(session)
        except AssertionError:
            failures.append(name)
            traceback.print_exc()
        finally:
            session.shutdown()
        if name not in failures:
            print(f"PASS group {name}", flush=True)
    require(not failures, f"failed groups: {failures}")


if __name__ == "__main__":
    main(*(Path(arg).resolve() for arg in sys.argv[1:]))
