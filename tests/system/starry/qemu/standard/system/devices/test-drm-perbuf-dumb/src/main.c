/*
 * test-drm-perbuf-dumb — 验证 /dev/dri/card0 的 per-buffer dumb 分配
 *
 * 覆盖：
 *   - 两次 CREATE_DUMB 各拿到独立 handle
 *   - 两次 MAP_DUMB 返回不同 offset
 *   - 两个 buffer 的 mmap 区域互不干扰（写一个不影响另一个）
 *   - 在 buf1 上画一个梯度
 *   - ADDFB2 两次拿到不同 fb_id
 *   - 两次 atomic commit 在 fb1 / fb2 之间翻页（双缓冲流程）
 *
 * 这条路径在 F+G+H+I 的"所有 dumb buffer 共享 scanout"基线下会失败：
 * 两个 mmap 指向同一段物理内存，写 buf2 会覆盖 buf1。L 引入的 per-buffer
 * GlobalPage 分配让两个 buffer 各自有独立物理页。
 */

#define _GNU_SOURCE
#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

struct drm_mode_create_dumb {
    uint32_t height, width, bpp, flags;
    uint32_t handle, pitch;
    uint64_t size;
};
struct drm_mode_map_dumb {
    uint32_t handle, pad;
    uint64_t offset;
};
struct drm_mode_destroy_dumb {
    uint32_t handle;
};
struct drm_set_client_cap {
    uint64_t capability;
    uint64_t value;
};
struct drm_prime_handle {
    uint32_t handle, flags;
    int32_t fd;
};
struct drm_clip_rect {
    uint16_t x1, y1, x2, y2;
};
struct drm_mode_dirtyfb {
    uint32_t fb_id, flags, color, num_clips;
    uint64_t clips_ptr;
};
struct drm_mode_fb_cmd2 {
    uint32_t fb_id, width, height, pixel_format, flags;
    uint32_t handles[4], pitches[4], offsets[4];
    uint64_t modifier[4];
};
struct drm_mode_mode_info {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh, flags, kind;
    char name[32];
};
struct drm_mode_card_res {
    uint64_t fb_id_ptr, crtc_id_ptr, connector_id_ptr, encoder_id_ptr;
    uint32_t count_fbs, count_crtcs, count_connectors, count_encoders;
    uint32_t min_width, max_width, min_height, max_height;
};
struct drm_mode_get_plane_res {
    uint64_t plane_id_ptr;
    uint32_t count_planes;
};
struct drm_mode_get_plane {
    uint32_t plane_id, crtc_id, fb_id, possible_crtcs, gamma_size;
    uint32_t count_format_types;
    uint64_t format_type_ptr;
};
struct drm_mode_get_connector {
    uint64_t encoders_ptr, modes_ptr, props_ptr, prop_values_ptr;
    uint32_t count_modes, count_props, count_encoders;
    uint32_t encoder_id, connector_id, connector_type, connector_type_id;
    uint32_t connection, mm_width, mm_height, subpixel, pad;
};
struct drm_mode_obj_get_properties {
    uint64_t props_ptr, prop_values_ptr;
    uint32_t count_props, obj_id, obj_type;
};
struct drm_mode_get_property {
    uint64_t values_ptr, enum_blob_ptr;
    uint32_t prop_id, flags;
    char name[32];
    uint32_t count_values, count_enum_blobs;
};
struct drm_mode_atomic {
    uint32_t flags, count_objs;
    uint64_t objs_ptr, count_props_ptr, props_ptr, prop_values_ptr;
    uint64_t reserved, user_data;
};
struct drm_mode_create_blob {
    uint64_t data;
    uint32_t length, blob_id;
};
struct drm_mode_destroy_blob { uint32_t blob_id; };
struct dma_heap_allocation_data {
    uint64_t len;
    uint32_t fd, fd_flags;
    uint64_t heap_flags;
};

#define DMA_HEAP_IOCTL_ALLOC            _IOWR('H', 0, struct dma_heap_allocation_data)
#define DMA_BUF_IOCTL_SYNC              _IOW('b', 0, uint64_t)
#define DMA_BUF_SYNC_RW                 3u
#define DMA_BUF_SYNC_END                4u
#define DRM_IOCTL_MODE_GETRESOURCES      _IOWR('d', 0xA0, struct drm_mode_card_res)
#define DRM_IOCTL_MODE_GETPLANERESOURCES _IOWR('d', 0xB5, struct drm_mode_get_plane_res)
#define DRM_IOCTL_MODE_GETPLANE          _IOWR('d', 0xB6, struct drm_mode_get_plane)
#define DRM_IOCTL_PRIME_HANDLE_TO_FD     _IOWR('d', 0x2D, struct drm_prime_handle)
#define DRM_IOCTL_PRIME_FD_TO_HANDLE     _IOWR('d', 0x2E, struct drm_prime_handle)
#define DRM_IOCTL_MODE_GETCONNECTOR      _IOWR('d', 0xA7, struct drm_mode_get_connector)
#define DRM_IOCTL_MODE_RMFB              _IOWR('d', 0xAF, uint32_t)
#define DRM_IOCTL_MODE_GETPROPERTY       _IOWR('d', 0xAA, struct drm_mode_get_property)
#define DRM_IOCTL_MODE_DIRTYFB           _IOWR('d', 0xB1, struct drm_mode_dirtyfb)
#define DRM_IOCTL_MODE_CREATE_DUMB       _IOWR('d', 0xB2, struct drm_mode_create_dumb)
#define DRM_IOCTL_MODE_MAP_DUMB          _IOWR('d', 0xB3, struct drm_mode_map_dumb)
#define DRM_IOCTL_MODE_DESTROY_DUMB      _IOWR('d', 0xB4, struct drm_mode_destroy_dumb)
#define DRM_IOCTL_MODE_ADDFB2            _IOWR('d', 0xB8, struct drm_mode_fb_cmd2)
#define DRM_IOCTL_MODE_OBJ_GETPROPERTIES _IOWR('d', 0xB9, struct drm_mode_obj_get_properties)
#define DRM_IOCTL_MODE_ATOMIC            _IOWR('d', 0xBC, struct drm_mode_atomic)
#define DRM_IOCTL_MODE_DESTROYPROPBLOB   _IOWR('d', 0xBE, struct drm_mode_destroy_blob)
#define DRM_IOCTL_MODE_CREATEPROPBLOB    _IOWR('d', 0xBD, struct drm_mode_create_blob)
#define DRM_IOCTL_SET_CLIENT_CAP         _IOW('d', 0x0d, struct drm_set_client_cap)

#define DRM_MODE_OBJECT_CRTC      0xcccccccc
#define DRM_MODE_OBJECT_CONNECTOR 0xc0c0c0c0
#define DRM_MODE_OBJECT_PLANE     0xeeeeeeee
#define DRM_PLANE_TYPE_PRIMARY    1
#define DRM_MODE_ATOMIC_ALLOW_MODESET 0x0400
#define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
#define DRM_CLIENT_CAP_ATOMIC    3
#define DRM_FORMAT_XRGB8888       0x34325258

static uint32_t find_prop(int fd, uint32_t obj, uint32_t ty, const char *name) {
    uint32_t ids[32] = {0};
    uint64_t vals[32] = {0};
    struct drm_mode_obj_get_properties q = {
        .obj_id = obj,
        .obj_type = ty,
        .count_props = 32,
        .props_ptr = (uint64_t)(uintptr_t)ids,
        .prop_values_ptr = (uint64_t)(uintptr_t)vals,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &q) != 0) {
        return 0;
    }
    for (uint32_t i = 0; i < q.count_props && i < 32; i++) {
        struct drm_mode_get_property p = { .prop_id = ids[i] };
        if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &p) == 0
            && strcmp(p.name, name) == 0) {
            return ids[i];
        }
    }
    return 0;
}

static int read_properties(int fd, uint32_t obj, uint32_t type,
                           const uint32_t *ids, uint64_t *values, uint32_t count)
{
    uint32_t found_ids[32] = {0};
    uint64_t found_values[32] = {0};
    struct drm_mode_obj_get_properties q = {
        .obj_id = obj,
        .obj_type = type,
        .count_props = 32,
        .props_ptr = (uint64_t)(uintptr_t)found_ids,
        .prop_values_ptr = (uint64_t)(uintptr_t)found_values,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &q) != 0)
        return -1;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t j = 0;
        while (j < q.count_props && j < 32 && found_ids[j] != ids[i])
            j++;
        if (j == q.count_props || j == 32) {
            errno = ENOENT;
            return -1;
        }
        values[i] = found_values[j];
    }
    return 0;
}

static uint32_t find_primary_plane(int fd) {
    uint32_t plane_ids[8] = {0};
    struct drm_mode_get_plane_res resources = {
        .plane_id_ptr = (uint64_t)(uintptr_t)plane_ids,
        .count_planes = 8,
    };
    if (ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &resources) != 0)
        return 0;

    for (uint32_t i = 0; i < resources.count_planes && i < 8; i++) {
        struct drm_mode_get_plane plane = { .plane_id = plane_ids[i] };
        if (ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &plane) != 0)
            continue;

        uint32_t property_ids[32] = {0};
        uint64_t property_values[32] = {0};
        struct drm_mode_obj_get_properties properties = {
            .props_ptr = (uint64_t)(uintptr_t)property_ids,
            .prop_values_ptr = (uint64_t)(uintptr_t)property_values,
            .count_props = 32,
            .obj_id = plane_ids[i],
            .obj_type = DRM_MODE_OBJECT_PLANE,
        };
        if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &properties) != 0)
            continue;

        for (uint32_t j = 0; j < properties.count_props && j < 32; j++) {
            struct drm_mode_get_property property = {
                .prop_id = property_ids[j],
            };
            if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &property) == 0 &&
                strcmp(property.name, "type") == 0 &&
                property_values[j] == DRM_PLANE_TYPE_PRIMARY)
                return plane_ids[i];
        }
    }
    return 0;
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

static int destroy_dumb(int fd, uint32_t *handle)
{
    struct drm_mode_destroy_dumb destroy = { .handle = *handle };
    int ret = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy);
    if (ret == 0)
        *handle = 0;
    return ret;
}

static int close_owned(int *fd)
{
    int owned = *fd;
    *fd = -1; /* Linux close never permits retrying the descriptor number. */
    return close(owned);
}

static int check_unattached_dmabuf(int dma_fd);

int main(void) {
    TEST_START("test-drm-perbuf-dumb");

    int other_fd = -1, export_fd = -1, heap_fd = -1, dma_fd = -1;
    uint32_t handle1 = 0, handle2 = 0, small_handle = 0, unexpected_handle = 0;
    uint32_t import_handle = 0, heap_handle = 0, import_fb = 0, heap_fb = 0;
    uint32_t fb_id1 = 0, fb_id2 = 0, blob_id = 0;
    uint8_t *p1 = MAP_FAILED, *p2 = MAP_FAILED, *alias_map = MAP_FAILED;
    uint8_t *heap_map = MAP_FAILED;
    int scanout_touched = 0;

    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    REQUIRE(fd >= 0, "open /dev/dri/card0");

    struct drm_set_client_cap client_cap = {
        .capability = DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        .value = 1,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &client_cap),
              "SET_CLIENT_CAP UNIVERSAL_PLANES before plane enumeration");
    client_cap.capability = DRM_CLIENT_CAP_ATOMIC;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &client_cap),
              "SET_CLIENT_CAP ATOMIC before atomic KMS use");

    /* --- 枚举 connector / crtc，拿到屏幕分辨率 --- */
    uint32_t crtcs[4] = {0}, conns[4] = {0};
    struct drm_mode_card_res res = {
        .crtc_id_ptr = (uint64_t)(uintptr_t)crtcs,
        .connector_id_ptr = (uint64_t)(uintptr_t)conns,
        .count_crtcs = 4,
        .count_connectors = 4,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res), "GETRESOURCES");
    REQUIRE(res.count_crtcs >= 1 && res.count_connectors >= 1 &&
            crtcs[0] != 0 && conns[0] != 0, "at least one crtc + connector");
    uint32_t crtc = crtcs[0], conn = conns[0];

    struct drm_mode_mode_info modes[64] = {0};
    struct drm_mode_get_connector c = {
        .connector_id = conn,

    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c), "GETCONNECTOR probe");
    REQUIRE(c.count_modes > 0 && c.count_modes <= 64,
          "connector reports a bounded mode list");
    c.count_props = 0;
    c.count_encoders = 0;
    c.count_modes = 64;
    c.modes_ptr = (uint64_t)(uintptr_t)modes;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c), "GETCONNECTOR");
    REQUIRE(c.count_modes > 0 && c.count_modes <= 64,
            "connector mode list fits the supplied buffer");
    struct drm_mode_mode_info mode = modes[0];
    uint32_t w = mode.hdisplay, h = mode.vdisplay;
    REQUIRE(w > 0 && h > 0, "mode reports nonzero resolution");

    uint32_t plane = find_primary_plane(fd);
    REQUIRE(plane != 0, "find primary plane from KMS resources");
    uint32_t P_CRTC_MODE   = find_prop(fd, crtc, DRM_MODE_OBJECT_CRTC, "MODE_ID");
    uint32_t P_CRTC_ACTIVE = find_prop(fd, crtc, DRM_MODE_OBJECT_CRTC, "ACTIVE");
    uint32_t P_CONN_CRTC   = find_prop(fd, conn, DRM_MODE_OBJECT_CONNECTOR, "CRTC_ID");
    uint32_t P_PLANE_FB    = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "FB_ID");
    uint32_t P_PLANE_CRTC  = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_ID");
    uint32_t P_SX = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "SRC_X");
    uint32_t P_SY = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "SRC_Y");
    uint32_t P_SW = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "SRC_W");
    uint32_t P_SH = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "SRC_H");
    uint32_t P_CX = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_X");
    uint32_t P_CY = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_Y");
    uint32_t P_CW = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_W");
    uint32_t P_CH = find_prop(fd, plane, DRM_MODE_OBJECT_PLANE, "CRTC_H");
    CHECK(P_CRTC_MODE && P_CRTC_ACTIVE && P_CONN_CRTC && P_PLANE_FB,
          "core props discoverable by name");

    uint32_t objs[3]   = { conn, crtc, plane };
    uint32_t counts[3] = { 1, 2, 10 };
    uint32_t props[13] = {
        P_CONN_CRTC,
        P_CRTC_ACTIVE, P_CRTC_MODE,
        P_PLANE_FB, P_PLANE_CRTC,
        P_SX, P_SY, P_SW, P_SH,
        P_CX, P_CY, P_CW, P_CH,
    };
    for (uint32_t i = 0; i < 13; i++)
        REQUIRE(props[i] != 0, "scanout snapshot property is discoverable");
    const uint32_t types[3] = {
        DRM_MODE_OBJECT_CONNECTOR, DRM_MODE_OBJECT_CRTC, DRM_MODE_OBJECT_PLANE,
    };
    uint64_t initial[13] = {0};
    uint32_t offset = 0;
    for (uint32_t i = 0; i < 3; i++) {
        REQUIRE_ZERO(read_properties(fd, objs[i], types[i], props + offset,
                                     initial + offset, counts[i]),
                     "snapshot scanout object properties");
        offset += counts[i];
    }
    /* Do not replace another client's mode or framebuffer: atomic restore
     * cannot assume the corresponding objects will remain accessible. */
    REQUIRE(initial[0] == 0 && initial[1] == 0 && initial[2] == 0 &&
            initial[3] == 0 && initial[4] == 0, "test owns an idle scanout");

    struct drm_mode_create_dumb d1 = { .width = w, .height = h, .bpp = 32 };
    struct drm_mode_create_dumb d2 = d1;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d1), "CREATE_DUMB d1");
    handle1 = d1.handle;
    REQUIRE(handle1 != 0, "d1 has a valid dumb handle");
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d2), "CREATE_DUMB d2");
    if (d2.handle != handle1)
        handle2 = d2.handle;
    REQUIRE(d1.handle != d2.handle, "distinct dumb handles");
    REQUIRE(handle2 != 0, "d2 has a valid dumb handle");
    REQUIRE(d1.pitch == d2.pitch && d1.size == d2.size, "consistent pitch/size");
    REQUIRE(d1.pitch >= (uint64_t)w * 4 && d1.pitch % 4 == 0 &&
            d1.size >= (uint64_t)d1.pitch * h && d1.size <= SIZE_MAX,
            "dumb allocations cover the requested image before writing");

    struct drm_mode_create_dumb small = { .width = 17, .height = 17, .bpp = 32 };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &small),
                 "CREATE_DUMB with non-page-aligned image size");
    small_handle = small.handle;
    if (small_handle == handle1 || small_handle == handle2)
        small_handle = 0;
    REQUIRE(small_handle != 0, "small allocation has its own dumb handle");
    CHECK(small.pitch == 68 && small.size == 4096,
          "CREATE_DUMB reports page-aligned allocation size");
    int ret = destroy_dumb(fd, &small_handle);
    CHECK_CLEANUP(ret == 0, "DESTROY_DUMB small buffer");
    if (ret != 0)
        goto cleanup;

    /* Linux virtio_gpu_mode_dumb_create accepts only 32 bpp. */
    struct drm_mode_create_dumb unsupported = { .width = w, .height = h, .bpp = 16 };
    errno = 0;
    ret = ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &unsupported);
    if (ret == 0 && unsupported.handle != handle1 && unsupported.handle != handle2)
        unexpected_handle = unsupported.handle;
    REQUIRE(ret == -1 && errno == EINVAL, "unsupported dumb format returns EINVAL");

    struct drm_mode_map_dumb m1 = { .handle = d1.handle };
    struct drm_mode_map_dumb m2 = { .handle = d2.handle };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &m1), "MAP_DUMB m1");
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &m2), "MAP_DUMB m2");
    CHECK(m1.offset != m2.offset, "distinct mmap offsets");

    /* GEM handles belong to the open file description, not the device node. */
    other_fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    REQUIRE(other_fd >= 0, "second open /dev/dri/card0");
    struct drm_mode_map_dumb foreign = { .handle = d1.handle };
    CHECK_ERR(ioctl(other_fd, DRM_IOCTL_MODE_MAP_DUMB, &foreign), ENOENT,
              "GEM handle is private to one open file description");

    p1 = mmap(NULL, d1.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m1.offset);
    REQUIRE(p1 != MAP_FAILED, "mmap p1");
    p2 = mmap(NULL, d2.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m2.offset);
    REQUIRE(p2 != MAP_FAILED, "mmap p2");
    memset(p1, 0xAA, d1.size);
    memset(p2, 0x55, d2.size);
    CHECK(p1[0] == 0xAA && p1[d1.size - 1] == 0xAA, "p1 untouched after p2 write");
    CHECK(p2[0] == 0x55 && p2[d2.size - 1] == 0x55, "p2 untouched after p1 write");

    /* Dumb PRIME must export guest pages, not a host-only 3D wrapper. */
    struct drm_prime_handle exported = {
        .handle = d1.handle, .flags = O_CLOEXEC, .fd = -1,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &exported),
                 "PRIME_HANDLE_TO_FD dumb");
    export_fd = exported.fd;
    REQUIRE(export_fd >= 0, "PRIME_HANDLE_TO_FD returns an owned descriptor");
    struct stat export_stat;
    REQUIRE_ZERO(fstat(export_fd, &export_stat), "fstat PRIME DMA-BUF");
    CHECK((export_stat.st_mode & S_IFMT) == 0, "PRIME DMA-BUF has anonymous-inode mode");
    CHECK((export_stat.st_mode & 0777) == 0600, "PRIME DMA-BUF mode is owner read/write");
    CHECK(export_stat.st_size == (off_t)d1.size, "PRIME DMA-BUF stat size matches dumb buffer");
    CHECK(lseek(export_fd, 0, SEEK_END) == (off_t)d1.size, "PRIME DMA-BUF SEEK_END reports size");
    CHECK(lseek(export_fd, 0, SEEK_SET) == 0, "PRIME DMA-BUF SEEK_SET zero succeeds");
    CHECK_ERR(lseek(export_fd, 1, SEEK_SET), EINVAL, "PRIME DMA-BUF rejects nonzero SEEK_SET");

    struct drm_prime_handle imported = { .fd = export_fd };
    REQUIRE_ZERO(ioctl(other_fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &imported),
                 "PRIME_FD_TO_HANDLE dumb on second open");
    import_handle = imported.handle;
    REQUIRE(import_handle != 0, "PRIME import has a valid handle");
    struct drm_mode_map_dumb imported_map = { .handle = import_handle };
    REQUIRE_ZERO(ioctl(other_fd, DRM_IOCTL_MODE_MAP_DUMB, &imported_map),
                 "MAP_DUMB imported PRIME handle");
    alias_map = mmap(NULL, d1.size, PROT_READ | PROT_WRITE, MAP_SHARED, other_fd,
                     imported_map.offset);
    REQUIRE(alias_map != MAP_FAILED, "mmap imported PRIME dumb");
    alias_map[2] = 0x3C;
    CHECK(p1[2] == 0x3C, "PRIME import shares guest backing pages");
    ret = munmap(alias_map, d1.size);
    CHECK_CLEANUP(ret == 0, "unmap imported PRIME dumb");
    if (ret != 0)
        goto cleanup;
    alias_map = MAP_FAILED;

    struct drm_mode_fb_cmd2 imported_fb = {
        .width = w, .height = h, .pixel_format = DRM_FORMAT_XRGB8888,
        .handles = { import_handle }, .pitches = { d1.pitch },
    };
    REQUIRE_ZERO(ioctl(other_fd, DRM_IOCTL_MODE_ADDFB2, &imported_fb),
                 "ADDFB2 imported PRIME dumb");
    import_fb = imported_fb.fb_id;
    REQUIRE(import_fb != 0, "PRIME view has a valid framebuffer ID");
    ret = ioctl(other_fd, DRM_IOCTL_MODE_RMFB, &import_fb);
    CHECK_CLEANUP(ret == 0, "RMFB imported PRIME dumb");
    if (ret != 0)
        goto cleanup;
    import_fb = 0;
    ret = close_owned(&export_fd);
    CHECK_CLEANUP(ret == 0, "close exported PRIME dma-buf fd");
    if (ret != 0)
        goto cleanup;

    /* The imported GEM handle owns its dma-buf reference. */
    struct drm_mode_map_dumb retained_map = { .handle = import_handle };
    REQUIRE_ZERO(ioctl(other_fd, DRM_IOCTL_MODE_MAP_DUMB, &retained_map),
                 "MAP_DUMB imported handle after exported fd close");
    alias_map = mmap(NULL, d1.size, PROT_READ | PROT_WRITE, MAP_SHARED, other_fd,
                     retained_map.offset);
    REQUIRE(alias_map != MAP_FAILED, "mmap imported backing after exported fd close");
    alias_map[3] = 0xA7;
    CHECK(p1[3] == 0xA7, "imported handle retains shared backing after fd close");
    ret = munmap(alias_map, d1.size);
    CHECK_CLEANUP(ret == 0, "unmap imported backing after exported fd close");
    if (ret != 0)
        goto cleanup;
    alias_map = MAP_FAILED;
    ret = destroy_dumb(other_fd, &import_handle);
    CHECK_CLEANUP(ret == 0, "DESTROY_DUMB imported PRIME handle");
    if (ret != 0)
        goto cleanup;
    ret = close_owned(&other_fd);
    CHECK_CLEANUP(ret == 0, "close second card0 file");
    if (ret != 0)
        goto cleanup;

    /* Map the external dma-buf fd itself, not the imported GEM handle. */
    heap_fd = open("/dev/dma_heap/system", O_RDWR | O_CLOEXEC);
    REQUIRE(heap_fd >= 0, "open dma-heap for external PRIME import");
    struct dma_heap_allocation_data heap = {
        .len = 4096, .fd_flags = O_RDWR | O_CLOEXEC,
    };
    REQUIRE_ZERO(ioctl(heap_fd, DMA_HEAP_IOCTL_ALLOC, &heap),
                 "DMA_HEAP_IOCTL_ALLOC for PRIME import");
    dma_fd = (int)heap.fd;
    REQUIRE(dma_fd >= 0, "allocation returns an owned dma-heap descriptor");
    if (!check_unattached_dmabuf(dma_fd))
        goto cleanup;
    struct drm_prime_handle heap_import = { .fd = dma_fd };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &heap_import),
                 "PRIME_FD_TO_HANDLE dma-heap buffer");
    heap_handle = heap_import.handle;
    if (heap_handle == handle1 || heap_handle == handle2)
        heap_handle = 0;
    REQUIRE(heap_handle != 0, "dma-heap import has its own GEM handle");
    heap_map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, dma_fd, 0);
    REQUIRE(heap_map != MAP_FAILED, "mmap external dma-heap fd");
    uint64_t sync = DMA_BUF_SYNC_RW;
    REQUIRE_ZERO(ioctl(dma_fd, DMA_BUF_IOCTL_SYNC, &sync),
                 "begin CPU access to PRIME-imported dma-buf");
    heap_map[0] = 0x5a;
    CHECK(heap_map[0] == 0x5a, "external dma-heap mapping is writable");
    sync |= DMA_BUF_SYNC_END;
    REQUIRE_ZERO(ioctl(dma_fd, DMA_BUF_IOCTL_SYNC, &sync),
                 "end CPU access to PRIME-imported dma-buf");
    sync = 0;
    CHECK_ERR(ioctl(dma_fd, DMA_BUF_IOCTL_SYNC, &sync), EINVAL,
              "DMA_BUF_IOCTL_SYNC requires an access direction");
    struct drm_mode_map_dumb mapped = { .handle = heap_handle };
    CHECK_ERR(ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mapped), EINVAL,
              "MAP_DUMB rejects imported GEM object with EINVAL");
    ret = close_owned(&dma_fd);
    CHECK_CLEANUP(ret == 0, "close source dma-heap fd");
    if (ret != 0)
        goto cleanup;
    heap_map[1] = 0xa5;
    CHECK(heap_map[1] == 0xa5, "dma-heap mapping remains valid after source fd close");
    ret = munmap(heap_map, 4096);
    CHECK_CLEANUP(ret == 0, "unmap external dma-heap mapping");
    if (ret != 0)
        goto cleanup;
    heap_map = MAP_FAILED;
    struct drm_mode_fb_cmd2 heap_view = {
        .width = 32, .height = 32, .pixel_format = DRM_FORMAT_XRGB8888,
        .handles = { heap_handle }, .pitches = { 128 },
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &heap_view),
                 "ADDFB2 imported dma-heap handle after source fd close");
    heap_fb = heap_view.fb_id;
    REQUIRE(heap_fb != 0, "dma-heap view has a valid framebuffer ID");
    ret = ioctl(fd, DRM_IOCTL_MODE_RMFB, &heap_fb);
    CHECK_CLEANUP(ret == 0, "RMFB imported dma-heap buffer");
    if (ret != 0)
        goto cleanup;
    heap_fb = 0;
    ret = destroy_dumb(fd, &heap_handle);
    CHECK_CLEANUP(ret == 0, "DESTROY_DUMB imported dma-heap buffer");
    if (ret != 0)
        goto cleanup;
    ret = close_owned(&heap_fd);
    CHECK_CLEANUP(ret == 0, "close dma-heap device");
    if (ret != 0)
        goto cleanup;

    /* 在 p1 上画一个梯度，验证用户态写穿透到内核 GlobalPage */
    uint32_t *px1 = (uint32_t *)p1;
    for (uint32_t y = 0; y < h; y++) {
        for (uint32_t x = 0; x < w; x++) {
            px1[(size_t)y * (d1.pitch / 4) + x] =
                ((x * 255 / w) << 16) | ((y * 255 / h) << 8) | 0x80;
        }
    }
    CHECK(px1[0] == ((0 << 16) | (0 << 8) | 0x80), "gradient corner pixel");

    /* --- ADDFB2 两次，期望不同 fb_id --- */
    struct drm_mode_fb_cmd2 fb1 = {
        .width = w, .height = h, .pixel_format = DRM_FORMAT_XRGB8888,
        .handles = { d1.handle }, .pitches = { d1.pitch },
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &fb1), "ADDFB2 fb1");
    fb_id1 = fb1.fb_id;
    REQUIRE(fb_id1 != 0, "fb1 has a valid framebuffer ID");
    struct drm_mode_fb_cmd2 fb2 = {
        .width = w, .height = h, .pixel_format = DRM_FORMAT_XRGB8888,
        .handles = { d2.handle }, .pitches = { d2.pitch },
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &fb2), "ADDFB2 fb2");
    if (fb2.fb_id != fb_id1)
        fb_id2 = fb2.fb_id;
    REQUIRE(fb1.fb_id != fb2.fb_id, "distinct fb_ids");
    REQUIRE(fb_id2 != 0, "fb2 has a valid framebuffer ID");

    /* --- 把 mode 包成 propblob，构造原子提交 --- */
    struct drm_mode_create_blob cb = {
        .data = (uint64_t)(uintptr_t)&mode,
        .length = sizeof(mode),
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_CREATEPROPBLOB, &cb), "CREATEPROPBLOB");
    blob_id = cb.blob_id;
    REQUIRE(blob_id != 0, "scanout mode has a valid blob ID");

    uint64_t values[13] = {
        crtc,
        1, cb.blob_id,
        fb1.fb_id, crtc,
        0, 0, (uint64_t)w << 16, (uint64_t)h << 16,
        0, 0, w, h,
    };
    struct drm_mode_atomic atom = {
        .flags = DRM_MODE_ATOMIC_ALLOW_MODESET,
        .count_objs = 3,
        .objs_ptr = (uint64_t)(uintptr_t)objs,
        .count_props_ptr = (uint64_t)(uintptr_t)counts,
        .props_ptr = (uint64_t)(uintptr_t)props,
        .prop_values_ptr = (uint64_t)(uintptr_t)values,
    };
    /* A failed ioctl is not evidence that the driver left scanout untouched. */
    scanout_touched = 1;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom), "atomic commit fb1");

    struct drm_clip_rect clip = {
        .x1 = 0,
        .y1 = 0,
        .x2 = w < 32 ? (uint16_t)w : 32,
        .y2 = h < 32 ? (uint16_t)h : 32,
    };
    struct drm_mode_dirtyfb dirty = {
        .fb_id = fb1.fb_id,
        .num_clips = 1,
        .clips_ptr = (uint64_t)(uintptr_t)&clip,
    };
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &dirty),
                 "DIRTYFB accepts valid clipped framebuffer damage");

    /* 翻到 fb2 — 这是双缓冲翻页的核心路径 */
    values[3] = fb2.fb_id;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom), "atomic commit fb2");

    /* DESTROY_DUMB 应该接受合法 handle */
    REQUIRE_ZERO(destroy_dumb(fd, &handle1), "DESTROY_DUMB d1");
    REQUIRE_ZERO(destroy_dumb(fd, &handle2), "DESTROY_DUMB d2");

    /* GEM lifecycle: DESTROY_DUMB drops only the handle. Existing mmaps
     * keep their backing alive via the per-mapping retainer, and any
     * `fb_id` built over the destroyed handle keeps its own backing
     * ref. Verify both: read+write the existing mmap, then re-flip
     * between fb1 / fb2 via atomic commit. */
    p1[0] = 0x5Au;
    p1[1] = 0xA5u;
    p2[0] = 0x3Cu;
    p2[1] = 0xC3u;
    CHECK(p1[0] == 0x5Au && p1[1] == 0xA5u,
          "existing mmap p1 readable after DESTROY_DUMB");
    CHECK(p2[0] == 0x3Cu && p2[1] == 0xC3u,
          "existing mmap p2 readable after DESTROY_DUMB");

    /* Re-flip fb1 then fb2 — fb backing must survive handle destroy. */
    values[3] = fb1.fb_id;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom),
              "atomic commit fb1 after DESTROY_DUMB");
    values[3] = fb2.fb_id;
    REQUIRE_ZERO(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom),
              "atomic commit fb2 after DESTROY_DUMB");

cleanup:
    if (scanout_touched) {
        atom.prop_values_ptr = (uint64_t)(uintptr_t)initial;
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &atom) == 0,
                      "restore connector, CRTC mode and primary plane snapshot");
        uint64_t restored[13] = {0};
        const char *const names[] = { "connector", "CRTC", "primary plane" };
        offset = 0;
        for (uint32_t i = 0; i < 3; i++) {
            char msg[96];
            snprintf(msg, sizeof(msg), "read back restored %s properties", names[i]);
            errno = 0;
            int readback = read_properties(fd, objs[i], types[i], props + offset,
                                           restored + offset, counts[i]);
            CHECK_CLEANUP(readback == 0, msg);
            if (readback == 0) {
                snprintf(msg, sizeof(msg), "%s properties match snapshot", names[i]);
                errno = 0;
                CHECK_CLEANUP(memcmp(restored + offset, initial + offset,
                                     counts[i] * sizeof(*initial)) == 0, msg);
            }
            offset += counts[i];
        }
    }
    if (blob_id) {
        struct drm_mode_destroy_blob blob = { .blob_id = blob_id };
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_DESTROYPROPBLOB, &blob) == 0,
                      "destroy scanout mode blob");
    }
    if (fb_id2)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &fb_id2) == 0, "remove fb2");
    if (fb_id1)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &fb_id1) == 0, "remove fb1");
    if (heap_fb)
        CHECK_CLEANUP(ioctl(fd, DRM_IOCTL_MODE_RMFB, &heap_fb) == 0, "remove dma-heap FB");
    if (heap_map != MAP_FAILED)
        CHECK_CLEANUP(munmap(heap_map, 4096) == 0, "unmap external dma-heap mapping");
    if (heap_handle)
        CHECK_CLEANUP(destroy_dumb(fd, &heap_handle) == 0, "release dma-heap GEM handle");
    if (dma_fd >= 0)
        CHECK_CLEANUP(close_owned(&dma_fd) == 0, "close source dma-heap fd");
    if (heap_fd >= 0)
        CHECK_CLEANUP(close_owned(&heap_fd) == 0, "close dma-heap device");
    if (import_fb)
        CHECK_CLEANUP(ioctl(other_fd, DRM_IOCTL_MODE_RMFB, &import_fb) == 0,
                      "remove imported PRIME FB");
    if (alias_map != MAP_FAILED)
        CHECK_CLEANUP(munmap(alias_map, d1.size) == 0, "unmap imported PRIME alias");
    if (import_handle)
        CHECK_CLEANUP(destroy_dumb(other_fd, &import_handle) == 0, "release imported PRIME handle");
    if (export_fd >= 0)
        CHECK_CLEANUP(close_owned(&export_fd) == 0, "close exported PRIME dma-buf fd");
    if (p2 != MAP_FAILED)
        CHECK_CLEANUP(munmap(p2, d2.size) == 0, "unmap dumb buffer p2");
    if (p1 != MAP_FAILED)
        CHECK_CLEANUP(munmap(p1, d1.size) == 0, "unmap dumb buffer p1");
    if (other_fd >= 0)
        CHECK_CLEANUP(close_owned(&other_fd) == 0, "close second card0 file");
    if (unexpected_handle)
        CHECK_CLEANUP(destroy_dumb(fd, &unexpected_handle) == 0, "release unexpected dumb handle");
    if (small_handle)
        CHECK_CLEANUP(destroy_dumb(fd, &small_handle) == 0, "release small dumb handle");
    if (handle2)
        CHECK_CLEANUP(destroy_dumb(fd, &handle2) == 0, "release dumb handle d2");
    if (handle1)
        CHECK_CLEANUP(destroy_dumb(fd, &handle1) == 0, "release dumb handle d1");
    if (fd >= 0)
        CHECK_CLEANUP(close_owned(&fd) == 0, "close card0");
    TEST_DONE();
}

/* Release both temporary descriptors before testing the last source close. */
static int check_unattached_dmabuf(int dma_fd)
{
    int epoll_fd = -1, complete = 0;
    int duplicate = dup(dma_fd);
    REQUIRE(duplicate >= 0, "dup dma-heap dma-buf fd");

    /* Starry enforces one paired CPU session per open file description. */
    uint64_t sync = DMA_BUF_SYNC_RW | DMA_BUF_SYNC_END;
    CHECK_ERR(ioctl(dma_fd, DMA_BUF_IOCTL_SYNC, &sync), EINVAL,
              "unpaired DMA_BUF_SYNC_END is rejected");
    sync = DMA_BUF_SYNC_RW;
    REQUIRE_ZERO(ioctl(dma_fd, DMA_BUF_IOCTL_SYNC, &sync),
                 "begin CPU access to unattached dma-heap buffer");
    CHECK_ERR(ioctl(duplicate, DMA_BUF_IOCTL_SYNC, &sync), EBUSY,
              "dup cannot start a nested CPU session");
    sync |= DMA_BUF_SYNC_END;
    REQUIRE_ZERO(ioctl(duplicate, DMA_BUF_IOCTL_SYNC, &sync),
                 "end CPU access to unattached dma-heap buffer through dup");

    epoll_fd = epoll_create1(EPOLL_CLOEXEC);
    REQUIRE(epoll_fd >= 0, "create epoll instance for dma-buf readiness");
    struct epoll_event watched = { .events = EPOLLIN | EPOLLOUT, .data.u64 = 0x5a17 };
    REQUIRE_ZERO(epoll_ctl(epoll_fd, EPOLL_CTL_ADD, dma_fd, &watched),
                 "register dma-buf fd with epoll");
    struct epoll_event ready = {0};
    REQUIRE(epoll_wait(epoll_fd, &ready, 1, 0) == 1, "idle dma-buf is immediately epoll-ready");
    CHECK(ready.events == watched.events, "idle dma-buf reports IN and OUT without errors");
    CHECK(ready.data.u64 == watched.data.u64, "epoll returns registered user data");
    REQUIRE_ZERO(epoll_ctl(epoll_fd, EPOLL_CTL_DEL, dma_fd, NULL),
                 "remove dma-buf fd from epoll");
    CHECK(epoll_wait(epoll_fd, &ready, 1, 0) == 0, "deleted dma-buf watch is no longer returned");
    complete = 1;

cleanup:
    if (epoll_fd >= 0)
        CHECK_CLEANUP(close_owned(&epoll_fd) == 0, "close dma-buf epoll instance");
    if (duplicate >= 0)
        CHECK_CLEANUP(close_owned(&duplicate) == 0, "close duplicated dma-heap fd");
    return complete;
}
