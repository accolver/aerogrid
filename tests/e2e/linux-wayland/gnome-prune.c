// Only the private daemon loads this. Block its serialized disk writer, not
// the IPC reply or Shell, at the first armed recovery.json rename.
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static pid_t daemon_pid;

__attribute__((constructor)) static void isolate(void) {
    daemon_pid = getpid();
    unsetenv("LD_PRELOAD");
}

int rename(const char *src, const char *dst) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts))
        _exit(120);
    const char *wal = getenv("AG_TEST_WAL");
    if (getpid() == daemon_pid && wal && !strcmp(dst, wal) &&
        access(getenv("AG_TEST_ARM"), F_OK) == 0) {
        FILE *out = fopen(getenv("AG_TEST_CUT"), "wx");
        if (!out || fprintf(out, "%lld\n%s\n", (long long)ts.tv_sec * 1000000 +
                            ts.tv_nsec / 1000, src) < 0 || fclose(out))
            _exit(121);
        // Never publish, even on timeout or interruption.
        poll(NULL, 0, 20000);
        _exit(122);
    }
    return renameat(AT_FDCWD, src, AT_FDCWD, dst);
}
