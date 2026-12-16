# Sourced by ci.sh and run.sh with the requested Starry architecture.
arch=$1
case "$arch" in
    aarch64)
        linux_arch=arm64
        config=linux-arm64.config
        console=ttyAMA0
        qemu_args=(-machine virt -cpu cortex-a53)
        ;;
    riscv64)
        linux_arch=riscv
        config=linux-riscv64.config
        console=ttyS0
        qemu_args=(-machine virt -accel tcg -cpu rv64 -nodefaults)
        ;;
    *)
        echo "Unsupported architecture '$arch': expected aarch64 or riscv64" >&2
        exit 2
        ;;
esac
cross_compile=$arch-linux-musl-
