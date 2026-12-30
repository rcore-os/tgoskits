#include <stdio.h>
#include "qemu.h"

int main(void)
{
    if (boot_qemu(1)) return 1;
    puts("KVM: FQK, exit 85");
    if (boot_qemu(0)) return 1;
    puts("TCG: FQK, exit 85");
    return 0;
}
