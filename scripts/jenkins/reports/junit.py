"""Publish Jenkins checks and verify the event stream for normal board tests."""
import json
import os
from pathlib import Path
import re
import sys
import xml.etree.ElementTree as ET

from metrics import write_metrics
from public_evidence import PublicEvidence, serial_connection_failed


def board_groups(path, selection):
    """Groups may start together and finish in a different order."""
    groups = {}
    total = None
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            event = json.loads(line)
            if not isinstance(event, dict):
                raise ValueError("Invalid board event")
            name, status, count = (event.get(key) for key in ("name", "status", "total"))
            if (not isinstance(name, str) or not name.strip()
                    or re.search(r"[\x00-\x1f\ud800-\udfff\ufffe\uffff]", name)
                    or type(count) is not int or count < 1 or total not in (None, count)):
                raise ValueError("Invalid board group or inconsistent total")
            total = count
            if status == "running" and name not in groups:
                groups[name] = status
            elif status in ("passed", "skipped", "failed") and groups.get(name) == "running":
                groups[name] = status
            else:
                raise ValueError("Duplicate or unexpected board event")
    if total != len(groups) or "running" in groups.values():
        raise ValueError("Incomplete board test results")
    if selection is not None:
        labels = [name.rpartition("/") for name in groups]
        boards = {board for _, _, board in labels}
        cases = {case for case, _, _ in labels}
        if ("" in cases or boards != set(selection["boards"])
                or selection["cases"] and cases != set(selection["cases"])):
            raise ValueError(f"Board selection mismatch, expected {selection}, received {list(groups)}")
    return groups


def log_tail(out):
    log = out / "test.log"
    if not log.is_file():
        return ""
    with log.open("rb") as stream:
        stream.seek(max(0, os.fstat(stream.fileno()).st_size - 8192))
        return re.sub(r"[\x00-\x08\x0b-\x1f\ufffe\uffff]", "", stream.read().decode(errors="replace"))


def main():
    out = Path(os.environ["OUT"])
    if out.resolve() != out.absolute() or any(
        f.is_symlink() or (f.exists() and not f.is_file())
        for f in (out / "events.jsonl", out / "test.log", out / "report.xml", out / "metrics.json")
    ):
        raise SystemExit("Unsafe report directory or file")
    key = os.environ["JOB_KEY"]
    status = int(os.environ["RUN_STATUS"])
    suite = ET.Element("testsuite", name=key, errors="0", time=os.environ["DURATION"])
    node = os.getenv("NODE_NAME", "")
    tail = None

    def add(name, result, message="Board group failed"):
        nonlocal tail
        case = ET.SubElement(suite, "testcase", name=name, classname=key.replace("/", "."))
        if result == "skipped":
            ET.SubElement(case, "skipped")
        elif result == "failed":
            if tail is None:
                tail = log_tail(out)
            if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,62}", node):
                message += f" [node={node}]"
            ET.SubElement(case, "failure", message=message).text = tail

    stopped_by = os.getenv("STOPPED_BY")
    if status == -1 and stopped_by:
        # A cancelled sibling may have only a partial board event stream.
        add("execution", "skipped")
        suite.find("testcase/skipped").set("message", f"Stopped after {stopped_by} failed")
        suite.attrib.update(tests="1", failures="0", skipped="1")
        ET.ElementTree(suite).write(out / "report.xml", encoding="utf-8", xml_declaration=True)
        return 1

    events = out / "events.jsonl"
    groups = {}
    board_result = ""
    execution_error = {-1: "check interrupted or timed out", 124: "check timed out"}.get(
        status, f"check failed (exit {status})")
    try:
        selection = None
        board = events.exists()
        if len(sys.argv) > 1:
            row = json.loads(Path(sys.argv[1]).read_text())
            board = row["board_events"]
            if board:
                selection = row["board_selection"]
                if not selection:
                    raise ValueError("Missing board selection")
        if board:
            groups = board_groups(events, selection)
            board_result = f"{list(groups.values()).count('passed')}/{len(groups)} board groups passed"
            for name, result in groups.items():
                message = "Board group failed"
                # The console is shared by all groups. Attribute a cause only
                # when this check ran a single group and it already failed.
                if result == "failed" and len(groups) == 1:
                    tail = log_tail(out)
                    signal = re.search(r"Synchronous-exception fatal signal (SIGILL|SIGSEGV|SIGBUS|SIGFPE)\b", tail)
                    if signal:
                        message += f" ({signal[1]})"
                    elif any(serial_connection_failed(line) for line in tail.splitlines()):
                        message += " (serial connection failed)"
                add(name, result, message)
        elif not status:
            if os.getenv("XTASK_STASH_FAILED") == "true":
                add("delivery", "failed", "Infrastructure failure during xtask stash")
            else:
                add("check", "passed")
    except (OSError, KeyError, TypeError, ValueError) as error:
        board_result = "invalid test report"
        message = f"Invalid check results: {error}"
        if status:
            message = f"{execution_error}. {message}"
        print(message, file=sys.stderr)
        add("report", "failed", message)
    if status and suite.find("testcase/failure") is None:
        add("execution", "failed", execution_error)
    skipped = len(suite.findall("testcase/skipped"))
    if len(suite) == skipped:
        print("No board group executed", file=sys.stderr)
        add("execution", "failed", "No board group executed")
    # Only a single case owns the full command duration. Board groups can overlap.
    if len(suite) == 1:
        suite[0].set("time", suite.get("time"))
    failures = len(suite.findall("testcase/failure"))
    suite.attrib.update(tests=str(len(suite)), failures=str(failures), skipped=str(skipped))
    ET.ElementTree(suite).write(out / "report.xml", encoding="utf-8", xml_declaration=True)
    try:
        evidence = None
        if os.getenv("PUBLIC_CHECK") == "true":
            evidence = PublicEvidence(bool(failures))
            if len(groups) > 1:
                evidence.shared_board_groups(groups)
        data = write_metrics(out, evidence)
        if evidence:
            destination = Path(os.environ["CONTROL_DIR"]) / "check-note"
            if os.getenv("REPLAY_CHECK") == "true" and (out / "test.log").is_file():
                destination = out / "replay.txt"
            destination.write_text(evidence.render(data, board_result), encoding="utf-8")
    except (OSError, ValueError) as error:
        print(f"Metrics unavailable: {error}", file=sys.stderr)
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
