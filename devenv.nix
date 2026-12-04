{ pkgs, lib, ... }:
let
  # Use the same relocatable sysroots as CI. Nix cross wrappers link guests to /nix/store.
  muslToolchain =
    arch: hash:
    let
      prefix = "${arch}-linux-musl";
    in
    pkgs.runCommand "${prefix}-cross"
      {
        src = pkgs.fetchurl {
          url = "https://github.com/arceos-org/setup-musl/releases/download/prebuilt/${prefix}-cross.tgz";
          inherit hash;
        };
      }
      ''
        mkdir -p "$out"
        tar -xf "$src" -C "$out" --strip-components=1
        ln -sf ${prefix}-gcc "$out/bin/${prefix}-cc"
      '';

  # The release archives run on x86_64. Other Linux hosts keep Nix's cross compilers.
  muslBin = arch: cc: ''
    for tool in ${cc}/bin/${cc.targetPrefix}*; do
      name="''${tool##*/}"
      ln -s "$tool" "$out/bin/${arch}-linux-musl-''${name#${cc.targetPrefix}}"
    done
  '';
  crossCompilers =
    if pkgs.stdenv.hostPlatform.isx86_64 then
      lib.mapAttrsToList muslToolchain {
        aarch64 = "sha256-yQmBeFbWztqGqlEIlPo1J+rHmJ8O9uh7VyHFhzegbDg=";
        loongarch64 = "sha256-csT0jJVTRTVr0FdmEpvEfuA7397r7E9H6AgrLsxF5fo=";
        riscv64 = "sha256-2wvEE71Kk/IBLMdLm6DErynYvBi4jpxhmYc4zLkYYEs=";
        x86_64 = "sha256-xdQQ2fgqTyTFSf5dJPmI+FsmebRSQTqffl97lW8v5+o=";
      }
    else
      with pkgs.pkgsCross;
      [
        (pkgs.runCommand "tgoskits-musl-compilers" { } ''
          mkdir -p "$out/bin"
          ${muslBin "x86_64" musl64.stdenv.cc}
          ${muslBin "aarch64" aarch64-multiplatform-musl.stdenv.cc}
          ${muslBin "riscv64" riscv64-musl.stdenv.cc}
          ${muslBin "loongarch64" loongarch64-linux.pkgsMusl.stdenv.cc}
        '')
      ];

  staticEmulators = pkgs.runCommand "tgoskits-qemu-user-static" { } ''
    mkdir -p "$out/bin"
    for arch in x86_64 aarch64 riscv64 loongarch64; do
      ln -s "${pkgs.pkgsStatic.qemu-user}/bin/qemu-$arch" "$out/bin/qemu-$arch-static"
    done
  '';
in
{
  packages =
    with pkgs;
    [
      # Use the real rustup: xtask and app builders query and install targets through it.
      rustup
      cargo-binutils
      clang
      llvmPackages.llvm
      llvmPackages.lld
      gdb
      cmake
      gnumake
      meson
      ninja
      pkg-config
      openssl
      udev
      zlib

      # Emulation, disk images and board firmware.
      qemu
      staticEmulators
      dosfstools
      dtc
      e2fsprogs
      fakeroot
      mtools
      ubootTools
      util-linux
      xorriso

      # Application, documentation and asset builds.
      bpf-linker
      bluespec
      ffmpeg
      go_1_26
      iverilog
      jdk17_headless
      nodejs_24
      verilator
      yosys
      (python3.withPackages (ps: [ ps.pip ]))

      autoconf
      bison
      bzip2
      cacert
      cpio
      curl
      file
      flex
      git
      git-lfs
      patchelf
      perl
      ripgrep
      unzip
      wget
      xz
    ]
    ++ crossCompilers;

  env.LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
}
