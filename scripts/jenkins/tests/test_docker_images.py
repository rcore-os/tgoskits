"""Exercise image selection, host leases and promotion without changing a real daemon."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import chdir, redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
TOOLS = ROOT / "scripts/jenkins"
sys.path[:0] = [str(TOOLS / "runtime"), str(TOOLS / "planning"), str(ROOT / "tools/ci")]
import ci_images
import docker_run
from layout import HOSTS, IMAGE_REPOS


def ref(role, digit):
    return IMAGE_REPOS[role] + "@sha256:" + digit * 64


class DockerImagesTest(unittest.TestCase):
    def setUp(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(chdir(root))
        self.log = self.enterContext(redirect_stderr(io.StringIO()))
        self.enterContext(redirect_stdout(io.StringIO()))
        self.enterContext(patch.dict(os.environ, dict(
            PATH=os.environ["PATH"], CONTROL_DIR=str(ROOT), PLAN_MODE="main",
            TGOSKITS_CACHE_DIR=root, NODE_NAME="qcls1-01"), clear=True))

    def test_new_plan_resolves_once_for_the_control_inputs_and_replay_does_not_refresh(self):
        manifests = []
        digest = {"standard": "1", "lvz": "2"}

        def registry(request, **kwargs):
            if isinstance(request, str):
                return io.BytesIO(b'{"token":"anonymous"}')
            manifests.append(request.full_url)
            role = "lvz" if "-lvz/" in request.full_url else "standard"
            reply = io.BytesIO()
            reply.headers = {"Docker-Content-Digest": ref(role, digest[role]).split("@")[1]}
            return reply

        def launch(*, container=False, **env):
            with patch.dict(os.environ, env), patch.object(os, "execv") as execute:
                runpy.run_path(str(TOOLS / "planning/plan.py"))
                execute.assert_called_once()
                entry = Path(execute.call_args.args[1][1]).name
                self.assertEqual(entry, "docker_run.py" if container else "matrix.py")
                return {k: os.getenv("TGOSKITS_" + k.upper() + "_DIGEST") for k in digest}

        with patch.object(ci_images, "urlopen", side_effect=registry):
            expected = {k: ref(k, v).split("@")[1] for k, v in digest.items()}
            self.assertEqual(launch(CI_EVENT="pull_request", container=True), expected)
            # Without host Cargo, only a topic comparison needs package discovery.
            with patch("shutil.which", return_value=None), patch.dict(os.environ, CI_EVENT="push", SINCE_REF="a" * 40):
                for branch in ("refs/heads/dev", "refs/heads/main"):
                    self.assertEqual(launch(CI_REF=branch), expected)
                self.assertEqual(launch(CI_REF="refs/heads/topic", TG_HYBRID_PLAN="full"), expected)
                self.assertEqual(launch(CI_REF="refs/heads/topic", container=True), expected)
            self.assertTrue(manifests[0].endswith(ci_images.image_tag("base", "")))
            self.assertTrue(manifests[1].endswith(ci_images.image_tag("axvisor-lvz", ref("standard", "1"))))
            self.assertEqual(launch(), expected)
            self.assertEqual(len(manifests), 2)
            with (patch.object(time, "time", return_value=time.time() + 3600),
                  patch.object(ci_images, "urlopen", side_effect=TimeoutError)):
                self.assertEqual(launch(), expected)
            digest["standard"] = "3"
            original = ci_images.image_tag
            with patch.object(ci_images, "image_tag", side_effect=lambda n, p: (
                    "inputs-" + "b" * 64 if n == "base" else original(n, p))):
                self.assertEqual(launch()["standard"], ref("standard", "3").split("@")[1])
            self.assertEqual(len(manifests), 4)
            self.assertTrue(manifests[-1].endswith(original("axvisor-lvz", ref("standard", "3"))))
            launch(PARENT_BUILD="42")
            launch(TG_RETRY_PLAN="42.test")
            launch(TGOSKITS_STANDARD_DIGEST=expected["standard"], TGOSKITS_LVZ_DIGEST=expected["lvz"])
            self.assertEqual(len(manifests), 4)

    def test_probe_for_mainline_publication_keeps_input_pins_and_retries_missing_tags(self):
        tags = []
        def lookup(repo, tag, **kwargs):
            tags.append(tag)
            if len(tags) == 1:
                return ""
            return ref("lvz", "7")
        standard = ref("standard", "4")
        with (patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST=standard.split("@")[1]),
              patch.object(ci_images, "registry_reference", side_effect=lookup),
              patch.object(sys, "argv", ["docker_images.py", "probe"])):
            for expected in ({'standard': standard}, {'standard': standard, 'lvz': ref("lvz", "7")}):
                runpy.run_path(str(TOOLS / "runtime/docker_images.py"), run_name="__main__")
                self.assertEqual(json.loads(Path("docker-refs.json").read_text()), expected)
        self.assertEqual(tags, [ci_images.image_tag("axvisor-lvz", standard)] * 2)

    def test_plan_never_substitutes_latest_for_unpublished_or_changed_inputs(self):
        import docker_images
        standard = ref("standard", "5")
        pinned = ref("lvz", "9")
        old = ref("standard", "4")
        path, _ = docker_images.manifest_entry("standard", {})
        path.parent.mkdir()
        path.write_text("inputs-" + "f"*64 + " " + old)
        lvz_path, old_tag = docker_images.manifest_entry("lvz", {"standard": old})
        lvz_path.write_text(f"{old_tag} {pinned}")
        with (patch.dict(os.environ, TGOSKITS_LVZ_DIGEST=pinned.split("@")[1]),
              patch.object(ci_images, "registry_reference", return_value=""),
              patch.object(docker_images, "command", return_value=json.dumps([old])) as inspect):
            self.assertEqual(docker_images.resolve(), {"lvz": pinned})
            self.assertIn("WARNING", self.log.getvalue())
            self.assertEqual(docker_images.resolve(force=True), {"lvz": pinned})
            inspect.assert_not_called()
        with (patch.object(ci_images, "registry_reference", side_effect=TimeoutError),
              patch.object(docker_images, "command", return_value=json.dumps([old, pinned]))):
            self.assertEqual(docker_images.resolve(), {})
            with patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST=standard.split("@")[1]):
                self.assertEqual(docker_images.resolve(), {"standard": standard})

        # A missing LVZ image must not block unrelated checks or create a floating plan.
        with (patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST=standard.split("@")[1],
                         PLAN_SHA="a" * 40, PLAN_BUILD="20", PLAN_REQUEST="gh-42-1"),
              patch.object(ci_images, "urlopen", side_effect=TimeoutError),
              patch.object(docker_images, "command", side_effect=subprocess.CalledProcessError(1, "docker")),
              patch.object(os, "execv") as execute):
            runpy.run_path(str(TOOLS / "planning/plan.py"))
            args = execute.call_args.args[1]
            for option in ("--output", "--report"):
                args[args.index(option) + 1] = str(Path.cwd() / args[args.index(option) + 1])
            result = subprocess.run(args, cwd=ROOT, env=dict(os.environ, PLAN_PHASE="static"),
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("static", result.stdout)
            result = subprocess.run(args, cwd=ROOT, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(IMAGE_REPOS["lvz"], result.stderr)

            # Reusing a plan may not silently switch versions after a tag update.
            # The controller archive is outside the child's empty checkout directory.
            child = Path("child")
            child.mkdir()
            archive = Path("target/jenkins/report/matrix.json")
            bundle = json.loads(archive.read_text())
            row = bundle["rows"][0]
            for env in (dict(PARENT_BUILD="20", PLAN_PHASE="static"),
                        dict(PARENT_BUILD="20", PLAN_PHASE="static", CHECK_ID=row["id"]),
                        dict(TG_RETRY_PLAN="20.1." + row["id"], PLAN_BUILD="21", PLAN_REQUEST="gh-42-2")):
                with self.subTest(reuse=env.get("PARENT_BUILD")):
                    for image in (standard, IMAGE_REPOS["standard"] + ":latest"):
                        row["container_image"] = image
                        archive.write_text(json.dumps(bundle))
                        reuse = subprocess.run([sys.executable, TOOLS / "planning/plan.py"], cwd=child,
                                               env=dict(os.environ, CONTROL_DIR=str(Path.cwd()), **env),
                                               capture_output=True, text=True)
                        if image == standard:
                            self.assertEqual(reuse.returncode, 0, reuse.stderr)
                            self.assertIn(row["id"], reuse.stdout)
                        else:
                            self.assertNotEqual(reuse.returncode, 0)
                            self.assertIn("Cannot resolve Docker digest", reuse.stderr)

    def test_scheduled_starry_warmup_pins_only_matching_verified_images(self):
        import docker_images

        standard, lvz = ref("standard", "1"), ref("lvz", "2")
        riscv, x86 = ref("standard", "3"), ref("standard", "4")
        roles = {"starry-riscv64": riscv, "starry-x86_64": x86}
        registry = {ci_images.image_tag(k, standard): v for k, v in roles.items()}
        control = Path.cwd()
        images = {image: image.split("@")[1] for image in (standard, lvz, riscv, x86)}

        def plan():
            with patch.object(os, "execv") as execute:
                runpy.run_path(str(TOOLS / "planning/plan.py"))
                args = execute.call_args.args[1]
                for option in ("--output", "--report"):
                    args[args.index(option) + 1] = str(control / args[args.index(option) + 1])
                subprocess.run(args, cwd=ROOT, check=True, env=dict(
                    os.environ, PLAN_SHA="a"*40, PLAN_BUILD="1", PLAN_REQUEST="gh-1-1"),
                    stdout=subprocess.DEVNULL)
            bundle = json.loads((control / "target/jenkins/report/matrix.json").read_text())
            return {row["id"]: row for row in bundle["rows"]}

        def assets(image, arch):
            if arch != "riscv64":
                raise ValueError("wrong sysroot")
            self.assertEqual(image, images[riscv])
            return arch

        with (patch.dict(os.environ, CONTROL_DIR=str(control), TGOSKITS_STANDARD_DIGEST=images[standard],
                         TGOSKITS_LVZ_DIGEST=images[lvz]),
              patch.object(ci_images, "registry_reference", side_effect=lambda repo, tag, **kw: registry.get(tag, "")) as lookup,
              patch.object(docker_images, "rootless_daemon", return_value="a"*12),
              patch.object(docker_images, "inspect", side_effect=images.get),
              patch.object(docker_images, "command") as command,
              patch.object(docker_images.health, "starry_assets", side_effect=assets),
              patch.object(docker_images.health, "standard_qemu"), patch.object(docker_images.health, "lvz_qemu")):
            targets = {"standard": standard, "lvz": lvz, **roles}
            self.assertEqual(plan()["starry-qemu-riscv64"]["container_image"], standard)
            self.assertEqual(docker_images.refresh(targets, delete_expired=True), 0)
            # A plan can be executed on another host. A partial warmup must
            # never force that host to download an optional image during CI.
            receipts = [control / f"starry-ready-{host}.json" for host in HOSTS]
            receipts[0].write_text(json.dumps({"starry-riscv64": riscv}))
            self.assertEqual(plan()["starry-qemu-riscv64"]["container_image"], standard)
            for receipt in receipts[1:]:
                receipt.write_text(json.dumps({"starry-riscv64": x86}))
            self.assertEqual(plan()["starry-qemu-riscv64"]["container_image"], standard)
            for receipt in receipts:
                receipt.write_text(json.dumps(docker_images.local_starry(targets)))
            rows = plan()
            self.assertEqual({k for k, v in rows.items() if v["container_image"] not in (standard, lvz)},
                             {"starry-qemu-riscv64"})
            row = rows["starry-qemu-riscv64"]
            self.assertEqual(row["container_image"], riscv)
            (control / "record.json").write_text(json.dumps(row))
            with patch.object(docker_images, "ensure", wraps=docker_images.ensure) as prepare:
                docker_run.prepare_image()
                prepare.assert_called_once_with("starry-riscv64", riscv)
            import matrix
            original = json.loads((control / "target/jenkins/report/matrix.json").read_text())
            with patch.dict(os.environ, PLAN_SHA="a"*40, PLAN_BUILD="2", PLAN_REQUEST="gh-1-2",
                            TG_STARRY_IMAGES="{}"):
                selector = "1.1.starry-qemu-riscv64"
                self.assertEqual(matrix.retry_rows(original, selector), [row])
                row["starry_image"] = "starry-x86_64"
                with self.assertRaisesRegex(ValueError, "Starry"):
                    matrix.retry_rows(dict(original, rows=[row]), selector)
            # No new lookup on the CI path. A changed parent invalidates all four inputs.
            with patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST=images[x86]):
                self.assertEqual(plan()["starry-qemu-riscv64"]["container_image"], x86)
            lookup.assert_not_called()
            command.assert_not_called()
            self.assertEqual(docker_images.resolve(force=True, prewarm=True), targets)
            # A stale pin must not force a cold pull after a local daemon reset.
            images.pop(riscv)
            self.assertEqual(plan()["starry-qemu-riscv64"]["container_image"], standard)

    def test_prepared_image_is_bound_to_its_check_before_the_test_timer_starts(self):
        control = Path.cwd() / "control"
        control.mkdir()
        image = ref("standard", "4")
        identifier = "sha256:" + "8" * 64
        (control / "record.json").write_text(json.dumps({"container_image": image}))
        with (patch.dict(os.environ, CONTROL_DIR=str(control)),
              patch.object(docker_run, "image_id", return_value=identifier) as prepare,
              patch.object(docker_run, "object_mount", return_value=None)):
            docker_run.prepare_image()
            options, resolved = docker_run.task_options(Path.cwd(), image)
            self.assertEqual(resolved, identifier)
            self.assertIn("--pull=never", options)
            self.assertEqual((control / "image-id").read_text(), identifier)
            with self.assertRaisesRegex(ValueError, "prepared Docker image"):
                docker_run.task_options(Path.cwd(), ref("lvz", "5"))
            prepare.assert_called_once_with(image, None)

    def test_concurrent_miss_pulls_only_once_and_a_bad_image_never_replaces_latest(self):
        standard, lvz = ref("standard", "1"), ref("lvz", "2")
        old = "sha256:" + "0" * 64
        latest = IMAGE_REPOS["standard"] + ":latest"
        ids = {standard: "sha256:" + "a" * 64, lvz: "sha256:" + "b" * 64}
        images = {latest: old}
        pulls, probes = [], []
        broken = set()

        def docker(args, **kwargs):
            args = list(args)
            self.assertEqual(args[0], "docker")
            target = args[-1]
            output = ""
            if args[1:3] == ["image", "inspect"]:
                if target not in images:
                    return subprocess.CompletedProcess(args, 1, "", "No such image")
                output = images[target]
            elif args[1] == "info":
                output = json.dumps(["daemon", ["name=rootless"]]) if "SecurityOptions" in target else os.getcwd()
            elif "pull" in args:
                pulls.append(target)
                images[target] = ids[target]
            elif "tag" in args:
                images[target] = args[-2]
            elif args[1] == "run":
                self.assertIn("--pull=never", args)
                probes.append(target)
                if target in broken:
                    raise subprocess.CalledProcessError(1, args)
                output = "12" if "python3" in args else "QEMU emulator version 11.1.1"
            else:
                self.fail(args)
            return subprocess.CompletedProcess(args, 0, output, "")

        with patch.object(subprocess, "run", side_effect=docker), patch("resources.disk", return_value={"used_percent": 20}):
            with ThreadPoolExecutor(4) as pool:
                self.assertEqual(list(pool.map(docker_run.image_id, [standard] * 4)), [ids[standard]] * 4)
            self.assertEqual(pulls, [standard])
            self.assertEqual(probes.count("--require-warm-handoff"), 1)
            self.assertEqual(images[latest], old)
            import docker_images
            # Publishing a new marker must replace a stale link without modifying its target.
            unrelated = Path.cwd() / "unrelated"
            unrelated.write_text("unchanged")
            (Path("docker-images") / "standard.ref").symlink_to(unrelated)
            self.assertEqual(docker_images.refresh({"standard": standard, "lvz": lvz}), 0)
            self.assertEqual(unrelated.read_text(), "unchanged")
            self.assertEqual(images[latest], ids[standard])
            self.assertEqual(images[IMAGE_REPOS["lvz"] + ":latest"], ids[lvz])
            with patch.object(ci_images, "urlopen", side_effect=AssertionError("stale host after maintenance")):
                self.assertEqual(docker_images.resolve(), {"standard": standard, "lvz": lvz})
            self.assertEqual(pulls, [standard, lvz])
            new = ref("standard", "3")
            ids[new] = "sha256:" + "c" * 64
            broken.add("--require-warm-handoff")
            self.assertNotEqual(docker_images.refresh({"standard": new, "lvz": lvz}), 0)
            self.assertEqual(images[latest], ids[standard])
            with self.assertRaises(SystemExit):
                docker_run.image_id(new)
            broken.clear()
            # A host ACL failure blocks promotion, not ordinary compiler and TCG checks.
            with patch("health.kvm_api", side_effect=PermissionError):
                self.assertEqual(docker_run.image_id(new), ids[new])
                self.assertNotEqual(docker_images.refresh({"standard": new, "lvz": lvz}), 0)
                self.assertEqual(images[latest], ids[standard])
            self.assertEqual(docker_images.refresh({"standard": new, "lvz": lvz}), 0)
            self.assertEqual(images[latest], ids[new])
            self.assertEqual(pulls, [standard, lvz, new])
            with patch.object(ci_images, "urlopen", side_effect=AssertionError("stale host after maintenance")):
                self.assertEqual(docker_images.resolve(), {"standard": new, "lvz": lvz})
            self.assertNotIn(str(ROOT), self.log.getvalue())
            with patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST=standard.split("@")[1]):
                self.assertEqual(docker_images.refresh({"standard": standard, "lvz": lvz}), 0)
                self.assertEqual(images[latest], ids[new])
                self.assertNotEqual(docker_images.refresh({"standard": new, "lvz": lvz}), 0)
            with patch("resources.disk", return_value={"used_percent": 92}):
                self.assertNotEqual(docker_images.refresh({"standard": ref("standard", "4"), "lvz": lvz}), 0)
            self.assertEqual(pulls, [standard, lvz, new])
            self.assertEqual(images[latest], ids[new])

    def test_maintenance_shares_a_cold_pull_deadline_without_extending_check_pulls(self):
        import docker_images
        targets = {"standard": ref("standard", "1"), "lvz": ref("lvz", "2")}
        images = {}
        durations = {targets["standard"]: 2400, targets["lvz"]: 800}
        limits = []

        def download(args, *, timeout, **kwargs):
            self.assertEqual(args[:3], ["docker", "image", "pull"])
            limits.append(timeout)
            duration = durations[args[-1]]
            clock.return_value += min(duration, timeout)
            if duration > timeout:
                raise subprocess.TimeoutExpired(args, timeout)
            images[args[-1]] = "sha256:" + args[-1][-64:]

        with (patch.dict(os.environ, TGOSKITS_STANDARD_DIGEST="sha256:" + "1" * 64,
                         TGOSKITS_LVZ_DIGEST="sha256:" + "2" * 64),
              patch.object(time, "monotonic", return_value=100) as clock,
              patch.object(docker_images, "inspect", side_effect=images.get),
              patch.object(docker_images, "rootless_daemon", return_value="a" * 12),
              patch.object(docker_images, "command", return_value=os.getcwd()),
              patch("resources.disk", return_value={"used_percent": 20}),
              patch("health.standard_qemu"), patch("health.lvz_qemu"),
              patch.object(subprocess, "run", side_effect=download)):
            with self.assertRaises(SystemExit):
                docker_run.image_id(targets["standard"])
            self.assertEqual(limits, [480])
            # A maintenance run can immediately recover from the shorter check timeout.
            self.assertEqual(docker_images.refresh(targets), 0)
            self.assertEqual(limits, [480, 3600, 1200])
            # The remaining time is optional. Never spend disk needed for ordinary checks.
            extra = ref("standard", "3")
            scheduled = {**targets, "starry-riscv64": extra}
            durations[extra] = 5
            with (patch("docker_images.disk_headroom", return_value=12 * 1024**3) as headroom,
                  patch("health.starry_assets", return_value="ready")):
                with patch("resources.disk", return_value={"used_percent": 81}):
                    self.assertEqual(docker_images.refresh(scheduled, delete_expired=True), 0)
                headroom.return_value = 7 * 1024**3
                self.assertEqual(docker_images.refresh(scheduled, delete_expired=True), 0)
                self.assertEqual(limits, [480, 3600, 1200])
                headroom.return_value = 12 * 1024**3
                self.assertEqual(docker_images.refresh(scheduled, delete_expired=True), 0)
                self.assertEqual(limits, [480, 3600, 1200, 3600])
            # Spending the whole budget must not start a second pull or throttle an untried digest.
            images.clear()
            durations[targets["standard"]] = 3601
            limits.clear()
            with redirect_stdout(io.StringIO()) as issues:
                self.assertNotEqual(docker_images.refresh(targets), 0)
            self.assertEqual(limits, [3600])
            self.assertIn("lvz image pull budget exhausted", issues.getvalue())
            durations[targets["lvz"]] = 1
            self.assertEqual(docker_run.image_id(targets["lvz"]), "sha256:" + "2" * 64)
            images.clear()
            durations[targets["standard"]] = 2400
            durations[targets["lvz"]] = 1500
            with redirect_stdout(io.StringIO()) as issues:
                self.assertNotEqual(docker_images.refresh(targets), 0)
            self.assertEqual(limits[-2:], [3600, 1200])
            self.assertEqual(issues.getvalue().strip(), "lvz image pull timed out after 1200s")
            self.assertNotIn(targets["lvz"], images)

    def test_scheduled_refresh_reclaims_only_its_own_idle_unreferenced_digests(self):
        import docker_images
        active, old, busy, tagged, shared, used, unmanaged = [ref("standard", str(i)) for i in range(7)]
        lvz = ref("lvz", "7")
        targets = {"standard": active, "lvz": lvz}
        ids = {r: "sha256:" + r[-64:] for r in (active, old, busy, tagged, shared, used, unmanaged, lvz)}
        images = {unmanaged: ids[unmanaged]}
        removed = []
        host = {"docker_daemon": "a"*12, "docker_security": ["name=rootless"]}

        def docker(*args):
            target = args[-1]
            if args[1:3] == ("image", "tag"):
                images[target] = args[-2]
                return ""
            if args[1:3] == ("image", "inspect"):
                # Docker's containerd store includes the digest itself in RepoTags.
                tags = [target] if target in (old, tagged) else []
                if target == tagged:
                    tags.append("manual:kept")
                digests = [target, "other@" + ids[target]] if target == shared else [target]
                return json.dumps([ids[target], tags, digests])
            if args[1] == "ps":
                self.assertIn("-aq", args)
                return "stopped-container" if target == "ancestor=" + ids[busy] else ""
            self.assertEqual(args, ("docker", "image", "rm", "--no-prune", target))
            removed.append(target)
            del images[target]
            return ""

        with (patch.object(docker_images, "inspect", side_effect=images.get),
              patch.object(docker_images, "pull", side_effect=lambda r, **kwargs: images.update({r: ids[r]})),
              patch.object(docker_images, "command", side_effect=docker),
              patch("health.docker_info", return_value=host), patch("health.standard_qemu"),
              patch("health.kvm_api"), patch("health.lvz_qemu")):
            for image in (old, busy, tagged, shared, used, unmanaged):
                docker_images.ensure("standard", image)
            self.assertEqual(docker_images.refresh(targets), 0)
            for marker in Path("docker-images").rglob("*"):
                if marker.is_file():
                    os.utime(marker, (1, 1))
            docker_images.ensure("standard", used)
            self.assertEqual(docker_images.refresh(targets), 0)
            self.assertFalse(removed)
            with patch.dict(host, docker_daemon="b"*12):
                self.assertEqual(docker_images.refresh(targets, delete_expired=True), 0)
            self.assertFalse(removed)
            # Reject a mismatched repository before attempting any destructive step.
            self.assertNotEqual(docker_images.refresh(dict(targets, standard=lvz), delete_expired=True), 0)
            self.assertFalse(removed)
            self.assertEqual(docker_images.refresh(targets, delete_expired=True), 0)
            self.assertEqual(removed, [old])
            self.assertEqual(docker_images.refresh(targets, delete_expired=True), 0)
            self.assertEqual(removed, [old])

    def test_pull_outage_is_throttled_per_missing_digest(self):
        with (patch("docker_images.inspect", return_value=None),
              patch("health.docker_info", return_value={"docker_daemon": "a"*12, "docker_security": ["name=rootless"]}),
              patch("docker_images.pull", side_effect=subprocess.TimeoutExpired("docker", 480)) as pull):
            for _ in range(3):
                with self.assertRaises(SystemExit):
                    docker_run.image_id(ref("standard", "7"))
            pull.assert_called_once()
            # A newly published digest is not held back by the previous timeout.
            with self.assertRaises(SystemExit):
                docker_run.image_id(ref("standard", "8"))
            # A concurrent replay can request the old digest between attempts.
            with self.assertRaisesRegex(SystemExit, "recently failed"):
                docker_run.image_id(ref("standard", "7"))
            self.assertEqual(pull.call_count, 2)
            with patch.object(time, "time", return_value=time.time() + 61):
                with self.assertRaises(SystemExit):
                    docker_run.image_id(ref("standard", "7"))
            self.assertEqual(pull.call_count, 3)
