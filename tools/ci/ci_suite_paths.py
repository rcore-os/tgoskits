"""Repository paths shared by CI impact analysis and suite discovery."""

from pathlib import Path

SYSTEM_SUITE_ROOTS = {
    name: Path("tests/system") / name for name in ("arceos", "starry", "axvisor")
}
ARCEOS_ROOT = SYSTEM_SUITE_ROOTS["arceos"]
ARCEOS_QEMU_ROOT = ARCEOS_ROOT / "qemu"
ARCEOS_BOARD_ROOT = ARCEOS_ROOT / "board"
ARCEOS_COMMON_ROOT = ARCEOS_ROOT / "common"
AXVISOR_ROOT = SYSTEM_SUITE_ROOTS["axvisor"]
AXVISOR_PROFILES = AXVISOR_ROOT / "qemu/profiles"

# These entries have their own manual runners or supply manual configuration.
MANUAL_SYSTEM_PATHS = (
    ARCEOS_BOARD_ROOT / "loongson-3a6000-ll",
    SYSTEM_SUITE_ROOTS["starry"] / "nixos",
    AXVISOR_PROFILES,
)


def relocated_system_path(workspace_root: Path, path: Path) -> Path:
    """Find the current owner of a deleted path from a layout migration."""
    destination = _legacy_destination(path)
    if destination != path and not (workspace_root / path).exists():
        return destination
    return path


def _legacy_destination(path: Path) -> Path:
    if path.is_relative_to(ARCEOS_ROOT):
        relative = path.relative_to(ARCEOS_ROOT)
        if not relative.parts:
            return path
        group, *parts = relative.parts
        if group == "build-support":
            return ARCEOS_COMMON_ROOT.joinpath(group, *parts)
        if group == "rust":
            root = (
                ARCEOS_COMMON_ROOT
                if parts and parts[0] in {"src", "Cargo.toml", "build.rs"}
                else ARCEOS_QEMU_ROOT
            )
            return root.joinpath(group, *parts)
        if group == "cpu":
            if parts == ["normal", "std", "Cargo.toml"]:
                return ARCEOS_QEMU_ROOT / "cpu/Cargo.toml"
            root = (
                ARCEOS_QEMU_ROOT
                if parts == ["README.md"]
                or parts[:2] in (["normal", "configs"], ["normal", "suite.toml"])
                else ARCEOS_COMMON_ROOT
            )
            return root.joinpath(group, *parts)
        if group in {"boot", "c", "drivers"}:
            return ARCEOS_QEMU_ROOT.joinpath(group, *parts)
        if group.startswith("board-"):
            return ARCEOS_BOARD_ROOT.joinpath(group.removeprefix("board-"), *parts)

    if path.is_relative_to(AXVISOR_ROOT):
        relative = path.relative_to(AXVISOR_ROOT)
        parts = relative.parts
        if parts[:1] == ("profiles",):
            return AXVISOR_PROFILES.joinpath(*parts[1:])
        if parts[:1] == ("normal",):
            if parts[:2] == ("normal", "board-loongson-3a6000-ll"):
                return AXVISOR_ROOT.joinpath("board/loongson-3a6000-ll", *parts[2:])
            return AXVISOR_ROOT.joinpath(*parts[1:])
    return path
