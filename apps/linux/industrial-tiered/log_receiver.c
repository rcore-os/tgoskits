/* SPDX-License-Identifier: Apache-2.0 */

#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <unistd.h>

#define LOG_RUNTIME_DIR "/run/runtime"
#define LOG_SOCKET_PATH "/run/runtime/log_runtime.socket"
#define LOG_FILE_PATH "/run/runtime/plc.log"
#define LOG_FILE_LIMIT (1024 * 1024)
#define LOG_FILE_RETAIN (LOG_FILE_LIMIT / 2)
#define LOG_IO_BUFFER_SIZE 4096

static int write_all_at(int fd, const char *data, size_t len, off_t offset)
{
    while (len > 0) {
        ssize_t written = pwrite(fd, data, len, offset);

        if (written < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (written == 0) {
            errno = EIO;
            return -1;
        }

        data += (size_t)written;
        len -= (size_t)written;
        offset += written;
    }
    return 0;
}

static int retain_file_tail(int fd, off_t *file_size, off_t keep)
{
    char buffer[LOG_IO_BUFFER_SIZE];
    off_t source;
    off_t destination = 0;

    if (keep > *file_size) {
        keep = *file_size;
    }
    source = *file_size - keep;

    while (source < *file_size) {
        size_t count = (size_t)(*file_size - source);
        ssize_t read_count;

        if (count > sizeof(buffer)) {
            count = sizeof(buffer);
        }
        do {
            read_count = pread(fd, buffer, count, source);
        } while (read_count < 0 && errno == EINTR);

        if (read_count < 0) {
            return -1;
        }
        if (read_count == 0) {
            errno = EIO;
            return -1;
        }
        if (write_all_at(fd, buffer, (size_t)read_count, destination) < 0) {
            return -1;
        }

        source += read_count;
        destination += read_count;
    }

    if (ftruncate(fd, destination) < 0) {
        return -1;
    }
    *file_size = destination;
    return 0;
}

static int append_log(int fd, off_t *file_size, const char *data, size_t len)
{
    size_t written = 0;

    while (written < len) {
        size_t room;
        size_t count;

        if (*file_size >= (off_t)LOG_FILE_LIMIT) {
            if (retain_file_tail(fd, file_size, LOG_FILE_RETAIN) < 0) {
                return -1;
            }
        }

        room = (size_t)((off_t)LOG_FILE_LIMIT - *file_size);
        count = len - written;
        if (count > room) {
            count = room;
        }

        if (write_all_at(fd, data + written, count, *file_size) < 0) {
            return -1;
        }
        *file_size += (off_t)count;
        written += count;
    }
    return 0;
}

static int open_log_file(off_t *file_size)
{
    off_t end;
    int fd = open(LOG_FILE_PATH, O_RDWR | O_CREAT | O_CLOEXEC, 0644);

    if (fd < 0) {
        return -1;
    }

    end = lseek(fd, 0, SEEK_END);
    if (end < 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    if (end > (off_t)LOG_FILE_LIMIT &&
        retain_file_tail(fd, &end, LOG_FILE_RETAIN) < 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }

    *file_size = end;
    return fd;
}

static int prepare_runtime_dir(void)
{
    if (mkdir(LOG_RUNTIME_DIR, 0755) == 0 || errno == EEXIST) {
        return 0;
    }
    return -1;
}

static int create_listener(void)
{
    struct sockaddr_un address;
    size_t path_length = strlen(LOG_SOCKET_PATH);
    int fd;

    if (path_length >= sizeof(address.sun_path)) {
        errno = ENAMETOOLONG;
        return -1;
    }

    fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        return -1;
    }

    memset(&address, 0, sizeof(address));
    address.sun_family = AF_UNIX;
    memcpy(address.sun_path, LOG_SOCKET_PATH, path_length + 1);

    if (bind(fd, (struct sockaddr *)&address, sizeof(address)) < 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    if (listen(fd, 8) < 0) {
        int saved = errno;
        unlink(LOG_SOCKET_PATH);
        close(fd);
        errno = saved;
        return -1;
    }
    return fd;
}

static void detach_stdio(void)
{
    int null_fd = open("/dev/null", O_RDWR);

    if (null_fd < 0) {
        return;
    }
    dup2(null_fd, STDIN_FILENO);
    dup2(null_fd, STDOUT_FILENO);
    dup2(null_fd, STDERR_FILENO);
    if (null_fd > STDERR_FILENO) {
        close(null_fd);
    }
}

static void receive_logs(int listener_fd, int log_fd, off_t file_size)
{
    char buffer[LOG_IO_BUFFER_SIZE];

    for (;;) {
        int client_fd = accept(listener_fd, NULL, NULL);

        if (client_fd < 0) {
            if (errno == EINTR) {
                continue;
            }
            sleep(1);
            continue;
        }

        for (;;) {
            ssize_t read_count = read(client_fd, buffer, sizeof(buffer));

            if (read_count < 0) {
                if (errno == EINTR) {
                    continue;
                }
                break;
            }
            if (read_count == 0) {
                break;
            }
            if (append_log(log_fd, &file_size, buffer,
                           (size_t)read_count) < 0) {
                break;
            }
        }
        close(client_fd);
    }
}

int main(void)
{
    off_t file_size;
    int log_fd;
    int listener_fd;
    pid_t child;

    if (prepare_runtime_dir() < 0) {
        perror("log_receiver");
        return 1;
    }

    log_fd = open_log_file(&file_size);
    if (log_fd < 0) {
        perror("log_receiver");
        return 1;
    }

    listener_fd = create_listener();
    if (listener_fd < 0) {
        perror("log_receiver");
        close(log_fd);
        return 1;
    }

    child = fork();
    if (child < 0) {
        perror("log_receiver");
        unlink(LOG_SOCKET_PATH);
        close(listener_fd);
        close(log_fd);
        return 1;
    }

    if (child > 0) {
        close(listener_fd);
        close(log_fd);
        return 0;
    }

    (void)setsid();
    detach_stdio();
    receive_logs(listener_fd, log_fd, file_size);
    return 1;
}
