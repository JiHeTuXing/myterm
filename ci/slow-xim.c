#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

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
