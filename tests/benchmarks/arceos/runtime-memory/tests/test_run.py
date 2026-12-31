from __future__ import annotations

import gzip
import io
import json
import os
import sys
import tempfile
import threading
import time
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import run  # noqa: E402

FAKE_GUEST = Path(__file__).resolve().with_name("fake_guest.py")


class BlockingStream(io.StringIO):
    def __init__(self) -> None:
        super().__init__()
        self.started = threading.Event()
        self.release = threading.Event()

    def write(self, text: str) -> int:
        self.started.set()
        self.release.wait(timeout=5.0)
        return super().write(text)


class BrokenStream:
    def write(self, _text: str) -> int:
        raise BrokenPipeError("closed pipe")

    def flush(self) -> None:
        pass


class ProgressTests(unittest.TestCase):
    def test_host_and_serial_lines_are_distinguishable(self):
        stream = io.StringIO()
        progress = run.Progress(stream)
        progress.host("QEMU 已启动 PID 4242")
        progress.serial("linux", 1, "RMEM READY 1 32 1")
        progress.serial("arceos", 2, "RMEM BYE 3")
        progress.close()
        lines = stream.getvalue().splitlines()
        self.assertEqual(lines[0], "[宿主] QEMU 已启动 PID 4242")
        self.assertEqual(lines[1], "[串口 Linux 第1轮] RMEM READY 1 32 1")
        self.assertEqual(lines[2], "[串口 ArceOS 第2轮] RMEM BYE 3")

    def test_quiet_suppresses_progress_but_keeps_errors(self):
        stream = io.StringIO()
        progress = run.Progress(stream, enabled=False)
        progress.host("构建提示")
        progress.serial("linux", 1, "RMEM ACK 1 2 3")
        progress.error("第 1/1 轮 · Linux · 失败：boot timeout")
        progress.warning("QEMU 版本未验证")
        progress.close()
        text = stream.getvalue()
        self.assertNotIn("构建提示", text)
        self.assertNotIn("RMEM ACK", text)
        self.assertIn("[宿主][错误] 第 1/1 轮 · Linux · 失败：boot timeout", text)
        self.assertIn("[宿主][警告] QEMU 版本未验证", text)

    def test_bounded_queue_drops_without_blocking_producer(self):
        stream = BlockingStream()
        progress = run.Progress(stream, max_pending=2, close_timeout=1.0)
        progress.host("first")
        self.assertTrue(stream.started.wait(timeout=2.0))
        started = time.monotonic()
        for index in range(20):
            progress.host(f"line {index}")
        self.assertLess(time.monotonic() - started, 0.5)
        self.assertGreater(progress.dropped, 0)
        stream.release.set()
        progress.close()
        self.assertIn("[宿主] first\n", stream.getvalue())

    def test_close_has_bounded_wait_for_stalled_stream(self):
        stream = BlockingStream()
        progress = run.Progress(stream, close_timeout=0.2)
        progress.host("stuck")
        self.assertTrue(stream.started.wait(timeout=2.0))
        started = time.monotonic()
        progress.close()
        self.assertLess(time.monotonic() - started, 1.0)
        stream.release.set()

    def test_broken_pipe_is_tolerated(self):
        progress = run.Progress(BrokenStream())
        progress.host("first")
        progress.close()
        progress.host("after close")


class GateTests(unittest.TestCase):
    def test_exact_fifteen_percent_passes(self):
        gate = run.evaluate_gate([12_000_040] * 3, [10_200_034] * 3)
        self.assertTrue(gate["formal"])
        self.assertTrue(gate["passed"])
        self.assertEqual(gate["verdict"], "pass")
        self.assertEqual(gate["exact_check"]["lhs_20_arceos"], 204_000_680)
        self.assertEqual(gate["exact_check"]["rhs_17_linux"], 204_000_680)
        self.assertAlmostEqual(gate["improvement_percent"], 15.0, places=6)

    def test_just_below_fifteen_percent_fails_unrounded(self):
        gate = run.evaluate_gate([12_000_040] * 3, [10_200_035] * 3)
        self.assertFalse(gate["passed"])
        self.assertEqual(gate["verdict"], "fail-threshold")
        higher_linux = run.evaluate_gate([12_000_041] * 3, [10_200_034] * 3)
        self.assertTrue(higher_linux["passed"])
        self.assertFalse(run.evaluate_gate([1000] * 3, [851] * 3)["passed"])
        self.assertTrue(run.evaluate_gate([1000] * 3, [850] * 3)["passed"])

    def test_median_of_round_means_and_round_count(self):
        gate = run.evaluate_gate([1000, 5000, 900], [840, 810, 990])
        self.assertEqual(gate["linux_median_sum_kb"], 1000)
        self.assertEqual(gate["arceos_median_sum_kb"], 840)
        self.assertTrue(gate["passed"])
        for linux, arceos in ((2, 3), (3, 2), (4, 3)):
            short = run.evaluate_gate([1000] * linux, [850] * arceos)
            self.assertFalse(short["passed"])
            self.assertEqual(short["verdict"], "insufficient-rounds")

    def test_smoke_never_marks_formal_pass(self):
        gate = run.evaluate_gate([1000], [500], required_rounds=1, smoke=True)
        self.assertIsNone(gate["passed"])
        self.assertFalse(gate["formal"])
        self.assertEqual(gate["verdict"], "smoke-self-check")

    def test_qemu_accepts_reference_and_other_parseable_versions(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, PATH=directory):
            qemu = Path(directory) / "qemu-system-aarch64"
            for version, accepted in (
                ("8.2.1", True),
                ("8.2.2", True),
                ("11.1.1 (distribution build)", True),
                ("12.0.0 (based on 8.2.2)", True),
                ("development (based on 8.2.2)", False),
            ):
                line = f"QEMU emulator version {version}"
                qemu.write_text(f"#!/bin/sh\necho '{line}'\n", encoding="utf-8")
                qemu.chmod(0o755)
                with self.subTest(version=version):
                    if accepted:
                        self.assertEqual(run.resolve_qemu(), (str(qemu), line))
                    else:
                        with self.assertRaises(run.HarnessError):
                            run.resolve_qemu()

    def test_qemu_command_assembly_starts_with_qemu_path(self):
        linux_argv, arceos_argv = run.build_guest_argvs(
            "/usr/bin/qemu-system-aarch64",
            Path("/tmp/kernel"),
            Path("/tmp/initramfs"),
            Path("/tmp/guest.bin"),
        )
        for argv in (linux_argv, arceos_argv):
            self.assertEqual(argv[0], "/usr/bin/qemu-system-aarch64")
            self.assertEqual(argv[1:3], ["-machine", "virt,mem-merge=off"])
            self.assertEqual(argv[argv.index("-accel") + 1], "tcg")
        self.assertIn("-initrd", linux_argv)
        self.assertIn("-append", linux_argv)
        self.assertIn("/tmp/guest.bin", arceos_argv)


class StatsAndSampleTests(unittest.TestCase):
    def test_nearest_rank_p95_and_stats(self):
        samples = [
            {"pss_kb": value, "rss_kb": value + 1, "uss_kb": value, "swap_kb": 0}
            for value in range(100, 2100, 100)
        ]
        stats = run.compute_phase_stats(samples)
        self.assertAlmostEqual(stats.mean_kb, 1050.0)
        self.assertEqual(stats.p95_kb, 2000.0 - 100.0)
        self.assertEqual(stats.peak_kb, 2000)
        self.assertEqual(stats.total_kb, 21000)

    def test_smaps_parse_and_bad_sample_validation(self):
        text = (
            "1000000-1004000 rw-p 00000000 00:00 0 [heap]\n"
            "Rss:                4096 kB\n"
            "Pss:                2048 kB\n"
            "Private_Clean:        16 kB\n"
            "Private_Dirty:      1024 kB\n"
            "Swap:                  0 kB\n"
        )
        sample, error = run.parse_smaps_rollup(text)
        self.assertIsNone(error)
        self.assertEqual(sample, run.SmapsSample(2048, 4096, 1040, 0))
        self.assertIsNone(run.validate_sample(sample, error))
        missing, missing_error = run.parse_smaps_rollup("Pss: 10 kB\n")
        self.assertIsNone(missing)
        self.assertIn("missing fields", missing_error)
        swap_sample = run.SmapsSample(2048, 4096, 1040, 4)
        self.assertIn("swap in use", run.validate_sample(swap_sample, None))
        self.assertIn("non-positive", run.validate_sample(run.SmapsSample(0, 1, 0, 0), None))
        self.assertIn("exited", run.validate_sample(None, "process exited while sampling"))

    def test_expected_sums_match_guest_pattern(self):
        seq = 0x123
        work_bytes = 48
        values = [
            ((((index % 256) * 31 + (seq & 0xFF)) % 256) ^ ((seq >> 8) & 0xFF))
            for index in range(work_bytes)
        ]
        weights = [index % 256 + 1 for index in range(work_bytes)]
        expected = (
            sum(value * weight for value, weight in zip(values, weights)),
            sum((value ^ 0xA5) * weight for value, weight in zip(values, weights)),
        )
        self.assertEqual(run.expected_sums(seq, work_bytes, 1), expected)
        self.assertEqual(
            run.expected_sums(seq, work_bytes, 2),
            (expected[0] * 2, expected[1] * 2),
        )

    def test_expected_sums_reject_legacy_constant_and_adjacent_sequences(self):
        legacy = (267386880, 267386880)
        first = run.expected_sums(1, run.WORK_BYTES, 1)
        second = run.expected_sums(2, run.WORK_BYTES, 1)
        self.assertNotEqual(first, legacy)
        self.assertNotEqual(first[0], first[1])
        self.assertNotEqual(first, second)

    def test_smem_output_only_accepts_exact_target_pid_row(self):
        text = "\n".join(
            [
                "  999 900 901 902 0",
                " 42420 700 701 702 0",
                " 4242 abc 200 300 0",
                " 4242 100 200 300 4",
                " 77 111 222 333 0",
            ]
        )
        values, error = run.parse_smem_output(text, 4242)
        self.assertIsNone(error)
        self.assertEqual(
            values, {"pss_kb": 100, "rss_kb": 200, "uss_kb": 300, "swap_kb": 4}
        )
        missing, missing_error = run.parse_smem_output(
            " 42420 700 701 702 0\n 999 1 2 3 0\n", 4242
        )
        self.assertIsNone(missing)
        self.assertIn("no valid smem row", missing_error)

    def test_smem_spotcheck_records_side_round_rollup_and_delta(self):
        pid = os.getpid()
        with tempfile.TemporaryDirectory() as temp_dir:
            script = Path(temp_dir) / "smem"
            script.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "expected = ['-H', '-c', 'pid pss rss uss swap', '-P', "
                "'qemu-system-aarch64']\n"
                "if sys.argv[1:] != expected:\n"
                "    sys.exit(3)\n"
                "print(' 999 900 901 902 0')\n"
                f"print(' {pid} 800 900 700 0')\n"
                "print(' 42420 1 2 3 4')\n",
                encoding="utf-8",
            )
            script.chmod(0o755)
            check = run.spotcheck_smem(script, True, pid, side="linux", round_index=2)
        self.assertEqual(check["side"], "linux")
        self.assertEqual(check["round"], 2)
        self.assertEqual(check["status"], "ok")
        self.assertEqual(check["smem"]["pss_kb"], 800)
        self.assertIsNotNone(check["rollup"])
        self.assertEqual(check["delta_pss_kb"], 800 - check["rollup"]["pss_kb"])

    def test_smem_spotcheck_missing_target_pid_is_not_ok(self):
        pid = os.getpid()
        with tempfile.TemporaryDirectory() as temp_dir:
            script = Path(temp_dir) / "smem"
            script.write_text(
                "#!/usr/bin/env python3\n"
                "print(' 999 900 901 902 0')\n"
                f"print(' {pid + 1000} 800 900 700 0')\n",
                encoding="utf-8",
            )
            script.chmod(0o755)
            check = run.spotcheck_smem(script, True, pid, side="arceos", round_index=1)
        self.assertEqual(check["status"], "missing")
        self.assertIsNone(check["smem"])
        self.assertIsNone(check["delta_pss_kb"])

    def test_initramfs_packs_console_device_and_init(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            init_path = root / "init"
            init_path.write_bytes(b"\x7fELFfake-init")
            archive_path = root / "initramfs.cpio.gz"
            run.build_initramfs(init_path, archive_path)
            raw = gzip.decompress(archive_path.read_bytes())
        self.assertTrue(raw.startswith(b"070701"))
        self.assertIn(b"dev/console\0", raw)
        self.assertIn(b"init\0", raw)
        self.assertIn(b"TRAILER!!!\0", raw)
        self.assertIn(b"\x7fELFfake-init", raw)


class ValidationTests(unittest.TestCase):
    def setUp(self):
        self.cfg = run.RunConfig(
            rounds=1,
            warmup_secs=0.2,
            steady_secs=0.4,
            idle_secs=0.2,
            sample_interval=0.1,
            request_interval=0.1,
            boot_timeout=1.0,
            ack_timeout=0.5,
            quit_timeout=0.5,
            smoke=True,
        )

    def make_result(
        self, *, side="linux", work_bytes=run.WORK_BYTES, passes=run.PASSES
    ):
        samples = []
        for phase, count in (("idle", 2), ("warmup", 2), ("steady", 4)):
            for index in range(count):
                samples.append(
                    {
                        "side": side,
                        "round": 1,
                        "pid": 4242,
                        "phase": phase,
                        "sample_index": index,
                        "t_rel_s": round(index * self.cfg.sample_interval, 3),
                        "pss_kb": 1000 + index,
                        "rss_kb": 1200 + index,
                        "uss_kb": 900 + index,
                        "swap_kb": 0,
                        "tasks_sent": 0,
                        "tasks_acked": 0,
                        "ok": True,
                        "error": "",
                    }
                )
        tasks = []
        seq = 1
        for phase, count in (("warmup", 2), ("steady", 4)):
            for index in range(count):
                sum_a, sum_b = run.expected_sums(seq, work_bytes, passes)
                sent = index * self.cfg.request_interval
                tasks.append(
                    {
                        "side": side,
                        "round": 1,
                        "phase": phase,
                        "seq": seq,
                        "sent_t_rel_s": sent,
                        "received_t_rel_s": sent + 0.009,
                        "ack_t_rel_s": sent + 0.01,
                        "latency_ms": 10.0,
                        "sum": sum_a,
                        "sum2": sum_b,
                    }
                )
                seq += 1
        return run.RoundResult(
            side=side,
            round_index=1,
            ok=True,
            error=None,
            samples=samples,
            tasks=tasks,
            smem_checks=[],
            boot_seconds=1.0,
            bye_count=len(tasks),
            argv=[],
            serial_path="serial.log",
            cleanup_status="terminated",
        )

    def test_valid_round_has_no_errors(self):
        result = self.make_result()
        self.assertEqual(run.validate_round_result(result, self.cfg), [])

    def test_bad_samples_fail(self):
        result = self.make_result()
        result.samples[3]["swap_kb"] = 8
        errors = run.validate_round_result(result, self.cfg)
        self.assertTrue(any("swap in use" in error for error in errors))
        result = self.make_result()
        result.samples[3]["ok"] = False
        result.samples[3]["pss_kb"] = 0
        errors = run.validate_round_result(result, self.cfg)
        self.assertTrue(any("invalid" in error or "non-positive" in error for error in errors))

    def test_workload_and_result_mismatches_fail(self):
        result = self.make_result()
        result.tasks[0]["sum"] += 1
        errors = run.validate_round_result(result, self.cfg)
        self.assertTrue(any("checksum" in error for error in errors))
        result = self.make_result()
        result.bye_count = len(result.tasks) - 1
        errors = run.validate_round_result(result, self.cfg)
        self.assertTrue(any("BYE count" in error for error in errors))
        result = self.make_result()
        result.tasks.pop()
        errors = run.validate_round_result(result, self.cfg)
        self.assertTrue(any("task count" in error for error in errors))

    def test_output_directory_is_not_overwritten(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            existing = Path(temp_dir) / "existing"
            existing.mkdir()
            with self.assertRaises(run.HarnessError):
                run.run_benchmark(
                    Path(temp_dir) / "kernel", existing, None, smoke=True, high_load=False
                )

    @staticmethod
    def add_sampling_gap(result):
        steady = [sample for sample in result.samples if sample["phase"] == "steady"]
        for sample, t_rel in zip(steady, (0.0, 0.05, 0.36, 0.38)):
            sample["t_rel_s"] = t_rel

    def make_attempt_result(self, side, argv, serial_path):
        result = self.make_result(side=side)
        result.argv = list(argv)
        result.serial_path = str(serial_path)
        return result

    def invoke_benchmark(
        self,
        root: Path,
        result_factory,
        qemu_version: str = "QEMU emulator version 11.1.1",
    ):
        kernel = root / "kernel"
        kernel.write_bytes(b"kernel")
        output = root / "results"
        calls = []

        def guest(side, round_index, argv, serial_path, _cfg, **_kwargs):
            calls.append((side, list(argv), Path(serial_path)))
            return result_factory(side, round_index, argv, serial_path)

        resolve_qemu = Mock(
            return_value=(str(root / "qemu-system-aarch64"), qemu_version)
        )
        stream = io.StringIO()
        with patch.multiple(
            run,
            smoke_config=Mock(return_value=self.cfg),
            resolve_qemu=resolve_qemu,
            build_arceos_guest=Mock(return_value=(root / "arceos.bin", [])),
            build_linux_init=Mock(return_value=(root / "linux-init", [])),
            build_initramfs=Mock(),
            sha256_file=Mock(return_value="0" * 64),
            run_guest_instance=Mock(side_effect=guest),
            platform=Mock(platform=Mock(return_value="test")),
        ):
            with patch("builtins.print"), run.Progress(stream) as progress:
                exit_code = run._run_benchmark(
                    kernel,
                    output,
                    None,
                    True,
                    False,
                    progress=progress,
                )
        summary = json.loads((output / "summary.json").read_text(encoding="utf-8"))
        return exit_code, calls, summary, stream.getvalue(), resolve_qemu.call_count

    def test_newer_qemu_warns_records_and_resolves_once(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)

            def result_factory(side, round_index, argv, serial_path):
                return self.make_attempt_result(side, argv, serial_path)

            code, calls, summary, prompt, resolve_count = self.invoke_benchmark(
                root,
                result_factory,
                "QEMU emulator version 12.0.0 (based on 8.2.2)",
            )
        qemu_path = str(root / "qemu-system-aarch64")
        self.assertEqual(code, 0)
        self.assertEqual(resolve_count, 1)
        self.assertEqual([call[0] for call in calls], ["linux", "arceos"])
        self.assertTrue(all(call[1][0] == qemu_path for call in calls))
        self.assertEqual(summary["linux_argv"][0], qemu_path)
        self.assertEqual(summary["arceos_argv"][0], qemu_path)
        self.assertIn("12.0.0", summary["qemu_version_warning"])
        self.assertIn("[宿主][警告]", prompt)

    def test_sampling_gap_retry_preserves_first_failure_without_double_counting(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            attempts = {}

            def result_factory(side, round_index, argv, serial_path):
                attempts[side] = attempts.get(side, 0) + 1
                result = self.make_attempt_result(side, argv, serial_path)
                if side == "linux" and attempts[side] == 1:
                    self.add_sampling_gap(result)
                return result

            code, calls, summary, _prompt, _resolve_count = self.invoke_benchmark(
                root,
                result_factory,
            )
        self.assertEqual(code, 0)
        self.assertEqual([call[0] for call in calls], ["linux", "linux", "arceos"])
        self.assertNotEqual(calls[0][2], calls[1][2])
        self.assertEqual(len(summary["results"]), 2)
        linux_entry = next(
            entry for entry in summary["results"] if entry["side"] == "linux"
        )
        self.assertTrue(linux_entry["ok"])
        self.assertEqual(linux_entry["retry_count"], 1)
        self.assertIn("sampling gap", linux_entry["retry_reason"])
        self.assertEqual(len(summary["sampling_retries"]), 1)
        first_failure = summary["sampling_retries"][0]
        self.assertIn("sampling gap", first_failure["error"])
        self.assertEqual(first_failure["serial_path"], str(calls[0][2]))
        self.assertNotEqual(first_failure["serial_path"], linux_entry["serial_path"])
        self.assertEqual(len(summary["sides"]["linux"]["rounds"]), 1)

    def test_ack_retry_requires_verified_backlog_and_a_clean_replacement(self):
        # Four requests spread over six seconds arrive together after a stall.
        self.cfg = replace(
            self.cfg, idle_secs=4, warmup_secs=4, steady_secs=8,
            sample_interval=2, request_interval=2, ack_timeout=15,
        )
        for mode, expected_success, attempts in (
            ("burst", True, 2),
            ("host-stall", True, 2),
            ("persistent", False, 2),
            ("bad-checksum", False, 1),
            ("no-response", False, 1),
            ("isolated-delay", True, 1),
        ):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temp_dir:
                paths = []

                def attempt(path):
                    paths.append(path)
                    result = self.make_attempt_result("linux", [], path)
                    if len(paths) > 1 and mode != "persistent":
                        return result
                    steady = result.tasks[-4:]
                    if mode == "isolated-delay":
                        steady[-1].update(
                            received_t_rel_s=11.5, ack_t_rel_s=11.51, latency_ms=5510
                        )
                        return result
                    for task in steady:
                        if mode != "host-stall":
                            task["received_t_rel_s"] = 6.1
                        task["ack_t_rel_s"] = 6.11
                        task["latency_ms"] = (6.11 - task["sent_t_rel_s"]) * 1000
                    if mode == "bad-checksum":
                        steady[0]["sum"] += 1
                    elif mode == "no-response":
                        result.tasks.pop()
                        result.error = "ACK timeout for seq 6"
                        result.ok = False
                    return result

                result, retries = run.run_round_with_sampling_retry(
                    "linux", 1, Path(temp_dir), self.cfg, attempt
                )
                self.assertEqual(result.ok, expected_success, result.error)
                self.assertEqual(len(paths), attempts)
                self.assertEqual(len(retries), attempts - 1)
                if retries:
                    self.assertIn("ACK", retries[0]["error"])
                    self.assertNotEqual(paths[0], paths[1])

    def test_sampling_retry_only_for_pure_gap(self):
        cases = (
            ("persistent-gap", "persistent", 2, 1),
            ("mixed-bad-sample", "mixed", 1, 0),
            ("checksum-failure", "checksum", 1, 0),
        )
        for name, mode, expected_calls, retry_count in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as temp_dir:
                root = Path(temp_dir)

                def result_factory(side, round_index, argv, serial_path, mode=mode):
                    result = self.make_attempt_result(side, argv, serial_path)
                    if mode in ("persistent", "mixed"):
                        self.add_sampling_gap(result)
                    if mode == "mixed":
                        result.samples[2]["ok"] = False
                        result.samples[2]["error"] = "simulated read failure"
                    if mode == "checksum":
                        result.tasks[0]["sum"] += 1
                    return result

                code, calls, summary, _prompt, _resolve_count = self.invoke_benchmark(
                    root,
                    result_factory,
                )
                self.assertEqual(code, 1)
                self.assertEqual(len(calls), expected_calls)
                entry = summary["results"][0]
                self.assertFalse(entry["ok"])
                self.assertEqual(entry["retry_count"], retry_count)
                self.assertEqual(len(summary["sampling_retries"]), retry_count)
                if mode == "persistent":
                    self.assertIn("sampling gap", entry["error"])


class HarnessTests(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.cfg = run.RunConfig(
            rounds=1,
            warmup_secs=0.3,
            steady_secs=0.6,
            idle_secs=0.2,
            sample_interval=0.1,
            request_interval=0.1,
            boot_timeout=2.0,
            ack_timeout=1.0,
            quit_timeout=1.0,
        )

    def tearDown(self):
        self.temp_dir.cleanup()

    def sample_reader(self, _pid):
        return run.SmapsSample(1024, 2048, 512, 0), None

    def invoke(self, mode, cfg=None, sample_reader=None, progress=None):
        cfg = cfg or self.cfg
        argv = [sys.executable, str(FAKE_GUEST), "32", "1", mode]
        return run.run_guest_instance(
            "linux",
            1,
            argv,
            self.root / f"{mode}.log",
            cfg,
            work_bytes=32,
            passes=1,
            sample_reader=sample_reader or self.sample_reader,
            progress=progress,
        )

    def test_normal_guest_passes_validation(self):
        result = self.invoke("normal")
        self.assertTrue(result.ok, result.error)
        errors = run.validate_round_result(result, self.cfg, work_bytes=32)
        self.assertEqual(errors, [])
        idle_samples = [s for s in result.samples if s["phase"] == "idle"]
        warmup_samples = [s for s in result.samples if s["phase"] == "warmup"]
        steady_samples = [s for s in result.samples if s["phase"] == "steady"]
        self.assertEqual(len(idle_samples), 2)
        self.assertEqual(len(warmup_samples), 3)
        self.assertEqual(len(steady_samples), 6)
        self.assertEqual(len(result.tasks), 9)
        self.assertFalse(any(task["phase"] == "idle" for task in result.tasks))
        self.assertIn("pid", run.SAMPLE_COLUMNS)
        self.assertIn("pid", run.TASK_COLUMNS)
        self.assertTrue(all(sample["pid"] > 0 for sample in result.samples))
        self.assertTrue(all(task["pid"] > 0 for task in result.tasks))
        for task in result.tasks:
            self.assertLessEqual(task["sent_t_rel_s"], task["received_t_rel_s"])
            self.assertLessEqual(task["received_t_rel_s"], task["ack_t_rel_s"])
            self.assertIn("host_load_1m", task)

    def test_boot_timeout_fails_and_cleans_up(self):
        cfg = run.RunConfig(
            rounds=1,
            warmup_secs=0.2,
            steady_secs=0.2,
            idle_secs=0.1,
            sample_interval=0.1,
            request_interval=0.1,
            boot_timeout=0.3,
            ack_timeout=0.3,
            quit_timeout=0.3,
        )
        result = self.invoke("no-ready", cfg=cfg)
        self.assertFalse(result.ok)
        self.assertIn("boot timeout", result.error)
        self.assertIn(result.cleanup_status, ("terminated", "killed"))

    def test_ack_timeout_fails(self):
        cfg = run.RunConfig(
            rounds=1,
            warmup_secs=0.3,
            steady_secs=0.3,
            idle_secs=0.1,
            sample_interval=0.1,
            request_interval=0.1,
            boot_timeout=2.0,
            ack_timeout=0.15,
            quit_timeout=0.5,
        )
        result = self.invoke("no-ack", cfg=cfg)
        self.assertFalse(result.ok)
        self.assertIn("timeout", result.error)
        self.assertIn("received=n/a", result.error)
        self.assertIn("load1=", result.error)

    def test_ack_read_before_deadline_is_not_lost_while_sampling(self):
        cfg = replace(
            self.cfg, idle_secs=0.1, warmup_secs=0.1, steady_secs=0.1,
            sample_interval=1.0, request_interval=1.0,
        )
        queued = threading.Event()
        offset = 0.0

        def serial(_side, _round, line):
            if line.startswith("RMEM ACK 1 "):
                queued.set()

        def host(message):
            nonlocal offset
            if not offset and "请求 1 " in message:
                self.assertTrue(queued.wait(timeout=cfg.boot_timeout))
                # Only the consumer is late. The reader already saw the ACK.
                offset = cfg.ack_timeout + 0.5

        with patch.object(run, "time", Mock(monotonic=lambda: time.monotonic() + offset)):
            result = self.invoke("normal", cfg=cfg, progress=Mock(host=host, serial=serial))
        self.assertTrue(result.ok, result.error)
        first = result.tasks[0]
        self.assertLess(first["received_t_rel_s"], cfg.ack_timeout)
        self.assertGreater(first["ack_t_rel_s"], cfg.ack_timeout)

    def test_wrong_digest_fails(self):
        result = self.invoke("wrong-digest")
        self.assertFalse(result.ok)
        self.assertIn("result mismatch", result.error)

    def test_legacy_constant_and_missing_xor_rejected(self):
        for mode in ("legacy-constant", "missing-xor"):
            with self.subTest(mode=mode):
                result = self.invoke(mode)
                self.assertFalse(result.ok)
                self.assertIn("result mismatch", result.error)

    def test_workload_count_mismatch_fails(self):
        result = self.invoke("bye-count")
        self.assertFalse(result.ok)
        self.assertIn("completed", result.error)

    def test_process_exit_fails(self):
        result = self.invoke("exit-early")
        self.assertFalse(result.ok)
        self.assertTrue(
            "process exited" in result.error or "serial stream closed" in result.error,
            result.error,
        )

    def test_progress_reports_phases_pss_and_serial_lines(self):
        stream = io.StringIO()
        progress = run.Progress(stream)
        result = self.invoke("normal", progress=progress)
        progress.close()
        self.assertTrue(result.ok, result.error)
        text = stream.getvalue()
        self.assertIn(f"QEMU 已启动 PID {result.samples[0]['pid']}", text)
        self.assertIn("空闲阶段开始", text)
        self.assertIn("预热阶段开始", text)
        self.assertIn("稳态阶段开始", text)
        self.assertIn("PSS 1024 kB", text)
        self.assertIn("[串口 Linux 第1轮] RMEM READY", text)
        self.assertIn("[串口 Linux 第1轮] RMEM ACK 1", text)
        self.assertIn("[串口 Linux 第1轮] RMEM BYE", text)


if __name__ == "__main__":
    unittest.main()
