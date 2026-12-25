"""Check saved SG2002 results without contacting Jenkins or reserving a board."""

import argparse
import json
from pathlib import Path


def junit_counts(report, *, event_count=None):
    """Accept both Jenkins build actions and testReport responses."""
    if not isinstance(report, dict):
        raise ValueError("Incomplete JUnit report")
    total, passed, failed, skipped = (
        report.get(key) for key in ("totalCount", "passCount", "failCount", "skipCount")
    )
    for count in [failed, skipped] + [n for n in (total, passed) if n is not None]:
        if type(count) is not int or count < 0:
            raise ValueError("Incomplete JUnit counts or invalid count value")
    if total is None:
        total = passed + failed + skipped if passed is not None else event_count
    if total is None or total == 0:
        raise ValueError("Incomplete JUnit report or no tests executed")
    if (failed + skipped > total or (passed is not None and passed + failed + skipped != total)
            or (event_count is not None and total != event_count)):
        raise ValueError("Inconsistent JUnit counts")
    return total, failed, skipped


def verify_sg2002(result):
    if result.get("result") != "SUCCESS":
        raise ValueError(f"Jenkins 构建未成功，状态为 {result.get('result')}")
    events = result.get("events")
    if not isinstance(events, list) or len(events) != 1 or not isinstance(events[0], dict):
        raise ValueError("缺少唯一的 SG2002 启动结果，请检查 events.jsonl")
    event = events[0]
    if event.get("name") != "boot/licheerv-nano-sg2002" or event.get("status") != "passed":
        raise ValueError("SG2002 启动事件不匹配或未通过")
    if type(event.get("total")) is not int or event["total"] != 1:
        raise ValueError("SG2002 启动事件数量不一致")
    report = result.get("junit")
    if not isinstance(report, dict):
        raise ValueError("缺少 JUnit 报告")
    _, failed, skipped = junit_counts(report, event_count=len(events))
    if failed or skipped:
        raise ValueError(f"JUnit 记录了 {failed} 项失败和 {skipped} 项跳过")
    return f"Jenkins #{result.get('number', '?')} · SG2002 StarryOS 启动通过，1 项通过，0 项失败，0 项跳过"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("result", type=Path)
    args = parser.parse_args()
    try:
        saved = json.loads(args.result.read_text(encoding="utf-8"))
        if not isinstance(saved, dict):
            raise ValueError("构建结果格式错误")
        print(verify_sg2002(saved))
    except (OSError, ValueError) as exc:
        parser.exit(1, f"复查失败，{exc}\n")
