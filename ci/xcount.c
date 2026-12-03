// LD_PRELOAD shim v2: stream-parse the X11 request bytes this process writes
// (per fd, using the bytes actually written), count requests per opcode on the
// main thread, histogram GetProperty by atom, and record the call stacks that
// issue round-trip requests so they can be symbolized with addr2line.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <execinfo.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static ssize_t (*real_writev)(int, const struct iovec *, int);
static ssize_t (*real_sendmsg)(int, const struct msghdr *, int);
static int (*real_poll)(struct pollfd *, nfds_t, int);
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static signed char is_x[4096];
struct st { size_t skip; unsigned char hdr[16]; int hlen; };
static struct st fdst[4096];
static unsigned long ops[256], ops_prev[256], props[65536], props_prev[65536];
static unsigned long waits, waits_prev; static double wait_s, wait_s_prev, wait_max;
/* Round trips issued by the graphics driver (Mesa/EGL/DRI), counted apart from
 * the ones this application issues. On a machine with no GPU (llvmpipe) Mesa's
 * software rasterizer asks the server for the drawable's geometry on every
 * frame; that traffic is real but not something this project can remove, so the
 * acceptance check must not confuse it with eframe's own calls. */
static unsigned long drv[256], drv_prev[256];
static double t0;
#define MAXSTK 96
#define DEPTH 48
struct stk { unsigned long hash; unsigned op; unsigned atom; unsigned long n; int depth; void *pc[DEPTH]; };
static struct stk stks[MAXSTK]; static int nstk;

static double now(void) { struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts); return ts.tv_sec + ts.tv_nsec / 1e9; }
static int is_main(void) { return syscall(SYS_gettid) == getpid(); }
static int x_socket(int fd) {
    if (fd < 0 || fd >= 4096) return 0;
    if (is_x[fd]) return is_x[fd] > 0;
    struct sockaddr_un sa; socklen_t len = sizeof sa; memset(&sa, 0, sizeof sa);
    int yes = 0;
    if (getpeername(fd, (struct sockaddr *)&sa, &len) == 0 && sa.sun_family == AF_UNIX)
        for (socklen_t i = 0; i + 8 < len; i++) if (!memcmp((char *)sa.sun_path + i, "X11-unix", 8)) { yes = 1; break; }
    is_x[fd] = yes ? 1 : -1;
    return yes;
}
/* Whether the innermost frame that is not this shim lives in a graphics
 * driver: /usr/lib/.../dri/swrast_dri.so, libEGL_mesa.so, libGL.so, ... */
static int from_driver(void *const *pc, int d) {
    /* Anywhere in the stack, not just the innermost frame: the request itself
     * is issued by libxcb, and the driver is further out (libxcb <-
     * libEGL_mesa <- swrast_dri <- ... <- our GL call). */
    for (int i = 0; i < d; i++) {
        Dl_info info;
        if (!dladdr(pc[i], &info) || !info.dli_fname) continue;
        const char *p = info.dli_fname;
        if (strstr(p, "xcount")) continue;
        if (strstr(p, "/dri/") || strstr(p, "libEGL") || strstr(p, "libGL") ||
            strstr(p, "swrast") || strstr(p, "libgallium") || strstr(p, "libvulkan") ||
            strstr(p, "libLLVM"))
            return 1;
    }
    return 0;
}

static int roundtrip(unsigned op) { return op == 14 || op == 20 || op == 38 || op == 40 || op == 15 || op == 16 || op == 43 || op == 44 || op == 3 || op == 23 || op == 119; }

static void record(unsigned op, unsigned atom, int main) {
    if (!main) return;
    int rt = roundtrip(op);
    void *pc[DEPTH];
    int d = rt ? backtrace(pc, DEPTH) : 0;
    int driver = rt && from_driver(pc, d);
    unsigned long h = op * 1315423911ul + atom;
    for (int i = 0; i < d; i++) h = h * 31 + (unsigned long)pc[i];

    /* Publish total, attribution and stack together in the dumper's bucket. */
    pthread_mutex_lock(&mu);
    ops[op]++;
    if (op == 20 && atom < 65536) props[atom]++;
    if (driver) drv[op]++;
    if (rt) {
        int i = 0;
        while (i < nstk && stks[i].hash != h) i++;
        if (i < nstk) {
            stks[i].n++;
        } else if (nstk < MAXSTK) {
            struct stk *s = &stks[nstk++];
            s->hash = h; s->op = op; s->atom = atom; s->n = 1; s->depth = d;
            memcpy(s->pc, pc, sizeof(void *) * d);
        }
    }
    pthread_mutex_unlock(&mu);
}

static void feed(int fd, const struct iovec *iov, int n, size_t written) {
    int main = is_main();
    pthread_mutex_lock(&mu);
    struct st *s = &fdst[fd];
    for (int i = 0; i < n && written; i++) {
        const unsigned char *b = iov[i].iov_base; size_t len = iov[i].iov_len; if (len > written) len = written; written -= len;
        size_t p = 0;
        while (p < len) {
            if (s->skip) { size_t k = len - p < s->skip ? len - p : s->skip; s->skip -= k; p += k; continue; }
            s->hdr[s->hlen++] = b[p++];
            if (s->hlen < 4) continue;
            size_t L = (size_t)(s->hdr[2] | (s->hdr[3] << 8)) * 4;
            if (L == 0) { if (s->hlen < 8) continue; L = (size_t)(s->hdr[4] | s->hdr[5] << 8 | s->hdr[6] << 16 | (size_t)s->hdr[7] << 24) * 4; }
            size_t want = L < 16 ? L : 16; if (want < 4) want = 4;
            if ((size_t)s->hlen < want) continue;
            unsigned atom = 0;
            if (s->hdr[0] == 20 && s->hlen >= 12) atom = s->hdr[8] | s->hdr[9] << 8 | s->hdr[10] << 16 | (unsigned)s->hdr[11] << 24;
            unsigned op = s->hdr[0];
            s->skip = L > (size_t)s->hlen ? L - s->hlen : 0; s->hlen = 0;
            pthread_mutex_unlock(&mu); record(op, atom, main); pthread_mutex_lock(&mu);
        }
    }
    pthread_mutex_unlock(&mu);
}

ssize_t writev(int fd, const struct iovec *iov, int n) {
    if (!real_writev) real_writev = dlsym(RTLD_NEXT, "writev");
    ssize_t r = real_writev(fd, iov, n);
    if (r > 0 && x_socket(fd)) feed(fd, iov, n, (size_t)r);
    return r;
}
ssize_t sendmsg(int fd, const struct msghdr *msg, int flags) {
    if (!real_sendmsg) real_sendmsg = dlsym(RTLD_NEXT, "sendmsg");
    ssize_t r = real_sendmsg(fd, msg, flags);
    if (r > 0 && x_socket(fd)) feed(fd, msg->msg_iov, (int)msg->msg_iovlen, (size_t)r);
    return r;
}
int poll(struct pollfd *fds, nfds_t n, int timeout) {
    if (!real_poll) real_poll = dlsym(RTLD_NEXT, "poll");
    if (n == 1 && timeout < 0 && is_main() && x_socket(fds[0].fd)) {
        double a = now(); int r = real_poll(fds, n, timeout); double w = now() - a;
        pthread_mutex_lock(&mu); waits++; wait_s += w; if (w > wait_max) wait_max = w; pthread_mutex_unlock(&mu);
        return r;
    }
    return real_poll(fds, n, timeout);
}

static void *dumper(void *arg) {
    (void)arg;
    const char *out = getenv("XCOUNT_OUT"), *stk = getenv("XCOUNT_STACKS");
    for (;;) {
        sleep(5);
        pthread_mutex_lock(&mu);
        FILE *f = out ? fopen(out, "a") : NULL;
        if (f) {
            fprintf(f, "--- t=%.0fs  last 5s, main thread: blocking X polls %lu, waited %.1f ms, longest %.2f ms\n",
                    now() - t0, waits - waits_prev, (wait_s - wait_s_prev) * 1e3, wait_max * 1e3);
            for (int op = 0; op < 256; op++) if (ops[op] != ops_prev[op]) {
                unsigned long total = ops[op] - ops_prev[op];
                unsigned long driver = drv[op] - drv_prev[op];
                if (driver) fprintf(f, "    op %3d  %lu  (driver %lu)\n", op, total, driver);
                else fprintf(f, "    op %3d  %lu\n", op, total);
            }
            for (int a = 0; a < 65536; a++) if (props[a] != props_prev[a]) fprintf(f, "    GetProperty atom %d  %lu\n", a, props[a] - props_prev[a]);
            fclose(f);
        }
        memcpy(ops_prev, ops, sizeof ops); memcpy(props_prev, props, sizeof props);
        memcpy(drv_prev, drv, sizeof drv);
        waits_prev = waits; wait_s_prev = wait_s; wait_max = 0;
        FILE *g = stk ? fopen(stk, "w") : NULL;
        if (g) {
            for (int i = 0; i < nstk; i++) {
                fprintf(g, "STACK op=%u atom=%u count=%lu\n", stks[i].op, stks[i].atom, stks[i].n);
                for (int k = 0; k < stks[i].depth; k++) {
                    Dl_info info; if (dladdr(stks[i].pc[k], &info) && info.dli_fname)
                        fprintf(g, "  %s 0x%lx\n", info.dli_fname, (unsigned long)((char *)stks[i].pc[k] - (char *)info.dli_fbase));
                    else fprintf(g, "  ? %p\n", stks[i].pc[k]);
                }
            }
            fclose(g);
        }
        pthread_mutex_unlock(&mu);
    }
    return NULL;
}
__attribute__((constructor)) static void init(void) {
    t0 = now();
    void *warm[4]; backtrace(warm, 4);   // load libgcc_s before it is needed under a lock
    if (getenv("XCOUNT_OUT")) { pthread_t t; pthread_create(&t, NULL, dumper, NULL); pthread_detach(t); }
}
