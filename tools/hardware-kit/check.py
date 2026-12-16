"""校验计划文件，不运行计划。Python 3.9+，依赖 jsonschema >= 4.18, < 5。

python3 kit/check.py                  # 两个样例和反例自测
python3 kit/check.py path/to/plan.json # 校验指定计划，可给多个路径
"""

import json
import sys
from copy import deepcopy
from graphlib import CycleError, TopologicalSorter
from pathlib import Path

try:
    from jsonschema import Draft202012Validator, ValidationError
except ImportError:
    sys.exit('缺少依赖，请安装 python3 -m pip install "jsonschema>=4.18,<5"')

ROOT = Path(__file__).resolve().parent


def unique_keys(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"JSON 对象重复键 {key!r}")
        obj[key] = value
    return obj


def load(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_keys)


def index(items, label):
    ids = set()
    for item in items:
        key = item["id"]
        if key in ids:
            raise ValueError(f"{label} 重复 ID {key!r}")
        ids.add(key)
    return ids


def validate(plan, validator):
    try:
        validator.validate(plan)
    except ValidationError as exc:
        raise ValueError(f"{exc.json_path} {exc.message}") from exc
    steps = index(plan["steps"], "steps")
    facts = index(plan["facts"], "facts")
    stages = index(plan.get("stages", []), "stages")
    graph = TopologicalSorter()
    for step in plan["steps"]:
        if "stage" in step and step["stage"] not in stages:
            raise ValueError(f"未定义阶段 {step['stage']}")
        for field, ids in (("needs", steps), ("requires", facts)):
            bad = set(step[field]) - ids
            if bad:
                raise ValueError(f"{step['id']}.{field} 未定义的引用 {sorted(bad)}")
        graph.add(step["id"], *step["needs"])
    try:
        graph.prepare()
    except CycleError as exc:
        raise ValueError("循环依赖 " + " → ".join(exc.args[1])) from exc


def check_file(path, validator):
    plan = load(path)
    validate(plan, validator)
    unresolved = {fact["id"] for fact in plan["facts"] if fact["status"] != "supported"}
    gaps = {step["id"]: sorted(set(step["requires"]) & unresolved) for step in plan["steps"]}
    warnings = [f"{key} 缺 {', '.join(value)}" for key, value in gaps.items() if value]
    print(f"{path.name}  计划格式及引用有效（未执行）")
    if warnings:
        print("  未满足的直接前提  " + " / ".join(warnings))
    return plan


def self_test(validator):
    base = check_file(ROOT / "examples/qemu-input.json", validator)
    check_file(ROOT / "examples/opi-usb.json", validator)
    first = base["steps"][0]
    bad_cases = [
        ("引用未知步骤", ("steps", 0, "needs"), ["unknown-step"]),
        ("引用未知事实", ("steps", 0, "requires"), ["unknown-fact"]),
        ("循环", ("steps", 0, "needs"), [base["steps"][-1]["id"]]),
        ("自引用", ("steps", 0, "needs"), [first["id"]]),
        ("重复步骤", ("steps", 1, "id"), first["id"]),
        ("重复事实", ("facts", 1, "id"), base["facts"][0]["id"]),
        ("重复依赖", ("steps", 1, "needs"), [first["id"]] * 2),
        ("非法版本", ("revision",), 0),
        ("非法路径", ("routes",), ["R5"]),
        ("非法状态", ("facts", 0, "status"), "verified"),
        ("命令", ("steps", 0, "command"), "example"),
        ("坐标", ("steps", 0, "x"), 42),
        ("运行状态", ("steps", 0, "status"), "verified"),
        ("授权", ("target", "approved"), True),
        ("空白验收条件", ("steps", 0, "acceptance"), "  "),
    ]
    for title, path, value in bad_cases:
        plan = deepcopy(base)
        parent = plan
        for key in path[:-1]:
            parent = parent[key]
        parent[path[-1]] = value
        try:
            validate(plan, validator)
        except ValueError:
            continue
        raise RuntimeError(f"未拦截非法计划 {title}")
    print(f"自测通过  2 个正例，{len(bad_cases)} 个反例")


def main():
    schema = load(ROOT / "spec/plan.schema.json")
    Draft202012Validator.check_schema(schema)
    validator = Draft202012Validator(schema)
    if len(sys.argv) == 1:
        self_test(validator)
    else:
        for name in sys.argv[1:]:
            check_file(Path(name), validator)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError) as error:
        sys.exit(str(error))
