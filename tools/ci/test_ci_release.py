"""Exercise the release boundary with local Cargo projects and no registry access."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

from tools.ci.check_release import check_sources, plan_config


def crate(directory, name, extra=""):
    (directory / "src").mkdir(parents=True, exist_ok=True)
    (directory / "src/lib.rs").touch()
    (directory / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "1.0.0"\nedition = "2021"\n{extra}'
    )


class ReleaseTests(unittest.TestCase):
    def test_only_published_edges_require_registry_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            repo = root / "upstream"
            crate(repo, "external")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run([
                "git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                "commit", "--no-gpg-sign", "-qm", "Local dependency",
            ], cwd=repo, check=True)
            git_dep = f'external = {{ git = "{repo.as_uri()}", version = "1" }}\n'
            workspace = root / "workspace"
            crate(workspace / "tool", "tool", "publish = false\n[dependencies]\n" + git_dep)
            crate(workspace / "base", "base")
            (workspace / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["library", "tool", "base"]\nresolver = "2"\n'
                '[workspace.dependencies]\n' + git_dep
            )

            def resolve(dependencies, *, offline=False):
                crate(workspace / "library", "library", dependencies)
                env = dict(os.environ, CARGO_HOME=str(root / "home"))
                if offline:
                    env["CARGO_NET_OFFLINE"] = "true"
                return json.loads(subprocess.check_output(
                    ["cargo", "metadata", "--format-version", "1", "--all-features"],
                    cwd=workspace, env=env,
                ))

            local = '[dependencies]\nbase = { path = "../base", version = "1" }\n'
            check_sources(resolve(local + '[dev-dependencies]\nexternal.workspace = true\n'))

            with self.assertRaisesRegex(ValueError, "library -> external.*git"):
                check_sources(resolve(
                    '[target.\'cfg(windows)\'.build-dependencies]\n'
                    'external = { workspace = true, optional = true }\n'
                ))
            with self.assertRaisesRegex(ValueError, "library -> base.*version"):
                check_sources(resolve('[dependencies]\nbase = { path = "../base" }\n'))

            # The tool has already populated the local Git cache. Resolve the patch
            # without contacting crates.io and follow it through a private helper.
            with (workspace / "Cargo.toml").open("a") as manifest:
                manifest.write("[patch.crates-io]\n" + git_dep)
            crate(workspace / "base", "base", 'publish = false\n[dependencies]\nexternal = "1"\n')
            with self.assertRaisesRegex(ValueError, "library -> base -> external.*git"):
                check_sources(resolve(local, offline=True))

    def test_release_plan_preserves_main_policy_and_disables_uploads(self):
        config = Path(__file__).resolve().parents[2] / "release-plz.toml"
        production = tomllib.loads(config.read_text())
        self.assertTrue(production["workspace"].get("publish", True))
        preview = tomllib.loads(plan_config(config.read_text()))
        production["workspace"]["publish"] = False
        self.assertEqual(preview, production)
        with self.assertRaisesRegex(ValueError, "release_always"):
            plan_config("[workspace]\nrelease_always = false\n")
