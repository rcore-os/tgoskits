"""Build Jenkins execution records from the checked-out Jenkins catalogs."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import sys
import textwrap
import tomllib

from cargo_command import cargo_commands
from layout import AGENT_POOL, IMAGE_REPOS, valid_image_reference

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
# The controller may plan an older checkout. Its system directories also
# contain scheduled checks, so they must never be scanned as main CI.
LEGACY_CATALOGS = {
    "main": {
        "static": ("common/preflight",),
        "workspace": ("common/workspace",),
        "arceos": ("arceos/qemu", "arceos/boards"),
        "starry": ("starryos/qemu", "starryos/boards"),
        "axvisor": ("axvisor/qemu", "axvisor/boards"),
    },
    "starry-apps": {"starry_apps": ("starryos/apps",)},
    "axvisor-nightly": {"axvisor": ("axvisor/nightly",)},
    "benchmarks": {"performance": ("performance/benchmarks", "performance/boards")},
}


def docker_image(repository, variable):
    digest = os.getenv(variable, "")
    if not digest:
        return repository + ":latest"
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError(f"Invalid {variable}: expected sha256:<64 lowercase hex digits>")
    return f"{repository}@{digest}"


BASE = docker_image(IMAGE_REPOS["standard"], "TGOSKITS_STANDARD_DIGEST")
LVZ = docker_image(IMAGE_REPOS["lvz"], "TGOSKITS_LVZ_DIGEST")
NIX = "docker.io/nixos/nix:2.33.1"
# Historical builds read the catalog from the requested revision.
NIX_CHECKS = {"nixos-qemu-x86-64", "starry-nixos-x86-64-qemu"}
APP_CLIPPY_CHECKS = {"clippy-all", "starry-apps-clippy-all"}
CLIPPY_CHECKS = {"clippy", "run-clippy"}
IMAGES = {"lvz": LVZ, "nix": NIX}


def check_defaults(item, catalog_name, phase):
    """A command is enough. File location determines the pipeline and environment."""
    command = item["command"].strip()
    if not command:
        raise ValueError(f"Empty command in {catalog_name}")
    if phase == "starry_apps" and catalog_name.endswith("/host"):
        item["host_only"] = True
    if catalog_name.endswith("/boards"):
        item["board"] = True
    if phase == "performance":
        # Older revisions used "prepare" to build the StarryOS binary.
        if item.get("phase") == "prepare":
            item["phase"] = "starry_build"
        item.setdefault("phase", "benchmark")
    else:
        if "phase" in item:
            raise ValueError(f"Unexpected phase in {catalog_name}")
        item["phase"] = phase
    default = {"static": 30, "arceos": 60, "starry_apps": 120}.get(phase, 90)
    if catalog_name.startswith("apps/axvisor/") or catalog_name == "axvisor/nightly":
        default = 120
    item.setdefault("timeout_minutes", 60 if item.get("board") else default)
    if "id" not in item:
        slug = re.sub("[^a-z0-9]+", "-", command.lower()).strip("-")[:52].rstrip("-")
        digest = hashlib.blake2s(command.encode(), digest_size=6).hexdigest()
        prefix = re.sub("[^a-z0-9]+", "-", catalog_name.lower()).strip("-")
        item["id"] = f"{prefix}-{slug or 'check'}-{digest}"
    item.setdefault("name", item["id"])
    return item


def catalog(mode):
    root = ROOT / "jenkins" / "checks"
    legacy = not any((root / folder).is_dir() for folder in ("test-suit", "apps", "benchmarks", "workspace"))
    checks = []
    for phase, folder in CATALOGS[mode].items():
        if legacy:
            paths = [root / (name + ".toml") for name in LEGACY_CATALOGS[mode][phase]]
        else:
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
            checks.extend(check_defaults(item, name, phase) for item in items)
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
        minutes = check["timeout_minutes"]
        limit = 60 if check["phase"] == "static" else 120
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
        # Older catalogs only requested a generic report.
        if not isinstance(report, bool) and not (isinstance(report, str) and re.fullmatch("[a-z0-9-]+", report)):
            raise ValueError(f"Invalid performance metric family: {key}")
        if archived:
            # Only main CI hands its resolved plan to downstream jobs.
            if check["phase"] not in CATALOGS["main"]:
                raise ValueError(f"Invalid archived CI phase for {key}")
            ref = check.get("container_image")
            if not any(valid_image_reference(repo, ref) for repo in IMAGE_REPOS.values()):
                raise ValueError(f"Invalid archived CI image for {key}")
            continue
        image = check.get("image")
        if image is not None and (not isinstance(image, str) or image not in IMAGES):
            raise ValueError(f"Unknown execution environment: {key}")
        if image == "nix" and (key not in NIX_CHECKS or check["phase"] != "starry_apps"):
            raise ValueError(f"Nix image is reserved for the StarryOS NixOS check: {key}")


def legacy_nix_payload(check):
    """Unwrap only the previous catalog's literal launcher. Never evaluate it."""
    prefix = rf"""docker run --rm --device=/dev/kvm \
  --label "org.tgoskits.jenkins.workspace=$PWD" \
  --label "org.tgoskits.jenkins.owner=$BUILD_TAG" \
  --env NIX_CONFIG=$'experimental-features = nix-command flakes\nsandbox = false' \
  ${{GIT_REFERENCE_MOUNT:+--mount "$GIT_REFERENCE_MOUNT"}} \
  --volume "$PWD:/workspace" \
  --workdir /workspace \
  {NIX} \
  sh -lc '"""
    command = check["command"].strip()
    if (check["phase"] == "starry_apps" and "image" not in check
            and command.startswith(prefix) and command.endswith("'")):
        payload = textwrap.dedent(command[len(prefix):-1]).strip()
        if payload and "'" not in payload:
            return payload
    raise ValueError("Unknown NixOS launcher. Use image = 'nix' with an in-container command")


def execution(check, since):
    if check["id"] in NIX_CHECKS and check.get("image") != "nix":
        check = dict(check, command=legacy_nix_payload(check), image="nix")
    tags = ["linux"]
    if check.get("board"):
        tags.append("board")
    board = "board" in tags and check["phase"] in ("arceos", "starry", "axvisor")
    return dict(
        id=check["id"], name=check["name"], phase=check["phase"],
        template=check.get("template_id", check["id"]),
        command=check["command"].strip(), since=since, runs_on=tags,
        host_only=check.get("host_only", False),
        board_events=board, board_selection=board_selection(check) if board else None,
        virq_guest=any((s.get("kind"), s.get("package"), s.get("test"), s.get("arch"))
                       == ("ktest-qemu", "axvm", "vcpu_runtime", "aarch64")
                       for s in check.get("suite", ())),
        label=AGENT_POOL,
        timeout_minutes=check["timeout_minutes"],
        benchmark=check["phase"] in BENCHMARK_PHASES,
        container_image=IMAGES.get(check.get("image"), BASE),
        performance_report=check.get("performance_report", False),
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
            if event == "schedule" or (check["id"] in APP_CLIPPY_CHECKS and os.getenv("RUN_CLIPPY_ALL") == "true"):
                yield check
        elif check["id"] in NIX_CHECKS:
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


def plan(mode, report=None):
    report = {} if report is None else report
    scope = os.getenv("TEST_SCOPE") or "ci"
    event = os.getenv("CI_EVENT") or "workflow_dispatch"
    if scope != "ci" and (mode != "main" or event != "workflow_dispatch"):
        raise ValueError("Only manual CI builds can narrow the test scope")
    since = os.getenv("SINCE_REF", "")
    if since and not re.fullmatch("[0-9a-f]{40}", since):
        raise ValueError("SINCE_REF must be a full Git SHA")
    if event == "pull_request" and not since:
        raise ValueError("Missing pull request base SHA")
    checks = catalog(mode)
    original = checks
    report.update(event=event, scope=scope, strategy="manual" if scope != "ci" else "full")
    ref = os.getenv("CI_REF", "")
    topic = event == "push" and ref.startswith("refs/heads/") and ref not in ("refs/heads/dev", "refs/heads/main")
    base = ""
    selected_since = ""
    if mode == "starry-apps":
        if event != "workflow_dispatch" and (names("APPS") or names("ARCHES")):
            raise ValueError("Starry app selection requires a manual build")
        checks = list(apps_plan(checks, event))
        selected_since = since
    elif mode == "main":
        from changes import comparison_base, incremental
        base = comparison_base(ROOT, since, report, event=event)
        if base and (event == "pull_request" or topic):
            checks, selected_since = incremental(ROOT, checks, base, report)
    if checks is not original:
        validate(checks)
    phase, exact = os.getenv("PLAN_PHASE"), os.getenv("CHECK_ID")
    chosen = [c for c in checks if manual(c, scope) and (not phase or c["phase"] == phase)
              and (not exact or c["id"] == exact)]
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
    # Clippy selects packages even when the full Jenkins matrix is required.
    rows = []
    for check in chosen:
        row = execution(check, base if check["id"] in CLIPPY_CHECKS else selected_since)
        if check["id"] == "clippy" and report.get("clippy_tree_base"):
            row["since"] = report["clippy_tree_base"]
            row["command"] = row["command"].replace(" --since ", " --since-tree ")
        rows.append(row)
    return rows


def identity():
    return {key: os.getenv(key, "") for key in
            ("PLAN_BUILD", "PLAN_SHA", "PLAN_REQUEST", "TEST_SCOPE", "CI_EVENT", "SINCE_REF")}


def write_report(folder, report, rows):
    folder.mkdir(parents=True, exist_ok=True)
    selected, skipped = report.pop("selected"), report.pop("skipped")
    report.update(identity=identity(), selected_count=len(selected), skipped_count=len(skipped))
    for name, data in (("impact", report), ("selected-checks", selected), ("skipped-checks", skipped),
                       ("matrix", dict(identity=identity(), rows=rows))):
        (folder / f"{name}.json").write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
    print(f"Plan: {report['strategy']}, {len(selected)} selected, {len(skipped)} skipped",
          file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=CATALOGS)
    parser.add_argument("--output", type=Path, help="Write records for the Jenkins stash")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--reuse", type=Path)
    args = parser.parse_args()
    report = {}
    reuse_tool = False
    if args.reuse:
        bundle = json.loads(args.reuse.read_text())
        expected = identity()
        if (args.mode != "main" or not re.fullmatch("[1-9][0-9]*", expected["PLAN_BUILD"])
                or not re.fullmatch("[0-9a-f]{40}", expected["PLAN_SHA"])
                or not expected["PLAN_REQUEST"] or bundle["identity"] != expected):
            parser.error("Parent plan does not match this build")
        rows = bundle["rows"]
        validate(rows, archived=True)
        reuse_tool = any(row["id"] == "sync-lint" and row["phase"] == "static" for row in rows)
        if phase := os.getenv("PLAN_PHASE"):
            rows = [row for row in rows if row["phase"] == phase]
        if exact := os.getenv("CHECK_ID"):
            if not phase:
                parser.error("A replay requires a pipeline phase")
            rows = [row for row in rows if row["id"] == exact]
            if not rows:
                parser.error(f"Check {exact} is absent from the archived {phase} plan")
        for row in rows:
            row["label"] = AGENT_POOL
    else:
        rows = plan(args.mode, report)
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
