// Test shim: remember the X socket fd; a helper thread waits for a trigger
// file and then calls shutdown(fd, SHUT_RDWR) from *inside* the process - the
// exact action a fixed watchdog would take on a wedged X connection.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
static ssize_t (*real_writev)(int, const struct iovec *, int);
static volatile int xfd = -1;
static int is_x(int fd) {
    struct sockaddr_un sa; socklen_t len = sizeof sa; memset(&sa, 0, sizeof sa);
    if (getpeername(fd, (struct sockaddr *)&sa, &len) || sa.sun_family != AF_UNIX) return 0;
    for (socklen_t i = 0; i + 8 < len; i++) if (!memcmp((char *)sa.sun_path + i, "X11-unix", 8)) return 1;
    return 0;
}
ssize_t writev(int fd, const struct iovec *iov, int n) {
    if (!real_writev) real_writev = dlsym(RTLD_NEXT, "writev");
    if (xfd < 0 && is_x(fd)) xfd = fd;   // first X socket written to = winit's connection
    return real_writev(fd, iov, n);
}
static void *trigger(void *arg) {
    (void)arg; const char *f = getenv("SHUT_TRIGGER");
    for (;;) {
        usleep(200000);
        if (f && access(f, F_OK) == 0 && xfd >= 0) {
            struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
            fprintf(stderr, "[shim] shutdown(%d, SHUT_RDWR) at %ld.%03ld\n", xfd, ts.tv_sec, ts.tv_nsec / 1000000);
            shutdown(xfd, SHUT_RDWR);
            unlink(f);
        }
    }
    return NULL;
}
__attribute__((constructor)) static void init(void) { pthread_t t; pthread_create(&t, NULL, trigger, NULL); pthread_detach(t); }
