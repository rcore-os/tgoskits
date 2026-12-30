#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define EXPECT(ok) do { if (!(ok)) { perror(#ok); return 1; } } while (0)

int main(int argc, char **argv)
{
    if (argc != 2) return 1;
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    EXPECT(kvm >= 0 && ioctl(kvm, KVM_GET_API_VERSION, 0) == KVM_API_VERSION);
    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    EXPECT(vm >= 0);
    uint8_t *ram = mmap(NULL, 0x100000, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    EXPECT(ram != MAP_FAILED);
    FILE *in = fopen(argv[1], "rb");
    EXPECT(in && fread(ram + 0xf0000, 1, 65536, in) == 65536);
    EXPECT(fgetc(in) == EOF && !ferror(in) && !fclose(in));
    struct kvm_userspace_memory_region region = {
        .memory_size = 0x100000, .userspace_addr = (uintptr_t)ram,
    };
    EXPECT(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &region) == 0);
    const int cpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    EXPECT(cpu >= 0);
    int size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    EXPECT(size >= (int)sizeof(struct kvm_run));
    struct kvm_run *run = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    EXPECT(run != MAP_FAILED);
    struct kvm_sregs sregs;
    EXPECT(ioctl(cpu, KVM_GET_SREGS, &sregs) == 0);
    sregs.cs.base = 0xf0000;
    sregs.cs.selector = 0xf000;
    EXPECT(ioctl(cpu, KVM_SET_SREGS, &sregs) == 0);
    struct kvm_regs regs = {.rip = 0xfff0, .rflags = 2};
    EXPECT(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    unsigned progress = 0;
    for (;;) {
        if (ioctl(cpu, KVM_RUN, 0) != 0) {
            if (errno == EINTR) continue;
            perror("KVM_RUN");
            return 1;
        }
        if (run->exit_reason != KVM_EXIT_IO || run->io.direction != KVM_EXIT_IO_OUT ||
            run->io.size != 1 || run->io.count != 1 || run->io.data_offset >= (unsigned)size) {
            ioctl(cpu, KVM_GET_REGS, &regs);
            fprintf(stderr, "unexpected exit=%u reason=%llu ip=%llx\n",
                    run->exit_reason, run->hw.hardware_exit_reason, regs.rip);
            return 1;
        }
        uint8_t byte = *((uint8_t *)run + run->io.data_offset);
        if (run->io.port == 0xf4) {
            EXPECT(progress == 3 && byte == 0x2a);
            EXPECT(ioctl(cpu, KVM_GET_SREGS, &sregs) == 0);
            EXPECT((sregs.cr0 & 1) && sregs.cs.selector == 8 && sregs.cs.db);
            EXPECT(sregs.ds.selector == 16 && sregs.gdt.limit == 23);
            puts("\nFREERTOS_VMM_PASSED");
            return 0;
        }
        EXPECT(run->io.port == 0xe9 && progress < 3 && byte == "FQK"[progress]);
        putchar(byte);
        fflush(stdout);
        progress++;
    }
}
