#define _GNU_SOURCE
#include <cpuid.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>
#include "kvm_uapi.h"
#include "test_framework.h"

static int cpu_has_vmx(void) {
    unsigned int a = 0, b = 0, c = 0, d = 0;
    return __get_cpuid(1, &a, &b, &c, &d) && ((c & (1u << 5)) != 0);
}

int main(void) {
    TEST_START("kvm-realmode");
    if (!cpu_has_vmx()) {
        int kvm_probe = open("/dev/kvm", O_RDWR | O_CLOEXEC);
        CHECK(kvm_probe < 0 && errno == ENOENT,
              "/dev/kvm returns ENOENT when VMX is unavailable");
        printf("KVM_NO_VMX_CONTRACT_PASSED\n");
        TEST_DONE();
    }
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    CHECK(kvm >= 0, "open /dev/kvm succeeds");
    int api = ioctl(kvm, KVM_GET_API_VERSION, 0);
    CHECK(api == KVM_API_VERSION, "KVM_GET_API_VERSION == 12");
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY) > 0, "USER_MEMORY cap");
    int mmap_sz = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    CHECK(mmap_sz >= (int)sizeof(struct kvm_run), "vcpu mmap size >= sizeof(kvm_run)");

    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    CHECK(vm >= 0, "KVM_CREATE_VM succeeds");
    uint8_t *ram = mmap(NULL, 0x1000, PROT_READ | PROT_WRITE,
                        MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(ram != MAP_FAILED, "mmap guest RAM page");
    static const uint8_t code[] = {
        0xba, 0xf8, 0x03, /* mov dx, 0x3f8 */
        0xb0, 'K',        /* mov al, 'K'   */
        0xee,             /* out dx, al    */
        0xb0, 'V',        /* mov al, 'V'   */
        0xee,             /* out dx, al    */
        0xb0, 'M',        /* mov al, 'M'   */
        0xee,             /* out dx, al    */
        0xb0, '\n',       /* mov al, '\n'  */
        0xee,             /* out dx, al    */
        0xf4,             /* hlt           */
    };
    memcpy(ram, code, sizeof(code));
    struct kvm_userspace_memory_region mem = {
        .slot = 0, .flags = 0, .guest_phys_addr = 0,
        .memory_size = 0x1000, .userspace_addr = (uint64_t)(uintptr_t)ram,
    };
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &mem) == 0, "SET_USER_MEMORY_REGION");

    int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    CHECK(vcpu >= 0, "KVM_CREATE_VCPU(0) succeeds");
    struct kvm_run *run = mmap(NULL, (size_t)mmap_sz, PROT_READ | PROT_WRITE,
                               MAP_SHARED, vcpu, 0);
    CHECK(run != MAP_FAILED, "mmap kvm_run");

    struct kvm_sregs sregs;
    CHECK(ioctl(vcpu, KVM_GET_SREGS, &sregs) == 0, "KVM_GET_SREGS");
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    CHECK(ioctl(vcpu, KVM_SET_SREGS, &sregs) == 0, "KVM_SET_SREGS");

    struct kvm_regs regs;
    CHECK(ioctl(vcpu, KVM_GET_REGS, &regs) == 0, "KVM_GET_REGS");
    memset(&regs, 0, sizeof(regs));
    regs.rip = 0;
    regs.rflags = 2;
    CHECK(ioctl(vcpu, KVM_SET_REGS, &regs) == 0, "KVM_SET_REGS");

    char out[16] = {0};
    size_t pos = 0;
    for (;;) {
        CHECK(ioctl(vcpu, KVM_RUN, 0) == 0, "KVM_RUN succeeds");
        if (run->exit_reason == KVM_EXIT_IO) {
            CHECK(run->io.direction == KVM_EXIT_IO_OUT && run->io.size == 1 &&
                      run->io.port == 0x3f8 && run->io.count == 1,
                  "expected 1-byte OUT to port 0x3f8");
            char ch = *((char *)run + run->io.data_offset);
            if (pos + 1 < sizeof(out))
                out[pos++] = ch;
            putchar(ch);
        } else if (run->exit_reason == KVM_EXIT_HLT) {
            break;
        } else {
            fprintf(stderr, "unexpected KVM exit_reason=%u fail=0x%llx\n",
                    run->exit_reason,
                    (unsigned long long)run->fail_entry.hardware_entry_failure_reason);
            CHECK(0, "guest exited cleanly via HLT");
            break;
        }
    }
    CHECK(strcmp(out, "KVM\n") == 0, "guest serial output matches KVM\\n");
    printf("KVM_REALMODE_PASSED\n");
    munmap(run, (size_t)mmap_sz);
    close(vcpu);
    munmap(ram, 0x1000);
    close(vm);
    close(kvm);
    TEST_DONE();
}
