#!/usr/bin/env python3

import importlib.util
import tempfile
import unittest
from pathlib import Path
from unittest import mock

MODULE_PATH = Path(__file__).with_name("ci_impact.py")
SPEC = importlib.util.spec_from_file_location("ci_impact", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_impact = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_impact)


class CiImpactTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_dir.cleanup)
        self.workspace_root = Path(self.temp_dir.name)
        package_dirs = {
            "shared": "components/shared",
            "arm-vgic": "components/virtualization/arm-vgic",
            "axivshmem": "components/virtualization/axivshmem",
            "standalone": "tools/standalone",
            "axtest": "components/testing/axtest/axtest",
            "ktest-only": "components/ktest-only",
            "arceos-test-suit": "tests/system/arceos/common/rust",
            "axplat-dyn-starry": "platforms/axplat-dyn/bin/starry",
            "starry": "kernels/starry",
            "axplat-dyn-axvisor": "platforms/axplat-dyn/bin/axvisor",
            "axvisor": "kernels/axvisor",
        }
        self.packages = []
        for package, relative_dir in package_dirs.items():
            manifest = self.workspace_root / relative_dir / "Cargo.toml"
            manifest.parent.mkdir(parents=True, exist_ok=True)
            manifest.write_text("[package]\n", encoding="utf-8")
            package_metadata = {}
            if package == "ktest-only":
                package_metadata = {
                    "metadata": {
                        "docs": {
                            "rs": {
                                "targets": [
                                    ci_impact.ARCH_TARGETS["x86_64"],
                                    ci_impact.ARCH_TARGETS["aarch64"],
                                ]
                            }
                        }
                    }
                }
            self.packages.append(
                {
                    "id": f"path+file:///{package}#0.1.0",
                    "name": package,
                    "manifest_path": str(manifest),
                    **package_metadata,
                }
            )

        self.package_ids = {package["name"]: package["id"] for package in self.packages}
        self.metadata_by_arch = {
            arch: self._metadata(arch) for arch in ci_impact.ARCH_TARGETS
        }

    def _metadata(self, arch: str) -> dict:
        shared = self.package_ids["shared"]
        arm_vgic = self.package_ids["arm-vgic"]
        dependency_names = {
            "arceos-test-suit": ["shared"],
            "axplat-dyn-starry": ["shared", "starry"],
            "starry": ["axivshmem"],
            "axplat-dyn-axvisor": ["axvisor"],
            "axvisor": ["shared"] + (["arm-vgic"] if arch == "aarch64" else []),
            "ktest-only": ["axtest"],
        }
        nodes = []
        for package in self.packages:
            deps = []
            for name in dependency_names.get(package["name"], []):
                dep_kinds = (
                    [{"kind": "dev", "target": None}] if name == "axtest" else []
                )
                deps.append({"pkg": self.package_ids[name], "dep_kinds": dep_kinds})
            nodes.append({"id": package["id"], "deps": deps})
        self.assertIn(shared, {node["id"] for node in nodes})
        self.assertIn(arm_vgic, {node["id"] for node in nodes})
        return {
            "workspace_root": str(self.workspace_root),
            "workspace_members": [package["id"] for package in self.packages],
            "packages": self.packages,
            "resolve": {"nodes": nodes},
        }

    def test_shared_crate_selects_every_os_on_every_arch(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("components/shared/src/lib.rs")],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("shared",))
        self.assertEqual(
            impact.affected_packages,
            ("arceos-test-suit", "axplat-dyn-axvisor", "axplat-dyn-starry", "axvisor", "shared"),
        )
        self.assertEqual(
            set(impact.targets),
            {
                f"{os_name}:{arch}"
                for os_name in ("arceos", "starry", "axvisor")
                for arch in ci_impact.ARCH_TARGETS
            },
        )

    def test_markdown_does_not_expand_a_mixed_code_change(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [
                Path("components/shared/src/lib.rs"),
                Path("components/virtualization/arm-vgic/README.md"),
            ],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("shared",))
        self.assertEqual(
            impact.ignored_markdown,
            ("components/virtualization/arm-vgic/README.md",),
        )
        self.assertEqual(
            set(impact.targets),
            {
                f"{os_name}:{arch}"
                for os_name in ("arceos", "starry", "axvisor")
                for arch in ci_impact.ARCH_TARGETS
            },
        )

    def test_target_specific_crate_selects_every_registered_target_for_its_os(
        self,
    ) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("components/virtualization/arm-vgic/src/lib.rs")],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.affected_oses, ("axvisor",))
        self.assertEqual(
            impact.targets,
            tuple(f"axvisor:{arch}" for arch in ci_impact.ARCH_TARGETS),
        )

    def test_standalone_crate_does_not_select_an_os(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("tools/standalone/src/main.rs")],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("standalone",))
        self.assertEqual(impact.affected_packages, ("standalone",))
        self.assertEqual(impact.targets, ())

    def test_standalone_axtest_package_selects_its_ci_architectures(self) -> None:
        arm = ci_impact.ARCH_TARGETS["aarch64"]
        loongarch = ci_impact.ARCH_TARGETS["loongarch64"]
        host = "x86_64-unknown-linux-gnu"
        x86 = ci_impact.ARCH_TARGETS["x86_64"]
        riscv = ci_impact.ARCH_TARGETS["riscv64"]
        package = next(p for p in self.packages if p["name"] == "ktest-only")
        cases = [
            ({}, ("x86_64",)),
            ({"docs": {"rs": {"targets": [arm, loongarch]}}},
             ("aarch64", "loongarch64")),
            ({"axtest": {"target_triples": [loongarch]},
              "docs": {"rs": {"targets": [host]}}}, ("loongarch64",)),
            ({"axtest": {"target_triples": [arm, loongarch, arm, host, x86, riscv]},
              "docs": {"rs": {"targets": [host]}}},
             ("aarch64", "x86_64", "riscv64", "loongarch64")),
            ({"axtest": {"target_triples": [arm]},
              "docs": {"rs": {"targets": "ignored"}}}, ("aarch64",)),
            ({"axtest": {"target_triples": None},
              "docs": {"rs": {"targets": [arm]}}}, ("aarch64",)),
            ({"axtest": {"target_triples": []}}, None),
            ({"axtest": {"target_triples": [host]}}, None),
            ({"axtest": {"target_triples": arm}}, None),
            ({"axtest": False, "docs": {"rs": {"targets": [arm]}}}, None),
            ({"docs": {"rs": {"targets": [1]}}}, None),
        ]
        for metadata, expected_arches in cases:
            with self.subTest(metadata=metadata):
                package["metadata"] = metadata
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root,
                    [Path("components/ktest-only/src/lib.rs")],
                    self.metadata_by_arch,
                )
                if expected_arches is None:
                    self.assertTrue(impact.full)
                    self.assertIn("invalid cargo metadata", impact.reason)
                    self.assertEqual(
                        set(impact.targets),
                        {
                            f"{os_name}:{arch}"
                            for os_name in ci_impact.OS_ROOT_PACKAGES
                            for arch in ci_impact.ARCH_TARGETS
                        },
                    )
                else:
                    self.assertFalse(impact.full, impact.reason)
                    self.assertEqual(
                        impact.targets,
                        tuple(f"arceos:{arch}" for arch in expected_arches),
                    )

    def test_markdown_and_apps_do_not_expand_runtime_impact(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [
                Path("components/shared/README.md"),
                Path("apps/starry/demo/prebuild.sh"),
            ],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.targets, ())
        self.assertEqual(impact.ignored_markdown, ("components/shared/README.md",))
        self.assertEqual(impact.ignored_apps, ("apps/starry/demo/prebuild.sh",))

    def test_test_suite_path_is_preserved_for_exclusive_exact_routing(self) -> None:
        for prefix, os_name in ci_impact.TEST_SUITE_PATHS:
            with self.subTest(prefix=prefix, os_name=os_name):
                path = prefix / "generated-suite/config.toml"
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root, [path], self.metadata_by_arch
                )

                self.assertFalse(impact.full)
                self.assertTrue(impact.exclusive)
                self.assertEqual(impact.test_suite_paths, (path.as_posix(),))
                self.assertEqual(impact.ignored_apps, ())
                self.assertEqual(impact.targets, ())

    def test_ci_owned_app_inputs_select_declared_target(self) -> None:
        synthetic_inputs = ((Path("apps/arceos/synthetic-guest"), "axvisor:qemu:aarch64"),)
        with mock.patch.object(ci_impact, "CI_OWNED_APP_INPUTS", synthetic_inputs):
            impact = ci_impact.analyze_changed_paths(
                self.workspace_root,
                [Path("apps/arceos/synthetic-guest/src/main.rs")],
                self.metadata_by_arch,
            )

        self.assertFalse(impact.full)
        self.assertEqual(impact.ignored_apps, ())
        self.assertEqual(impact.input_selections, ("axvisor:qemu:aarch64",))
        self.assertEqual(impact.targets, ("axvisor:aarch64",))

    def test_extra_device_inputs_keep_package_and_add_declared_selection(
        self,
    ) -> None:
        device_file = Path("kernels/starry/src/pseudofs/dev/synthetic_dev.rs")
        with mock.patch.object(
            ci_impact, "STARRY_IVSHMEM_DEVICE_INPUTS", frozenset({device_file})
        ):
            for path, package in (
                (device_file, "starry"),
                (Path("components/virtualization/axivshmem/src/lib.rs"), "axivshmem"),
            ):
                with self.subTest(path=path):
                    impact = ci_impact.analyze_changed_paths(
                        self.workspace_root, [path], self.metadata_by_arch
                    )
                    self.assertFalse(impact.full)
                    self.assertEqual(impact.changed_packages, (package,))
                    self.assertEqual(impact.affected_oses, ("starry",))
                    self.assertEqual(
                        impact.input_selections, ("axvisor:qemu:aarch64",)
                    )
                    self.assertIn("axvisor:aarch64", impact.targets)
                    self.assertIn("starry:aarch64", impact.targets)

            unrelated = ci_impact.analyze_changed_paths(
                self.workspace_root,
                [Path("kernels/starry/src/pseudofs/dev/unrelated.rs")],
                self.metadata_by_arch,
            )
            self.assertEqual(unrelated.input_selections, ())
            self.assertNotIn("axvisor:aarch64", unrelated.targets)

    def test_riscv32_suite_path_routes_to_arceos_riscv32(self) -> None:
        self.assertEqual(ci_impact.ARCH_TARGETS["riscv32"], "riscv32imac-unknown-none-elf")
        self.assertEqual(
            ci_impact._arch_hints(Path("tests/system/arceos/qemu/rust/qemu-riscv32.toml")),
            {"riscv32"},
        )
        self.assertEqual(
            ci_impact._arch_hints(
                Path("tests/system/arceos/qemu/rust/build-riscv32imac-unknown-none-elf.toml")
            ),
            {"riscv32"},
        )
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("tests/system/arceos/qemu/rust/qemu-riscv32.toml")],
            self.metadata_by_arch,
        )
        self.assertFalse(impact.full)
        self.assertTrue(impact.exclusive)
        self.assertEqual(
            impact.test_suite_paths,
            ("tests/system/arceos/qemu/rust/qemu-riscv32.toml",),
        )

    def test_os_specific_config_without_arch_hint_selects_all_os_arches(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("platforms/axplat-dyn/boards/example/arceos/defconfig.toml")],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(
            impact.targets,
            tuple(f"arceos:{arch}" for arch in ci_impact.ARCH_TARGETS),
        )

    def test_shared_board_assets_select_all_systems_on_the_board(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("platforms/axplat-dyn/boards/rock-4d/hardware/board.dtb")],
            {},
        )
        self.assertFalse(impact.full)
        self.assertEqual(
            impact.input_selections,
            ("arceos:board:rock-4d", "axvisor:board:rock-4d", "starry:board:rock-4d"),
        )

    def test_deleted_package_manifest_falls_back_to_full(self) -> None:
        manifest = self.workspace_root / "tools/standalone/Cargo.toml"
        manifest.unlink()

        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("tools/standalone/Cargo.toml")],
            self.metadata_by_arch,
        )

        self.assertTrue(impact.full)
        self.assertIn("was deleted", impact.reason)

    def test_diff_and_metadata_failures_fall_back_to_full(self) -> None:
        with mock.patch.object(
            ci_impact,
            "changed_paths_since",
            side_effect=ci_impact.subprocess.CalledProcessError(1, ["git", "diff"]),
        ):
            diff_failure = ci_impact.analyze_pull_request(self.workspace_root, "base")

        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[
                    Path("components/shared/src/lib.rs"),
                    Path("components/shared/README.md"),
                ],
            ),
            mock.patch.object(
                ci_impact,
                "load_metadata_by_arch",
                side_effect=OSError("metadata unavailable"),
            ),
        ):
            metadata_failure = ci_impact.analyze_pull_request(
                self.workspace_root, "base"
            )

        self.assertTrue(diff_failure.full)
        self.assertTrue(metadata_failure.full)
        self.assertEqual(
            metadata_failure.ignored_markdown,
            ("components/shared/README.md",),
        )
        expected_targets = {
            f"{os_name}:{arch}"
            for os_name in ("arceos", "starry", "axvisor")
            for arch in ci_impact.ARCH_TARGETS
        }
        self.assertEqual(set(metadata_failure.targets), expected_targets)

    def test_global_change_skips_unneeded_metadata_loading(self) -> None:
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[Path("tools/ci/ci_impact.py")],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertTrue(impact.full)
        load_metadata.assert_not_called()

    def test_cargo_lock_piggybacks_on_resolved_changes_and_otherwise_runs_full(
        self,
    ) -> None:
        # 1. Alone or paired only with ignored paths -> falls back to full.
        for paths in ([Path("Cargo.lock")], [Path("Cargo.lock"), Path("README.md")]):
            with (
                self.subTest(full_paths=paths),
                mock.patch.object(ci_impact, "changed_paths_since", return_value=paths),
                mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
            ):
                impact = ci_impact.analyze_pull_request(self.workspace_root, "base")
                self.assertTrue(impact.full)
                load_metadata.assert_not_called()

        # 2. Paired with a resolved package change -> stays scoped.
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[
                    Path("Cargo.lock"),
                    Path("components/virtualization/arm-vgic/src/lib.rs"),
                ],
            ),
            mock.patch.object(
                ci_impact, "load_metadata_by_arch", return_value=self.metadata_by_arch
            ) as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")
        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("arm-vgic",))
        self.assertEqual(impact.affected_oses, ("axvisor",))
        load_metadata.assert_called_once_with(self.workspace_root)

        # 3. Paired with a precise config input -> skips cargo metadata.
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[
                    Path("Cargo.lock"),
                    Path("platforms/axplat-dyn/boards/qemu-aarch64/axvisor/qemu-aarch64.toml"),
                ],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")
        self.assertFalse(impact.full)
        self.assertEqual(impact.input_selections, ("axvisor:qemu:aarch64",))
        load_metadata.assert_not_called()

        # 4. Paired with an exclusive test-suite path -> preserves exclusive routing.
        suite_impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("Cargo.lock"), Path("tests/system/starry/qemu/system/qemu-aarch64.toml")],
            {},
        )
        self.assertFalse(suite_impact.full)
        self.assertTrue(suite_impact.exclusive)

    def test_layout_move_keeps_both_git_paths_for_precise_suite_routing(self) -> None:
        paths = [
            Path("tests/system/arceos/rust/src/task/delivery.rs"),
            Path("tests/system/arceos/common/rust/src/task/delivery.rs"),
            Path("tests/system/axvisor/normal/board-loongson-3a6000-ll/smoke/board-loongson-3a6000-ll.toml"),
            Path("tests/system/axvisor/board/loongson-3a6000-ll/smoke/board-loongson-3a6000-ll.toml"),
        ]
        impact = ci_impact.analyze_changed_paths(self.workspace_root, paths, {})
        self.assertFalse(impact.full)
        self.assertTrue(impact.exclusive)
        self.assertCountEqual(impact.test_suite_paths, [path.as_posix() for path in paths])
        self.assertEqual(impact.targets, ())

    def test_starry_container_inputs_follow_the_image_graph(self) -> None:
        for filename, arches in (("aarch64.toml", ["aarch64"]), ("packages.sh", ci_impact.ARCH_TARGETS)):
            impact = ci_impact.analyze_changed_paths(
                self.workspace_root, [Path("tools/containers/starry") / filename], {}
            )
            self.assertFalse(impact.full)
            self.assertCountEqual(impact.input_selections, [f"starry:qemu:{arch}" for arch in arches])

    def test_unknown_and_global_paths_fall_back_to_full(self) -> None:
        global_path = sorted(ci_impact.FULL_PREFIXES, key=str)[0] / "generated-check.py"
        for changed_path in (Path("unknown/input.bin"), global_path, Path("apps/starry/hdl-lang/setup-hdl-toolchain.sh")):
            with self.subTest(path=changed_path):
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root, [changed_path], self.metadata_by_arch
                )
                self.assertTrue(impact.full)
                self.assertTrue(impact.reason)


if __name__ == "__main__":
    unittest.main()
