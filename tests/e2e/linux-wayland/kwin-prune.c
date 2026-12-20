// Disposable daemon only. Let the real writer finish and close its temporary
// file, then expose its pathname and stop immediately before atomic replacement.
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static pid_t daemon_pid;

__attribute__((constructor)) static void isolate(void) {
    daemon_pid = getpid();
    unsetenv("LD_PRELOAD");
}

int rename(const char *src, const char *dst) {
    const char *wal = getenv("AG_TEST_WAL");
    if (getpid() == daemon_pid && wal && !strcmp(dst, wal)) {
        char gate[4096], pending[4096];
        snprintf(gate, sizeof gate, "%s.arm", wal);
        snprintf(pending, sizeof pending, "%s.pending", wal);
        int fd = open(gate, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (fd >= 0) {
            if (symlink(src, pending) != 0)
                _exit(120);
            // No FIFO writer. Timeout, interruption or any wake is a failed test.
            struct pollfd barrier = {.fd = fd, .events = POLLIN};
            poll(&barrier, 1, 20000);
            _exit(121);
        }
    }
    return renameat(AT_FDCWD, src, AT_FDCWD, dst);
}
