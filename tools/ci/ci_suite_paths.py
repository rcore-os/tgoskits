"""Repository paths shared by CI impact analysis and system group routing."""

from pathlib import Path

SYSTEM_SUITE_ROOTS = {
    name: Path("tests/system") / name for name in ("arceos", "starry", "axvisor")
}


def system_suite_os(path: Path) -> str | None:
    for os_name, root in SYSTEM_SUITE_ROOTS.items():
        if path.is_relative_to(root):
            return os_name
    return None
