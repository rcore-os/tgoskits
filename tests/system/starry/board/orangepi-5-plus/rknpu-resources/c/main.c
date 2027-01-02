#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

/* Starry's resource policy, exercised with at most 16 MiB of live small GEMs.
 * Large aggregate byte limits are covered by the file layer's quota tests. */
enum { PAGE_BYTES = 4096, OWNER_OBJECTS = 1024, DEVICE_OWNERS = 4 };

struct action {
    uint32_t flags, value;
};

struct mem_create {
    uint32_t handle, flags;
    uint64_t size, obj_addr, dma_addr, sram_size;
    int32_t iommu_domain_id;
    uint32_t core_mask;
};

struct mem_destroy {
    uint32_t handle, reserved;
    uint64_t obj_addr;
};

struct mem_sync {
    uint32_t flags, reserved;
    uint64_t obj_addr, offset, size;
};

struct mem_map {
    uint32_t handle, reserved;
    uint64_t offset;
};

struct prime_handle {
    uint32_t handle, flags;
    int32_t fd;
};

#define ACTION _IOWR('d', 0x40, struct action)
#define GET_IOMMU_EN 18
#define MEM_CREATE _IOWR('d', 0x42, struct mem_create)
#define MEM_MAP _IOWR('d', 0x43, struct mem_map)
#define MEM_DESTROY _IOWR('d', 0x44, struct mem_destroy)
#define MEM_SYNC _IOWR('d', 0x45, struct mem_sync)
#define PRIME_EXPORT _IOWR('d', 0x2d, struct prime_handle)
#define PRIME_IMPORT _IOWR('d', 0x2e, struct prime_handle)
#define DMA_BUF_IOCTL_SYNC _IOW('b', 0, uint64_t)
enum { CPU_READ = 1, CPU_WRITE = 2, CPU_END = 4 };

static const char *phase;

static void check_device_mapping(const char *expected);
static void reject_sync(int fd, struct mem_sync request, const char *operation);
static void check_cache_range(void);
static void owner_lifetime(void);
static void check_detached_cpu_sync(int fd);
static void device_lifetime(void);
static void require(int condition, const char *operation);
static int open_card(void);
static void close_fd(int fd);
static void destroy(int fd, uint32_t handle);

int main(int argc, char **argv)
{
    phase = "DMA mode";
    require(argc == 2, "expected DMA mode");
    check_device_mapping(argv[1]);
    check_cache_range();
    owner_lifetime();
    device_lifetime();
    /* Publish the whole line in one write so kernel logs cannot separate the
     * success token from its newline. The leading newline also isolates it
     * from preceding console output. */
    static const char success[] = "\nSTARRY_RKNPU_RESOURCES_OK\n";
    return syscall(SYS_write, STDOUT_FILENO, success, sizeof(success) - 1)
        == (long)(sizeof(success) - 1) ? 0 : 1;
}

static void check_device_mapping(const char *expected)
{
    uint32_t translated = strcmp(expected, "translated") == 0;
    require(translated || strcmp(expected, "direct") == 0, "invalid DMA mode");
    int fd = open_card();
    struct action state = {.flags = GET_IOMMU_EN, .value = UINT32_MAX};
    require(syscall(SYS_ioctl, fd, ACTION, &state) == 0, "GET_IOMMU_EN");
    require(state.value == translated, "unexpected DMA mode");

    /* Drivers must publish the final device address before userspace builds
     * the command stream. Creating a second GEM must not relocate the first. */
    struct mem_create first = {.size = PAGE_BYTES};
    struct mem_create second = {.size = PAGE_BYTES};
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &first) == 0, "first DMA buffer");
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &second) == 0, "second DMA buffer");
    /* The previous ABI returned a high-half kernel alias on this board. */
    require(first.obj_addr && first.obj_addr <= INT64_MAX &&
            second.obj_addr && second.obj_addr <= INT64_MAX &&
            (first.obj_addr + PAGE_BYTES <= second.obj_addr ||
             second.obj_addr + PAGE_BYTES <= first.obj_addr),
            "distinct non-kernel object ranges");
    require(first.dma_addr && second.dma_addr && first.dma_addr != second.dma_addr &&
            first.dma_addr <= UINT32_MAX - (PAGE_BYTES - 1) &&
            second.dma_addr <= UINT32_MAX - (PAGE_BYTES - 1) &&
            ((first.dma_addr | second.dma_addr) & (PAGE_BYTES - 1)) == 0,
            "distinct DMA pages within NPU address width");
    struct mem_create query = {.handle = first.handle};
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &query) == 0, "query live DMA buffer");
    require(query.dma_addr == first.dma_addr && query.obj_addr == first.obj_addr,
            "stable device address and object token");
    struct prime_handle exported = {.handle = first.handle, .flags = O_CLOEXEC};
    require(syscall(SYS_ioctl, fd, PRIME_EXPORT, &exported) == 0, "export live buffer");
    struct prime_handle alias = {.fd = exported.fd};
    require(syscall(SYS_ioctl, fd, PRIME_IMPORT, &alias) == 0 &&
            alias.handle == first.handle, "same-file import reuses handle");
    int peer = open_card();
    struct mem_sync tail = {.flags = 3, .obj_addr = first.obj_addr + 7, .offset = 17};
    reject_sync(peer, tail, "foreign object before import");
    struct prime_handle imported = {.fd = exported.fd};
    require(syscall(SYS_ioctl, peer, PRIME_IMPORT, &imported) == 0, "import live buffer");
    struct mem_create shared = {.handle = imported.handle};
    require(syscall(SYS_ioctl, peer, MEM_CREATE, &shared) == 0 &&
            shared.dma_addr == first.dma_addr && shared.obj_addr == first.obj_addr,
            "overlapping imports share one mapping");
    close_fd(exported.fd);
    destroy(fd, first.handle);
    reject_sync(fd, tail, "destroyed local handle with live peer");
    require(syscall(SYS_ioctl, peer, MEM_SYNC, &tail) == 0,
            "peer retains interior token through end of object");
    require(syscall(SYS_ioctl, peer, MEM_CREATE, &shared) == 0 &&
            shared.dma_addr == first.dma_addr, "mapping survives exporter destruction");
    destroy(peer, imported.handle);
    close_fd(peer);
    struct mem_create replacement = {.size = PAGE_BYTES};
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &replacement) == 0, "replacement buffer");
    require(replacement.obj_addr != first.obj_addr, "no token reuse");
    reject_sync(fd, tail, "retired token after replacement");
    destroy(fd, replacement.handle);
    destroy(fd, second.handle);
    close_fd(fd);
    printf("RKNPU DMA mode=%s stable addresses verified\n", expected);
    fflush(stdout);
}

static void reject_sync(int fd, struct mem_sync request, const char *operation)
{
    errno = 0;
    require(syscall(SYS_ioctl, fd, MEM_SYNC, &request) == -1 && errno == EINVAL, operation);
}

static void check_cache_range(void)
{
    phase = "cache subrange";
    int fd = open_card();
    struct mem_create gem = {.flags = 1u << 1, .size = PAGE_BYTES};
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &gem) == 0, "cacheable GEM");
    struct mem_map map = {.handle = gem.handle};
    require(syscall(SYS_ioctl, fd, MEM_MAP, &map) == 0, "cacheable map offset");
    volatile uint8_t *bytes = (void *)syscall(SYS_mmap, NULL, PAGE_BYTES,
        PROT_READ | PROT_WRITE, MAP_SHARED, fd, map.offset);
    require(bytes != MAP_FAILED, "cacheable mmap");
    /*
     * Positive pattern + edge preservation check across clean and invalidate.
     * Note: CPU-only readback cannot independently prove PoC visibility to a
     * non-coherent device observer; that visibility is exercised by the NPU
     * submission path and deterministic host cache-model tests.
     */
    for (size_t i = 0; i < 128; ++i)
        bytes[129 + i] = (uint8_t)(i ^ 0x5au);
    struct mem_sync sync = {.flags = 1, .obj_addr = gem.obj_addr, .offset = 129, .size = 128};
    require(syscall(SYS_ioctl, fd, MEM_SYNC, &sync) == 0, "clean subrange");
    bytes[128] = 0x73;
    bytes[257] = 0xa9;
    bytes[1024] = 0x2c;
    sync.flags = 2;
    require(syscall(SYS_ioctl, fd, MEM_SYNC, &sync) == 0, "invalidate subrange");
    for (size_t i = 0; i < 128; ++i) {
        require(bytes[129 + i] == (uint8_t)(i ^ 0x5au),
                "preserve pattern bytes inside subrange");
    }
    require(bytes[128] == 0x73 && bytes[257] == 0xa9 && bytes[1024] == 0x2c,
            "preserve bytes outside subrange");
    static const char cache_marker[] = "\nSTARRY_RKNPU_CACHE_PATTERN_OK\n";
    syscall(SYS_write, STDOUT_FILENO, cache_marker, sizeof(cache_marker) - 1);
    sync.obj_addr += 64;
    sync.offset = 65;
    sync.size = PAGE_BYTES - 129;
    require(syscall(SYS_ioctl, fd, MEM_SYNC, &sync) == 0, "exact interior tail");
    ++sync.size;
    reject_sync(fd, sync, "range crosses object by one byte");
    sync.offset = UINT64_MAX;
    sync.size = 0;
    reject_sync(fd, sync, "interior offset overflow");
    require(syscall(SYS_munmap, bytes, PAGE_BYTES) == 0, "cacheable munmap");
    destroy(fd, gem.handle);
    close_fd(fd);
}

static void require(int condition, const char *operation)
{
    if (!condition) {
        char message[256];
        int size = snprintf(message, sizeof(message),
            "\nSTARRY_RKNPU_RESOURCES_FAILED phase=%s operation=%s errno=%d\n",
            phase, operation, errno);
        if (size > 0 && (size_t)size < sizeof(message))
            syscall(SYS_write, STDOUT_FILENO, message, (size_t)size);
        else {
            static const char fallback[] = "\nSTARRY_RKNPU_RESOURCES_FAILED\n";
            syscall(SYS_write, STDOUT_FILENO, fallback, sizeof(fallback) - 1);
        }
        exit(1);
    }
}

static int open_card(void)
{
    int fd = syscall(SYS_openat, AT_FDCWD, "/dev/dri/card1", O_RDWR | O_CLOEXEC, 0);
    require(fd >= 0, "open");
    return fd;
}

static void close_fd(int fd)
{
    require(syscall(SYS_close, fd) == 0, "close");
}

static void destroy(int fd, uint32_t handle)
{
    struct mem_destroy request = {.handle = handle};
    require(syscall(SYS_ioctl, fd, MEM_DESTROY, &request) == 0, "destroy");
}

static uint32_t create_page(int fd)
{
    struct mem_create request = {.size = PAGE_BYTES};
    require(syscall(SYS_ioctl, fd, MEM_CREATE, &request) == 0, "create page");
    return request.handle;
}

static void expect_quota(int fd, uint64_t size)
{
    struct mem_create request = {.size = size};
    errno = 0;
    long result = syscall(SYS_ioctl, fd, MEM_CREATE, &request);
    int error = errno;
    /* Restore the old implementation's successful allocation before reporting
     * the regression, including the single 64 MiB + 1 request. */
    if (result == 0)
        destroy(fd, request.handle);
    errno = error;
    require(result == -1 && error == ENOMEM, "quota must return ENOMEM");
}

static void owner_lifetime(void)
{
    phase = "owner and backing lifetime";
    int owner = open_card();
    expect_quota(owner, 64ULL * 1024 * 1024 + 1);
    uint32_t mapped_handle = create_page(owner);
    uint32_t exported_handle = create_page(owner);
    for (unsigned i = 2; i < OWNER_OBJECTS; ++i)
        create_page(owner);
    expect_quota(owner, PAGE_BYTES);

    int independent = open_card();
    create_page(independent);
    struct mem_map map = {.handle = mapped_handle};
    require(syscall(SYS_ioctl, owner, MEM_MAP, &map) == 0, "map offset");
    volatile uint32_t *mapping = (void *)syscall(SYS_mmap, NULL, PAGE_BYTES,
        PROT_READ | PROT_WRITE, MAP_SHARED, owner, map.offset);
    require(mapping != MAP_FAILED, "mmap");
    *mapping = 0x73514a29;

    struct prime_handle exported = {.handle = exported_handle, .flags = O_CLOEXEC};
    require(syscall(SYS_ioctl, owner, PRIME_EXPORT, &exported) == 0, "PRIME export");
    destroy(owner, mapped_handle);
    destroy(owner, exported_handle);
    check_detached_cpu_sync(exported.fd);

    /* librknnrt resolves a PRIME import with a handle-only MEM_CREATE.
     * Its backing remains charged to the exporter until the final reference. */
    struct prime_handle imported = {.fd = exported.fd};
    require(syscall(SYS_ioctl, independent, PRIME_IMPORT, &imported) == 0, "PRIME import");
    struct mem_create query = {.handle = imported.handle};
    require(syscall(SYS_ioctl, independent, MEM_CREATE, &query) == 0, "query imported handle");
    require(query.handle == imported.handle && query.size == PAGE_BYTES && query.sram_size == 0,
            "imported backing geometry");
    require(*mapping == 0x73514a29, "mapping survives handle destroy");
    expect_quota(owner, PAGE_BYTES);
    /* Each independent backing releases exactly one slot at its final drop. */
    close_fd(exported.fd);
    expect_quota(owner, PAGE_BYTES);
    destroy(independent, imported.handle);
    create_page(owner);
    expect_quota(owner, PAGE_BYTES);
    require(syscall(SYS_munmap, mapping, PAGE_BYTES) == 0, "munmap");
    create_page(owner);
    expect_quota(owner, PAGE_BYTES);
    close_fd(independent);
    close_fd(owner);
}

/* A dma-buf fd owns the storage even when no NPU registration remains. */
static void check_detached_cpu_sync(int fd)
{
    uint64_t flags = CPU_READ | CPU_WRITE;
    require(syscall(SYS_ioctl, fd, DMA_BUF_IOCTL_SYNC, &flags) == 0, "CPU access start");
    flags |= CPU_END;
    require(syscall(SYS_ioctl, fd, DMA_BUF_IOCTL_SYNC, &flags) == 0, "CPU access end");
    flags = CPU_END;
    errno = 0;
    require(syscall(SYS_ioctl, fd, DMA_BUF_IOCTL_SYNC, &flags) == -1 && errno == EINVAL,
            "CPU access requires direction");
}

static void device_lifetime(void)
{
    phase = "device and duplicated file lifetime";
    int owners[DEVICE_OWNERS];
    for (unsigned i = 0; i < DEVICE_OWNERS; ++i) {
        owners[i] = open_card();
        for (unsigned j = 0; j < OWNER_OBJECTS; ++j)
            create_page(owners[i]);
    }
    int next = open_card();
    expect_quota(next, PAGE_BYTES);
    int duplicate = syscall(SYS_dup, owners[0]);
    require(duplicate >= 0, "dup");
    close_fd(owners[0]);
    expect_quota(next, PAGE_BYTES);
    close_fd(duplicate);
    for (unsigned i = 0; i < OWNER_OBJECTS; ++i)
        create_page(next);
    expect_quota(next, PAGE_BYTES);
    close_fd(next);
    for (unsigned i = 1; i < DEVICE_OWNERS; ++i)
        close_fd(owners[i]);
}
