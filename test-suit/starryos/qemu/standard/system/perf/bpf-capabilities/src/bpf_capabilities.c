#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

/* The grouped QEMU C toolchain exposes musl but not the Linux UAPI headers. */
enum bpf_cmd {
    BPF_MAP_CREATE = 0, BPF_MAP_LOOKUP_ELEM = 1, BPF_MAP_UPDATE_ELEM = 2,
    BPF_MAP_DELETE_ELEM = 3, BPF_PROG_LOAD = 5, BPF_BTF_LOAD = 18, BPF_LINK_CREATE = 28,
};
enum bpf_map_type { BPF_MAP_TYPE_ARRAY = 2, BPF_MAP_TYPE_DEVMAP = 14, BPF_MAP_TYPE_CPUMAP = 16 };
enum {
    BPF_PERF_EVENT = 41, BPF_PROG_TYPE_TRACEPOINT = 5, BPF_PSEUDO_MAP_FD = 1,
    BPF_FUNC_map_lookup_elem = 1, BPF_REG_0 = 0, BPF_REG_1 = 1, BPF_REG_2 = 2, BPF_REG_10 = 10,
    BPF_LD = 0x00, BPF_ST = 0x02, BPF_JMP = 0x05, BPF_ALU64 = 0x07,
    BPF_W = 0x00, BPF_DW = 0x18, BPF_IMM = 0x00, BPF_MEM = 0x60,
    BPF_ADD = 0x00, BPF_K = 0x00, BPF_X = 0x08, BPF_MOV = 0xb0,
    BPF_JEQ = 0x10, BPF_CALL = 0x80, BPF_EXIT = 0x90,
    BTF_MAGIC = 0xeb9f, BTF_VERSION = 1, BTF_KIND_INT = 1,
    PERF_TYPE_TRACEPOINT = 2, PERF_FLAG_FD_CLOEXEC = 1 << 3,
};
struct btf_header {
    uint16_t magic;
    uint8_t version, flags;
    uint32_t hdr_len, type_off, type_len, str_off, str_len;
};
struct btf_type {
    uint32_t name_off, info, size;
};
struct bpf_insn {
    uint8_t code;
    uint8_t dst_reg : 4, src_reg : 4;
    int16_t off;
    int32_t imm;
};
union bpf_attr {
    struct {
        uint32_t map_type, key_size, value_size, max_entries;
    };
    struct {
        uint32_t map_fd;
        uint64_t key, value;
    };
    struct {
        uint32_t prog_type, insn_cnt;
        uint64_t insns, license;
    };
    struct {
        uint64_t btf, btf_log_buf;
        uint32_t btf_size;
    };
    struct {
        uint32_t prog_fd, target_fd, attach_type, flags;
        uint64_t cookie;
    } link_create;
};
struct perf_event_attr_v0 {
    uint32_t type, size;
    uint64_t config, sample_period, sample_type, read_format, flags;
    uint32_t wakeup_events, bp_type;
    uint64_t config1;
};
_Static_assert(sizeof(struct bpf_insn) == 8, "BPF instruction ABI");
_Static_assert(sizeof(struct btf_header) == 24, "BTF header ABI");
_Static_assert(sizeof(struct perf_event_attr_v0) == 64, "perf_event_attr ABI v0");

enum result { PASS, UNAVAILABLE, BLOCKED, FAIL };

static int bpf_call(enum bpf_cmd cmd, union bpf_attr *attr) {
    return (int)syscall(SYS_bpf, cmd, attr, sizeof(*attr));
}

static enum result report_error(const char *operation, int error) {
    fprintf(stderr, "%s: %s (errno=%d)\n", operation, strerror(error), error);
    return FAIL;
}

static enum result probe_error(const char *operation) {
    int error = errno;
    if (error == EINVAL || error == ENOSYS || error == EOPNOTSUPP) {
        printf("%s rejected the probe request (errno=%d)\n", operation, error);
        return UNAVAILABLE;
    }
    if (error == EPERM || error == EACCES) {
        printf("%s denied the probe request (errno=%d)\n", operation, error);
        return BLOCKED;
    }
    return report_error(operation, error);
}

static enum result test_btf_load(void) {
    /* Type ID 1 is an unsigned, 32-bit integer named "u32". */
    struct {
        struct btf_header header;
        struct btf_type type;
        uint32_t int_encoding;
        char strings[5];
    } blob = {
        .header = {
            .magic = BTF_MAGIC,
            .version = BTF_VERSION,
            .hdr_len = sizeof(struct btf_header),
            .type_len = sizeof(struct btf_type) + sizeof(uint32_t),
            .str_off = sizeof(struct btf_type) + sizeof(uint32_t),
            .str_len = 5,
        },
        .type = {.name_off = 1, .info = BTF_KIND_INT << 24, .size = 4},
        .int_encoding = 32,
        .strings = "\0u32",
    };
    union bpf_attr attr = {
        .btf = (uintptr_t)&blob,
        .btf_size = sizeof(blob.header) + blob.header.type_len + blob.header.str_len,
    };
    int fd = bpf_call(BPF_BTF_LOAD, &attr);
    if (fd < 0)
        return probe_error("BPF_BTF_LOAD(valid BTF)");

    int flags = fcntl(fd, F_GETFD);
    close(fd);
    if (flags < 0 || !(flags & FD_CLOEXEC)) {
        fprintf(stderr, "BTF file descriptor lacks FD_CLOEXEC\n");
        return FAIL;
    }

    blob.header.magic = 0;
    fd = bpf_call(BPF_BTF_LOAD, &attr);
    if (fd != -1 || errno != EINVAL) {
        if (fd >= 0)
            close(fd);
        fprintf(stderr, "BPF_BTF_LOAD did not reject invalid magic with EINVAL\n");
        return FAIL;
    }
    return PASS;
}

static int create_u32_map(enum bpf_map_type type) {
    union bpf_attr attr = {
        .map_type = type,
        .key_size = sizeof(uint32_t),
        .value_size = sizeof(uint32_t),
        .max_entries = 1,
    };
    return bpf_call(BPF_MAP_CREATE, &attr);
}

static int map_elem(enum bpf_cmd cmd, int fd, uint32_t key, uint32_t *value) {
    union bpf_attr attr = {
        .map_fd = (uint32_t)fd,
        .key = (uintptr_t)&key,
        .value = (uintptr_t)value,
    };
    return bpf_call(cmd, &attr);
}

static enum result test_redirect_map(enum bpf_map_type type) {
    int fd = create_u32_map(type);
    if (fd < 0)
        return probe_error("BPF_MAP_CREATE");

    enum result result = FAIL;
    /* CPU 0 with a queue size of 8, or the loopback interface in this netns. */
    uint32_t expected = type == BPF_MAP_TYPE_CPUMAP ? 8 : if_nametoindex("lo");
    uint32_t actual = 0;
    if (expected == 0) {
        result = report_error("if_nametoindex(lo)", errno);
    } else if (map_elem(BPF_MAP_UPDATE_ELEM, fd, 0, &expected) < 0) {
        result = report_error("BPF_MAP_UPDATE_ELEM", errno);
    } else if (map_elem(BPF_MAP_LOOKUP_ELEM, fd, 0, &actual) < 0) {
        result = report_error("BPF_MAP_LOOKUP_ELEM", errno);
    } else if (actual != expected) {
        fprintf(stderr, "map value: expected %u, got %u\n", expected, actual);
    } else if (map_elem(BPF_MAP_DELETE_ELEM, fd, 0, NULL) < 0) {
        result = report_error("BPF_MAP_DELETE_ELEM", errno);
    } else if (map_elem(BPF_MAP_LOOKUP_ELEM, fd, 0, &actual) != -1 || errno != ENOENT) {
        fprintf(stderr, "deleted map entry did not return ENOENT\n");
    } else {
        result = PASS;
    }
    close(fd);
    return result;
}

static enum result test_cpumap(void) {
    return test_redirect_map(BPF_MAP_TYPE_CPUMAP);
}

static enum result test_devmap(void) {
    return test_redirect_map(BPF_MAP_TYPE_DEVMAP);
}

static int open_tracepoint(void) {
    static const char *paths[] = {
        "/sys/kernel/tracing/events/syscalls/sys_enter_openat/id",
        "/sys/kernel/debug/tracing/events/syscalls/sys_enter_openat/id",
    };
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        FILE *file = fopen(paths[i], "r");
        if (!file)
            continue;
        unsigned int id;
        int read_count = fscanf(file, "%u", &id);
        fclose(file);
        if (read_count != 1) {
            errno = EINVAL;
            return -1;
        }
        struct perf_event_attr_v0 attr = {
            .type = PERF_TYPE_TRACEPOINT, .size = sizeof(attr), .config = id,
        };
        return (int)syscall(SYS_perf_event_open, &attr, 0, -1, -1, PERF_FLAG_FD_CLOEXEC);
    }
    return -1;
}

static int load_tracepoint_program(int map_fd) {
    /* Look up key 0 in the array and set its value to 1 on every hit. */
    const struct bpf_insn instructions[] = {
        {.code = BPF_ST | BPF_W | BPF_MEM, .dst_reg = BPF_REG_10, .off = -4},
        {.code = BPF_ALU64 | BPF_MOV | BPF_X, .dst_reg = BPF_REG_2, .src_reg = BPF_REG_10},
        {.code = BPF_ALU64 | BPF_ADD | BPF_K, .dst_reg = BPF_REG_2, .imm = -4},
        {.code = BPF_LD | BPF_DW | BPF_IMM, .dst_reg = BPF_REG_1,
         .src_reg = BPF_PSEUDO_MAP_FD, .imm = map_fd},
        {0},
        {.code = BPF_JMP | BPF_CALL, .imm = BPF_FUNC_map_lookup_elem},
        {.code = BPF_JMP | BPF_JEQ | BPF_K, .dst_reg = BPF_REG_0, .off = 1},
        {.code = BPF_ST | BPF_W | BPF_MEM, .dst_reg = BPF_REG_0, .imm = 1},
        {.code = BPF_ALU64 | BPF_MOV | BPF_K, .dst_reg = BPF_REG_0},
        {.code = BPF_JMP | BPF_EXIT},
    };
    const char license[] = "GPL";
    union bpf_attr attr = {
        .prog_type = BPF_PROG_TYPE_TRACEPOINT,
        .insn_cnt = sizeof(instructions) / sizeof(instructions[0]),
        .insns = (uintptr_t)instructions,
        .license = (uintptr_t)license,
    };
    return bpf_call(BPF_PROG_LOAD, &attr);
}

static enum result check_event(int map_fd, uint32_t expected) {
    int fd = (int)syscall(SYS_openat, AT_FDCWD, "/dev/null", O_RDONLY, 0);
    if (fd < 0)
        return report_error("openat trigger", errno);
    close(fd);
    uint32_t value;
    if (map_elem(BPF_MAP_LOOKUP_ELEM, map_fd, 0, &value) < 0)
        return report_error("read tracepoint result", errno);
    if (value != expected) {
        fprintf(stderr, "tracepoint map: expected %u, got %u\n", expected, value);
        return FAIL;
    }
    return PASS;
}

static enum result test_perf_link(void) {
    int target_fd = open_tracepoint();
    if (target_fd < 0) {
        int error = errno;
        if (error == ENOENT || error == EACCES || error == EPERM) {
            printf("perf tracepoint prerequisite unavailable (errno=%d)\n", error);
            return BLOCKED;
        }
        return report_error("perf_event_open tracepoint", error);
    }

    int map_fd = -1, prog_fd = -1, link_fd = -1, duplicate = -1;
    enum result result;
    map_fd = create_u32_map(BPF_MAP_TYPE_ARRAY);
    if (map_fd < 0) {
        result = probe_error("BPF_MAP_CREATE(array prerequisite)");
        goto done;
    }
    prog_fd = load_tracepoint_program(map_fd);
    if (prog_fd < 0) {
        result = probe_error("BPF_PROG_LOAD(tracepoint prerequisite)");
        goto done;
    }

    union bpf_attr attr = {
        .link_create = {
            .prog_fd = (uint32_t)prog_fd,
            .target_fd = (uint32_t)target_fd,
            .attach_type = BPF_PERF_EVENT,
        },
    };
    link_fd = bpf_call(BPF_LINK_CREATE, &attr);
    if (link_fd < 0) {
        result = probe_error("BPF_LINK_CREATE(perf event)");
        goto done;
    }
    int flags = fcntl(link_fd, F_GETFD);
    if (flags < 0 || !(flags & FD_CLOEXEC)) {
        fprintf(stderr, "link file descriptor lacks FD_CLOEXEC\n");
        result = FAIL;
        goto done;
    }
    duplicate = dup(link_fd);
    if (duplicate < 0) {
        result = report_error("dup link", errno);
        goto done;
    }
    if (close(link_fd) < 0) {
        link_fd = -1;
        result = report_error("close link", errno);
        goto done;
    }
    link_fd = -1;

    result = check_event(map_fd, 1);
    if (result != PASS)
        goto done;
    if (close(duplicate) < 0) {
        duplicate = -1;
        result = report_error("close last link", errno);
        goto done;
    }
    duplicate = -1;
    uint32_t zero = 0;
    if (map_elem(BPF_MAP_UPDATE_ELEM, map_fd, 0, &zero) < 0) {
        result = report_error("clear tracepoint result", errno);
        goto done;
    }
    result = check_event(map_fd, 0);

done:
    if (duplicate >= 0)
        close(duplicate);
    if (link_fd >= 0)
        close(link_fd);
    if (prog_fd >= 0)
        close(prog_fd);
    if (map_fd >= 0)
        close(map_fd);
    close(target_fd);
    return result;
}

int main(int argc, char **argv) {
    int strict = argc == 2 && strcmp(argv[1], "--require-all") == 0;
    if (argc != 1 && !strict) {
        fprintf(stderr, "usage: %s [--require-all]\n", argv[0]);
        return 2;
    }
    static const struct {
        const char *name;
        enum result (*run)(void);
        int required;
    } checks[] = {
        {"BPF_BTF_LOAD", test_btf_load, 0},
        {"BPF_LINK_CREATE/perf-event", test_perf_link, 1},
        {"CPUMAP/map-operations", test_cpumap, 0},
        {"DEVMAP/map-operations", test_devmap, 0},
    };
    static const char *labels[] = {"PASS", "UNAVAILABLE", "BLOCKED", "FAIL"};
    int failed = 0;
    for (size_t i = 0; i < sizeof(checks) / sizeof(checks[0]); i++) {
        enum result result = checks[i].run();
        printf("BPF_CAPABILITY %s %s\n", checks[i].name, labels[result]);
        if (result == FAIL || ((strict || checks[i].required) && result != PASS))
            failed = 1;
    }
    return failed;
}
