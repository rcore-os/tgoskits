/* SPDX-License-Identifier: Apache-2.0 */

#include "starry_ivshmem.h"
#include "ivshmem_lane_internal.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define TGOS_STARRY_IVSHMEM_PAYLOAD_INFO_VERSION 1ULL

struct starry_ivshmem_payload_info {
  uint64_t version;
  uint64_t generation;
  uint64_t local_offset;
  uint64_t peer_offset;
  uint64_t payload_size;
};

#define TGOS_STARRY_IVSHMEM_PAYLOAD_INFO                                         \
  _IOR(0x49, 0x06, struct starry_ivshmem_payload_info)

struct starry_ivshmem_peer_list {
  uint64_t peers;
  uint64_t capacity;
  uint64_t count;
  uint32_t local_peer;
  uint32_t max_peers;
};

#define TGOS_STARRY_IVSHMEM_LIST_PEERS                                           \
  _IOWR(0x49, 0x07, struct starry_ivshmem_peer_list)

struct starry_ivshmem_shared_arg {
  uint32_t operation;
  uint32_t offset;
  uint32_t len;
  uint32_t sequence;
};

#define TGOS_STARRY_IVSHMEM_SHARED_ARG                                           \
  _IOWR(0x49, 0x08, struct starry_ivshmem_shared_arg)

#define TGOS_STARRY_IVSHMEM_SHARED_TX_CHECK 1U
#define TGOS_STARRY_IVSHMEM_SHARED_TX_COMMIT 2U
#define TGOS_STARRY_IVSHMEM_SHARED_RX_POLL 3U
#define TGOS_STARRY_IVSHMEM_SHARED_RX_RELEASE 4U

_Static_assert(sizeof(struct starry_ivshmem_payload_info) == 0x28,
               "payload info ABI must remain 40 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_PAYLOAD_INFO == 0x80284906U,
               "payload info ioctl must remain _IOR(0x49, 6, payload_info)");
_Static_assert(sizeof(struct starry_ivshmem_peer_list) == 0x20,
               "peer list ABI must remain 32 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_LIST_PEERS == 0xC0204907U,
               "peer list ioctl must remain _IOWR(0x49, 7, peer_list)");
_Static_assert(sizeof(struct starry_ivshmem_shared_arg) == 0x10,
               "shared payload ABI must remain 16 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_SHARED_ARG == 0xC0104908U,
               "shared payload ioctl must remain _IOWR(0x49, 8, shared_arg)");

struct ivshmem {
  int fd;
  int failed;
  size_t capacity;
  struct starry_ivshmem_payload_info info;
  uint8_t *local_payload;
  const uint8_t *peer_payload;
};

static int starry_error_from_errno(struct ivshmem *connection, int error) {
  if (error == EAGAIN || error == EWOULDBLOCK) {
    return -EAGAIN;
  }
  if (error == EIO || error == EPIPE || error == ENODEV) {
    connection->failed = 1;
    return -EPIPE;
  }
  return -error;
}

static int starry_wait_fd(struct ivshmem *connection, short events,
                          int32_t timeout_ms) {
  struct pollfd pfd = {
      .fd = connection->fd,
      .events = events,
  };
  int result = poll(&pfd, 1, timeout_ms);

  if (result == 0) {
    return -EAGAIN;
  }
  if (result < 0) {
    return starry_error_from_errno(connection, errno);
  }
  if ((pfd.revents & POLLNVAL) != 0) {
    return -EBADF;
  }
  if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
    connection->failed = 1;
    return -EPIPE;
  }
  if ((pfd.revents & events) == 0) {
    return -EAGAIN;
  }
  return 0;
}

static int32_t starry_deadline_remaining_ms(uint64_t deadline) {
  uint64_t now = starry_now_us();

  if (now >= deadline) {
    return 0;
  }
  if (deadline - now > (uint64_t)INT32_MAX * 1000ULL) {
    return INT32_MAX;
  }
  return (int32_t)((deadline - now + 999ULL) / 1000ULL);
}

static int starry_timeout_valid(int32_t timeout_ms) {
  return timeout_ms >= 0 && timeout_ms <= IVSHMEM_MAX_TIMEOUT_MS;
}

static struct ivshmem *starry_connection_alloc(int fd) {
  struct ivshmem *connection = calloc(1U, sizeof(*connection));

  if (connection == NULL) {
    close(fd);
    return NULL;
  }
  connection->fd = fd;
  return connection;
}

int ivshmem_list_peers(uint16_t *peers, size_t cap) {
  struct starry_ivshmem_peer_list list;
  int fd;
  int error;

  if (peers == NULL && cap != 0U) {
    return -EINVAL;
  }
  fd = open(TGOS_STARRY_IVSHMEM_MANAGER, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
  if (fd < 0) {
    return -errno;
  }
  memset(&list, 0, sizeof(list));
  list.peers = (uint64_t)(uintptr_t)peers;
  list.capacity = (uint64_t)cap;
  if (ioctl(fd, (int)(uint32_t)TGOS_STARRY_IVSHMEM_LIST_PEERS, &list) != 0) {
    error = errno;
    close(fd);
    return -error;
  }
  close(fd);
  if (list.count > (uint64_t)SIZE_MAX) {
    return -EOVERFLOW;
  }
  return (int)list.count;
}

int ivshmem_open(struct ivshmem **out) {
  int peer_count;
  int fd;

  if (out == NULL) {
    return -EINVAL;
  }
  *out = NULL;

  peer_count = ivshmem_list_peers(NULL, 0);
  if (peer_count > 1) {
    return -EDESTADDRREQ;
  }
  if (peer_count < 0 && peer_count != -ENOTTY && peer_count != -ENOENT) {
    return peer_count;
  }

  fd = open(TGOS_STARRY_IVSHMEM_DEVICE, O_RDWR | O_CLOEXEC | O_NONBLOCK);
  if (fd < 0) {
    return -errno;
  }
  *out = starry_connection_alloc(fd);
  if (*out == NULL) {
    return -ENOMEM;
  }
  return 0;
}

int ivshmem_open_peer(uint16_t peer_id, struct ivshmem **out) {
  uint16_t peers[IVSHMEM_LANE_MAX_PEERS];
  char path[32];
  int peer_count;
  int path_len;
  int index;
  int found = 0;
  int fd;

  if (out == NULL) {
    return -EINVAL;
  }
  *out = NULL;
  peer_count = ivshmem_list_peers(peers, sizeof(peers) / sizeof(peers[0]));
  if (peer_count < 0) {
    return peer_count;
  }
  if (peer_count <= 1) {
    return -EOPNOTSUPP;
  }
  if (peer_count > (int)(sizeof(peers) / sizeof(peers[0]))) {
    return -EINVAL;
  }
  for (index = 0; index < peer_count; index++) {
    if (peers[index] == peer_id) {
      found = 1;
      break;
    }
  }
  if (!found) {
    return -EINVAL;
  }
  path_len = snprintf(path, sizeof(path), TGOS_STARRY_IVSHMEM_PEER_DEVICE_FORMAT,
                      (unsigned int)peer_id);
  if (path_len < 0 || (size_t)path_len >= sizeof(path)) {
    return -EINVAL;
  }
  fd = open(path, O_RDWR | O_CLOEXEC | O_NONBLOCK);
  if (fd < 0) {
    return -errno;
  }
  *out = starry_connection_alloc(fd);
  if (*out == NULL) {
    return -ENOMEM;
  }
  return 0;
}

static int starry_shared_ioctl(struct ivshmem *connection,
                               struct starry_ivshmem_shared_arg *request) {
  if (ioctl(connection->fd, (int)(uint32_t)TGOS_STARRY_IVSHMEM_SHARED_ARG,
            request) != 0) {
    return starry_error_from_errno(connection, errno);
  }
  return 0;
}

static int starry_wait_shared(uint64_t deadline) {
  struct timespec delay;
  uint64_t now;
  uint64_t remaining_us;

  for (;;) {
    now = starry_now_us();
    if (now >= deadline) {
      return -EAGAIN;
    }
    remaining_us = deadline - now;
    if (remaining_us > 1000U) {
      remaining_us = 1000U;
    }
    delay.tv_sec = 0;
    delay.tv_nsec = (long)remaining_us * 1000L;
    if (nanosleep(&delay, NULL) == 0) {
      return 0;
    }
    if (errno != EINTR) {
      return -errno;
    }
  }
}

static int starry_shared_required(uint32_t offset, uint32_t len,
                                  size_t *required) {
  uint64_t end;

  if (len == 0U) {
    return -EINVAL;
  }
  end = (uint64_t)offset + (uint64_t)len;
  if (end > (uint64_t)SIZE_MAX) {
    return -EINVAL;
  }
  *required = (size_t)end;
  return 0;
}

static int starry_shared_range_valid(struct ivshmem *connection, uint32_t offset,
                                     uint32_t len, size_t *required) {
  int error = starry_shared_required(offset, len, required);

  if (error != 0) {
    return error;
  }
  if (*required > connection->capacity) {
    return -EINVAL;
  }
  return 0;
}

int ivshmem_write_shared(struct ivshmem *connection, uint32_t offset, uint32_t len,
                     int32_t timeout_ms, void (*fill)(void *, size_t, void *),
                     void *context) {
  struct starry_ivshmem_shared_arg request;
  struct starry_ivshmem_payload_view view;
  uint64_t deadline;
  size_t required;
  int error;

  if (connection == NULL || fill == NULL || len == 0U ||
      !starry_timeout_valid(timeout_ms)) {
    return -EINVAL;
  }
  if (connection->failed) {
    return -EPIPE;
  }
  deadline = starry_now_us() + (uint64_t)timeout_ms * 1000ULL;

  for (;;) {
    memset(&request, 0, sizeof(request));
    request.operation = TGOS_STARRY_IVSHMEM_SHARED_TX_CHECK;
    request.offset = offset;
    request.len = len;
    error = starry_shared_ioctl(connection, &request);
    if (error == 0) {
      break;
    }
    if (error != -EAGAIN) {
      return error;
    }
    error = starry_wait_shared(deadline);
    if (error != 0) {
      return error;
    }
  }

  error = starry_shared_required(offset, len, &required);
  if (error != 0) {
    return error;
  }
  error = starry_ivshmem_payload_get(connection, required, &view);
  if (error != 0) {
    return error;
  }
  error = starry_shared_range_valid(connection, offset, len, &required);
  if (error != 0) {
    return error;
  }
  if (connection->local_payload == NULL) {
    return -EPROTO;
  }

  /*
   * The callback writes directly into the connection-owned BAR2 alias. No
   * kernel or cross-lane lock is held while userspace code runs.
   */
  fill(connection->local_payload + offset, len, context);

  for (;;) {
    memset(&request, 0, sizeof(request));
    request.operation = TGOS_STARRY_IVSHMEM_SHARED_TX_COMMIT;
    request.offset = offset;
    request.len = len;
    error = starry_shared_ioctl(connection, &request);
    if (error == 0) {
      return 0;
    }
    if (error != -EAGAIN) {
      return error;
    }
    error = starry_wait_shared(deadline);
    if (error != 0) {
      return error;
    }
  }
}

int ivshmem_read_shared(struct ivshmem *connection, int32_t timeout_ms,
                    void (*consume)(const void *, size_t, void *),
                    void *context) {
  struct starry_ivshmem_shared_arg request;
  struct starry_ivshmem_payload_view view;
  uint64_t deadline;
  size_t required;
  int error;

  if (connection == NULL || consume == NULL ||
      !starry_timeout_valid(timeout_ms)) {
    return -EINVAL;
  }
  if (connection->failed) {
    return -EPIPE;
  }
  deadline = starry_now_us() + (uint64_t)timeout_ms * 1000ULL;

  for (;;) {
    memset(&request, 0, sizeof(request));
    request.operation = TGOS_STARRY_IVSHMEM_SHARED_RX_POLL;
    error = starry_shared_ioctl(connection, &request);
    if (error == 0) {
      break;
    }
    if (error != -EAGAIN) {
      return error;
    }
    error = starry_wait_shared(deadline);
    if (error != 0) {
      return error;
    }
  }

  if (request.sequence == 0U) {
    return -EPROTO;
  }
  error = starry_shared_required(request.offset, request.len, &required);
  if (error != 0) {
    return error;
  }
  error = starry_ivshmem_payload_get(connection, required, &view);
  if (error != 0) {
    return error;
  }
  error = starry_shared_range_valid(connection, request.offset, request.len,
                                    &required);
  if (error != 0) {
    return error;
  }
  if (connection->peer_payload == NULL) {
    return -EPROTO;
  }

  consume(connection->peer_payload + request.offset, request.len, context);

  for (;;) {
    struct starry_ivshmem_shared_arg release = request;

    release.operation = TGOS_STARRY_IVSHMEM_SHARED_RX_RELEASE;
    error = starry_shared_ioctl(connection, &release);
    if (error == 0) {
      return 0;
    }
    if (error != -EAGAIN) {
      return error;
    }
    error = starry_wait_shared(deadline);
    if (error != 0) {
      return error;
    }
  }
}

int starry_ivshmem_payload_get(struct ivshmem *connection,
                             size_t minimum_capacity,
                             struct starry_ivshmem_payload_view *view) {
  struct starry_ivshmem_payload_info info;
  long page_size;

  if (connection == NULL || view == NULL || minimum_capacity == 0U) {
    return -EINVAL;
  }
  memset(view, 0, sizeof(*view));
  if (connection->failed) {
    return -EPIPE;
  }
  if (connection->capacity != 0U) {
    if (connection->capacity < minimum_capacity) {
      return -ENOSPC;
    }
    view->generation = connection->info.generation;
    view->local_offset = connection->info.local_offset;
    view->peer_offset = connection->info.peer_offset;
    view->capacity = connection->capacity;
    view->local_payload = connection->local_payload;
    view->peer_payload = connection->peer_payload;
    return 0;
  }

  memset(&info, 0, sizeof(info));
  /*
   * musl declares the request parameter as int while Linux consumes the
   * unsigned 32-bit ioctl encoding. Preserve those low 32 request bits.
   */
  if (ioctl(connection->fd, (int)(uint32_t)TGOS_STARRY_IVSHMEM_PAYLOAD_INFO,
            &info) != 0) {
    return starry_error_from_errno(connection, errno);
  }
  page_size = sysconf(_SC_PAGESIZE);
  if (info.version != TGOS_STARRY_IVSHMEM_PAYLOAD_INFO_VERSION ||
      info.payload_size == 0U || info.payload_size > (uint64_t)SIZE_MAX ||
      info.local_offset > (uint64_t)INT64_MAX ||
      info.peer_offset > (uint64_t)INT64_MAX ||
      info.local_offset == info.peer_offset || page_size <= 0 ||
      info.local_offset % (uint64_t)page_size != 0U ||
      info.peer_offset % (uint64_t)page_size != 0U) {
    return -EPROTO;
  }
  if ((size_t)info.payload_size < minimum_capacity) {
    return -ENOSPC;
  }

  /*
   * payload_size is a byte count and may be unaligned. POSIX mmap only
   * constrains the file offset, which was checked above, so map the returned
   * capacity verbatim instead of rounding or consulting file metadata.
   */
  connection->local_payload =
      mmap(NULL, (size_t)info.payload_size, PROT_READ | PROT_WRITE, MAP_SHARED,
           connection->fd, (off_t)info.local_offset);
  if (connection->local_payload == MAP_FAILED) {
    connection->local_payload = NULL;
    return -errno;
  }
  connection->peer_payload =
      mmap(NULL, (size_t)info.payload_size, PROT_READ, MAP_SHARED,
           connection->fd, (off_t)info.peer_offset);
  if (connection->peer_payload == MAP_FAILED) {
    int error = errno;

    connection->peer_payload = NULL;
    munmap(connection->local_payload, (size_t)info.payload_size);
    connection->local_payload = NULL;
    return -error;
  }
  connection->info = info;
  connection->capacity = (size_t)info.payload_size;
  view->generation = info.generation;
  view->local_offset = info.local_offset;
  view->peer_offset = info.peer_offset;
  view->capacity = connection->capacity;
  view->local_payload = connection->local_payload;
  view->peer_payload = connection->peer_payload;
  return 0;
}

int ivshmem_close(struct ivshmem *connection) {
  int error = 0;

  if (connection == NULL) {
    return -EINVAL;
  }
  if (connection->peer_payload != NULL &&
      munmap((void *)connection->peer_payload, connection->capacity) != 0) {
    error = -errno;
  }
  if (connection->local_payload != NULL &&
      munmap(connection->local_payload, connection->capacity) != 0 &&
      error == 0) {
    error = -errno;
  }
  if (connection->fd >= 0 && close(connection->fd) != 0 && error == 0) {
    error = -errno;
  }
  free(connection);
  return error;
}

int ivshmem_send(struct ivshmem *connection, const void *data, size_t len,
             int32_t timeout_ms) {
  uint64_t deadline;

  if (connection == NULL || data == NULL || len == 0U) {
    return -EINVAL;
  }
  if (len > IVSHMEM_MAX_RECORD_BYTES) {
    return -EMSGSIZE;
  }
  if (!starry_timeout_valid(timeout_ms)) {
    return -EINVAL;
  }
  if (connection->failed) {
    return -EPIPE;
  }
  deadline = starry_now_us() + (uint64_t)timeout_ms * 1000ULL;

  for (;;) {
    ssize_t written = write(connection->fd, data, len);
    int32_t remaining;
    int error;

    if (written == (ssize_t)len) {
      return 0;
    }
    if (written > 0) {
      return -EIO;
    }
    if (written == 0) {
      if (timeout_ms == 0) {
        return -EAGAIN;
      }
    } else {
      if (errno == EINTR) {
        if (timeout_ms == 0) {
          return -EINTR;
        }
        remaining = starry_deadline_remaining_ms(deadline);
        if (remaining == 0) {
          return -EAGAIN;
        }
        continue;
      }
      if (errno != EAGAIN && errno != EWOULDBLOCK) {
        return starry_error_from_errno(connection, errno);
      }
      if (timeout_ms == 0) {
        return -EAGAIN;
      }
    }
    remaining = starry_deadline_remaining_ms(deadline);
    if (remaining == 0) {
      return -EAGAIN;
    }
    error = starry_wait_fd(connection, POLLOUT, remaining);
    if (error == -EINTR) {
      remaining = starry_deadline_remaining_ms(deadline);
      if (remaining == 0) {
        return -EAGAIN;
      }
      continue;
    }
    if (error != 0) {
      return error;
    }
  }
}

int ivshmem_recv(struct ivshmem *connection, void *buffer, size_t cap,
             int32_t timeout_ms) {
  uint64_t deadline;

  if (connection == NULL || buffer == NULL || cap == 0U) {
    return -EINVAL;
  }
  if (!starry_timeout_valid(timeout_ms)) {
    return -EINVAL;
  }
  if (connection->failed) {
    return -EPIPE;
  }
  deadline = starry_now_us() + (uint64_t)timeout_ms * 1000ULL;

  for (;;) {
    int32_t remaining;
    int error;
    ssize_t received;

    received = read(connection->fd, buffer, cap);

    if (received > 0) {
      if ((size_t)received > IVSHMEM_MAX_RECORD_BYTES) {
        return -EMSGSIZE;
      }
      return (int)received;
    }
    if (received == 0) {
      connection->failed = 1;
      return -EPIPE;
    }
    if (errno == EINVAL) {
      /*
       * Starry rejects a legal packet that is larger than the caller's buffer
       * without consuming it. At the maximum record size, EINVAL cannot mean a
       * legal short-buffer failure and is therefore a wire protocol anomaly.
       */
      if (cap >= IVSHMEM_MAX_RECORD_BYTES) {
        return -EMSGSIZE;
      }
      return -ENOSPC;
    }
    if (errno == EINTR) {
      if (timeout_ms == 0) {
        return -EINTR;
      }
      remaining = starry_deadline_remaining_ms(deadline);
      if (remaining == 0) {
        return -EAGAIN;
      }
      continue;
    }
    if (errno != EAGAIN && errno != EWOULDBLOCK) {
      return starry_error_from_errno(connection, errno);
    }
    if (timeout_ms == 0) {
      return -EAGAIN;
    }
    remaining = starry_deadline_remaining_ms(deadline);
    if (remaining == 0) {
      return -EAGAIN;
    }
    error = starry_wait_fd(connection, POLLIN, remaining);
    if (error == -EINTR) {
      remaining = starry_deadline_remaining_ms(deadline);
      if (remaining == 0) {
        return -EAGAIN;
      }
      continue;
    }
    if (error != 0) {
      return error;
    }
  }
}

uint64_t starry_now_us(void) {
  struct timespec time;

  if (clock_gettime(CLOCK_MONOTONIC, &time) != 0) {
    return 0U;
  }
  return (uint64_t)time.tv_sec * 1000000ULL + (uint64_t)time.tv_nsec / 1000ULL;
}

const char *starry_error_name(int error) {
  if (error >= 0) {
    return "unknown";
  }
  switch (-error) {
  case EAGAIN:
    return "would-block";
  case EMSGSIZE:
    return "short-frame";
  case ETIMEDOUT:
    return "timeout";
  case EINVAL:
    return "invalid-argument";
  case EDESTADDRREQ:
    return "destination-required";
  case EOPNOTSUPP:
    return "unsupported";
  case EBUSY:
    return "busy";
  case EPIPE:
    return "peer-closed";
  case ENOSPC:
    return "payload-too-small";
  case ENODEV:
    return "device-unavailable";
  case EPROTO:
    return "protocol";
  case EOVERFLOW:
    return "overflow";
  default:
    return strerror(-error);
  }
}
