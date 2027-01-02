"""Extract only public diagnostics from the same pass as performance metrics."""
from collections import Counter, deque
import os
import re
import subprocess


# Only publish known phrases. Compiler and panic messages may contain user data.
RUST_DIAGNOSTIC = re.compile(
    r"error\[(E[0-9]{4})\]: (mismatched types|cannot find (?:value|type|function|module)|"
    r"unresolved import|unresolved imports|no method named|use of moved value|"
    r"borrow of moved value|cannot borrow|missing field|use of undeclared type)\b"
)
UNITTEST_FAILURE = re.compile(r"(?:FAIL|ERROR): (test_[A-Za-z0-9_]{1,115}) \((?:[A-Za-z0-9_]{1,64}\.){1,8}\1\)(?: |$)")
UNITTEST_FRAME = re.compile(
    r'File "(?:[^"]*/)?((?:tools/ci|scripts/jenkins/tests)/test_[A-Za-z0-9_]{1,64}\.py)", '
    r'line ([1-9][0-9]{0,6}), in (test_[A-Za-z0-9_]{1,115})'
)
PANIC_REASONS = {
    "the port must be reusable after guard teardown": "port not reusable after guard teardown",
    "assertion failed:": "assertion failed",
    "assertion `left == right` failed": "assertion failed (left and right differ)",
    "assertion `left != right` failed": "assertion failed (left and right equal)",
    "called `Option::unwrap()` on a `None` value": "Option unwrap on None",
    "called `Result::unwrap()` on an `Err` value": "Result unwrap on Err",
    "index out of bounds": "index out of bounds",
}


def serial_connection_failed(line):
    # OSTool also wraps a matched guest failure in a WebSocket cleanup error.
    return ("ostool-server serial websocket error:" in line
            and "Fail pattern matched" not in line and "backend console cleanup failed:" not in line)


ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
LEVEL = re.compile(r"^(?:\[\s*\d+(?:\.\d+)?\]\s*)?\[?(WARN(?:ING)?|ERROR|CRIT(?:ICAL)?|PANIC)(?=[:\] ]|\[E\d{4}\])", re.I)
SEVERITY = ("WARN", "ERROR", "CRITICAL", "PANIC")
QEMU_CASE = r"qemu/[a-z0-9_]+/[a-zA-Z0-9_-]+(?:/[a-zA-Z0-9_-]+)*"
QEMU_FAILURE = re.compile(rf"failed: ({QEMU_CASE}): axvisor qemu test failed for case `\1`")
QEMU_MARKER = re.compile(r": Fail pattern matched '\(\?m\)\^([A-Z][A-Z0-9_]{0,79}_FAILED)\\s\*\$':")
QEMU_ROW = re.compile(rf"(PASS|FAIL) ({QEMU_CASE}) \(\d{{1,8}}(?:\.\d{{1,6}})?(?:ms|s)\)")
MILESTONE = re.compile(
    r"test [A-Za-z_][A-Za-z0-9_:]{0,119} \.\.\. (?:ok|ignored)|running \d{1,7} tests?|failures:|"
    r"\[\d+/\d+\] starry qemu [A-Za-z0-9_-]{1,64}|boot_mode: (?:uboot|httpboot)|"
    r"Converting ELF to BIN format\.\.\.|Starting kernel \.\.\.|"
    r"Waiting for axloader through the network control plane\.\.\.|"
    r"Serial is connected for target-system interaction only\.|"
    r"axloader: (?:kernel verified|ready_to_handoff|preparing kernel handoff)"
)


class LogContext:
    """Collect only normalized public events, never arbitrary console text."""

    def __init__(self):
        self.counts = Counter()
        self.tail = deque(maxlen=30)
        self.lines = {}
        self.end = self.windows = 0

    def add(self, number, line, fields, level):
        if "panicked at " in line or line.startswith(("ARCEOS_PANIC_EMERGENCY", "Kernel panic", "Oops:", "BUG:")):
            level = "PANIC"
        elif match := LEVEL.match(line):
            level = {"WARNING": "WARN", "CRIT": "CRITICAL"}.get(match[1].upper(), match[1].upper())
        elif (line.startswith(("failed: ", "STARRY_SYSTEM_TEST_FAILED:", "test result: FAILED."))
              or line.startswith("test ") and line.endswith(" ... FAILED")):
            level = "ERROR"
        if level:
            self.counts[level] += 1
        if level and level != "WARN":
            start = max(1, number - 10)
            separate = not self.windows or start > self.end + 1
            if not separate or self.windows < 3:
                if separate:
                    self.windows += 1
                for n, text in self.tail:
                    if n >= start and len(self.lines) < 120:
                        self.lines[n] = text
                self.end = number + 20
        if not fields:
            if m := re.match(r"Error: (starry|axvisor|arceos) (board|qemu) tests failed for (\d{1,5}) ", line):
                fields.append(f"{m[1]} {m[2]} tests failed ({m[3]})")
            elif m := re.match(r"test result: FAILED\. (\d{1,7}) passed; (\d{1,7}) failed;", line):
                fields.append(f"{m[1]} passed, {m[2]} failed")
        text = (level + " " + ", ".join(fields)).strip()
        if text:
            self.tail.append((number, text))
            if number <= self.end and len(self.lines) < 120:
                self.lines[number] = text

    def render(self):
        if self.counts:
            yield "Log markers - " + ", ".join(f"{k} {self.counts[k]}" for k in SEVERITY if self.counts[k])
        for number, text in (self.lines.items() if self.lines else self.tail):
            yield f"L{number} {text[:240]}"


class PublicEvidence:
    """Extract bounded, typed evidence. Never publish arbitrary log lines."""

    def __init__(self, failed):
        self.failed = failed
        self.packages = set()
        self.results = None
        check = os.getenv("CHECK_ID")
        self.std = check == "std-tests"
        self.python_tests = check in ("ci-config", "jenkins-tests")
        self.shared_console = False
        self.line_number = 0
        self.reset_case()

    def reset_case(self, name=None):
        self.context = LogContext()
        self.level = ""
        self.fields = []
        self.starry_case = name
        self.system_failure = None
        self.qemu_cases = None
        self.qemu_summary = []
        self.errors = []
        self.cause = None
        self.cleanup_warning = False
        self.compiler_error = None
        self.locations = {}
        self.npm_code = None
        self.after_panic = False
        self.failed_method = None

    @staticmethod
    def safe(field):
        return not re.search(r"(?i)gh[pousr]_|github_pat_|token|password|secret|credential|"
                             r"bearer|session|cookie|qcls|tgci|[a-z0-9]{32,}|(?:\d+\.){3}\d+", field)

    def record(self, field, *, primary=False, level="ERROR"):
        if not self.safe(field):
            return
        if not self.shared_console and field not in self.fields:
            self.fields.append(field)
            if level:
                self.level = level
        if primary and self.cause is None:
            self.cause = field
        elif len(self.errors) < 12 and field != self.cause and field not in self.errors:
            self.errors.append(field)

    def shared_board_groups(self, groups):
        # Overlapping board groups share a console. Only events own a result.
        self.shared_console = True
        for name, result in groups.items():
            if result == "failed" and len(name) <= 120 and re.fullmatch(r"[A-Za-z0-9_-]+(?:/[A-Za-z0-9_-]+)+", name):
                self.record("failed group " + name)

    def observe(self, line, *, clippy_failure=None):
        if self.shared_console:
            return
        self.line_number += 1
        if "\x1b" in line:
            line = ANSI.sub("", line).strip()
        self.fields = []
        self.level = ""
        self._observe(line)
        if self.failed:
            if clippy_failure:
                self.record("Clippy " + clippy_failure)
            if not self.fields and MILESTONE.fullmatch(line) and self.safe(line):
                self.fields.append(line)
            self.context.add(self.line_number, line, self.fields, self.level)

    def qemu_row(self, line, row):
        if len(line) > 160 or not self.safe(line):
            return
        failed = row[1] == "FAIL"
        if failed and not self.cause:
            self.record("case " + row[2], primary=True)
        # Bound the panel while giving failed cases priority over earlier passes.
        if len(self.qemu_cases) >= 16:
            first_pass = next((i for i, value in enumerate(self.qemu_cases) if value.startswith("PASS ")), None)
            if not failed or first_pass is None:
                return
            self.qemu_cases.pop(first_pass)
        self.qemu_cases.append(line)

    def _observe(self, line):
        if self.std:
            if re.fullmatch(r"ok: [a-zA-Z][a-zA-Z0-9_-]{0,63}", line) and self.safe(line):
                self.packages.add(line[4:])
            elif m := re.match(r"test result: (?:ok|FAILED)\. (\d{1,7}) passed; (\d{1,7}) failed; (\d{1,7}) ignored;", line):
                self.results = tuple(a + int(b) for a, b in zip(self.results or (0, 0, 0), m.groups()))
        if not self.failed:
            return
        if self.python_tests:
            # Keep the method and its repository frame, never subtest data or assertion values.
            if failure := UNITTEST_FAILURE.match(line):
                self.failed_method = failure[1] if self.safe(failure[1]) else None
                if self.failed_method:
                    self.record("unittest " + self.failed_method, primary=True)
                return
            if self.failed_method and (frame := UNITTEST_FRAME.fullmatch(line)) and frame[3] == self.failed_method:
                self.record(f"{frame[1]}:{frame[2]}", level="")
                self.failed_method = None
                return
        if line == "Docker image preparation failed":
            self.record(line, primary=True)
            return
        # Guest command echoes can contain both success and failure strings.
        # Only axbuild's failure wrapper identifies the matched marker.
        if line == "axvisor qemu test summary:":
            self.qemu_cases = []
            return
        if self.qemu_cases is not None:
            if row := QEMU_ROW.fullmatch(line):
                self.qemu_row(line, row)
                return
            if m := re.fullmatch(r"result: (\d{1,5})/(\d{1,5}) case\(s\) passed", line):
                if int(m[1]) < int(m[2]):
                    self.qemu_summary = [f"QEMU - {m[1]}/{m[2]} cases passed", *self.qemu_cases]
            self.qemu_cases = None
        if (failure := QEMU_FAILURE.match(line)) and len(failure[1]) <= 120 and self.safe(failure[1]):
            field = "case " + failure[1]
            if (marker := QEMU_MARKER.match(line, failure.end())) and self.safe(marker[1]):
                field += " - " + marker[1]
            self.record(field, primary=True)
        # Starry runs cases sequentially. A successful case can deliberately
        # panic, so discard its diagnostics even if it filled the entire budget.
        if line.startswith("[") and (case := re.fullmatch(r"\[\d+/\d+\] starry qemu (.+)", line)):
            self.reset_case(case[1])
            return
        if self.starry_case and line == "ok: " + self.starry_case:
            self.reset_case()
            return
        if self.starry_case == "system":
            # Publish only the runner's structured fields, never the guest log or path.
            if m := re.fullmatch(r"STARRY_SYSTEM_TEST_FAILED: /usr/bin/starry-test-suit/"
                                 r"([A-Za-z0-9_-]{1,120}) status=(\d{1,3}) elapsed_s=(\d{1,7}\.\d{3})", line):
                if self.safe(m[1]):
                    self.system_failure = f"{m[1]} (status {m[2]}, {m[3]}s)"
                    self.fields.append(self.system_failure)
            elif m := re.fullmatch(r"STARRY_SYSTEM_TEST_ABORTED: status=\d{1,3} not_run=(\d{1,7}) "
                                   r"reason=(?:case failed|fixture preparation failed)", line):
                self.record(f"{m[1]} not run", level="")
            elif m := re.fullmatch(r"STARRY_SYSTEM_TEST_SUMMARY: total=\d{1,7} passed=(\d{1,7}) "
                                   r"failed=(\d{1,7}) elapsed_s=(\d{1,7}\.\d{3})", line):
                self.record(f"System tests - {m[1]} passed, {m[2]} failed, {m[3]}s", level="")
        if (self.starry_case and line.startswith(f"failed: {self.starry_case}: ")
                and re.fullmatch(r"[A-Za-z][A-Za-z0-9_-]{0,63}", self.starry_case)
                and self.safe(self.starry_case)):
            if ": QEMU preflight for " in line and "missing or symlinked installation receipt" in line:
                self.record("QEMU image receipt missing or symlinked", primary=True)
            self.errors.insert(0, "case " + self.starry_case)
            del self.errors[12:]
            self.starry_case = None
        if "backend console cleanup failed:" in line:
            self.cleanup_warning = True
            return
        if self.after_panic:
            for prefix, reason in PANIC_REASONS.items():
                if line.startswith(prefix):
                    self.record(reason, primary=True, level="")
                    break
        self.after_panic = "panicked at " in line
        # A warning has the same source marker as a compiler error.
        if line.startswith("--> ") and not self.compiler_error:
            return
        previous = self.compiler_error
        code = re.match(r"error\[(E[0-9]{4})\]:", line)
        self.compiler_error = "rustc" if line.startswith("error:") else None
        if code:
            self.compiler_error = code[1]
        if m := re.search(r"(?:HTTP |http status: )([45]\d\d)\b", line):
            self.record("HTTP " + m[1])
        if serial_connection_failed(line):
            self.record("serial connection failed")
        if m := re.fullmatch(r"test ([A-Za-z_][A-Za-z0-9_:]{0,119}) \.\.\. FAILED", line):
            self.record("test " + m[1])
        elif m := RUST_DIAGNOSTIC.match(line):
            self.record(f"rustc {m[1]} {m[2]}", primary=True)
        elif code:
            self.record("rustc " + code[1], primary=True)
        elif m := re.match(r"error: could not compile `([a-zA-Z0-9_-]{1,64})`", line):
            self.record("could not compile " + m[1])
        elif not self.std and (m := re.match(r"test result: FAILED\. (\d{1,7}) passed; (\d{1,7}) failed;", line)):
            self.record(f"{m[1]} passed, {m[2]} failed")
        elif m := re.search(r"(?:panicked at |^--> )([a-zA-Z0-9_./-]{1,200}\.rs:\d{1,7}:\d{1,5})", line):
            # Only link repository paths. Never copy host or Cargo home prefixes.
            path = m[1]
            if not re.fullmatch(r"(?:apps|boot|components|drivers|kernels|platforms|tests|tools|os|scripts|fs|net|memory|bootloader)/"
                                r"(?:[a-zA-Z0-9_-]+/)*[a-zA-Z0-9_-]+\.rs:\d+:\d+", path):
                path = path.rsplit("/", 1)[-1]
            elif previous and line.startswith("--> ") and self.safe(path) and len(self.locations) < 12:
                source, number, _ = path.split(":")
                self.locations.setdefault((source, int(number)), previous)
            self.record(path, level="")
        elif m := re.fullmatch(r"Attempted to kill init! exitcode=(0x[0-9a-fA-F]{8})", line):
            self.record("init exited with " + m[1], primary=True, level="")
        elif "resolve guest boot asset " in line and "filesystem object was not found" in line:
            self.record("guest preparation - guest boot asset not found", primary=True)
        elif "the board preset DTB is read-only" in line:
            self.record("board preset DTB is read-only", primary=True)
        elif m := re.search(r"shell check sequence ended before shell_check_steps\[(\d{1,3})\] completed", line):
            self.record("shell check stopped before step " + m[1] + " completed")
        elif m := re.match(r"failed: ([A-Za-z][A-Za-z0-9_-]{0,63})(?:: |$)", line):
            self.record(("package " if self.std else "case ") + m[1])
        elif m := re.fullmatch(r"[a-zA-Z0-9_-]+: [a-zA-Z0-9_/-]+/([a-zA-Z0-9_-]{1,64}\.rs): (\d{1,7}) missing", line):
            self.record(f"{m[1]} missing {m[2]} docs")
        elif "ARCEOS_PANIC_EMERGENCY" in line:
            self.record("kernel panic", level="PANIC")
        elif "failed to upload DTB override" in line:
            self.record("DTB override failed")
        elif m := re.search(r"Synchronous-exception fatal signal (SIGILL|SIGSEGV|SIGBUS|SIGFPE)\b", line):
            self.record(m[1], primary=True)
        elif "failed to initialize kvm: Permission denied" in line:
            self.record("QEMU - KVM access denied", primary=True)
        elif m := re.fullmatch(r"npm error code (ECONNRESET|ETIMEDOUT|EAI_AGAIN|ESOCKETTIMEDOUT|EINTEGRITY|EUSAGE|E429|E5\d\d)", line):
            self.npm_code = m[1]
            self.fields.append("npm " + self.npm_code)
            self.level = "ERROR"
        elif line.startswith("Error: npm ci ") and " failed with exit status:" in line:
            self.record("npm ci" + (" · " + self.npm_code if self.npm_code else " failed"), primary=True)
        elif "GnuTLS recv error (-110)" in line:
            self.record("TLS connection interrupted", primary=True)
        elif "Cannot change ownership to uid" in line and "Operation not permitted" in line:
            self.record("archive extraction - cannot restore file ownership", primary=True)
        elif "No space left on device" in line:
            self.record("disk full", primary=True)

    def annotations(self):
        """Only annotate regular Rust files at the exact tested revision."""
        sha = os.getenv("CI_CHECKOUT_SHA", "")
        if not self.locations or not re.fullmatch("[0-9a-f]{40}", sha):
            return

        def git(*args):
            return subprocess.check_output(["git", "--no-replace-objects", *args],
                                           stderr=subprocess.DEVNULL, timeout=3)

        try:
            sources = sorted({path for path, _ in self.locations})
            files = git("ls-tree", "-l", sha, "--", *sources)
            for entry in files.decode("ascii").splitlines():
                info, path = entry.split("\t")
                mode, kind, oid, size = info.split()
                if kind != "blob" or mode not in ("100644", "100755") or int(size) > 4_000_000:
                    continue
                blob = git("cat-file", "blob", oid)
                count = blob.count(b"\n") + int(bool(blob) and not blob.endswith(b"\n"))
                for (source, number), code in self.locations.items():
                    if source == path and 0 < number <= count:
                        yield f"@{code} {path}:{number}"
        except (OSError, subprocess.SubprocessError, ValueError):
            return

    def render(self, data, board_result):
        # The first line belongs to the compact table. Additional lines are
        # optional diagnostics and are never used to decide a check's result.
        details = ([self.cause] if self.cause else []) + self.errors
        if self.npm_code and not details:
            details.append("npm · " + self.npm_code)
        if self.system_failure:
            details = [self.system_failure] + [item for item in details if item != "case system"]
        if self.failed and os.getenv("RUN_STATUS") == "124":
            details.insert(0, "command timed out")
        if self.failed and not details:
            details.append("cause unconfirmed")
        # Keep the symptom in the expanded panel, not ahead of the location.
        headline = [item for item in details if not self.cause or item != "kernel panic"]
        if self.cleanup_warning:
            details.append("console cleanup warning")
        if board_result:
            details.append(board_result)
        if self.results:
            passed, failed, ignored = self.results
            details.append(f"Rust tests - {passed} passed, {failed} failed, {ignored} ignored")
        if self.packages:
            details.append(f"Packages passed - {len(self.packages)}")
        if stats := data.get("clippy"):
            details.append(f"{stats['completed']}/{stats['total']} Clippy checks completed")
        summary = ", ".join((headline if self.failed else details)[:2])[:280] or "-"

        # Keep performance metrics and passed packages out of the failure panel.
        if self.failed:
            details.extend(self.qemu_summary)
            details.extend(self.context.render())
            details.append("---")

        def times(samples):
            return ", ".join(f"{name} {s:.2f}s" for name, s in samples if s is not None)

        def slowest(label, samples):
            selected = times((name, duration) for name, duration in samples
                             if re.fullmatch(r"[A-Za-z0-9_-]{1,64}", name) and self.safe(name))
            if selected:
                details.append("Slowest " + label + " - " + selected)

        details.append(times((key, data[key + "_seconds"]) for key in ("queue", "checkout", "command")))
        if data["axbuild_seconds"]:
            details.append(times(data["axbuild_seconds"].items()))
        if assets := data.get("qemu_asset_seconds"):
            details.append("Asset steps - " + times(sorted(assets.items(), key=lambda item: -item[1])[:4]))
        if data["sccache_hit_rate"] is not None:
            details.append(f"sccache hits {data['sccache_hits']}, misses {data['sccache_misses']}")
        if stats:
            slowest("Clippy", ((e["package"], e["elapsed_ms"] / 1000) for e in stats["slowest"][:3]))
        if cases := data.get("qemu_slowest"):
            slowest("QEMU", ((e["case"].removeprefix("qemu/"), e["seconds"]) for e in cases[:3]))
        passed_ms = [(name, ms) for name, ms in data.get("std_package_ms", {}).items() if name in self.packages]
        slowest("passed packages", ((name, ms / 1000) for name, ms in sorted(passed_ms, key=lambda p: -p[1])[:3]))
        packages = sorted(self.packages)
        for i in range(0, min(120, len(packages)), 4):
            details.append("Passed - " + ", ".join(packages[i:i+4]))
        if len(packages) > 120:
            details.append(f"{len(packages)-120} more packages passed")
        return "\n".join([summary, *self.annotations(), *details])
