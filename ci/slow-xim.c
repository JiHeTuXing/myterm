#define _GNU_SOURCE
#include <dlfcn.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static void delay_reply(int fd, size_t size) {
    struct stat input, output;
    if (size == 1 && fstat(STDIN_FILENO, &input) == 0 && S_ISSOCK(input.st_mode)
        && fstat(fd, &output) == 0 && input.st_dev == output.st_dev
        && input.st_ino == output.st_ino) {
        usleep(60000);
    }
}

ssize_t write(int fd, const void *data, size_t size) {
    ssize_t (*next_write)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    delay_reply(fd, size);
    return next_write(fd, data, size);
}

ssize_t send(int fd, const void *data, size_t size, int flags) {
    ssize_t (*next_send)(int, const void *, size_t, int) = dlsym(RTLD_NEXT, "send");
    delay_reply(fd, size);
    return next_send(fd, data, size, flags);
}
