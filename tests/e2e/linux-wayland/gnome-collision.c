// Only loaded into the private GNOME daemon. DiskWalWriter serializes
// recovery.json renames, including late writes and reconnect pruning.
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static pid_t owner;
static char wal[PATH_MAX], prefix[PATH_MAX], arm[PATH_MAX];
static int delay_first;

__attribute__((constructor)) static void isolate(void) {
    owner = getpid();
    const char *dir = getenv("XDG_RUNTIME_DIR");
    if (!dir || dir[0] != '/' || unsetenv("LD_PRELOAD") ||
        (unsigned)snprintf(wal, PATH_MAX, "%s/recovery.json", dir) >= PATH_MAX ||
        (unsigned)snprintf(prefix, PATH_MAX, "%s/.recovery.json.tmp.%d.", dir, owner) >= PATH_MAX ||
        (unsigned)snprintf(arm, PATH_MAX, "%s/collision.arm", dir) >= PATH_MAX)
        _exit(120);
    const char *delay = getenv("AEROGRID_GNOME_WAL_DELAY");
    delay_first = delay && !strcmp(delay, "1");
}

int rename(const char *src, const char *dst) {
    if (getpid() == owner && !strcmp(dst, wal)) {
        int saved = errno;
        size_t n = strlen(prefix);
        if (strncmp(src, prefix, n) || !src[n] ||
            src[n + strspn(src + n, "0123456789")])
            _exit(121);
        unsigned long long temp = strtoull(src + n, NULL, 10);
        if (!temp || temp >= UINT64_MAX)
            _exit(122);
        if (delay_first) {
            // Inject disk latency across the 50 ms deadline, independent
            // of Shell's 100 ms sample timer. Verify the verdict separately.
            delay_first = 0;
            struct timespec latency = {.tv_nsec = 80000000};
            int error;
            do {
                error = clock_nanosleep(CLOCK_MONOTONIC, 0, &latency, &latency);
            } while (error == EINTR);
            if (error)
                _exit(123);
        }
        // Consume once, while the prune still holds the publication lock.
        // The following exclusive create must fail in the real writer.
        if (!unlink(arm)) {
            char next[PATH_MAX];
            if ((unsigned)snprintf(next, PATH_MAX, "%s%llu", prefix, temp + 1) >= PATH_MAX)
                _exit(124);
            int fd = open(next, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
            if (fd < 0 || write(fd, "reserved", 8) != 8 || close(fd))
                _exit(125);
            fprintf(stderr, "GNOME WAL prune temp=%llu reserved=%llu\n", temp, temp + 1);
        } else if (errno != ENOENT) {
            _exit(126);
        }
        errno = saved;
    }
    return renameat(AT_FDCWD, src, AT_FDCWD, dst);
}
