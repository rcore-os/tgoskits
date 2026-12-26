#!/usr/bin/env python3
"""Keep the two system builds on the same shared inputs as the rootfs cache."""

import re
import tempfile
import unittest
from pathlib import Path


STARRY = Path(__file__).resolve().parents[2] / "tests/system/starry"
SYSTEMS = ("qemu/standard/system", "qemu/x86_64/e1000/system")
C_SOURCES = {".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".hxx", ".inc", ".inl"}

# Only inspect path-bearing arguments, not messages or text in comments. Keep
# token offsets so a multiline call points at the offending argument itself.
CMAKE_PATH_COMMANDS = {
    "include", "include_directories", "target_include_directories", "add_subdirectory",
    "add_executable", "add_library", "target_sources", "configure_file", "find_path",
    "find_file", "set", "list", "file", "install", "target_compile_options",
    "add_compile_options", "starry_arch_filtered_executable",
}
CMAKE_TOKEN = re.compile(
    r'(?P<comment>\#\[(?P<eq>=*)\[.*?\](?P=eq)\]|\#[^\n]*)'
    r'|(?P<command>\w+)\s*\(|(?P<end>\))'
    r'|"(?P<quoted>(?:\\.|[^"\\])*)"'
    r'|\[(?P<level>=*)\[(?P<bracket>.*?)\](?P=level)\]'
    r'|(?P<word>[^\s()"#]+)',
    re.DOTALL,
)
C_INCLUDE = re.compile(
    r'^[ \t]*#[ \t]*include[ \t]*"(?P<header>[^"\n]+)"'
    r'|//[^\n]*|/\*.*?\*/|R"(?P<delimiter>\w*)\(.*?\)(?P=delimiter)"'
    r'|"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\'',
    re.MULTILINE | re.DOTALL,
)


def cmake_paths(text):
    command = None
    for token in CMAKE_TOKEN.finditer(text):
        if token["command"]:
            command = token["command"].lower()
        elif token["end"]:
            command = None
        elif command in CMAKE_PATH_COMMANDS and not token["comment"]:
            value = token["quoted"] or token["bracket"] or token["word"] or ""
            for item in value.split(";"):
                yield token.start(), item.removeprefix("-I")


def direct_references(starry):
    common = starry / "common"
    for system in SYSTEMS:
        root = starry / system
        if not root.is_dir():
            raise FileNotFoundError(root)
        for path in sorted(root.rglob("*")):
            cmake = path.name == "CMakeLists.txt" or path.suffix == ".cmake"
            if not cmake and path.suffix.lower() not in C_SOURCES:
                continue
            text = path.read_text(encoding="utf-8")
            if "common" not in text:
                continue
            if cmake:
                references = cmake_paths(text)
            else:
                references = (
                    (m.start(), m["header"]) for m in C_INCLUDE.finditer(text) if m["header"]
                )
            for offset, original in references:
                if "common" not in original:
                    continue
                value = original.replace("${CMAKE_CURRENT_SOURCE_DIR}", str(path.parent))
                value = value.replace("${CMAKE_CURRENT_LIST_DIR}", str(path.parent))
                if "$" in value:
                    continue
                target = (path.parent / value).resolve()
                if not target.is_relative_to(common):
                    continue
                relative = target.relative_to(common)
                line = text.count("\n", 0, offset) + 1
                yield path.relative_to(starry), line, original, relative


class StarryHostAssets(unittest.TestCase):
    def test_system_builds_use_prepared_assets(self):
        for path, line, original, relative in direct_references(STARRY):
            with self.subTest(path=path, line=line):
                if path.name == "CMakeLists.txt" or path.suffix == ".cmake":
                    replacement = f'"${{AXBUILD_HOST_ASSETS}}/{relative}"'
                else:
                    replacement = (
                        f'#include "{relative.name}" with "${{AXBUILD_HOST_ASSETS}}/{relative.parent}"'
                    )
                self.fail(f"{path}:{line}: {original} -> use {replacement}")

    def test_only_paths_into_the_shared_tree_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            starry = Path(directory).resolve()
            project = starry / SYSTEMS[0] / "ipc/example"
            device = starry / SYSTEMS[1] / "example"
            project.mkdir(parents=True)
            device.mkdir(parents=True)
            shared = "../../../../../common/include"
            (project / "CMakeLists.txt").write_text(
                f'# include("{shared}")\nmessage(STATUS "{shared}")\n'
                f'target_include_directories(example PRIVATE\n    {shared}\n'
                '    "${AXBUILD_HOST_ASSETS}/include" "${CMAKE_CURRENT_SOURCE_DIR}/common/include")\n'
                f'#[[\ninclude({shared})\n]]\n'
            )
            (device / "inputs.cmake").write_text(
                f'include("${{CMAKE_CURRENT_LIST_DIR}}/./{shared}/../cmake/runner.cmake")\n'
                f'set(headers "${{CMAKE_CURRENT_SOURCE_DIR}}/{shared}")\n'
            )
            (device / "prepare-host.sh").write_text(f"cp {shared}/test.h .\n")
            (device / "main.cpp").write_text(
                f'/*\n#include "{shared}/ignored.h"\n*/\n#include "common/local.h"\n'
                f'# include "{shared}/test.h"\n'
            )
            self.assertEqual(
                [(path.name, line, str(target)) for path, line, _, target in direct_references(starry)],
                [
                    ("CMakeLists.txt", 4, "include"),
                    ("inputs.cmake", 1, "cmake/runner.cmake"),
                    ("inputs.cmake", 2, "include"),
                    ("main.cpp", 5, "include/test.h"),
                ],
            )
