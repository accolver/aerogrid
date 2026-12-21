// Private Xvfb daemon only. Hold one real publication before rename (#50)
// or after rename but before the writer can acknowledge it (#200).
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static pid_t owner;

__attribute__((constructor)) static void isolate(void) {
    owner = getpid();
    if (unsetenv("LD_PRELOAD"))
        _exit(120);
}

static void barrier(void) {
    const char *cut = getenv("AG_TEST_CUT");
    if (renameat(AT_FDCWD, getenv("AG_TEST_ARM"), AT_FDCWD, cut))
        _exit(121);
    for (int i = 0; i < 3000; ++i) {
        if (access(cut, F_OK) && errno == ENOENT)
            return;
        if (poll(NULL, 0, 1) < 0 && errno != EINTR)
            _exit(122);
    }
    _exit(123);
}

int rename(const char *src, const char *dst) {
    const char *wal = getenv("AG_TEST_WAL");
    int armed = getpid() == owner && wal && !strcmp(dst, wal) &&
                !access(getenv("AG_TEST_ARM"), F_OK);
    int after = armed && !access(getenv("AG_TEST_AFTER"), F_OK);
    if (armed && !after)
        barrier();
    int result = renameat(AT_FDCWD, src, AT_FDCWD, dst);
    if (!result && after)
        barrier();
    return result;
}
