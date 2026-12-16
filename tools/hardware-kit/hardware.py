"""Project entry point. Plans are data, never command lines."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import uuid

from replay import baseline, replay

ROOT = Path(__file__).resolve().parents[2]
KIT = Path(__file__).resolve().parent
RUNS = ROOT / "target/hardware/runs"
APP = ROOT / "apps/starry/qt-calc"
CAPABILITIES = {"managed_interactive_v1", "uart_attach_v1", "display_v1", "input_owner_v1"}


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def job(*args):
    return command("ostool", "job", "--server", "local://service/", *args)


def doctor():
    for tool in ("ostool", "qemu-system-x86_64"):
        if not shutil.which(tool):
            raise ValueError(f"缺少 {tool}，请按 hardware-kit README 安装")
    try:
        result = json.loads(command("ostool", "studio", "--doctor"))
    except (subprocess.CalledProcessError, json.JSONDecodeError) as error:
        raise ValueError("请升级 ostool CLI，在已有任务结束后停止旧服务并重试") from error
    missing = CAPABILITIES.difference(result["capabilities"])
    if missing:
        raise ValueError(f"服务缺少能力 {sorted(missing)}，请升级服务")
    return dict(result, version=command("ostool", "--version"))


def inspect(preset):
    rows = command(XTASK, "starry", "config", "ls").splitlines()
    match = next((row.split() for row in rows if row.split()[:1] == [preset]), None)
    if not match:
        return {"preset": preset, "status": "blocked", "missing": ["preset", "toolchain", "boot evidence"]}
    catalog = {"preset": preset, "target": match[-1], "status": "configured", "tests": []}
    base = ROOT / "test-suit/starryos/board" / preset
    for config in sorted(base.glob("*/board-*.toml")):
        case = config.parent
        builds = sorted(case.glob("build-*.toml"))
        catalog["tests"].append({
            "selector": f"board-{preset}/{case.name}",
            "config": str(config.relative_to(ROOT)),
            "builds": [str(p.relative_to(ROOT)) for p in builds],
        })
        if case.name == "uvc-v4l2" and any("starry-kernel/uvc" in p.read_text() for p in builds):
            catalog["uvc"] = {"route": "R0", "feature": "starry-kernel/uvc",
                              "evidence": str(config.relative_to(ROOT)), "device_verified": False}
    if preset == "qemu-x86_64":
        config = (APP / "interactive.toml").read_text()
        catalog["devices"] = [name for name in ("virtio-gpu-pci", "virtio-tablet-pci",
                                                "virtio-keyboard-pci") if name in config]
    return catalog


def checked(path):
    import check
    plan = check.load(path)
    check.validate(plan, check.Draft202012Validator(check.load(KIT / "spec/plan.schema.json")))
    missing = {f["id"] for f in plan["facts"] if f["status"] != "supported"}
    blocked = {s["id"] for s in plan["steps"] if missing.intersection(s["requires"])}
    for _ in plan["steps"]:
        blocked.update(s["id"] for s in plan["steps"] if blocked.intersection(s["needs"]))
    return plan, sorted(blocked)


def run(args):
    plan, blocked = checked(args.plan)
    if blocked or plan["target"]["kind"] != "qemu" or plan["target"]["preset"] != "qemu-x86_64":
        raise ValueError(f"此计划不能启动图形 profile，阻塞步骤 {blocked}")
    service = doctor()
    if len(inspect("qemu-x86_64")["devices"]) != 3:
        raise ValueError("缺少图形或输入设备")
    for old in RUNS.glob("*/project.json"):
        prior = json.loads(old.read_text())["plan"]
        if prior["plan_id"] == plan["plan_id"] and prior != plan and prior["revision"] >= plan["revision"]:
            raise ValueError("修改计划后须增加 revision")
    run_id = str(uuid.uuid4())
    directory = RUNS / run_id
    directory.mkdir(parents=True)
    request = directory / "project.json"
    project = {"workspace": str(ROOT), "started": time.time(), "profile": args.profile, "plan": plan,
               "run_id": run_id, "commit": command("git", "rev-parse", "HEAD"),
               "plan_sha256": hashlib.sha256(args.plan.read_bytes()).hexdigest(),
               "dirty": bool(command("git", "status", "--porcelain"))}
    request.write_text(json.dumps(project, ensure_ascii=False))
    with (directory / "build.log").open("w") as log:
        result = subprocess.run([XTASK, "starry", "app", "qemu", "-t", "qt-calc",
                                 "--arch", "x86_64", "--qemu-config", "interactive.toml",
                                 "--studio-request", request], cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
    if result.returncode:
        raise ValueError(f"提交失败，查看 {directory / 'build.log'}")
    receipt = json.loads((directory / "project.launch.receipt.json").read_text())
    if receipt["instance"] != service["instance"] and receipt["instance"] != doctor()["instance"]:
        raise ValueError(f"服务实例发生变化，请核对 {directory}")
    (directory / "baseline.json").write_text(json.dumps(baseline(directory)))
    return dict(receipt, run_id=run_id, directory=str(directory))


def report(run_id):
    directory = RUNS / str(uuid.UUID(run_id))
    info = json.loads((directory / "project.launch.receipt.json").read_text())
    if doctor()["instance"] != info["instance"]:
        raise ValueError("服务已重启，不能将旧作业关联到新实例")
    status = json.loads(job("inspect", info["job_id"]))
    if status["project"]["run_id"] != run_id:
        raise ValueError("作业与运行不匹配")
    if status["sequence"]:
        job("frame", info["job_id"], "--output", directory / "frame.png")
    (directory / "report.json").write_text(json.dumps(status, ensure_ascii=False, indent=2))
    return status


def main():
    parser = argparse.ArgumentParser(prog="cargo xtask hardware")
    commands = parser.add_subparsers(required=True)
    for name in ("doctor", "inspect", "plan", "run", "report", "replay"):
        p = commands.add_parser(name)
        p.add_argument("--json", action="store_true")
        p.set_defaults(action=name)
        if name == "inspect":
            p.add_argument("--preset", required=True)
        elif name == "plan":
            p.add_argument("verb", choices=["check"])
            p.add_argument("plan", type=Path)
        elif name == "run":
            p.add_argument("--plan", type=Path, required=True)
            p.add_argument("--profile", choices=["qt-calc-interactive"], required=True)
            p.add_argument("--detach", action="store_true", required=True)
        elif name in ("report", "replay"):
            p.add_argument("run_id")
    args = parser.parse_args()
    if args.action == "plan":
        plan, blocked = checked(args.plan)
        result = {"plan_id": plan["plan_id"], "revision": plan["revision"], "blocked": blocked}
    elif args.action == "run":
        result = run(args)
    elif args.action == "replay":
        doctor()
        result = replay(RUNS / str(uuid.UUID(args.run_id)), job)
    elif args.action == "report":
        result = report(args.run_id)
    elif args.action == "inspect":
        result = inspect(args.preset)
    else:
        result = doctor()
    print(json.dumps(result, ensure_ascii=False, indent=None if args.json else 2))


if __name__ == "__main__":
    XTASK = os.environ["TG_XTASK"]
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
