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
            "arm-vgic": "virtualization/arm-vgic",
            "axivshmem": "virtualization/axivshmem",
            "standalone": "tools/standalone",
            "axtest": "components/axtest/axtest",
            "ktest-only": "components/ktest-only",
            "arceos-test-suit": "test-suit/arceos/rust",
            "starryos": "os/StarryOS/starryos",
            "starry-kernel": "os/StarryOS/kernel",
            "axvisor": "os/axvisor",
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
            "starryos": ["shared", "starry-kernel"],
            "starry-kernel": ["axivshmem"],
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
            ("arceos-test-suit", "axvisor", "shared", "starryos"),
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
                Path("virtualization/arm-vgic/README.md"),
            ],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("shared",))
        self.assertEqual(
            impact.ignored_markdown,
            ("virtualization/arm-vgic/README.md",),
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
            [Path("virtualization/arm-vgic/src/lib.rs")],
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
            ({"axtest": {"target_triples": []},
              "docs": {"rs": {"targets": [arm]}}}, None),
            ({"axtest": {"target_triples": [host]},
              "docs": {"rs": {"targets": [arm]}}}, None),
            ({"axtest": {"target_triples": arm}}, None),
            ({"axtest": {"target_triples": False}}, None),
            ({"axtest": {"target_triples": [1]}}, None),
            ({"axtest": [], "docs": {"rs": {"targets": [arm]}}}, None),
            ({"axtest": False, "docs": {"rs": {"targets": [arm]}}}, None),
            ({"axtest": None, "docs": {"rs": {"targets": [arm]}}}, None),
            ({"docs": {"rs": {"targets": []}}}, None),
            ({"docs": {"rs": {"targets": [host]}}}, None),
            ({"docs": {"rs": {"targets": None}}}, None),
            ({"docs": {"rs": {"targets": arm}}}, None),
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
                self.assertEqual(impact.targets, ())

    def test_migrated_axvisor_path_routes_to_axvisor_instead_of_ignored_app(
        self,
    ) -> None:
        path = Path(
            "apps/axvisor/normal/board-ballpick-robot/pci-network/ping/"
            "board-ballpick-robot-linux.toml"
        )

        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [path],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.ignored_apps, ())
        self.assertTrue(impact.exclusive)
        self.assertEqual(impact.test_suite_paths, (path.as_posix(),))
        self.assertEqual(impact.targets, ())

    def test_apps_starry_functional_path_stays_ignored(self) -> None:
        path = Path("apps/starry/generated-app/config.toml")

        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [path],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(impact.ignored_apps, (path.as_posix(),))
        self.assertEqual(impact.test_suite_paths, ())

    def test_ci_owned_app_inputs_select_axvisor_aarch64_qemu_target(self) -> None:
        for prefix in (
            Path("apps/arceos/virtio-blk-test"),
            Path("apps/arceos/pci-memory-test"),
            Path("apps/arceos/ivshmem_publisher"),
            Path("apps/arceos/ivshmem_subscriber"),
        ):
            with self.subTest(prefix=prefix):
                path = prefix / "src/main.rs"
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root,
                    [path],
                    self.metadata_by_arch,
                )

                self.assertFalse(impact.full)
                self.assertEqual(impact.ignored_apps, ())
                self.assertEqual(
                    impact.input_selections, ("axvisor:qemu:aarch64",)
                )
                self.assertEqual(impact.targets, ("axvisor:aarch64",))

    def test_starry_ivshmem_device_inputs_keep_starry_and_add_axvisor_qemu(
        self,
    ) -> None:
        for path, package in (
            (Path("os/StarryOS/kernel/src/pseudofs/dev/ivshmem.rs"), "starry-kernel"),
            (Path("os/StarryOS/kernel/src/pseudofs/dev/ivshmem_session.rs"), "starry-kernel"),
            (Path("virtualization/axivshmem/src/lib.rs"), "axivshmem"),
        ):
            with self.subTest(path=path):
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root,
                    [path],
                    self.metadata_by_arch,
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
            [Path("os/StarryOS/kernel/src/pseudofs/dev/unrelated.rs")],
            self.metadata_by_arch,
        )
        self.assertEqual(unrelated.input_selections, ())
        self.assertNotIn("axvisor:aarch64", unrelated.targets)

    def test_os_specific_config_without_arch_hint_selects_all_os_arches(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [Path("os/arceos/configs/defconfig.toml")],
            self.metadata_by_arch,
        )

        self.assertFalse(impact.full)
        self.assertEqual(
            impact.targets,
            tuple(f"arceos:{arch}" for arch in ci_impact.ARCH_TARGETS),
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
                return_value=[Path("scripts/test/ci_impact.py")],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertTrue(impact.full)
        load_metadata.assert_not_called()

    def test_cargo_lock_does_not_expand_a_resolved_package_change(self) -> None:
        ci_owned_manifest = (
            self.workspace_root / "apps/arceos/virtio-blk-test/Cargo.toml"
        )
        ci_owned_manifest.parent.mkdir(parents=True, exist_ok=True)
        ci_owned_manifest.write_text("[package]\n", encoding="utf-8")

        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[
                    Path("Cargo.lock"),
                    Path("apps/arceos/virtio-blk-test/Cargo.toml"),
                    Path("virtualization/arm-vgic/src/lib.rs"),
                ],
            ),
            mock.patch.object(
                ci_impact,
                "load_metadata_by_arch",
                return_value=self.metadata_by_arch,
            ) as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("arm-vgic",))
        self.assertEqual(impact.affected_oses, ("axvisor",))
        self.assertEqual(
            impact.input_selections,
            ("axvisor:qemu:aarch64",),
        )
        self.assertNotIn("starry:aarch64", impact.targets)
        load_metadata.assert_called_once_with(self.workspace_root)

    def test_cargo_lock_only_still_falls_back_to_full(self) -> None:
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[Path("Cargo.lock")],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertTrue(impact.full)
        self.assertIn("Cargo.lock", impact.reason)
        load_metadata.assert_not_called()

    def test_cargo_lock_does_not_break_exclusive_test_suite_routing(self) -> None:
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root,
            [
                Path("Cargo.lock"),
                Path("test-suit/starryos/qemu/system/qemu-aarch64.toml"),
            ],
            {},
        )

        self.assertFalse(impact.full)
        self.assertTrue(impact.exclusive)
        self.assertEqual(
            impact.test_suite_paths,
            ("test-suit/starryos/qemu/system/qemu-aarch64.toml",),
        )

    def test_cargo_lock_with_precise_input_skips_metadata_loading(self) -> None:
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[
                    Path("Cargo.lock"),
                    Path("os/axvisor/configs/qemu/aarch64.toml"),
                ],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertFalse(impact.full)
        self.assertEqual(
            impact.input_selections,
            ("axvisor:qemu:aarch64",),
        )
        load_metadata.assert_not_called()

    def test_cargo_lock_with_only_ignored_paths_still_falls_back_to_full(
        self,
    ) -> None:
        with (
            mock.patch.object(
                ci_impact,
                "changed_paths_since",
                return_value=[Path("Cargo.lock"), Path("README.md")],
            ),
            mock.patch.object(ci_impact, "load_metadata_by_arch") as load_metadata,
        ):
            impact = ci_impact.analyze_pull_request(self.workspace_root, "base")

        self.assertTrue(impact.full)
        self.assertEqual(impact.ignored_markdown, ("README.md",))
        load_metadata.assert_not_called()

    def test_unknown_path_falls_back_to_full(self) -> None:
        for changed_path in (Path("unknown/input.bin"),):
            with self.subTest(path=changed_path):
                impact = ci_impact.analyze_changed_paths(
                    self.workspace_root, [changed_path], self.metadata_by_arch
                )
                self.assertTrue(impact.full)
                self.assertTrue(impact.reason)

    def test_global_path_falls_back_to_full(self) -> None:
        prefix = sorted(ci_impact.FULL_PREFIXES, key=str)[0]
        path = prefix / "generated-check.py"
        impact = ci_impact.analyze_changed_paths(
            self.workspace_root, [path], self.metadata_by_arch
        )
        self.assertTrue(impact.full)
        self.assertTrue(impact.reason)


if __name__ == "__main__":
    unittest.main()
