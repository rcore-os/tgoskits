/*
 * test-drm-modeset — 在 /dev/dri/card0 上跑一遍 KMS 平面 + 页面翻转 + vblank
 *
 * 覆盖：
 *   - MODE_GETPLANERESOURCES：plane 数量在 [1, 2]（只有 primary，或 primary + cursor）
 *   - MODE_GETPLANE：primary plane 报告支持 XRGB8888，possible_crtcs == 0b1
 *   - OBJ_GETPROPERTIES：plane 上必须有 type 属性，值为 PRIMARY
 *   - GETPROPERTY：type 描述为 ENUM，三个枚举值，第二个为 "Primary"
 *   - 跑一遍 SETCRTC + PAGE_FLIP_EVENT，poll 立即可读，read 拿到 drm_event_vblank
 *   - 空 read 返回 EAGAIN
 *   - WAIT_VBLANK 序列号单调递增
 *
 * 这些是 weston / mutter / Xorg-modesetting 启动时探测显卡 capabilities
 * 必走的 ioctl，覆盖到这里可验证 virtio-gpu 节点的 KMS userspace 接口。
 */

#define _GNU_SOURCE
#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <sys/syscall.h>
#include <unistd.h>

struct drm_mode_cursor {
    uint32_t flags, crtc_id;
    int32_t x, y;
    uint32_t width, height, handle;
};
#define DRM_MODE_CURSOR_BO 1
#define DRM_MODE_CURSOR_MOVE 2
#define DRM_IOCTL_MODE_CURSOR _IOWR('d', 0xA3, struct drm_mode_cursor)

struct drm_mode_create_dumb {
    uint32_t height; uint32_t width; uint32_t bpp; uint32_t flags;
    uint32_t handle; uint32_t pitch; uint64_t size;
};
struct drm_mode_fb_cmd2 {
    uint32_t fb_id; uint32_t width; uint32_t height; uint32_t pixel_format;
    uint32_t flags; uint32_t handles[4]; uint32_t pitches[4];
    uint32_t offsets[4]; uint64_t modifier[4];
};
struct drm_mode_mode_info {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh, flags, kind; char name[32];
};
struct drm_mode_crtc_lut {
    uint32_t crtc_id, gamma_size;
    uint64_t red, green, blue;
};
struct drm_mode_crtc {
    uint64_t set_connectors_ptr; uint32_t count_connectors;
    uint32_t crtc_id; uint32_t fb_id; uint32_t x; uint32_t y;
    uint32_t gamma_size; uint32_t mode_valid;
    struct drm_mode_mode_info mode;
};
struct drm_mode_card_res {
    uint64_t fb_id_ptr; uint64_t crtc_id_ptr; uint64_t connector_id_ptr;
    uint64_t encoder_id_ptr;
    uint32_t count_fbs; uint32_t count_crtcs;
    uint32_t count_connectors; uint32_t count_encoders;
    uint32_t min_width, max_width, min_height, max_height;
};
struct drm_mode_get_connector {
    uint64_t encoders_ptr; uint64_t modes_ptr;
    uint64_t props_ptr; uint64_t prop_values_ptr;
    uint32_t count_modes; uint32_t count_props; uint32_t count_encoders;
    uint32_t encoder_id; uint32_t connector_id;
    uint32_t connector_type; uint32_t connector_type_id;
    uint32_t connection; uint32_t mm_width; uint32_t mm_height;
    uint32_t subpixel; uint32_t pad;
};
struct drm_mode_get_plane_res {
    uint64_t plane_id_ptr; uint32_t count_planes;
};
struct drm_mode_get_plane {
    uint32_t plane_id; uint32_t crtc_id; uint32_t fb_id;
    uint32_t possible_crtcs; uint32_t gamma_size; uint32_t count_format_types;
    uint64_t format_type_ptr;
};
struct drm_mode_obj_get_properties {
    uint64_t props_ptr; uint64_t prop_values_ptr;
    uint32_t count_props; uint32_t obj_id; uint32_t obj_type;
};
struct drm_mode_get_property {
    uint64_t values_ptr; uint64_t enum_blob_ptr;
    uint32_t prop_id; uint32_t flags; char name[32];
    uint32_t count_values; uint32_t count_enum_blobs;
};
struct drm_property_enum { uint64_t value; char name[32]; };
struct drm_mode_crtc_page_flip {
    uint32_t crtc_id; uint32_t fb_id; uint32_t flags; uint32_t reserved;
    uint64_t user_data;
};
struct drm_set_client_cap {
    uint64_t capability;
    uint64_t value;
};
struct drm_mode_atomic {
    uint32_t flags, count_objs;
    uint64_t objs_ptr, count_props_ptr, props_ptr, prop_values_ptr;
    uint64_t reserved, user_data;
};
struct drm_wait_vblank_reply {
    uint32_t type; uint32_t sequence; int64_t tv_sec; int64_t tv_usec;
};
union drm_wait_vblank {
    struct { uint32_t type; uint32_t sequence; uint64_t signal; uint64_t pad; } req;
    struct drm_wait_vblank_reply reply;
};
struct drm_event { uint32_t type; uint32_t length; };
struct drm_event_vblank {
    struct drm_event base;
    uint64_t user_data; uint32_t tv_sec; uint32_t tv_usec;
    uint32_t sequence; uint32_t crtc_id;
};

#define DRM_IOCTL_MODE_GETRESOURCES      _IOWR('d', 0xA0, struct drm_mode_card_res)
#define DRM_IOCTL_MODE_GETGAMMA          _IOWR('d', 0xA4, struct drm_mode_crtc_lut)
#define DRM_IOCTL_MODE_SETGAMMA          _IOWR('d', 0xA5, struct drm_mode_crtc_lut)
#define DRM_IOCTL_MODE_GETCRTC           _IOWR('d', 0xA1, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_SETCRTC           _IOWR('d', 0xA2, struct drm_mode_crtc)
#define DRM_IOCTL_MODE_RMFB              _IOWR('d', 0xAF, uint32_t)
#define DRM_IOCTL_MODE_GETCONNECTOR      _IOWR('d', 0xA7, struct drm_mode_get_connector)
#define DRM_IOCTL_MODE_GETPROPERTY       _IOWR('d', 0xAA, struct drm_mode_get_property)
#define DRM_IOCTL_MODE_PAGE_FLIP         _IOWR('d', 0xB0, struct drm_mode_crtc_page_flip)
#define DRM_IOCTL_MODE_CREATE_DUMB       _IOWR('d', 0xB2, struct drm_mode_create_dumb)
#define DRM_IOCTL_MODE_GETPLANERESOURCES _IOWR('d', 0xB5, struct drm_mode_get_plane_res)
#define DRM_IOCTL_MODE_GETPLANE          _IOWR('d', 0xB6, struct drm_mode_get_plane)
#define DRM_IOCTL_MODE_ADDFB2            _IOWR('d', 0xB8, struct drm_mode_fb_cmd2)
#define DRM_IOCTL_MODE_ATOMIC            _IOWR('d', 0xBC, struct drm_mode_atomic)
#define DRM_IOCTL_GEM_CLOSE              _IOW('d', 0x09, struct drm_gem_close)
#define DRM_IOCTL_SET_CLIENT_CAP         _IOW('d', 0x0d, struct drm_set_client_cap)
#define DRM_IOCTL_MODE_DESTROY_DUMB      _IOWR('d', 0xB4, struct drm_mode_destroy_dumb)
#define DRM_IOCTL_MODE_DESTROYPROPBLOB   _IOWR('d', 0xBE, struct drm_mode_destroy_blob)
#define DRM_IOCTL_MODE_CREATEPROPBLOB    _IOWR('d', 0xBD, struct drm_mode_create_blob)
#define DRM_IOCTL_MODE_OBJ_GETPROPERTIES _IOWR('d', 0xB9, struct drm_mode_obj_get_properties)
#define DRM_IOCTL_WAIT_VBLANK            _IOWR('d', 0x3A, union drm_wait_vblank)
#define DRM_IOCTL_CRTC_GET_SEQUENCE      _IOWR('d', 0x3B, struct drm_crtc_get_sequence)
#define DRM_IOCTL_CRTC_QUEUE_SEQUENCE    _IOWR('d', 0x3C, struct drm_crtc_queue_sequence)

#define DRM_MODE_OBJECT_PLANE       0xeeeeeeee
#define DRM_MODE_OBJECT_CRTC        0xcccccccc
#define DRM_MODE_OBJECT_CONNECTOR   0xc0c0c0c0
#define DRM_PLANE_TYPE_PRIMARY      1
#define DRM_PLANE_TYPE_CURSOR       2
#define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
#define DRM_CLIENT_CAP_ATOMIC        3
#define DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT 6
#define DRM_MODE_PAGE_FLIP_EVENT    0x01
#define DRM_MODE_ATOMIC_ALLOW_MODESET 0x0400
#define DRM_MODE_PROP_ENUM          (1 << 3)
#define DRM_EVENT_FLIP_COMPLETE     0x02
#define DRM_FORMAT_XRGB8888         0x34325258
#define DRM_FORMAT_ARGB8888         0x34325241

/* CRTC vblank sequence clock uapi（include/uapi/drm/drm.h，Linux 4.12+）。 */
struct drm_crtc_get_sequence {
    uint32_t crtc_id; uint32_t active;
    uint64_t sequence; int64_t sequence_ns;
};
struct drm_crtc_queue_sequence {
    uint32_t crtc_id; uint32_t flags;
    uint64_t sequence; uint64_t user_data;
};
struct drm_mode_destroy_dumb { uint32_t handle; };
struct drm_gem_close { uint32_t handle, pad; };
struct drm_mode_destroy_blob { uint32_t blob_id; };
struct drm_mode_create_blob { uint64_t data; uint32_t length; uint32_t blob_id; };
struct drm_event_crtc_sequence {
    struct drm_event base; int64_t user_data; int64_t tv_ns; uint64_t sequence;
};

#define DRM_CRTC_SEQUENCE_RELATIVE     0x00000001
#define DRM_CRTC_SEQUENCE_NEXT_ON_MISS 0x00000002
#define DRM_EVENT_VBLANK               0x01
#define DRM_EVENT_CRTC_SEQUENCE        0x03
#define _DRM_VBLANK_RELATIVE           0x0000001
#define _DRM_VBLANK_EVENT              0x4000000

/* Both query APIs must observe the same committed binding. */
static void check_binding(int fd, uint32_t plane, uint32_t crtc, uint32_t fb)
{
    struct drm_mode_get_plane p = { .plane_id = plane };
    struct drm_mode_crtc c = { .crtc_id = crtc };
    CHECK_RET(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_GETPLANE, &p), 0, "GETPLANE binding");
    CHECK_RET(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_GETCRTC, &c), 0, "GETCRTC binding");
    CHECK(p.fb_id == fb && c.fb_id == fb, "plane and CRTC report committed framebuffer");
    CHECK(p.crtc_id == (fb ? crtc : 0), "plane reports committed CRTC binding");
}

static uint32_t find_object_property(int fd, uint32_t obj_id, uint32_t obj_type,
                                     const char *name)
{
    uint32_t ids[32] = {0};
    uint64_t values[32] = {0};
    struct drm_mode_obj_get_properties props = {
        .props_ptr = (uint64_t)(uintptr_t)ids,
        .prop_values_ptr = (uint64_t)(uintptr_t)values,
        .count_props = 32,
        .obj_id = obj_id,
        .obj_type = obj_type,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &props) != 0)
        return 0;

    for (uint32_t i = 0; i < props.count_props && i < 32; i++) {
        struct drm_mode_get_property property = { .prop_id = ids[i] };
        if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &property) == 0 &&
            strcmp(property.name, name) == 0)
            return ids[i];
    }
    return 0;
}

static uint64_t object_property_value(int fd, uint32_t obj_id,
                                      uint32_t obj_type, uint32_t prop_id)
{
    uint32_t ids[32] = {0};
    uint64_t values[32] = {0};
    struct drm_mode_obj_get_properties props = {
        .props_ptr = (uint64_t)(uintptr_t)ids,
        .prop_values_ptr = (uint64_t)(uintptr_t)values,
        .count_props = 32,
        .obj_id = obj_id,
        .obj_type = obj_type,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &props) != 0)
        return ~0ULL;
    for (uint32_t i = 0; i < props.count_props && i < 32; i++)
        if (ids[i] == prop_id)
            return values[i];
    return ~0ULL;
}

/* Linux exposes the same cursor through the legacy and universal plane APIs. */
static void check_cursor(int fd, uint32_t crtc, uint32_t plane)
{
    struct drm_mode_create_dumb image = { .width = 64, .height = 64, .bpp = 32 };
    int created = ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &image);
    CHECK(created == 0, "create cursor buffer");
    if (created != 0)
        return;
    struct drm_mode_cursor cursor = {
        .flags = DRM_MODE_CURSOR_BO, .crtc_id = crtc, .width = image.width,
        .height = image.height, .handle = image.handle,
    };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_CURSOR, &cursor), 0, "set cursor");
    struct drm_mode_get_plane state = { .plane_id = plane };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &state), 0, "get cursor binding");
    CHECK(state.crtc_id == crtc && state.fb_id != 0, "cursor plane is attached");
    uint32_t original = state.fb_id;
    uint32_t x = find_object_property(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_X");
    uint32_t y = find_object_property(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_Y");
    cursor.flags = DRM_MODE_CURSOR_MOVE;
    cursor.x = 37;
    cursor.y = 53;
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_CURSOR, &cursor), 0, "move cursor");
    state = (struct drm_mode_get_plane){ .plane_id = plane };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &state), 0, "get moved cursor");
    CHECK(state.fb_id == original && state.crtc_id == crtc, "move preserves cursor image");
    CHECK(object_property_value(fd, plane, DRM_MODE_OBJECT_PLANE, x) == 37 &&
          object_property_value(fd, plane, DRM_MODE_OBJECT_PLANE, y) == 53,
          "universal cursor position matches legacy move");
    cursor.flags = DRM_MODE_CURSOR_BO;
    cursor.handle = 0;
    CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_CURSOR, &cursor) == 0, "hide cursor");
    state = (struct drm_mode_get_plane){ .plane_id = plane };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &state), 0, "get hidden cursor");
    CHECK(state.crtc_id == 0 && state.fb_id == 0, "hide detaches the cursor plane");
    struct drm_mode_destroy_dumb dumb = { .handle = image.handle };
    CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &dumb) == 0,
                  "destroy cursor buffer");
}

static pid_t reap_waiter(pid_t child, int *status)
{
    pid_t result;
    do {
        result = waitpid(child, status, 0);
    } while (result < 0 && errno == EINTR);
    return result;
}

static volatile sig_atomic_t vblank_signal_seen;

static void vblank_signal_handler(int signo)
{
    vblank_signal_seen = signo == SIGUSR1;
}

static int wait_for_vblank_sleep(pid_t child)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld/status", (long)child);
    struct timespec started;
    if (clock_gettime(CLOCK_MONOTONIC, &started) != 0)
        return 1;
    for (;;) {
        FILE *file = fopen(path, "r");
        if (!file)
            return 1;
        char line[128], state = 0;
        while (fgets(line, sizeof(line), file)) {
            if (sscanf(line, "State: %c", &state) == 1)
                break;
        }
        fclose(file);
        if (state == 'S')
            return 0;
        if (state == 'Z' || state == 'X')
            return 1;
        struct timespec now;
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0 ||
            now.tv_sec - started.tv_sec >= 5)
            return 1;
        sched_yield();
    }
}

static int interrupted_vblank_child(int fd, int ready_fd)
{
    struct sigaction action = {.sa_handler = vblank_signal_handler};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGUSR1, &action, NULL) != 0)
        return 1;
    sigset_t unblocked;
    sigemptyset(&unblocked);
    sigaddset(&unblocked, SIGUSR1);
    if (sigprocmask(SIG_UNBLOCK, &unblocked, NULL) != 0)
        return 1;

    union drm_wait_vblank wait = {0};
    wait.req.type = _DRM_VBLANK_RELATIVE;
    wait.req.sequence = 180;
    wait.req.signal = 0x12345678;
    wait.req.pad = 0x87654321;
    if (write(ready_fd, "R", 1) != 1)
        return 1;
    close(ready_fd);

    errno = 0;
    long result = syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &wait);
    /* WAIT_VBLANK converts RELATIVE requests to ABSOLUTE and rewrites the
     * sequence before sleeping, even when a signal later interrupts it. The
     * signal/pad words overlap the reply timestamps, so they must stay intact
     * when EINTR prevents drm_wait_vblank_reply() from running. */
    if (result != -1 || errno != EINTR || !vblank_signal_seen ||
        wait.req.signal != 0x12345678 || wait.req.pad != 0x87654321) {
        fprintf(stderr, "FAIL: interrupted WAIT_VBLANK result=%ld errno=%d signal=%d\n",
                result, errno, (int)vblank_signal_seen);
        return 1;
    }
    return 0;
}

static int check_vblank_signal_interrupt(int fd)
{
    int ready_pipe[2];
    int piped = pipe(ready_pipe);
    CHECK(piped == 0, "create vblank signal synchronization pipe");
    if (piped != 0)
        return 0;
    pid_t child = fork();
    if (child == 0) {
        close(ready_pipe[0]);
        _exit(interrupted_vblank_child(fd, ready_pipe[1]));
    }
    CHECK(child >= 0, "fork vblank waiter");
    if (child < 0) {
        CHECK_CLEANUP(close(ready_pipe[1]) == 0, "close signal waiter pipe writer");
        CHECK_CLEANUP(close(ready_pipe[0]) == 0, "close signal waiter pipe reader");
        return 0;
    }
    int closed_write = close(ready_pipe[1]);
    CHECK_CLEANUP(closed_write == 0, "close signal waiter pipe writer");
    char ready;
    ssize_t n = read(ready_pipe[0], &ready, 1);
    int closed_read = close(ready_pipe[0]);
    CHECK_CLEANUP(closed_read == 0, "close signal waiter pipe reader");
    int blocked = n == 1 && ready == 'R' && wait_for_vblank_sleep(child) == 0;
    CHECK(blocked, "WAIT_VBLANK enters an interruptible wait");
    if (!blocked || kill(child, SIGUSR1) != 0) {
        CHECK_CLEANUP(kill(child, SIGKILL) == 0 || errno == ESRCH, "stop signal waiter");
    }
    int status;
    pid_t waited = reap_waiter(child, &status);
    CHECK_CLEANUP(waited == child, "reap signal waiter holding card0");
    int ok = blocked && waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    CHECK(ok, "signal interrupts WAIT_VBLANK without writing a reply");
    return ok && closed_write == 0 && closed_read == 0;
}

static int timed_vblank_child(int fd)
{
    union drm_wait_vblank wait = {0};
    wait.req.type = _DRM_VBLANK_RELATIVE;
    wait.req.sequence = 100000;
    struct timespec start, end;
    clock_gettime(CLOCK_MONOTONIC, &start);
    /*
     * Linux drm_wait_vblank_ioctl() enforces a 3000 ms timeout (3 * HZ)
     * before returning -EBUSY. Allow -500 ms for coarse timer alignment and
     * +3000 ms for TCG guest scheduling jitter while keeping the upper bound
     * strictly below 2x the 3-second deadline (6000 ms) so an inflated or
     * unbounded timeout still fails; alarm(8) bounds a completely stuck wait.
     */
    alarm(8);
    errno = 0;
    long result = syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &wait);
    int err = errno;
    alarm(0);
    clock_gettime(CLOCK_MONOTONIC, &end);
    long elapsed_ms = (end.tv_sec - start.tv_sec) * 1000
                      + (end.tv_nsec - start.tv_nsec) / 1000000;
    if (result == -1 && err == EBUSY && elapsed_ms >= 2500 && elapsed_ms < 6000)
        return 0;
    printf("  INFO | timed WAIT_VBLANK result=%ld errno=%d elapsed_ms=%ld\n",
           result, err, elapsed_ms);
    fflush(stdout);
    return 1;
}

static int check_vblank_timeout(int fd)
{
    pid_t child = fork();
    CHECK(child >= 0, "fork long vblank waiter");
    if (child < 0)
        return 0;
    if (child == 0)
        _exit(timed_vblank_child(fd));
    int status;
    pid_t waited = reap_waiter(child, &status);
    CHECK_CLEANUP(waited == child, "reap timeout waiter holding card0");
    int ok = waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    CHECK(ok, "WAIT_VBLANK times out with EBUSY near the 3-second deadline");
    return ok;
}

static long query_vblank(int fd, union drm_wait_vblank *query)
{
    *query = (union drm_wait_vblank){0};
    query->req.type = _DRM_VBLANK_RELATIVE;
    return syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, query);
}

static long queue_immediate_sequence(int fd, uint32_t crtc_id, uint64_t user_data)
{
    struct drm_crtc_queue_sequence event = {
        .crtc_id = crtc_id, .flags = DRM_CRTC_SEQUENCE_RELATIVE,
        .user_data = user_data, .sequence = 0,
    };
    return syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &event);
}

static int vblank_wait_child(int fd, uint32_t crtc_id, int ready_fd)
{
    struct drm_crtc_get_sequence before = { .crtc_id = crtc_id };
    if (syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &before) != 0)
        return 1;
    union drm_wait_vblank wait = {0};
    wait.req.type = _DRM_VBLANK_RELATIVE;
    wait.req.sequence = 100000;
    if (write(ready_fd, "R", 1) != 1)
        return 1;
    alarm(5);
    long result = syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &wait);
    alarm(0);
    ssize_t copied = write(ready_fd, &wait.reply, sizeof(wait.reply));
    close(ready_fd);
    return result == 0 && copied == (ssize_t)sizeof(wait.reply) &&
           (uint32_t)(wait.reply.sequence - (uint32_t)before.sequence) < 100000 ? 0 : 1;
}

#define REQUIRE(cond, msg) do { \
    int ok = !!(cond); \
    CHECK(ok, msg); \
    if (!ok) goto cleanup; \
} while (0)

#define REQUIRE_ZERO(call, msg) do { \
    long result = (call); \
    REQUIRE(result == 0, msg); \
} while (0)

/* GET_SEQUENCE returns the last published edge, which can predate the
 * ioctl under load. Bracket an actual refresh with CLOCK_MONOTONIC. A
 * callback already in flight may still publish an older edge first. */
static int sample_sequence(int fd, struct drm_crtc_get_sequence *seq,
                           uint64_t *lo_ns, uint64_t *hi_ns)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return -1;
    *lo_ns = (uint64_t)now.tv_sec * 1000000000ULL + now.tv_nsec;
    do {
        union drm_wait_vblank next = {0};
        next.req.type = _DRM_VBLANK_RELATIVE;
        next.req.sequence = 1;
        if (syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &next) != 0 ||
            ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, seq) != 0 ||
            clock_gettime(CLOCK_MONOTONIC, &now) != 0)
            return -1;
        *hi_ns = (uint64_t)now.tv_sec * 1000000000ULL + now.tv_nsec;
        if (seq->sequence_ns >= 0 && (uint64_t)seq->sequence_ns >= *lo_ns)
            return (uint64_t)seq->sequence_ns <= *hi_ns ? 0 : -1;
    } while (*hi_ns - *lo_ns < 1000000000ULL);
    return -1;
}

static int close_owned(int *fd)
{
    int owned = *fd;
    *fd = -1;
    return close(owned);
}

static int read_properties(int fd, uint32_t obj, uint32_t type,
                           const uint32_t *ids, uint64_t *out, uint32_t count)
{
    uint32_t found_ids[32] = {0};
    uint64_t values[32] = {0};
    struct drm_mode_obj_get_properties query = {
        .obj_id = obj, .obj_type = type, .count_props = 32,
        .props_ptr = (uint64_t)(uintptr_t)found_ids,
        .prop_values_ptr = (uint64_t)(uintptr_t)values,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &query) != 0)
        return -1;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t j = 0;
        while (j < query.count_props && j < 32 && found_ids[j] != ids[i])
            j++;
        if (j == query.count_props || j == 32) {
            errno = ENOENT;
            return -1;
        }
        out[i] = values[j];
    }
    return 0;
}

int main(void)
{
    TEST_START("drm-modeset");

    int render_seq = -1, other = -1, other_disable = -1, render = -1;
    int ready_pipe[2] = { -1, -1 };
    pid_t waiter = -1;
    void *guard = MAP_FAILED;
    uint32_t handle = 0, xrgb_fb_id = 0, argb_fb_id = 0, flip_fb_id = 0, blob_id = 0;
    uint32_t render_handle = 0;
    int scanout_touched = 0, lastclose_attempted = 0, reopen_attempted = 0;

    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC | O_NONBLOCK);
    REQUIRE(fd >= 0, "open /dev/dri/card0");

    const struct drm_set_client_cap universal_cap = {
        .capability = DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        .value = 1,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &universal_cap),
                 "SET_CLIENT_CAP UNIVERSAL_PLANES before plane enumeration");
    /* Universal planes expose the cursor before atomic clients opt in to
     * hotspot handling. Compare both views so a missing opt-in cannot skip
     * the actual cursor ioctls on a capable device. */
    struct drm_mode_get_plane_res universal = {0};
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &universal),
              "probe universal planes before atomic mode");
    struct drm_set_client_cap hotspot_cap = {
        .capability = DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT, .value = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &hotspot_cap),
              universal.count_planes == 2 ? EINVAL : EOPNOTSUPP,
              "cursor hotspots require an atomic client and a capable device");
    const struct drm_set_client_cap atomic_cap = {
        .capability = DRM_CLIENT_CAP_ATOMIC, .value = 1,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &atomic_cap),
                 "SET_CLIENT_CAP ATOMIC before atomic KMS use");

    if (universal.count_planes == 2) {
        hotspot_cap.value = 2;
        CHECK_ERR(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &hotspot_cap), EINVAL,
                  "hotspot opt-in accepts only boolean values");
        hotspot_cap.value = 1;
    }
    int hotspot = ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &hotspot_cap);
    if (universal.count_planes == 2) {
        CHECK_RET(hotspot, 0, "enable virtual cursor hotspots");
    } else {
        CHECK(hotspot == -1 && errno == EOPNOTSUPP, "no virtual cursor on this device");
    }

    /* --- plane enumeration --- */
    struct drm_mode_get_plane_res pres = {0};
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pres), "GETPLANERESOURCES probe");
    /* This virtio-gpu configuration has a primary plane, and may add a cursor
     * plane; don't assume IDs or enumeration order are stable. */
    REQUIRE(pres.count_planes >= 1 && pres.count_planes <= 2 &&
              pres.count_planes == universal.count_planes,
          "atomic and universal clients see the same planes after opt-in");
    uint32_t plane_ids[2] = {0};
    pres.plane_id_ptr = (uint64_t)(uintptr_t)plane_ids;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pres),
              "GETPLANERESOURCES fetch");
    uint32_t primary_plane_id = 0, cursor_plane_id = 0;
    for (uint32_t i = 0; i < pres.count_planes && i < 2; i++) {
        uint32_t id = plane_ids[i];
        uint32_t type = find_object_property(fd, id, DRM_MODE_OBJECT_PLANE, "type");
        uint64_t value = object_property_value(fd, id, DRM_MODE_OBJECT_PLANE, type);
        if (value == DRM_PLANE_TYPE_PRIMARY)
            primary_plane_id = id;
        if (value == DRM_PLANE_TYPE_CURSOR)
            cursor_plane_id = id;
    }
    REQUIRE(pres.count_planes == 1 || cursor_plane_id != 0, "identify optional cursor plane");
    REQUIRE(primary_plane_id != 0, "find primary plane by its KMS type property");
    plane_ids[0] = primary_plane_id;

    uint32_t formats[64] = {0};
    struct drm_mode_get_plane pl = {0};
    pl.plane_id = plane_ids[0];
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &pl), "GETPLANE primary format probe");
    REQUIRE(pl.count_format_types >= 1 && pl.count_format_types <= 64,
          "primary plane reports a bounded format list");
    pl.count_format_types = 64;
    pl.format_type_ptr = (uint64_t)(uintptr_t)formats;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &pl), "GETPLANE primary");
    CHECK(pl.possible_crtcs == 1, "primary plane possible_crtcs == 0b1");
    int has_xrgb8888 = 0;
    for (uint32_t i = 0; i < pl.count_format_types && i < 64; i++)
        if (formats[i] == DRM_FORMAT_XRGB8888)
            has_xrgb8888 = 1;
    CHECK(has_xrgb8888, "primary plane reports XRGB8888");

    /* --- plane properties --- */
    uint32_t prop_ids[32] = {0};
    uint64_t prop_vals[32] = {0};
    struct drm_mode_obj_get_properties props = {0};
    props.obj_id = plane_ids[0];
    props.obj_type = DRM_MODE_OBJECT_PLANE;
    props.count_props = 32;
    props.props_ptr = (uint64_t)(uintptr_t)prop_ids;
    props.prop_values_ptr = (uint64_t)(uintptr_t)prop_vals;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &props), "OBJ_GETPROPERTIES on plane");
    CHECK(props.count_props >= 1, "plane reports >=1 prop");

    /* 找 type 属性，校验值是 PRIMARY。prop id 不在 stable uapi 中，靠名字匹配。 */
    uint32_t type_prop_id = 0, fb_prop_id = 0, plane_crtc_id_prop = 0;
    uint32_t src_x_prop_id = 0;
    for (uint32_t i = 0; i < props.count_props && i < 32; i++) {
        struct drm_mode_get_property probe = {0};
        probe.prop_id = prop_ids[i];
        if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &probe) != 0)
            continue;
        if (strcmp(probe.name, "type") == 0) {
            type_prop_id = prop_ids[i];
            CHECK(prop_vals[i] == DRM_PLANE_TYPE_PRIMARY,
                  "plane type value == PRIMARY");
        } else if (strcmp(probe.name, "FB_ID") == 0) {
            fb_prop_id = prop_ids[i];
        } else if (strcmp(probe.name, "CRTC_ID") == 0) {
            plane_crtc_id_prop = prop_ids[i];
        } else if (strcmp(probe.name, "SRC_X") == 0) {
            src_x_prop_id = prop_ids[i];
        }
    }
    REQUIRE(type_prop_id != 0, "plane has 'type' property");
    CHECK(fb_prop_id != 0, "plane has 'FB_ID' property");
    CHECK(plane_crtc_id_prop != 0, "plane has 'CRTC_ID' property");
    CHECK(src_x_prop_id != 0, "plane has 'SRC_X' property");

    /* 描述 plane 的 type property。 */
    struct drm_property_enum enums[3] = {0};
    struct drm_mode_get_property prop = {0};
    prop.prop_id = type_prop_id;
    uint64_t type_values[3] = {0};
    prop.values_ptr = (uint64_t)(uintptr_t)type_values;
    prop.count_values = 3;
    prop.count_enum_blobs = 3;
    prop.enum_blob_ptr = (uint64_t)(uintptr_t)enums;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &prop), "GETPROPERTY type");
    CHECK((prop.flags & DRM_MODE_PROP_ENUM) != 0, "type prop is ENUM");
    CHECK(prop.count_values == 3 && prop.count_enum_blobs == 3,
          "type prop has three value/name pairs");
    for (unsigned i = 0; i < 3; ++i) {
        CHECK(type_values[i] == i && enums[i].value == type_values[i],
              "plane types retain the advertised order in both arrays");
    }
    CHECK(strcmp(enums[1].name, "Primary") == 0,
          "type enum[1].name == 'Primary'");

    /* --- prep a scanout fb so PAGE_FLIP has a target --- */
    struct drm_mode_card_res res = {0};
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res), "GETRESOURCES probe");
    /* Counts are input capacities on each call, not just probe results. */
    res.count_fbs = 0;
    res.count_encoders = 0;
    res.count_crtcs = 1;
    res.count_connectors = 1;
    uint32_t crtc_ids[1] = {0}, conn_ids[1] = {0};
    res.crtc_id_ptr = (uint64_t)(uintptr_t)crtc_ids;
    res.connector_id_ptr = (uint64_t)(uintptr_t)conn_ids;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res), "GETRESOURCES");

    REQUIRE(res.count_crtcs == 1 && res.count_connectors == 1 &&
            crtc_ids[0] != 0 && conn_ids[0] != 0, "device exposes the QEMU scanout");
    struct drm_mode_mode_info modes[64] = {0};
    /* This suite owns an initially idle QEMU scanout. A foreign framebuffer
     * cannot in general be restored through this file (or across lastclose). */
    struct drm_mode_crtc initial = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &initial), "read initial CRTC state");
    REQUIRE(initial.mode_valid == 0 && initial.fb_id == 0 &&
            pl.crtc_id == 0 && pl.fb_id == 0, "test owns an idle scanout");

    struct drm_mode_get_connector conn = {0};
    conn.connector_id = conn_ids[0];
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn), "GETCONNECTOR probe");
    REQUIRE(conn.count_modes > 0 && conn.count_modes <= 64,
          "connector reports a bounded mode list");
    conn.count_props = 0;
    conn.count_encoders = 0;
    conn.count_modes = 64;
    conn.modes_ptr = (uint64_t)(uintptr_t)modes;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn), "GETCONNECTOR");
    uint32_t connector_crtc_id_prop = find_object_property(
        fd, conn_ids[0], DRM_MODE_OBJECT_CONNECTOR, "CRTC_ID");
    REQUIRE(connector_crtc_id_prop != 0,
            "connector exposes CRTC_ID property for state readback");
    uint32_t mode_prop = find_object_property(fd, crtc_ids[0], DRM_MODE_OBJECT_CRTC,
                                              "MODE_ID");
    uint32_t active_prop = find_object_property(fd, crtc_ids[0], DRM_MODE_OBJECT_CRTC,
                                                "ACTIVE");
    uint32_t objects[] = { conn_ids[0], crtc_ids[0], plane_ids[0] };
    const uint32_t object_types[] = {
        DRM_MODE_OBJECT_CONNECTOR, DRM_MODE_OBJECT_CRTC, DRM_MODE_OBJECT_PLANE,
    };
    uint32_t counts[] = { 1, 2, 10 };
    uint32_t snapshot_props[] = {
        connector_crtc_id_prop, active_prop, mode_prop,
        fb_prop_id, plane_crtc_id_prop, src_x_prop_id,
        0, 0, 0, 0, 0, 0, 0,
    };
    const char *const geometry[] = {
        "SRC_Y", "SRC_W", "SRC_H", "CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H",
    };
    for (unsigned i = 0; i < sizeof(geometry) / sizeof(*geometry); i++)
        snapshot_props[6 + i] = find_object_property(fd, plane_ids[0],
                                                    DRM_MODE_OBJECT_PLANE, geometry[i]);
    for (unsigned i = 0; i < sizeof(snapshot_props) / sizeof(*snapshot_props); i++)
        REQUIRE(snapshot_props[i] != 0, "scanout snapshot property is discoverable");
    uint64_t initial_props[sizeof(snapshot_props) / sizeof(*snapshot_props)] = {0};
    for (unsigned i = 0, offset = 0; i < 3; offset += counts[i++]) {
        REQUIRE_ZERO(read_properties(fd, objects[i], object_types[i],
                                     snapshot_props + offset, initial_props + offset,
                                     counts[i]), "snapshot scanout object properties");
    }
    REQUIRE(initial_props[0] == 0, "idle connector is not routed to a CRTC");
    REQUIRE(initial_props[1] == 0 && initial_props[2] == 0 &&
            initial_props[3] == 0 && initial_props[4] == 0,
            "atomic properties agree that CRTC and plane are idle");
    REQUIRE(conn.count_modes > 0 && conn.count_modes <= 64 &&
            modes[0].hdisplay > 0 && modes[0].vdisplay > 0,
            "connector supplies a usable mode");

    uint64_t period_ns = modes[0].clock != 0
        ? (uint64_t)modes[0].htotal * modes[0].vtotal * 1000000ULL / modes[0].clock
        : 1000000000ULL / (modes[0].vrefresh ? modes[0].vrefresh : 60);
    CHECK(period_ns > 0, "advertised mode has a valid vblank period");
    if (period_ns == 0) goto cleanup;

    struct drm_mode_create_dumb cdumb = {
        .width = modes[0].hdisplay, .height = modes[0].vdisplay, .bpp = 32,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &cdumb), "CREATE_DUMB");
    handle = cdumb.handle;
    REQUIRE(handle != 0, "scanout dumb buffer has a valid handle");
    struct drm_mode_fb_cmd2 fb = {
        .width = cdumb.width, .height = cdumb.height,
        .pixel_format = DRM_FORMAT_XRGB8888,
        .handles = { cdumb.handle, 0, 0, 0 },
        .pitches = { cdumb.pitch, 0, 0, 0 },
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &fb), "ADDFB2 XRGB view");
    xrgb_fb_id = fb.fb_id;
    REQUIRE(xrgb_fb_id != 0, "XRGB view has a valid framebuffer ID");
    /* Keep the XRGB view live while using ARGB views of the same allocation. */
    fb.fb_id = 0;
    fb.pixel_format = DRM_FORMAT_ARGB8888;
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_ADDFB2, &fb), "ADDFB2 ARGB view of the same dumb buffer");
    REQUIRE(fb.fb_id != xrgb_fb_id, "ARGB and XRGB views have distinct framebuffer IDs");
    argb_fb_id = fb.fb_id;
    REQUIRE(argb_fb_id != 0, "ARGB view has a valid framebuffer ID");
    struct drm_mode_crtc setcrtc = {
        .crtc_id = crtc_ids[0], .fb_id = fb.fb_id,
        .mode_valid = 1, .mode = modes[0],
        .set_connectors_ptr = (uint64_t)(uintptr_t)conn_ids,
        .count_connectors = 1,
    };
    /* Even an ioctl that reports failure might have changed hardware state. */
    scanout_touched = 1;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &setcrtc), "SETCRTC");

    if (cursor_plane_id)
        check_cursor(fd, crtc_ids[0], cursor_plane_id);
    check_binding(fd, plane_ids[0], crtc_ids[0], fb.fb_id);

    /* A different FB ID is essential: flipping to the original buffer cannot
     * detect stale bindings. Both framebuffers may share the same GEM pages. */
    struct drm_mode_fb_cmd2 next_fb = fb;
    next_fb.fb_id = 0;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &next_fb), "ADDFB2 ARGB flip target");

    REQUIRE(next_fb.fb_id != argb_fb_id && next_fb.fb_id != xrgb_fb_id,
            "flip target is a distinct framebuffer");
    flip_fb_id = next_fb.fb_id;
    REQUIRE(flip_fb_id != 0, "flip target has a valid framebuffer ID");

    /* The virtual output has no legacy gamma table. A zero-sized read
     * needs no storage. A write checks support before validating length. */
    struct drm_mode_crtc_lut lut = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETGAMMA, &lut), 0, "empty gamma read");
    lut.gamma_size = 1;
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_GETGAMMA, &lut), EINVAL, "wrong gamma length");
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_SETGAMMA, &lut), ENOSYS, "no legacy gamma support");

    struct drm_crtc_get_sequence before_flip = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &before_flip), "GET_SEQUENCE before flip");

    /* --- page flip with event --- */
    struct drm_mode_crtc_page_flip flip = {
        .crtc_id = crtc_ids[0], .fb_id = next_fb.fb_id,
        .flags = DRM_MODE_PAGE_FLIP_EVENT,
        .user_data = 0xdeadbeefcafebabeULL,
    };
    struct drm_mode_crtc_page_flip unsupported_flip = flip;
    unsupported_flip.flags = 0x02; /* async is not implemented */
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &unsupported_flip), EINVAL,
              "PAGE_FLIP rejects unsupported async flag");
    unsupported_flip = flip;
    unsupported_flip.reserved = 1;
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &unsupported_flip), EINVAL,
              "PAGE_FLIP rejects nonzero reserved field");
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &flip), "PAGE_FLIP (with event)");
    check_binding(fd, plane_ids[0], crtc_ids[0], next_fb.fb_id);

    struct pollfd pfd = { .fd = fd, .events = POLLIN };
    int pr = poll(&pfd, 1, 2000);
    REQUIRE(pr == 1 && (pfd.revents & POLLIN), "poll returns POLLIN");

    struct drm_event_vblank ev = {0};
    ssize_t n = read(fd, &ev, sizeof(ev));
    REQUIRE(n == (ssize_t)sizeof(ev), "read returns full drm_event_vblank");
    CHECK(ev.base.type == DRM_EVENT_FLIP_COMPLETE,
          "event type == FLIP_COMPLETE");
    CHECK(ev.base.length == sizeof(ev), "event length == sizeof(event)");
    CHECK(ev.user_data == 0xdeadbeefcafebabeULL,
          "event user_data round-trips");
    CHECK(ev.crtc_id == crtc_ids[0], "event crtc_id matches");
    uint32_t seq1 = ev.sequence;

    /* 队列空时 read 应该 EAGAIN（fd 是 O_NONBLOCK）。 */
    char buf[64] = {0};
    CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "empty read returns EAGAIN");

    /* A relative zero request queries the current sequence. Absolute zero
     * can instead name a distant target once the 32-bit counter has advanced. */
    union drm_wait_vblank wv1 = {0}, wv2 = {0};
    CHECK_RET(query_vblank(fd, &wv1), 0, "WAIT_VBLANK 1");
    CHECK_RET(query_vblank(fd, &wv2), 0, "WAIT_VBLANK 2");
    CHECK(wv2.reply.sequence >= wv1.reply.sequence, "vblank seq monotonic");
    CHECK(wv2.reply.sequence >= seq1, "vblank seq >= flip seq");

    /* --- CRTC_GET_SEQUENCE：active 报告 + 序列号推进率 --- */
    uint64_t t1_lo_ns, t1_hi_ns, t2_lo_ns, t2_hi_ns;
    struct drm_crtc_get_sequence gseq1 = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(sample_sequence(fd, &gseq1, &t1_lo_ns, &t1_hi_ns),
                 "CRTC_GET_SEQUENCE works");
    CHECK(gseq1.active == 1, "GET_SEQUENCE active == 1 after SETCRTC");
    CHECK(gseq1.sequence_ns > 0, "GET_SEQUENCE timestamp positive");
    CHECK(gseq1.sequence >= seq1, "GET_SEQUENCE sequence >= flip seq");
    int64_t flip_edge_ns = (int64_t)ev.tv_sec * 1000000000LL
                         + (int64_t)ev.tv_usec * 1000;
    /* The first active edge after a disable starts a new epoch. If the flip
     * still reports the previously completed edge, compare against its
     * pre-flip sample rather than extrapolating backward across that gap. */
    int64_t expected_edge_ns = seq1 == before_flip.sequence
                             ? before_flip.sequence_ns
                             : gseq1.sequence_ns
                               - (int64_t)(gseq1.sequence - seq1) * (int64_t)period_ns;
    CHECK(expected_edge_ns >= flip_edge_ns && expected_edge_ns - flip_edge_ns < 1000,
          "flip timestamp identifies its sequence's vblank edge");

    /* Wait for frame progress, then check the rate against an independent clock.
     * The poll timeout only bounds a stalled display. */
    const uint64_t frames = 8;
    struct drm_crtc_queue_sequence qseq = {
        .crtc_id = crtc_ids[0],
        .flags = DRM_CRTC_SEQUENCE_RELATIVE,
        .sequence = frames,
        .user_data = 0xfeedfacefeedfaceULL,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &qseq),
                 "QUEUE_SEQUENCE accepts relative target");
    CHECK(qseq.sequence >= gseq1.sequence + frames,
          "relative QUEUE_SEQUENCE returns an absolute target");
    struct pollfd qpfd = { .fd = fd, .events = POLLIN };
    pr = poll(&qpfd, 1, 1000);
    REQUIRE(pr == 1 && (qpfd.revents & POLLIN), "poll wakes for queued sequence event");
    struct drm_event_crtc_sequence seq_ev = {0};
    n = read(fd, &seq_ev, sizeof(seq_ev));
    REQUIRE(n == (ssize_t)sizeof(seq_ev), "read returns drm_event_crtc_sequence");
    CHECK(seq_ev.base.type == DRM_EVENT_CRTC_SEQUENCE,
          "event type == CRTC_SEQUENCE");
    CHECK(seq_ev.base.length == sizeof(seq_ev),
          "crtc_sequence event length == sizeof(struct)");
    CHECK((uint64_t)seq_ev.user_data == 0xfeedfacefeedfaceULL,
          "sequence event user_data round-trips");
    CHECK(seq_ev.sequence >= qseq.sequence,
          "sequence event fired at or after target");

    struct drm_crtc_get_sequence gseq2 = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(sample_sequence(fd, &gseq2, &t2_lo_ns, &t2_hi_ns),
                 "CRTC_GET_SEQUENCE second query");
    CHECK(seq_ev.tv_ns >= gseq1.sequence_ns && seq_ev.tv_ns <= gseq2.sequence_ns,
          "sequence event timestamp monotonic");
    REQUIRE(gseq2.sequence >= seq_ev.sequence && gseq2.sequence >= gseq1.sequence,
            "GET_SEQUENCE covers the delivered event");
    uint64_t seq_delta = gseq2.sequence - gseq1.sequence;
    uint64_t min_elapsed_ns = t2_lo_ns > t1_hi_ns ? t2_lo_ns - t1_hi_ns : 0;
    uint64_t max_elapsed_ns = t2_hi_ns > t1_lo_ns ? t2_hi_ns - t1_lo_ns : 0;
    uint64_t min_expected = min_elapsed_ns / period_ns;
    uint64_t max_expected = max_elapsed_ns / period_ns;
    printf("  INFO | measured frames=%llu expected=%llu..%llu period_ns=%llu\n",
           (unsigned long long)seq_delta, (unsigned long long)min_expected,
           (unsigned long long)max_expected, (unsigned long long)period_ns);
    CHECK(seq_delta >= frames &&
              seq_delta + 2 >= min_expected &&
              seq_delta <= max_expected + 2,
          "sequence advances at the advertised mode rate for measured elapsed time");
    int64_t seq_ns_delta = gseq2.sequence_ns - gseq1.sequence_ns;
    uint64_t expected_ns = seq_delta * period_ns;
    uint64_t ns_diff = seq_ns_delta > 0
                     ? ((uint64_t)seq_ns_delta >= expected_ns
                            ? (uint64_t)seq_ns_delta - expected_ns
                            : expected_ns - (uint64_t)seq_ns_delta)
                     : UINT64_MAX;
    CHECK(seq_ns_delta > 0 && ns_diff <= period_ns,
          "sequence_ns advances proportionally to sequence delta * period_ns");

    struct drm_crtc_get_sequence gseq_bad = { .crtc_id = 0xdeadbeef };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &gseq_bad), ENOENT,
              "GET_SEQUENCE rejects unknown crtc");

    render_seq = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    REQUIRE(render_seq >= 0, "open render node for sequence permissions");
    struct drm_crtc_get_sequence render_get = { .crtc_id = crtc_ids[0] };
    CHECK_ERR(ioctl(render_seq, DRM_IOCTL_CRTC_GET_SEQUENCE, &render_get), EACCES,
              "render node rejects GET_SEQUENCE");
    struct drm_crtc_queue_sequence render_queue = {
        .crtc_id = crtc_ids[0], .flags = DRM_CRTC_SEQUENCE_RELATIVE, .sequence = 2,
    };
    CHECK_ERR(ioctl(render_seq, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &render_queue), EACCES,
              "render node rejects QUEUE_SEQUENCE");
    union drm_wait_vblank render_wait = {0};
    render_wait.req.type = _DRM_VBLANK_RELATIVE;
    CHECK_ERR(syscall(SYS_ioctl, render_seq, DRM_IOCTL_WAIT_VBLANK, &render_wait), EACCES,
              "render node rejects WAIT_VBLANK");
    struct drm_mode_crtc render_crtc = { .crtc_id = crtc_ids[0] };
    CHECK_ERR(ioctl(render_seq, DRM_IOCTL_MODE_GETCRTC, &render_crtc), EACCES,
              "render node rejects KMS queries");
    CHECK_ERR(ioctl(render_seq, DRM_IOCTL_MODE_SETCRTC, &render_crtc), EACCES,
              "render node cannot change the scanout");
    struct drm_mode_create_dumb render_dumb = { .width = 1, .height = 1, .bpp = 32 };
    errno = 0;
    int render_create = ioctl(render_seq, DRM_IOCTL_MODE_CREATE_DUMB, &render_dumb);
    if (render_create == 0)
        render_handle = render_dumb.handle;
    REQUIRE(render_create == -1 && errno == EACCES, "render node rejects KMS buffer creation");
    int render_seq_close = close_owned(&render_seq);
    CHECK_CLEANUP(render_seq_close == 0, "close render sequence probe");
    if (render_seq_close != 0)
        goto cleanup;

    /* --- QUEUE_SEQUENCE 错误路径 --- */
    struct drm_crtc_queue_sequence bad_flags = {
        .crtc_id = crtc_ids[0], .flags = 0x80000000, .sequence = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &bad_flags), EINVAL,
              "QUEUE_SEQUENCE rejects unknown flags");
    struct drm_crtc_queue_sequence bad_crtc = {
        .crtc_id = 0xdeadbeef, .flags = DRM_CRTC_SEQUENCE_RELATIVE, .sequence = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &bad_crtc), ENOENT,
              "QUEUE_SEQUENCE rejects unknown crtc");

    /* --- WAIT_VBLANK _DRM_VBLANK_EVENT：入队而非阻塞 --- */
    union drm_wait_vblank wev = {0};
    wev.req.type = _DRM_VBLANK_EVENT | _DRM_VBLANK_RELATIVE;
    wev.req.sequence = 1;
    wev.req.signal = 0xcafef00dcafebabeULL;
    CHECK_RET(ioctl(fd, DRM_IOCTL_WAIT_VBLANK, &wev), 0,
              "WAIT_VBLANK EVENT returns immediately");
    CHECK(wev.req.signal == 0xcafef00dcafebabeULL && wev.req.pad == 0,
          "WAIT_VBLANK EVENT preserves the request payload");
    struct pollfd wpfd = { .fd = fd, .events = POLLIN };
    pr = poll(&wpfd, 1, 1000);
    CHECK(pr == 1, "poll wakes for vblank event");
    struct drm_event_vblank vev = {0};
    n = read(fd, &vev, sizeof(vev));
    CHECK(n == (ssize_t)sizeof(vev), "read returns drm_event_vblank");
    CHECK(vev.base.type == DRM_EVENT_VBLANK, "event type == VBLANK");
    CHECK(vev.user_data == 0xcafef00dcafebabeULL,
          "vblank event user_data == request.signal");
    CHECK(vev.crtc_id == crtc_ids[0], "vblank event crtc_id matches");

    /* Each fresh open owns its event space; close cancels unexpired events. */
    other = open("/dev/dri/card0", O_RDWR | O_CLOEXEC | O_NONBLOCK);
    REQUIRE(other >= 0, "open independent card0 file");
    struct drm_crtc_queue_sequence immediate = {
        .crtc_id = crtc_ids[0], .flags = DRM_CRTC_SEQUENCE_RELATIVE,
        .user_data = 0xace0, .sequence = 0,
    };
    REQUIRE_ZERO(queue_immediate_sequence(other, crtc_ids[0], 0xace0), "queue immediate event on other open");
    CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "other open's event is isolated");
    n = read(other, &seq_ev, sizeof(seq_ev));
    CHECK(n == (ssize_t)sizeof(seq_ev) && seq_ev.user_data == 0xace0,
          "event belongs to originating open");
    for (unsigned i = 0; i < 128; i++) {
        struct drm_crtc_queue_sequence future = {
            .crtc_id = crtc_ids[0], .flags = DRM_CRTC_SEQUENCE_RELATIVE,
            .sequence = 100000, .user_data = i,
        };
        REQUIRE_ZERO(ioctl(other, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &future), "reserve future event space");
        if (i == 0) {
            struct pollfd future_pfd = { .fd = other, .events = POLLIN };
            CHECK(poll(&future_pfd, 1, 0) == 0,
                  "future sequence event is not delivered early");
        }
    }
    CHECK_ERR(ioctl(other, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &immediate), ENOMEM,
              "ready and future events share a per-open budget");
    int other_close = close_owned(&other);
    CHECK_CLEANUP(other_close == 0, "close independent event file");
    if (other_close != 0)
        goto cleanup;
    struct pollfd isolated = { .fd = fd, .events = POLLIN };
    CHECK(poll(&isolated, 1, 100) == 0, "closing other open cancels its events");

    CHECK_RET(queue_immediate_sequence(fd, crtc_ids[0], 0xface01), 0,
              "queue first immediate event for partial read");
    CHECK_RET(queue_immediate_sequence(fd, crtc_ids[0], 0xface02), 0,
              "queue second immediate event for partial read");
    guard = mmap(NULL, sizeof(seq_ev), PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    REQUIRE(guard != MAP_FAILED, "map inaccessible destination for partial read");
    if (guard != MAP_FAILED) {
        struct drm_event_crtc_sequence first_read = {0}, second_read = {0};
        struct iovec read_iov[2] = {
            { .iov_base = &first_read, .iov_len = sizeof(first_read) },
            { .iov_base = guard, .iov_len = sizeof(second_read) },
        };
        n = syscall(SYS_readv, fd, read_iov, 2);
        CHECK(n == (ssize_t)sizeof(first_read) && first_read.user_data == 0xface01,
              "readv returns bytes copied before the second event faults");
        n = syscall(SYS_read, fd, &second_read, sizeof(second_read));
        CHECK(n == (ssize_t)sizeof(second_read) && second_read.user_data == 0xface02,
              "partial read leaves the faulted event queued");
        int unmapped = munmap(guard, sizeof(seq_ev));
        CHECK_CLEANUP(unmapped == 0, "unmap partial read guard");
        if (unmapped != 0)
            goto cleanup;
        guard = MAP_FAILED;
    }

    /* --- 相对阻塞等待按周期睡眠 --- */
    union drm_wait_vblank wblock = {0};
    wblock.req.type = _DRM_VBLANK_RELATIVE;
    wblock.req.sequence = 2;
    struct drm_crtc_get_sequence wait_before = { .crtc_id = crtc_ids[0] };
    struct drm_crtc_get_sequence wait_after = { .crtc_id = crtc_ids[0] };
    errno = 0;
    long wait_before_result = syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_GET_SEQUENCE,
                                      &wait_before);
    int wait_before_errno = errno;
    struct timespec wait_started = {0}, wait_finished = {0};
    errno = 0;
    int wait_start_clock_result = clock_gettime(CLOCK_MONOTONIC, &wait_started);
    int wait_start_clock_errno = errno;
    errno = 0;
    long wait_result = syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &wblock);
    int wait_errno = errno;
    errno = 0;
    int wait_end_clock_result = clock_gettime(CLOCK_MONOTONIC, &wait_finished);
    int wait_end_clock_errno = errno;
    errno = 0;
    long wait_after_result = syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_GET_SEQUENCE,
                                     &wait_after);
    int wait_after_errno = errno;

    int64_t elapsed_ns = -1;
    if (wait_start_clock_result == 0 && wait_end_clock_result == 0 &&
        wait_started.tv_sec >= 0 &&
        wait_finished.tv_sec >= wait_started.tv_sec) {
        int64_t seconds = (int64_t)wait_finished.tv_sec - (int64_t)wait_started.tv_sec;
        int64_t nanoseconds = (int64_t)wait_finished.tv_nsec - (int64_t)wait_started.tv_nsec;
        if (seconds <= INT64_MAX / 1000000000LL) {
            int64_t base_ns = seconds * 1000000000LL;
            if (nanoseconds <= INT64_MAX - base_ns)
                elapsed_ns = base_ns + nanoseconds;
        }
    }
    printf("  INFO | WAIT_VBLANK relative 2 ret=%ld errno=%d elapsed_ns=%lld "
           "period_ns=%llu before=(ret=%ld errno=%d active=%u seq=%llu ns=%lld) "
           "reply=(seq=%u sec=%lld usec=%lld) after=(ret=%ld errno=%d active=%u seq=%llu ns=%lld)\n",
           wait_result, wait_errno, (long long)elapsed_ns,
           (unsigned long long)period_ns,
           wait_before_result, wait_before_errno, wait_before.active,
           (unsigned long long)wait_before.sequence, (long long)wait_before.sequence_ns,
           wblock.reply.sequence, (long long)wblock.reply.tv_sec,
           (long long)wblock.reply.tv_usec,
           wait_after_result, wait_after_errno, wait_after.active,
           (unsigned long long)wait_after.sequence, (long long)wait_after.sequence_ns);

    CHECK(wait_start_clock_result == 0,
          "CLOCK_MONOTONIC starts relative WAIT_VBLANK measurement");
    if (wait_start_clock_result != 0)
        printf("  INFO | WAIT_VBLANK start clock errno=%d\n", wait_start_clock_errno);
    CHECK(wait_end_clock_result == 0,
          "CLOCK_MONOTONIC ends relative WAIT_VBLANK measurement");
    if (wait_end_clock_result != 0)
        printf("  INFO | WAIT_VBLANK end clock errno=%d\n", wait_end_clock_errno);
    CHECK(wait_before_result == 0,
          "GET_SEQUENCE before relative WAIT_VBLANK succeeds");
    CHECK(wait_after_result == 0,
          "GET_SEQUENCE after relative WAIT_VBLANK succeeds");
    CHECK_RET(wait_result, 0, "WAIT_VBLANK relative 2 blocks");
    CHECK(wait_before.active == 1 && wait_after.active == 1,
          "relative WAIT_VBLANK snapshots show the CRTC active");

    int sequence_range_valid = wait_before.sequence <= wait_after.sequence &&
        wait_after.sequence - wait_before.sequence <= UINT32_MAX;
    uint32_t reply_delta = wblock.reply.sequence - (uint32_t)wait_before.sequence;
    int reply_sequence_valid = sequence_range_valid && reply_delta >= 2 &&
        (uint64_t)reply_delta <= wait_after.sequence - wait_before.sequence &&
        wait_before.sequence <= UINT64_MAX - reply_delta;
    CHECK(reply_sequence_valid,
          "relative WAIT_VBLANK reply advances at least two sequences within snapshots");

    int reply_timestamp_valid = wblock.reply.tv_sec >= 0 &&
        wblock.reply.tv_usec >= 0 && wblock.reply.tv_usec < 1000000 &&
        wblock.reply.tv_sec <= (INT64_MAX - wblock.reply.tv_usec * 1000) / 1000000000LL;
    int edge_matches_sequence = 0;
    if (reply_sequence_valid && reply_timestamp_valid && period_ns <= INT64_MAX) {
        uint64_t after_reply_delta = wait_after.sequence -
            (wait_before.sequence + reply_delta);
        if (period_ns == 0 || after_reply_delta <= (uint64_t)INT64_MAX / period_ns) {
            int64_t edge_offset_ns = (int64_t)(after_reply_delta * period_ns);
            int64_t reply_edge_ns = wblock.reply.tv_sec * 1000000000LL +
                                    wblock.reply.tv_usec * 1000;
            if (wait_after.sequence_ns >= edge_offset_ns) {
                int64_t expected_edge_ns = wait_after.sequence_ns - edge_offset_ns;
                edge_matches_sequence = expected_edge_ns >= reply_edge_ns &&
                    expected_edge_ns - reply_edge_ns < 1000;
            }
        }
    }
    CHECK(reply_timestamp_valid && edge_matches_sequence,
          "relative WAIT_VBLANK reply timestamp matches its sequence edge");

    if (!check_vblank_signal_interrupt(fd))
        goto cleanup;

    /* --- 队列再次清空 --- */
    CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "event queue drained");

    /* Keep the CRTC active while disabling its primary plane. Linux requires
     * the plane CRTC_ID and FB_ID to be cleared together. */
    uint32_t plane_obj = plane_ids[0], plane_prop_count = 2;
    uint32_t plane_state_props[2] = { fb_prop_id, plane_crtc_id_prop };
    uint64_t plane_state_values[2] = { 0, 0 };
    struct drm_mode_atomic detach_fb = {
        .count_objs = 1,
        .objs_ptr = (uint64_t)(uintptr_t)&plane_obj,
        .count_props_ptr = (uint64_t)(uintptr_t)&plane_prop_count,
        .props_ptr = (uint64_t)(uintptr_t)plane_state_props,
        .prop_values_ptr = (uint64_t)(uintptr_t)plane_state_values,
    };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_ATOMIC, &detach_fb), "atomic disable primary plane while CRTC stays active");
    struct drm_mode_get_plane disabled_plane = { .plane_id = plane_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &disabled_plane), 0,
              "GETPLANE after primary plane disable");
    CHECK(disabled_plane.fb_id == 0 && disabled_plane.crtc_id == 0,
          "primary plane reports no framebuffer or CRTC binding");
    struct drm_mode_crtc unbound_crtc = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &unbound_crtc), 0,
              "GETCRTC after primary plane disable");
    CHECK(unbound_crtc.fb_id == 0 && unbound_crtc.mode_valid == 1,
          "CRTC mode remains enabled without primary FB");
    struct drm_crtc_get_sequence unbound_seq = { .crtc_id = crtc_ids[0] };
    CHECK_RET(syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &unbound_seq), 0,
              "GET_SEQUENCE accepts active CRTC without primary FB");
    CHECK(unbound_seq.active == 1, "unbound active CRTC reports active vblank");
    union drm_wait_vblank unbound_wait = {0};
    unbound_wait.req.type = _DRM_VBLANK_RELATIVE;
    unbound_wait.req.sequence = 1;
    CHECK_RET(syscall(SYS_ioctl, fd, DRM_IOCTL_WAIT_VBLANK, &unbound_wait), 0,
              "WAIT_VBLANK works without primary FB");
    struct drm_crtc_queue_sequence unbound_event = {
        .crtc_id = crtc_ids[0], .flags = DRM_CRTC_SEQUENCE_RELATIVE,
        .sequence = 1, .user_data = 0xfeed0001,
    };
    CHECK_RET(syscall(SYS_ioctl, fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &unbound_event), 0,
              "QUEUE_SEQUENCE works without primary FB");
    struct pollfd unbound_pfd = { .fd = fd, .events = POLLIN };
    CHECK(poll(&unbound_pfd, 1, 1000) == 1,
          "active unbound CRTC delivers queued sequence");
    n = read(fd, &seq_ev, sizeof(seq_ev));
    CHECK(n == (ssize_t)sizeof(seq_ev) && seq_ev.user_data == 0xfeed0001,
          "unbound CRTC sequence event is readable");
    plane_state_values[0] = next_fb.fb_id;
    plane_state_values[1] = crtc_ids[0];
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_ATOMIC, &detach_fb), "atomic restore primary FB");
    check_binding(fd, plane_ids[0], crtc_ids[0], next_fb.fb_id);

    /* GETCRTC returns CRTC mode/framebuffer only. Connector attachment is
     * reported by the connector's atomic CRTC_ID property. */
    struct drm_mode_crtc getc = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &getc), 0, "GETCRTC readback");
    CHECK(getc.fb_id == next_fb.fb_id, "GETCRTC fb_id follows PAGE_FLIP");
    CHECK(object_property_value(fd, conn_ids[0], DRM_MODE_OBJECT_CONNECTOR,
                                connector_crtc_id_prop) == crtc_ids[0],
          "connector CRTC_ID property matches SETCRTC attachment");
    CHECK(getc.mode_valid == 1, "GETCRTC mode_valid == 1");
    CHECK(getc.mode.hdisplay == modes[0].hdisplay,
          "GETCRTC mode.hdisplay matches");

    /* Linux cannot look up this connector ID, so SETCRTC returns ENOENT. */
    uint32_t bogus_conn = 0xdeadbeef;
    struct drm_mode_crtc bad_conn = {
        .crtc_id = crtc_ids[0], .fb_id = fb.fb_id,
        .mode_valid = 1, .mode = modes[0],
        .set_connectors_ptr = (uint64_t)(uintptr_t)&bogus_conn,
        .count_connectors = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &bad_conn), ENOENT,
              "SETCRTC rejects unknown connector");

    /* A rejected SETCRTC must leave the actual connector property unchanged. */
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &getc), 0,
              "GETCRTC after failed SETCRTC");
    CHECK(getc.fb_id == next_fb.fb_id,
          "GETCRTC fb_id unchanged after failed SETCRTC");
    CHECK(object_property_value(fd, conn_ids[0], DRM_MODE_OBJECT_CONNECTOR,
                                connector_crtc_id_prop) == crtc_ids[0],
          "failed SETCRTC leaves connector CRTC_ID unchanged");
    check_binding(fd, plane_ids[0], crtc_ids[0], next_fb.fb_id);

    /* Linux rejects a disable request that still names connectors and leaves
     * the previously committed state intact. */
    struct drm_mode_crtc bad_disable = {
        .crtc_id = crtc_ids[0],
        .set_connectors_ptr = (uint64_t)(uintptr_t)conn_ids,
        .count_connectors = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &bad_disable), EINVAL,
              "disable CRTC rejects connectors");
    check_binding(fd, plane_ids[0], crtc_ids[0], next_fb.fb_id);

    if (!check_vblank_timeout(fd))
        goto cleanup;
    struct drm_crtc_get_sequence before_disable = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &before_disable), 0,
              "query sequence before disable");
    struct drm_crtc_queue_sequence suspended = {
        .crtc_id = crtc_ids[0], .flags = DRM_CRTC_SEQUENCE_RELATIVE,
        .sequence = 100000, .user_data = 0xadd00ff,
    };
    CHECK_RET(ioctl(fd, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &suspended), 0,
              "queue event before disabling CRTC");
    other_disable = open("/dev/dri/card0", O_RDWR | O_CLOEXEC | O_NONBLOCK);
    REQUIRE(other_disable >= 0, "open independent file for disable event");
    union drm_wait_vblank other_pending = {0};
    other_pending.req.type = _DRM_VBLANK_RELATIVE | _DRM_VBLANK_EVENT;
    other_pending.req.sequence = 100000;
    other_pending.req.signal = 0xadd00fe;
    REQUIRE_ZERO(syscall(SYS_ioctl, other_disable, DRM_IOCTL_WAIT_VBLANK, &other_pending), "queue vblank event on independent file");
    REQUIRE_ZERO(pipe(ready_pipe), "create disable waiter synchronization pipe");
    waiter = fork();
    REQUIRE(waiter >= 0, "fork waiter for concurrent CRTC disable");
    if (waiter == 0) {
        close(ready_pipe[0]);
        _exit(vblank_wait_child(fd, crtc_ids[0], ready_pipe[1]));
    }
    int closed_write = close_owned(&ready_pipe[1]);
    CHECK_CLEANUP(closed_write == 0, "close parent disable waiter pipe writer");
    if (closed_write != 0)
        goto cleanup;
    char ready;
    int blocked = read(ready_pipe[0], &ready, 1) == 1 && ready == 'R' &&
                  wait_for_vblank_sleep(waiter) == 0;
    REQUIRE(blocked, "WAIT_VBLANK is blocked before CRTC disable");
    struct drm_mode_crtc disable = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_SETCRTC, &disable), "disable CRTC");
    int wait_status;
    pid_t waited = reap_waiter(waiter, &wait_status);
    int reaped = waited == waiter;
    if (reaped || errno == ECHILD)
        waiter = -1;
    REQUIRE(reaped && WIFEXITED(wait_status) && WEXITSTATUS(wait_status) == 0,
            "concurrent disable completes WAIT_VBLANK with frozen sequence");
    struct drm_wait_vblank_reply completed_wait = {0};
    ssize_t completed_wait_bytes = read(ready_pipe[0], &completed_wait, sizeof(completed_wait));
    CHECK_CLEANUP(close_owned(&ready_pipe[0]) == 0, "close disable waiter pipe reader");
    check_binding(fd, plane_ids[0], crtc_ids[0], 0);
    struct drm_mode_crtc disabled_crtc = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &disabled_crtc), 0,
              "GETCRTC after explicit disable");
    CHECK(disabled_crtc.mode_valid == 0,
          "explicit disable clears the CRTC mode");
    struct pollfd suspended_pfd = { .fd = fd, .events = POLLIN };
    CHECK(poll(&suspended_pfd, 1, 1000) == 1,
          "queued vblank completes when CRTC is disabled");
    struct drm_event_crtc_sequence resumed_event = {0};
    n = read(fd, &resumed_event, sizeof(resumed_event));
    CHECK(n == (ssize_t)sizeof(resumed_event) &&
          resumed_event.user_data == 0xadd00ff &&
          resumed_event.sequence >= before_disable.sequence &&
          resumed_event.sequence < suspended.sequence &&
          completed_wait_bytes == (ssize_t)sizeof(completed_wait) &&
          completed_wait.sequence == (uint32_t)resumed_event.sequence &&
          completed_wait.tv_sec * 1000000000LL + completed_wait.tv_usec * 1000 <= resumed_event.tv_ns &&
          resumed_event.tv_ns - (completed_wait.tv_sec * 1000000000LL + completed_wait.tv_usec * 1000) < 1000,
          "disabled event carries the current rather than target sequence");
    struct pollfd other_pfd = { .fd = other_disable, .events = POLLIN };
    CHECK(poll(&other_pfd, 1, 1000) == 1,
          "disable completes queued event on independent file");
    struct drm_event_vblank other_event = {0};
    n = read(other_disable, &other_event, sizeof(other_event));
    CHECK(n == (ssize_t)sizeof(other_event) &&
          other_event.user_data == 0xadd00fe &&
          other_event.sequence == (uint32_t)resumed_event.sequence &&
          (int64_t)other_event.tv_sec * 1000000000LL +
          (int64_t)other_event.tv_usec * 1000 <= resumed_event.tv_ns &&
          resumed_event.tv_ns - ((int64_t)other_event.tv_sec * 1000000000LL +
          (int64_t)other_event.tv_usec * 1000) < 1000,
          "both disabled events describe the same frozen edge");
    int other_disable_close = close_owned(&other_disable);
    CHECK_CLEANUP(other_disable_close == 0, "close independent disable event file");
    if (other_disable_close != 0)
        goto cleanup;
    uint32_t plane = plane_ids[0], count = 1;
    uint64_t src_x = 1;
    struct drm_mode_atomic plane_only = {
        .count_objs = 1,
        .objs_ptr = (uint64_t)(uintptr_t)&plane,
        .count_props_ptr = (uint64_t)(uintptr_t)&count,
        .props_ptr = (uint64_t)(uintptr_t)&src_x_prop_id,
        .prop_values_ptr = (uint64_t)(uintptr_t)&src_x,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &plane_only), "inactive plane property update");
    struct drm_crtc_get_sequence inactive = { .crtc_id = crtc_ids[0] };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &inactive), EINVAL,
              "plane-only update does not activate CRTC");
    setcrtc.fb_id = next_fb.fb_id;
    struct timespec reenable_start, reenable_end;
    REQUIRE_ZERO(clock_gettime(CLOCK_MONOTONIC, &reenable_start),
                 "read clock before re-enable measurement");
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &setcrtc), "re-enable CRTC");
    struct drm_crtc_get_sequence after_enable = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &after_enable), 0,
              "query sequence after re-enable");
    REQUIRE_ZERO(clock_gettime(CLOCK_MONOTONIC, &reenable_end),
                 "read clock after re-enable measurement");
    uint64_t reenabled_ns = (uint64_t)(reenable_end.tv_sec - reenable_start.tv_sec)
                            * 1000000000ULL + reenable_end.tv_nsec - reenable_start.tv_nsec;
    /* Modeset adds one. The first query can enable the timer partway
     * through a frame, so match elapsed_frames()'s nearest-frame rounding. */
    uint64_t active_frames = reenabled_ns / period_ns;
    active_frames += reenabled_ns % period_ns >= period_ns - period_ns / 2;
    CHECK(after_enable.sequence > resumed_event.sequence &&
          after_enable.sequence - resumed_event.sequence - 1 <= active_frames,
          "disabled interval does not advance vblank sequence");
    check_binding(fd, plane_ids[0], crtc_ids[0], next_fb.fb_id);
    struct drm_crtc_get_sequence after_event = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &after_event), 0,
              "query sequence after disable event");
    CHECK(after_event.sequence >= resumed_event.sequence &&
          resumed_event.tv_ns == before_disable.sequence_ns +
          (int64_t)(resumed_event.sequence - before_disable.sequence) * (int64_t)period_ns,
          "disabled event timestamp identifies the frozen edge");

    /* --- RMFB detaches the removed FB while the active CRTC remains enabled --- */
    uint32_t old_fb_id = next_fb.fb_id;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_RMFB, &flip_fb_id), "RMFB");
    flip_fb_id = 0;
    /* Linux atomic_remove_fb first detaches planes; this backend accepts an
     * active CRTC without a primary FB, so removal need not disable the CRTC
     * or detach its connector. */
    CHECK_RET(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &getc), 0,
              "GETCRTC after RMFB");
    CHECK(getc.fb_id == 0 && getc.mode_valid == 1,
          "RMFB detaches the FB but preserves the active CRTC mode");
    check_binding(fd, plane_ids[0], crtc_ids[0], 0);
    CHECK(object_property_value(fd, conn_ids[0], DRM_MODE_OBJECT_CONNECTOR,
                                connector_crtc_id_prop) == crtc_ids[0],
          "RMFB leaves the active connector attached to the CRTC");

    struct drm_crtc_get_sequence gseq_unbound = { .crtc_id = crtc_ids[0] };
    CHECK_RET(ioctl(fd, DRM_IOCTL_CRTC_GET_SEQUENCE, &gseq_unbound), 0,
              "GET_SEQUENCE accepts active CRTC after RMFB");
    CHECK(gseq_unbound.active == 1,
          "RMFB preserves active vblank on an unbound CRTC");

    struct drm_mode_crtc bad_fb = {
        .crtc_id = crtc_ids[0], .fb_id = old_fb_id,
        .mode_valid = 1, .mode = modes[0],
        .set_connectors_ptr = (uint64_t)(uintptr_t)conn_ids,
        .count_connectors = 1,
    };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &bad_fb), ENOENT,
              "SETCRTC rejects nonexistent fb_id");

    int xrgb_removed = syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_RMFB, &xrgb_fb_id);
    CHECK_CLEANUP(xrgb_removed == 0, "release the independent XRGB view");
    if (xrgb_removed != 0)
        goto cleanup;
    xrgb_fb_id = 0;

    /* Linux lastclose restores an in-kernel DRM client when one exists, but
     * does not promise to reset user KMS state on drivers without such a client. */
    struct drm_mode_create_blob mode_blob = {
        .data = (uint64_t)(uintptr_t)&modes[0],
        .length = sizeof(modes[0]),
    };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_CREATEPROPBLOB, &mode_blob), "CREATEPROPBLOB for unbound mode");
    blob_id = mode_blob.blob_id;
    REQUIRE(blob_id != 0, "unbound CRTC mode has a valid blob ID");
    CHECK(mode_prop != 0, "CRTC has 'MODE_ID' property");
    uint32_t crtc_obj = crtc_ids[0], crtc_count = 1;
    uint64_t mode_value = mode_blob.blob_id;
    struct drm_mode_atomic unbound_mode = {
        .flags = DRM_MODE_ATOMIC_ALLOW_MODESET,
        .count_objs = 1,
        .objs_ptr = (uint64_t)(uintptr_t)&crtc_obj,
        .count_props_ptr = (uint64_t)(uintptr_t)&crtc_count,
        .props_ptr = (uint64_t)(uintptr_t)&mode_prop,
        .prop_values_ptr = (uint64_t)(uintptr_t)&mode_value,
    };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_ATOMIC, &unbound_mode), "commit unbound CRTC mode");
    struct drm_mode_crtc before_close = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_GETCRTC, &before_close), "GETCRTC before final close");
    REQUIRE(before_close.mode_valid == 1 && before_close.fb_id == 0,
          "unbound mode is committed before close");
    render = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    REQUIRE(render >= 0, "render node opens for device-wide lastclose test");
    /* Intentionally release the card file's remaining FB, handle and blob
     * ownership via close, leaving the unbound CRTC mode for lastclose. */
    lastclose_attempted = 1;
    int card_closed = close_owned(&fd);
    CHECK_CLEANUP(card_closed == 0, "close original card0 for lastclose test");
    argb_fb_id = handle = blob_id = 0;
    int render_closed = close_owned(&render);
    CHECK_CLEANUP(render_closed == 0, "close render node to trigger device lastclose");
    if (card_closed != 0 || render_closed != 0)
        goto cleanup;
    reopen_attempted = 1;
    fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC | O_NONBLOCK);
    CHECK_CLEANUP(fd >= 0, "reopen card0 after device lastclose");
    if (fd < 0)
        goto cleanup;
    struct drm_mode_crtc after_close = { .crtc_id = crtc_ids[0] };
    REQUIRE_ZERO(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_GETCRTC, &after_close),
                 "GETCRTC after device lastclose");
    check_binding(fd, plane_ids[0], crtc_ids[0], after_close.fb_id);

cleanup:
    if (scanout_touched) {
        /* Lastclose is a behavior under test, never proof of restoration. */
        if (lastclose_attempted && !reopen_attempted) {
            fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC | O_NONBLOCK);
            CHECK_CLEANUP(fd >= 0, "reopen card0 for scanout cleanup");
        }
        if (fd >= 0) {
            if (lastclose_attempted) {
                struct drm_mode_crtc reset = { .crtc_id = initial.crtc_id };
                CHECK_CLEANUP(syscall(SYS_ioctl, fd, DRM_IOCTL_MODE_SETCRTC, &reset) == 0,
                              "restore initially disabled CRTC after lastclose test");
                CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &atomic_cap) == 0,
                              "re-enable ATOMIC on reopened card0 for scanout cleanup");
            }
            struct drm_mode_atomic restore = {
                .flags = DRM_MODE_ATOMIC_ALLOW_MODESET, .count_objs = 3,
                .objs_ptr = (uint64_t)(uintptr_t)objects,
                .count_props_ptr = (uint64_t)(uintptr_t)counts,
                .props_ptr = (uint64_t)(uintptr_t)snapshot_props,
                .prop_values_ptr = (uint64_t)(uintptr_t)initial_props,
            };
            CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &restore) == 0,
                          "restore connector, CRTC and primary plane snapshot");
            const char *const names[] = { "connector", "CRTC", "primary plane" };
            uint64_t values[10] = {0};
            for (unsigned i = 0, offset = 0; i < 3; offset += counts[i++]) {
                char msg[96];
                snprintf(msg, sizeof(msg), "read back restored %s properties", names[i]);
                errno = 0;
                int readback = read_properties(fd, objects[i], object_types[i],
                                               snapshot_props + offset, values, counts[i]);
                CHECK_CLEANUP(readback == 0, msg);
                if (readback == 0) {
                    snprintf(msg, sizeof(msg), "%s properties match snapshot", names[i]);
                    errno = 0;
                    CHECK_CLEANUP(memcmp(values, initial_props + offset,
                                         counts[i] * sizeof(*values)) == 0, msg);
                }
            }
            struct drm_mode_get_plane plane_back = { .plane_id = plane_ids[0] };
            struct drm_mode_crtc crtc_back = { .crtc_id = initial.crtc_id };
            int plane_read = ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &plane_back);
            CHECK_CLEANUP(plane_read == 0, "GETPLANE after scanout restore");
            int crtc_read = ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &crtc_back);
            CHECK_CLEANUP(crtc_read == 0, "GETCRTC after scanout restore");
            if (plane_read == 0 && crtc_read == 0) {
                errno = 0;
                CHECK_CLEANUP(crtc_back.mode_valid == initial.mode_valid &&
                              crtc_back.fb_id == initial.fb_id &&
                              plane_back.fb_id == pl.fb_id && plane_back.crtc_id == pl.crtc_id,
                              "legacy CRTC and plane bindings match the snapshot");
            }
        }
    }
    if (render >= 0)
        CHECK_CLEANUP(close_owned(&render) == 0, "close lastclose test render fd");
    if (waiter > 0) {
        CHECK_CLEANUP(kill(waiter, SIGKILL) == 0 || errno == ESRCH, "stop disable waiter");
        pid_t result = reap_waiter(waiter, NULL);
        CHECK_CLEANUP(result == waiter, "reap disable waiter before closing card0");
    }
    if (ready_pipe[1] >= 0)
        CHECK_CLEANUP(close_owned(&ready_pipe[1]) == 0, "close disable waiter pipe writer");
    if (ready_pipe[0] >= 0)
        CHECK_CLEANUP(close_owned(&ready_pipe[0]) == 0, "close disable waiter pipe reader");
    if (other_disable >= 0)
        CHECK_CLEANUP(close_owned(&other_disable) == 0, "close independent disable event file");
    if (guard != MAP_FAILED)
        CHECK_CLEANUP(munmap(guard, sizeof(struct drm_event_crtc_sequence)) == 0,
                      "unmap partial read guard");
    if (other >= 0)
        CHECK_CLEANUP(close_owned(&other) == 0, "close independent event file");
    if (render_handle) {
        struct drm_gem_close gem = { .handle = render_handle };
        CHECK_CLEANUP(ioctl(render_seq, DRM_IOCTL_GEM_CLOSE, &gem) == 0,
                      "close unexpected render GEM handle");
    }
    if (render_seq >= 0)
        CHECK_CLEANUP(close_owned(&render_seq) == 0, "close render sequence probe");
    if (blob_id) {
        struct drm_mode_destroy_blob blob = { .blob_id = blob_id };
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_DESTROYPROPBLOB, &blob) == 0,
                      "destroy unbound CRTC mode blob");
    }
    if (flip_fb_id)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &flip_fb_id) == 0, "remove flip target FB");
    if (argb_fb_id)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &argb_fb_id) == 0, "remove ARGB view");
    if (xrgb_fb_id)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &xrgb_fb_id) == 0, "remove XRGB view");
    if (handle) {
        struct drm_mode_destroy_dumb dumb = { .handle = handle };
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &dumb) == 0,
                      "destroy scanout dumb handle");
    }
    if (fd >= 0)
        CHECK_CLEANUP(close_owned(&fd) == 0, "close card0");
    TEST_DONE();
}
