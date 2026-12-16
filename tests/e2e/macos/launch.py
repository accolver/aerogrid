"""Launch the signed app with its own Accessibility identity from an SSH session."""
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import time

# Darwin sys/event.h and sys/un.h. Python does not export these constants.
NOTE_EXITSTATUS = 0x04000000
LOCAL_PEERPID = 0x002


class AquaDaemon:
    def __init__(self, args, work):
        self.args = [str(Path(args[0]).resolve(strict=True)), *args[1:]]
        self.returncode = None
        self.events = select.kqueue()
        self.socket = os.environ["AEROSPACE_SOCKET"]
        app = Path(self.args[0]).parents[2]
        log = work / "daemon.log"
        extra = []
        if os.environ.get("AEROGRID_EXPERIMENTAL_MINIMIZE") == "1":
            extra = ["--env", "AEROGRID_EXPERIMENTAL_MINIMIZE=1"]
        if os.environ.get("AEROGRID_EXPERIMENTAL_RESIZE_PARK") == "1":
            extra.extend(["--env", "AEROGRID_EXPERIMENTAL_RESIZE_PARK=1"])
        try:
            subprocess.run(["/usr/bin/open", "-g", "-n", *extra, "--stderr", log, "--stdout",
                            work / "daemon.out", app, "--args", *args[1:]], check=True, timeout=10)
            self.pid = self.discover(log)
            # LaunchServices owns the child. Get the real wait status from the kernel.
            event = select.kevent(self.pid, filter=select.KQ_FILTER_PROC,
                                  flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                                  fflags=select.KQ_NOTE_EXIT | NOTE_EXITSTATUS)
            self.events.control([event], 0, 0)
        except BaseException:
            self.events.close()
            self.abort_startup()
            raise

    def candidates(self):
        result = subprocess.run(
            ["/usr/bin/pgrep", "-u", str(os.getuid()), "-x", Path(self.args[0]).name],
            text=True, stdout=subprocess.PIPE, timeout=2, check=False)
        return [int(pid) for pid in result.stdout.split() if int(pid) > 1]

    def abort_startup(self):
        # No IPC or kernel event may exist yet. Only target this trial's unique
        # argv, even if LaunchServices added extra arguments before our flags.
        for pid in self.candidates():
            if self.matches(pid, cleanup=True):
                os.kill(pid, signal.SIGTERM)
                deadline = time.monotonic() + 3
                while self.matches(pid, cleanup=True):
                    if time.monotonic() >= deadline:
                        os.kill(pid, signal.SIGKILL)
                        break
                    time.sleep(0.05)

    def discover(self, log):
        deadline = time.monotonic() + 10
        while True:
            matches = [pid for pid in self.candidates() if self.matches(pid)]
            if len(matches) == 1:
                return matches[0]
            if matches or time.monotonic() >= deadline:
                raise RuntimeError(f"cannot identify unique daemon, see {log}")
            time.sleep(0.05)

    def peer(self):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(2)
            client.connect(self.socket)
            return client.getsockopt(0, LOCAL_PEERPID)

    def matches(self, pid, cleanup=False):
        result = subprocess.run(
            ["/bin/ps", "-ww", "-p", str(pid), "-o", "command="],
            text=True, stdout=subprocess.PIPE, timeout=2, check=False)
        command = result.stdout.strip()
        if result.returncode or not command.startswith(self.args[0] + " "):
            return False
        flags = " " + " ".join(map(str, self.args[1:]))
        return command.endswith(flags) if cleanup else command == self.args[0] + flags

    def poll(self, timeout=0):
        if self.returncode is None:
            events = self.events.control(None, 1, timeout)
            if events:
                event = events[0]
                self.events.close()
                if (event.ident != self.pid or event.flags & select.KQ_EV_ERROR
                        or not event.fflags & select.KQ_NOTE_EXIT
                        or not event.fflags & NOTE_EXITSTATUS):
                    raise RuntimeError("missing kernel exit status")
                self.returncode = os.waitstatus_to_exitcode(event.data)
        return self.returncode

    def wait(self, timeout):
        if self.poll(timeout) is None:
            raise subprocess.TimeoutExpired(self.args, timeout)
        return self.returncode

    def send(self, sig):
        if not self.matches(self.pid) or self.poll() is not None:
            raise RuntimeError("daemon already exited")
        os.kill(self.pid, sig)

    def terminate(self):
        self.send(signal.SIGTERM)

    def kill(self):
        self.send(signal.SIGKILL)
