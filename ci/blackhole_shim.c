// Test shim: once a trigger file exists, every request this process writes to
// its X socket is silently dropped (writev/sendmsg report success, nothing is
// sent). The X server keeps running and keeps delivering events, but never
// sees - so never answers - this client's requests: a per-connection wedge,
// the shape of the field freeze. Other X clients are unaffected, so a probe on
// a fresh connection still succeeds (unlike xgrab, which stalls everyone).
//   BLACKHOLE_TRIGGER=/path/flag LD_PRELOAD=./blackhole_shim.so myterm
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <unistd.h>
static ssize_t (*real_writev)(int, const struct iovec *, int);
/* The one connection that gets wedged: the first X socket this process
 * writes to, which is winit's. A later connection - the recovery probe opening
 * a fresh one - must keep working, or "is the server serving anyone?" could
 * never answer yes and nothing would ever be recovered. */
static int wedged = -1;
static ssize_t (*real_sendmsg)(int, const struct msghdr *, int);
static signed char known[4096];
static int is_x(int fd) {
    if (fd < 0 || fd >= 4096) return 0;
    if (known[fd]) return known[fd] > 0;
    struct sockaddr_un sa; socklen_t len = sizeof sa; memset(&sa, 0, sizeof sa);
    int yes = 0;
    if (!getpeername(fd, (struct sockaddr *)&sa, &len) && sa.sun_family == AF_UNIX)
        for (socklen_t i = 0; i + 8 < len; i++) if (!memcmp((char *)sa.sun_path + i, "X11-unix", 8)) { yes = 1; break; }
    known[fd] = yes ? 1 : -1;
    return yes;
}
static int armed(void) { const char *f = getenv("BLACKHOLE_TRIGGER"); return f && access(f, F_OK) == 0; }
static ssize_t total(const struct iovec *iov, int n) { ssize_t t = 0; for (int i = 0; i < n; i++) t += iov[i].iov_len; return t; }
ssize_t writev(int fd, const struct iovec *iov, int n) {
    if (!real_writev) real_writev = dlsym(RTLD_NEXT, "writev");
    if (is_x(fd) && armed()) {
        if (wedged < 0) wedged = fd;
        if (fd == wedged) return total(iov, n);
    }
    return real_writev(fd, iov, n);
}
ssize_t sendmsg(int fd, const struct msghdr *m, int flags) {
    if (!real_sendmsg) real_sendmsg = dlsym(RTLD_NEXT, "sendmsg");
    if (is_x(fd) && armed()) {
        if (wedged < 0) wedged = fd;
        if (fd == wedged) return total(m->msg_iov, (int)m->msg_iovlen);
    }
    return real_sendmsg(fd, m, flags);
}
