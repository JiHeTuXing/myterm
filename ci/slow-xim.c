#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <X11/Xlib.h>

Status XSendEvent(Display *display, Window window, Bool propagate, long mask, XEvent *event) {
    Status (*send_event)(Display *, Window, Bool, long, XEvent *) = dlsym(RTLD_NEXT, "XSendEvent");
    const char *drop = getenv("DROP_XIM_SELECTION_FILE");
    if (drop && event->type == SelectionNotify && event->xselection.property == event->xselection.target) {
        Atom (*intern)(Display *, const char *, Bool) = dlsym(RTLD_NEXT, "XInternAtom");
        if (event->xselection.target == intern(display, "LOCALES", True) && unlink(drop) == 0) {
            return 1;
        }
    }
    return send_event(display, window, propagate, mask, event);
}

ssize_t write(int fd, const void *data, size_t size) {
    ssize_t (*next_write)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    const char prefix[] = "{\"Reply\"";
    struct stat input;
    const char *delay = getenv("SLOW_XIM_USEC");
    if (delay && fd == STDOUT_FILENO && size >= sizeof(prefix) - 1 &&
        memcmp(data, prefix, sizeof(prefix) - 1) == 0 &&
        fstat(STDIN_FILENO, &input) == 0 && S_ISSOCK(input.st_mode)) {
        usleep(strtoul(delay, NULL, 10));
    }
    return next_write(fd, data, size);
}
