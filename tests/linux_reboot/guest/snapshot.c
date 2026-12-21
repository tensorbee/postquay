/*
 * Static guest probe for the operator-only snapshot. It talks to the local
 * service over its Unix socket and prints the JSON envelope so the serial
 * console can carry the evidence out of the disposable guest.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

int main(void) {
    const char *home = getenv("POSTQUAY_HOME");
    if (home == NULL) {
        fprintf(stderr, "POSTQUAY_HOME is not set\n");
        return 2;
    }

    struct sockaddr_un address;
    memset(&address, 0, sizeof(address));
    address.sun_family = AF_UNIX;
    int written = snprintf(address.sun_path, sizeof(address.sun_path), "%s/service.sock", home);
    if (written < 0 || (size_t)written >= sizeof(address.sun_path)) {
        fprintf(stderr, "socket path is too long\n");
        return 2;
    }

    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return 1;
    }
    if (connect(fd, (struct sockaddr *)&address, sizeof(address)) < 0) {
        perror("connect");
        close(fd);
        return 1;
    }

    const char *request =
        "{\"version\":1,\"request_id\":\"00000000-0000-4000-8000-000000000001\",\"command\":\"snapshot\"}";
    if (write(fd, request, strlen(request)) != (ssize_t)strlen(request)) {
        perror("write");
        close(fd);
        return 1;
    }
    shutdown(fd, SHUT_WR);

    char buffer[131072];
    size_t total = 0;
    for (;;) {
        ssize_t count = read(fd, buffer + total, sizeof(buffer) - total - 1);
        if (count < 0) {
            perror("read");
            close(fd);
            return 1;
        }
        if (count == 0) {
            break;
        }
        total += (size_t)count;
        if (total + 1 >= sizeof(buffer)) {
            fprintf(stderr, "snapshot response is too large\n");
            close(fd);
            return 1;
        }
    }
    close(fd);
    buffer[total] = '\0';
    printf("%s\n", buffer);
    return 0;
}
