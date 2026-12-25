"""Derive incremental selectors from literal xtask commands without executing them."""

import re
import shlex
import tomllib

from ci_impact import ARCH_TARGETS, OS_ROOT_PACKAGES
from ci_suite import _discover_os_runtime_cases


def board_arches(root, system):
    targets = {target: arch for arch, target in ARCH_TARGETS.items()}
    boards = {}
    for case in _discover_os_runtime_cases(root, system):
        if case.board:
            target = tomllib.loads(case.build_config.read_text()).get("target")
            boards.setdefault(case.board, set()).add(targets.get(target))
    return boards


def selectors(check, root, boards):
    system = check["phase"]
    mode = "board" if check.get("board") else "qemu"
    command = check["command"].strip()
    if "\n" in command:
        return None
    words = shlex.split(command)
    if words[:5] != ["cargo", "xtask", system, "test", mode] or len(words[5:]) % 2:
        return None
    flags = {}
    for key, value in zip(words[5::2], words[6::2]):
        if key in flags:
            return None
        flags[key] = value
    if mode == "board" and flags.get("--server") == "$OSTOOL_SERVER":
        del flags["--server"]
    if not all(re.fullmatch(r"[\w./-]+(,[\w./-]+)*", value) for value in flags.values()):
        return None
    suite = {"kind": f"{system}-{mode}"}
    if "--test-case" in flags:
        suite["cases"] = flags.pop("--test-case").split(",")
    if mode == "board":
        board = flags.pop("--board", "")
        if system not in boards:
            boards[system] = board_arches(root, system)
        arches = boards[system].get(board, set())
        if len(arches) != 1:
            return None
        arch = next(iter(arches))
        suite["board"] = board
    else:
        arch = flags.pop("--arch", "")
        suite["arch"] = arch
        if system == "arceos" and flags.get("--test-group") in ("cpu", "drivers", "boot"):
            suite["group"] = flags.pop("--test-group")
    if flags or arch not in ARCH_TARGETS:
        return None
    return suite, f"{system}:{arch}"


def route_checks(root, checks):
    boards = {}
    broad = set()
    narrowable = set()
    routed = []
    for item in checks:
        check = item.copy()
        routed.append(check)
        system = check["phase"]
        if system not in OS_ROOT_PACKAGES or ("suite" in check and check.get("board")):
            continue
        try:
            result = selectors(check, root, boards)
        except (ValueError, OSError):
            result = None
        if result:
            suite, target = result
            if "suite" not in check:
                check["suite"] = [suite]
                check.setdefault("impact_targets", [target])
            # A suite declaration identifies the owner, but may cover only
            # one part of its script. Rewrite only an equivalent QEMU command.
            if not check.get("board") and check["suite"] == [suite]:
                narrowable.add(check["id"])
        elif "suite" not in check and not any(k.startswith("impact_") for k in check):
            broad.add(system)
            check["impact_targets"] = [f"{system}:{arch}" for arch in ARCH_TARGETS]
    return routed, broad, narrowable
