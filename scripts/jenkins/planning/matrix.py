"""Build Jenkins execution records from the checked-out Jenkins catalogs."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import sys
import tomllib

from archived_plan import identity, selected_rows
from cargo_command import cargo_commands
from layout import AGENT_POOL, IMAGE_REPOS, NIX, NIX_CHECK, docker_image, public_check_name, valid_image_reference

ROOT = Path.cwd()
CATALOGS = {
    "main": {
        "static": "common",
        "workspace": "workspace",
        "arceos": "test-suit/arceos",
        "starry": "test-suit/starryos",
        "axvisor": "test-suit/axvisor",
    },
    "starry-apps": {"starry_apps": "apps/starry"},
    "axvisor-nightly": {"axvisor": "apps/axvisor"},
    "benchmarks": {"performance": "benchmarks"},
}
BENCHMARK_PHASES = {
    "starry_build", "benchmark", "arceos_host", "axvisor_host", "starry_host",
    "axvisor_performance", "starry_performance", "starry_board_performance",
}


BASE = docker_image("standard")
LVZ = docker_image("lvz")
IMAGES = {"lvz": LVZ, "nix": NIX}


def check_defaults(item, catalog_name, phase):
    """A command is enough. File location determines the pipeline and environment."""
    command = item["command"].strip()
    if not command:
        raise ValueError(f"Empty command in {catalog_name}")
    if catalog_name.endswith("/host"):
        item["host_only"] = True
    if catalog_name.endswith("/boards"):
        item["board"] = True
        # The AxVisor nightly robot suite also exercises native StarryOS.
        if catalog_name == "apps/axvisor/boards" and {s["kind"] for s in item.get("suite", [])} == {"starry-board"}:
            phase = "starry"
    if phase == "performance":
        item.setdefault("phase", "benchmark")
    else:
        if "phase" in item:
            raise ValueError(f"Unexpected phase in {catalog_name}")
        item["phase"] = phase
    default = {"static": 30, "arceos": 60, "starry_apps": 120}.get(phase, 90)
    if catalog_name.startswith("apps/axvisor/"):
        default = 120
    item.setdefault("timeout_minutes", 60 if item.get("board") else default)
    if "id" not in item:
        slug = re.sub("[^a-z0-9]+", "-", command.lower()).strip("-")[:52].rstrip("-")
        digest = hashlib.blake2s(command.encode(), digest_size=6).hexdigest()
        prefix = re.sub("[^a-z0-9]+", "-", catalog_name.lower()).strip("-")
        item["id"] = f"{prefix}-{slug or 'check'}-{digest}"
    item.setdefault("name", item["id"])
    return item


def catalog(mode, *, with_source=False, workspace=None):
    base = workspace or ROOT
    root = base / "scripts/jenkins/checks"
    checks = []
    for phase, folder in CATALOGS[mode].items():
        paths = sorted((root / folder).rglob("*.toml"))
        start = len(checks)
        for path in paths:
            name = path.relative_to(root).with_suffix("").as_posix()
            data = tomllib.loads(path.read_text())
            if data.keys() - {"check"}:
                raise ValueError(f"Unknown section in {name}")
            items = data.get("check", [])
            if not items and path.name != "boards.toml":
                raise ValueError(f"Empty Jenkins catalog: {name}")
            for item in items:
                if with_source:
                    item["manifest"] = name
                if mode == "benchmarks" and item.get("performance_report"):
                    item["performance_source"] = name.split("/")[1]
                checks.append(check_defaults(item, name, phase))
        if len(checks) == start:
            raise ValueError(f"No Jenkins checks for {phase} in {folder}")
    if mode == "benchmarks" and any(c["phase"] not in BENCHMARK_PHASES for c in checks):
        raise ValueError("Invalid benchmark phase")
    validate(checks)
    return checks


def validate(checks, *, archived=False):
    by_id = {}
    for check in checks:
        key = check["id"]
        if not re.fullmatch("[a-z0-9][a-z0-9-]*", key) or key in by_id:
            raise ValueError(f"Invalid or duplicate check ID: {key}")
        by_id[key] = check
    for key, check in by_id.items():
        if "also_run" in check:
            other = by_id.get(check["also_run"])
            if not other or other["phase"] != check["phase"] or "also_run" in other:
                raise ValueError(f"Invalid companion check for {key}")
        if "start_early" in check and type(check["start_early"]) is not bool:
            raise ValueError(f"Invalid start_early for {key}")
        if "cargo_jobs" in check:
            jobs = check["cargo_jobs"]
            if type(jobs) is not int or not 1 <= jobs <= 64 or key == NIX_CHECK:
                raise ValueError(f"Invalid cargo_jobs for {key}")
        if "shards" in check:
            raise ValueError(f"Unsupported shards for {key}")
        minutes = check["timeout_minutes"]
        limit = {"static": 60, "axvisor_performance": 135}.get(check["phase"], 120)
        if not check["command"].strip() or type(minutes) is not int or not 0 < minutes <= limit:
            raise ValueError(f"Missing command or invalid timeout: {key}")
        if check["phase"] in ("arceos", "starry", "axvisor"):
            declared = check.get("board_events" if archived else "board", False)
            selection = board_selection(check, required=declared)
            if archived:
                if (declared is not bool(selection)
                        or ("board" in check["runs_on"]) != bool(selection)
                        or check.get("board_selection") != selection):
                    raise ValueError(f"Archived board selection mismatch for {key}")
            elif declared is not bool(selection):
                raise ValueError(f"Expected one board command per board check in boards.toml: {key}")
        report = check.get("performance_report", False)
        if not isinstance(report, bool) and not (isinstance(report, str) and re.fullmatch("[a-z0-9-]+", report)):
            raise ValueError(f"Invalid performance metric family: {key}")
        if archived:
            # Only main CI hands its resolved plan to downstream jobs.
            if check.get("label") != AGENT_POOL:
                raise ValueError(f"Invalid archived agent pool for {key}")
            if check["phase"] not in CATALOGS["main"]:
                raise ValueError(f"Invalid archived CI phase for {key}")
            ref = check.get("container_image")
            if not any(valid_image_reference(repo, ref) for repo in IMAGE_REPOS.values()):
                raise ValueError(f"Invalid archived CI image for {key}")
            if "starry_image" in check and (
                    check["phase"] != "starry" or check.get("board_events") or not check["starry_image"]
                    or check["starry_image"] != starry_role(check["template"]) or "@" not in ref
                    or not valid_image_reference(IMAGE_REPOS["standard"], ref)):
                raise ValueError(f"Invalid archived Starry image for {key}")
            continue
        image = check.get("image")
        if image is not None and (not isinstance(image, str) or image not in IMAGES):
            raise ValueError(f"Unknown execution environment: {key}")
        if (image == "nix") != (key == NIX_CHECK) or (image == "nix" and check["phase"] != "starry_apps"):
            raise ValueError(f"Nix image is reserved for the StarryOS NixOS check: {key}")


def starry_role(template):
    if template.startswith("starry-qemu-"):
        return "starry-" + template.removeprefix("starry-qemu-").replace("-", "_")
    return None


def execution(check, since):
    tags = ["linux"]
    if check.get("board"):
        tags.append("board")
    board = "board" in tags and check["phase"] in ("arceos", "starry", "axvisor")
    template = check.get("template_id", check["id"])
    image = IMAGES.get(check.get("image"), BASE)
    role = starry_role(template) if check["phase"] == "starry" and not board and "image" not in check else None
    prebuilt = json.loads(os.getenv("TG_STARRY_IMAGES", "{}")).get(role) if role else None
    if prebuilt and ("@" not in prebuilt or not valid_image_reference(IMAGE_REPOS["standard"], prebuilt)):
        raise ValueError(f"Invalid prewarmed image for {template}")
    return dict(
        id=check["id"], name=check["name"], phase=check["phase"],
        template=template,
        command=check["command"].strip(), since=since, runs_on=tags,
        **({"cargo_jobs": check["cargo_jobs"]} if "cargo_jobs" in check else {}),
        host_only=check.get("host_only", False),
        board_events=board, board_selection=board_selection(check) if board else None,
        virq_guest=any((s.get("kind"), s.get("package"), s.get("test"), s.get("arch"))
                       == ("ktest-qemu", "axvm", "vcpu_runtime", "aarch64")
                       for s in check.get("suite", ())),
        label=AGENT_POOL,
        timeout_minutes=check["timeout_minutes"],
        benchmark=check["phase"] in BENCHMARK_PHASES,
        container_image=prebuilt or image,
        **({"starry_image": role} if prebuilt else {}),
        performance_report=check.get("performance_report", False),
        **({"performance_source": check["performance_source"]} if "performance_source" in check else {}),
        apk_region=check.get("apk_region", ""), apk_mirror=check.get("apk_mirror", ""),
        wifi_secrets=check.get("wifi_secrets", False),
    )


def board_selection(check, *, required=True):
    """One board invocation owns the event stream for this check."""
    commands = [args for args in cargo_commands(check["command"], board_check=required)
                if args[1:2] == ["xtask"] and args[3:5] == ["test", "board"]]
    if not commands and not required:
        return None
    if len(commands) != 1:
        raise ValueError(f"Expected one board test command in {check['id']}")
    args = commands[0]
    if args[2] != check["phase"]:
        raise ValueError(f"Wrong system for board command in {check['id']}")
    names, cases = [], []
    for index, arg in enumerate(args):
        if arg in ("--board", "--test-case", "-c"):
            value = args[index + 1] if index + 1 < len(args) else ""
        elif arg.startswith(("--board=", "--test-case=")):
            value = arg.partition("=")[2]
        elif arg.startswith("-c"):
            value = arg[2:].removeprefix("=")
        else:
            continue
        target = names if arg == "--board" or arg.startswith("--board=") else cases
        target.extend(value.split(","))
    if (not names or any(not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", name) for name in names)
            or (args[2] != "axvisor" and len(names) != 1)):
        raise ValueError(f"Invalid --board selection in {check['id']}")
    # Starry reports one group per case. ArceOS and AxVisor may report
    # a batch name for several individually selected members.
    if args[2] == "starry":
        if any(not c or "$" in c for c in cases):
            raise ValueError(f"Invalid board test case in {check['id']}")
        cases = [re.sub(r"^board/", "board-", c) for c in cases]
    else:
        cases = []
    return dict(boards=names, cases=cases)


def manual(check, scope):
    if scope == "ci":
        return True
    if scope == "cargo":
        return check["phase"] in ("static", "workspace") and any(cargo_commands(check["command"]))
    if scope in ("qemu", "qemu-standard"):
        if scope == "qemu-standard" and check.get("image") == "lvz":
            return False
        return not check.get("board") and any(
            args[1:4] == ["xtask", "ktest", "qemu"]
            or (args[1:2] == ["xtask"] and args[3:5] == ["test", "qemu"])
            for args in cargo_commands(check["command"])
        )
    return check.get("scope") == scope


def names(key):
    return list(dict.fromkeys(x.strip() for x in os.getenv(key, "").split(",") if x.strip()))


def app_targets(path, selected):
    """Mirror axbuild discovery. None means a grouping directory, [] a non-matching app."""
    if any(p.is_file() for p in path.glob("qemu-*.toml")):
        return [arch for arch in selected if (path / f"qemu-{arch}.toml").is_file()]
    if (path / "init.sh").is_file() and any(p.is_file() for p in path.glob("board-*.toml")):
        return []
    return selected if (path / "prebuild.sh").is_file() else None


def apps_plan(checks, event):
    apps, arches = names("APPS"), names("ARCHES")
    templates = {c["arch"]: c for c in checks if "arch" in c}
    if set(arches) - templates.keys():
        raise ValueError(f"Unknown Starry architectures: {arches}")
    selected = arches or list(templates)
    for check in checks:
        if check.get("scheduled"):
            if event == "schedule" or (check["id"] == "clippy-all" and os.getenv("RUN_CLIPPY_ALL") == "true"):
                yield check
        elif check["id"] == NIX_CHECK:
            if "nixos" in apps and arches and arches != ["x86_64"]:
                raise ValueError("NixOS requires x86_64")
            if (not apps or "nixos" in apps) and "x86_64" in selected:
                yield check
        elif not apps and (not arches or check.get("arch") in selected):
            yield check
    root = ROOT / "apps/starry"
    for index, app in enumerate(apps):
        if app == "nixos":
            continue
        path = root / app
        if (not re.fullmatch(r"[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*", app)
                or set(app.split("/")) & {".", ".."} or not path.is_dir()
                or not path.resolve().is_relative_to(root.resolve())):
            raise ValueError(f"Unknown Starry application: {app}")
        supported = app_targets(path, selected)
        if supported is None or any(app_targets(parent, selected) is not None
                                    for parent in path.parents[:app.count("/")]):
            raise ValueError(f"Unknown Starry application: {app}")
        if not supported or (arches and supported != selected):
            raise ValueError(f"Unsupported application/architecture pair: {app}, {selected}")
        # Generic manual templates pass no --cap. NixOS has its own launcher.
        requires = path / "requires"
        if requires.is_file():
            caps = [line for line in map(str.strip, requires.read_text().splitlines())
                    if line and not line.startswith("#")]
            if caps:
                raise ValueError(f"Starry application {app} requires unavailable capabilities: {', '.join(caps)}")
        for arch in supported:
            template = templates[arch]
            yield dict(template, template_id=template["id"], id=f"{template['id']}-app-{index}", name=f"QEMU {arch} · {app}",
                       command=shlex.join(["cargo", "xtask", "starry", "app", "qemu", "-t", app, "--arch", arch]))


def delegated_checks(checks, *, groups=None):
    """Limit hybrid CI to the groups explicitly handed off by GitHub."""
    if groups is None:
        groups = tomllib.loads((ROOT / ".github/ci/jenkins.toml").read_text())["checks"]
    if groups.keys() != CATALOGS["main"].keys():
        raise ValueError("Invalid Jenkins handoff phases")
    selected = []
    for phase, ids in groups.items():
        rows = [c for c in checks if c["phase"] == phase and c["id"] in ids]
        if not isinstance(ids, list) or not ids or len(rows) != len(ids) or len(set(ids)) != len(ids):
            raise ValueError(f"Missing, duplicate or misplaced Jenkins checks in {phase}")
        for row in rows:
            # The hybrid gate expects one result per delegated ID.
            item = dict(row)
            if phase in ("static", "workspace"):
                item["delegated_host"] = True
            selected.append(item)
    return selected


def topic_push(event):
    ref = os.getenv("CI_REF", "")
    return event == "push" and ref.startswith("refs/heads/") and ref not in ("refs/heads/dev", "refs/heads/main")


def plan(mode, report=None, *, hybrid=None):
    report = {} if report is None else report
    scope = os.getenv("TEST_SCOPE") or "ci"
    event = os.getenv("CI_EVENT") or "workflow_dispatch"
    if scope != "ci" and (mode != "main" or event != "workflow_dispatch"):
        raise ValueError("Only manual CI builds can narrow the test scope")
    since = os.getenv("SINCE_REF", "")
    if since and not re.fullmatch("[0-9a-f]{40}", since):
        raise ValueError("SINCE_REF must be a full Git SHA")
    # Hybrid PRs pin the trusted revision separately from the comparison.
    if event == "pull_request" and not since and not hybrid:
        raise ValueError("Missing pull request base SHA")
    checks = catalog(mode)
    if hybrid:
        if mode != "main":
            raise ValueError("Only daily checks can be delegated")
        # Explicit manual board requests are outside the automatic GitHub handoff.
        board_request = event == "workflow_dispatch" and any(
            c.get("board") and (c.get("scope") == scope or c["id"] == os.getenv("CHECK_ID"))
            for c in checks
        )
        if not board_request:
            checks = delegated_checks(checks)
    original = checks
    report.update(event=event, scope=scope, strategy="manual" if scope != "ci" else "full")
    base = ""
    if mode == "starry-apps":
        if event != "workflow_dispatch" and (names("APPS") or names("ARCHES")):
            raise ValueError("Starry app selection requires a manual build")
        checks = list(apps_plan(checks, event))
        base = since
    elif mode == "main":
        from changes import comparison_base, incremental
        topic = topic_push(event)
        base = comparison_base(ROOT, since, report, event=event, topic=topic)
        if base and hybrid != "full" and (event == "pull_request" or topic):
            checks = incremental(ROOT, checks, base, report)
    if checks is not original:
        validate(checks)
    phase, exact = os.getenv("PLAN_PHASE"), os.getenv("CHECK_ID")
    chosen = selected_rows((c for c in checks if manual(c, scope)), phase, exact)
    if mode == "main":
        # Sort after routing. Keep phase order and preserve ties within a phase.
        phases = list(CATALOGS[mode])
        chosen.sort(key=lambda c: (phases.index(c["phase"]), not c.get("start_early", False)))
    if mode == "benchmarks":
        consumers = any(c["phase"] in ("starry_performance", "starry_board_performance") for c in chosen)
        if consumers:
            builders = [c for c in checks if c["phase"] == "starry_build"]
            if len(builders) != 1:
                raise ValueError("StarryOS benchmarks require exactly one xtask build")
            if builders[0] not in chosen:
                chosen.append(builders[0])
        elif not exact:
            chosen = [c for c in chosen if c["phase"] != "starry_build"]
    used = {c.get("template_id", c["id"]) for c in chosen}
    report.update(mode=mode, phase=phase or "", check_id=exact or "")
    if (phase or exact or names("APPS") or names("ARCHES")) and report["strategy"] == "full":
        report["strategy"] = "manual"
    report["selected"] = [
        dict(id=c["id"], name=c["name"], phase=c["phase"], template=c.get("template_id", c["id"]),
             reason=c.get("reason", report["strategy"])) for c in chosen
    ]

    def skip_reason(check):
        if phase and check["phase"] != phase:
            return "other-pipeline"
        if exact and check["id"] != exact:
            return "other-check"
        if report["strategy"] == "incremental":
            return "suite-only" if report.get("exclusive") else "not-affected"
        return "outside-selection"

    report["skipped"] = [dict(id=c["id"], phase=c["phase"], reason=skip_reason(c))
                         for c in original if c["id"] not in used]
    # As on GitHub, the comparison is shared. Only the selected command
    # determines whether a check uses it (e.g. full std tests vs. Clippy).
    return [execution(check, base) for check in chosen]


def write_report(folder, report, rows):
    folder.mkdir(parents=True, exist_ok=True)
    selected, skipped = report.pop("selected"), report.pop("skipped")
    selected = [dict(row, name=public_check_name(row.get("name"), row["id"])) for row in selected]
    report.update(identity=identity(), selected_count=len(selected), skipped_count=len(skipped))
    for name, data in (("impact", report), ("selected-checks", selected), ("skipped-checks", skipped),
                       ("matrix", dict(identity=identity(), rows=rows))):
        (folder / f"{name}.json").write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
    print(f"Plan: {report['strategy']}, {len(selected)} selected, {len(skipped)} skipped",
          file=sys.stderr)


def retry_rows(bundle, selector):
    build, attempt, ids = selector.split(".")
    expected = identity()
    _, run, current = expected["PLAN_REQUEST"].split("-")
    if (not re.fullmatch(r"gh-[1-9][0-9]*-[1-9][0-9]*", expected["PLAN_REQUEST"])
            or not 0 < int(attempt) < int(current) or not 0 < int(build) < int(expected["PLAN_BUILD"])
            or bundle["identity"] != dict(expected, PLAN_BUILD=build, PLAN_REQUEST=f"gh-{run}-{attempt}")):
        raise ValueError("Retry does not match the original build")
    rows = bundle["rows"]
    validate(rows, archived=True)
    required = ids.split(",")
    selected = [row for row in rows if row["id"] in required]
    if len(set(required)) != len(required) or {r["id"] for r in selected} != set(required):
        raise ValueError("Invalid retry check selection")
    return selected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=CATALOGS)
    parser.add_argument("--output", type=Path, help="Write records for the Jenkins stash")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--require-digests", action="store_true", help="Reject unresolved Jenkins image tags")
    parser.add_argument("--hybrid", choices=("full", "incremental"))
    parser.add_argument("--reuse", type=Path)
    parser.add_argument("--retry", type=Path)
    args = parser.parse_args()
    report = {}
    reuse_tool = False
    if args.retry:
        if args.mode != "main" or args.reuse or not args.report or os.getenv("PARENT_BUILD"):
            parser.error("Only the CI controller can retry a plan")
        bundle = json.loads(args.retry.read_text())
        rows = retry_rows(bundle, os.environ["TG_RETRY_PLAN"])
        selected = {row["id"] for row in rows}
        report.update(mode="main", strategy="retry", original=bundle["identity"], selected=[], skipped=[])
        for row in bundle["rows"]:
            active = row["id"] in selected
            report["selected" if active else "skipped"].append(dict(
                id=row["id"], phase=row["phase"], template=row["template"], name=row["name"],
                reason="retry" if active else "previously-passed"))
    elif args.reuse:
        bundle = json.loads(args.reuse.read_text())
        expected = identity()
        if (args.mode != "main" or not re.fullmatch("[1-9][0-9]*", expected["PLAN_BUILD"])
                or not re.fullmatch("[0-9a-f]{40}", expected["PLAN_SHA"])
                or not expected["PLAN_REQUEST"] or bundle["identity"] != expected):
            parser.error("Parent plan does not match this build")
        rows = bundle["rows"]
        validate(rows, archived=True)
        reuse_tool = any(row["id"] == "sync-lint" and row["phase"] == "static" for row in rows)
        phase, exact = os.getenv("PLAN_PHASE"), os.getenv("CHECK_ID")
        if exact and not phase:
            parser.error("A replay requires a pipeline phase")
        rows = selected_rows(rows, phase, exact)
        if exact and not rows:
            parser.error(f"Check {exact} is absent from the archived {phase} plan")
    else:
        rows = plan(args.mode, report, hybrid=args.hybrid)
    if args.require_digests:
        for row in rows:
            if row["container_image"].endswith(":latest"):
                parser.error(f"Cannot resolve Docker digest for {row['id']}: {row['container_image']}")
    if not rows:
        parser.error("No eligible checks on the Jenkins lab")
    if args.report and not args.reuse:
        write_report(args.report, report, rows)
    if args.output:
        args.output.mkdir(parents=True, exist_ok=True)
    for row in rows:
        if args.output:
            (args.output / (row["id"] + ".json")).write_text(json.dumps(row))
        fields = [row["phase"], row["id"], row["label"], row["timeout_minutes"]]
        if reuse_tool and row["phase"] != "static" and "cargo xtask" in row["command"]:
            fields.append("xtask")
        print(*fields, sep="\t")


if __name__ == "__main__":
    main()
