"""Inspect or reconcile TGOSKits Pipeline jobs without replacing existing jobs."""

import argparse
import base64
import getpass
import hashlib
import http.client
import json
import os
import re
import subprocess
import time
from urllib.parse import urlencode, urlsplit
from xml.etree import ElementTree as ET

from job_config import (
    ATOM_JOBS, ATOM_REPO, BRANCH, INLINE, JOBS, REPO, ROOT, SHARED,
    # Also exposed for read-only job inspection scripts.
    HOOK_FILTER as HOOK_FILTER, INLINE_CLASS as INLINE_CLASS,
    scm_definition as scm_definition, trigger_matches as trigger_matches,
    definition, inline_upgrade, inspect_job, parameters, schedule, seed_registration,
    webhook_definition, webhook_script, webhook_state,
)
from planning.layout import (AGENTS, EXECUTORS_PER_AGENT, HOSTS, IMAGE_REPOS, WEBHOOK_PROJECT,
                             job_path, valid_image_reference)

BASE = job_path("TGOSKits")
WEBHOOK = job_path(WEBHOOK_PROJECT)

REGISTER = "register:"
COMMON_PLUGINS = {
    "credentials-binding", "github-branch-source", "http_request", "pipeline-utility-steps",
    "cloudbees-folder", "pipeline-build-step", "workflow-basic-steps", "workflow-cps",
    "workflow-durable-task-step", "workflow-job", "workflow-multibranch",
}
WEBHOOK_PLUGINS = COMMON_PLUGINS | {"generic-webhook-trigger", "lockable-resources"}
REQUIRED_PLUGINS = COMMON_PLUGINS | {
    "copyartifact", "git", "junit", "pipeline-stage-step", "workflow-scm-step",
}


def preflight(client, *, maintenance=False, webhook=False, webhook_only=False):
    plugins = client.state("/pluginManager/", "plugins[shortName,active]")["plugins"]
    required = set() if webhook_only else REQUIRED_PLUGINS
    if webhook or webhook_only:
        required = required | WEBHOOK_PLUGINS
    missing = required - {p["shortName"] for p in plugins if p.get("active") is True}
    blockers = ["Missing or inactive plugins: " + ", ".join(sorted(missing))] if missing else []
    if webhook_only:
        return blockers, []
    warnings = []
    fields = "computer[displayName,offline,numExecutors,assignedLabels[name]]"
    nodes = {item["displayName"]: item for item in client.state("/computer/", fields)["computer"]}
    unavailable = blockers if maintenance else warnings
    available = set()
    for name in AGENTS:
        node = nodes.get(name)
        if not node:
            unavailable.append(f"{name}: agent missing")
            continue
        online = node.get("offline") is False
        linux = any(label["name"] == "linux" for label in node.get("assignedLabels", []))
        executors = node.get("numExecutors")
        if not online:
            unavailable.append(f"{name}: offline")
        if not linux:
            unavailable.append(f"{name}: missing linux label")
        if type(executors) is not int or executors < 1:
            unavailable.append(f"{name}: no usable executors")
        elif online and linux:
            available.add(name)
        if executors != EXECUTORS_PER_AGENT:
            warnings.append(f"{name}: expected {EXECUTORS_PER_AGENT} executors, found {executors}")
    if not maintenance and not available:
        blockers.append("No configured linux agent is online with at least one executor")
    return blockers, warnings


def audit_matches(client, build, revision):
    """Read the reports of one concrete build, never a moving lastBuild alias."""
    # A failed registration can request diagnostics without verifying a revision.
    valid = revision is not None
    missing = []
    host_checks = set()
    daemons = {}
    images = {}
    for node in AGENTS:
        path = f"{build}artifact/health-{node}.json"
        try:
            code, data, _ = client.request(path, statuses=(200, 404))
        except (OSError, ValueError, http.client.HTTPException) as exc:
            if revision is not None:
                raise
            print(f"Audit report unavailable for {node}: {type(exc).__name__}")
            continue
        if code == 404:
            missing.append(node)
            continue
        try:
            report = json.loads(data)
        except ValueError:
            print("Invalid audit report", path)
            valid = False
            continue
        if not isinstance(report, dict) or report.get("node") != node:
            print(f"Audit report {path} does not confirm {node} at {revision}")
            valid = False
            continue
        if revision is not None:
            if report.get("audit_sha") != revision:
                print(f"Stale audit {build} does not confirm {revision}. A fresh audit is required.")
                return False
            if report.get("git_pending", False) is not False:
                print(f"Unfinished Git maintenance in audit report {path}")
                valid = False
            if type(report.get("kvm_api")) is not int or report["kvm_api"] != 12:
                print(f"Missing or invalid KVM API version in audit report {path}")
                valid = False
            if report.get("standard") == report.get("lvz"):
                print(f"Standard and LVZ images resolve to the same ID in {path}")
                valid = False
            for key, repository in IMAGE_REPOS.items():
                ref = report.get(key + "_reference")
                if not valid_image_reference(repository, ref):
                    print(f"Invalid {key} image reference in audit report {path}")
                    valid = False
                image = report.get(key)
                if not isinstance(image, str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", image):
                    print(f"Invalid {key} image ID in audit report {path}")
                    valid = False
                elif key not in images:
                    images[key] = ((ref, image), node)
                elif images[key][0] != (ref, image):
                    print(f"Different {key} images or references on {images[key][1]} and {node}")
                    valid = False
            daemon = report.get("docker_daemon")
            if isinstance(daemon, str) and re.fullmatch(r"[0-9a-f]{12}", daemon):
                daemons[node] = daemon
            else:
                print(f"Invalid Docker daemon identifier in audit report {path}")
                valid = False
            if type(report.get("host_check")) is not bool:
                print(f"Invalid host_check in audit report {path}")
                valid = False
            elif report["host_check"]:
                host_checks.add(node)
                for key in IMAGE_REPOS:
                    version = report.get(key + "_qemu")
                    if not isinstance(version, str) or not version.strip():
                        print(f"Missing {key} QEMU probe in {path}")
                        valid = False
                if report.get("reference") != revision:
                    print(f"Git reference on {node} does not confirm {revision}")
                    valid = False
        for field, level in (("blockers", "ERROR"), ("warnings", "WARNING")):
            issues = report.get(field)
            if not isinstance(issues, list) or not all(isinstance(item, str) for item in issues):
                print(f"Invalid {field} in audit report {path}")
                valid = False
                continue
            for issue in issues:
                print(f"{level} {node}: {issue}")
            if field == "blockers" and issues:
                valid = False
    if missing:
        print(f"Missing audit reports for {build}: {', '.join(missing)}")
    if revision is not None:
        owners = {}
        for host, pool in HOSTS.items():
            ids = {daemons[node] for node in pool if node in daemons}
            if len(ids) > 1:
                print(f"{host}: agents use different Docker daemons")
                valid = False
            for daemon in ids:
                if daemon in owners:
                    print(f"{host} and {owners[daemon]} share a Docker daemon")
                    valid = False
                owners[daemon] = host
            count = len(host_checks.intersection(pool))
            if count != 1:
                print(f"{host}: expected one host audit, found {count}")
                valid = False
    return valid and not missing


def sync_webhook(client, revision, *, apply):
    script = webhook_script()
    xml = client.config(WEBHOOK)
    action = webhook_state(xml, script)
    if not apply or action == "unchanged":
        return action
    if not re.fullmatch("[0-9a-f]{40}", revision):
        raise ValueError("Invalid webhook deployment revision")
    if xml is not None:
        verify_upgrade(client, WEBHOOK, xml)
    if action != "refresh":
        xml = webhook_definition(xml, revision, script)
        if action == "create":
            client.create(WEBHOOK, ET.tostring(xml, encoding="unicode"))
        else:
            client.request(WEBHOOK + "config.xml", ET.tostring(xml, encoding="utf-8"), xml=True)
    client.register(WEBHOOK, False, False)
    if webhook_state(client.config(WEBHOOK), script) != "unchanged":
        raise ValueError("Cannot verify webhook registration")
    return action


def job_busy(client, path, *, wait=False):
    # Webhook deliveries can start during a long host audit. Never stop a live delivery.
    deadline = time.monotonic() + 900 if wait and path == WEBHOOK else None
    last = None
    while True:
        state = client.state(path, "inQueue,builds[number,building]")
        active = [build.get("number") for build in state["builds"] if build["building"]]
        if not state["inQueue"] and not active:
            return False
        if deadline is None or time.monotonic() >= deadline:
            return True
        if last != (state["inQueue"], active):
            last = state["inQueue"], active
            print(f"Waiting for Webhook: queued={last[0]}, running={active}", flush=True)
        time.sleep(10)


def verify_upgrade(client, path, original):
    """Recheck the exact configuration after any wait and before replacing it."""
    if job_busy(client, path, wait=path == WEBHOOK):
        hint = ". Retry with --deploy --webhook when idle." if path == WEBHOOK else ""
        raise ValueError("Job busy: " + path + hint)
    latest = client.config(path)
    if latest is None or ET.tostring(latest) != ET.tostring(original):
        raise ValueError("Webhook changed during upgrade" if path == WEBHOOK else "Job changed during upgrade: " + path)


def sync(client, path, role, enabled, *, apply, revision=None):
    if role == "webhook":
        return sync_webhook(client, revision, apply=apply)
    if role == "maintenance" and not re.fullmatch("[0-9a-f]{40}", revision or ""):
        raise ValueError("Missing or invalid target audit revision")
    xml = client.config(path)
    create = xml is None
    if create:
        if not apply:
            return "create"
        client.create(path, definition(role))
        xml = client.config(path)
        if xml is None:
            raise ValueError("Created item unavailable: " + path)
    upgrade = inline_upgrade(xml, role)
    drift, registered = inspect_job(xml if upgrade is None else upgrade, role, enabled)
    if role and role != "maintenance" and revision and drift:
        candidate = upgrade if upgrade is not None else ET.fromstring(ET.tostring(xml))
        if seed_registration(candidate, role):
            if b"********" in ET.tostring(candidate):
                raise ValueError(f"Redacted job: {role}")
            upgrade = candidate
    if upgrade is not None:
        if apply:
            verify_upgrade(client, path, xml)
            client.request(path + "config.xml", ET.tostring(upgrade, encoding="utf-8"), xml=True)
            current = client.config(path)
            if current is None:
                raise ValueError("Cannot verify updated job: " + path)
            drift, registered = inspect_job(current, role, enabled)
        if not apply or not drift:
            return "upgrade"
    action = "create" if create else "refresh" if drift else "unchanged"
    if role == "maintenance" and not create:
        state = client.state(path, "inQueue,lastBuild[number,building,result,timestamp]")
        last = state.get("lastBuild") or {}
        if state["inQueue"] or last.get("building"):
            if apply:
                raise ValueError("Maintenance already queued or running")
            return "busy"
        number = last.get("number")
        if action == "unchanged":
            build = f"{path}{number}/" if type(number) is int and number > 0 else None
            timestamp = last.get("timestamp")
            fresh = type(timestamp) is int and 0 <= int(time.time() * 1000) - timestamp < 86_400_000
            if not build or last.get("result") != "SUCCESS" or not fresh:
                action = "recheck"
                if build and not apply and last.get("result") in ("UNSTABLE", "FAILURE"):
                    print(f"Previous maintenance build {build} finished {last['result']}")
                    audit_matches(client, build, None)
            elif not audit_matches(client, build, revision):
                action = "recheck"
    if apply and role and action != "unchanged":
        if role in INLINE and revision:
            build = client.register(path, registered, False, control=revision)
        else:
            build = client.register(path, registered, role == "maintenance")
        if role == "maintenance" and not audit_matches(client, build, revision):
            raise ValueError(f"Cannot confirm clean audit for audit_sha={revision} at {build}. Check reports and branch head.")
        current = client.config(path)
        if current is None or inspect_job(current, role, enabled)[0]:
            raise ValueError(f"Configuration drift after refresh: {path}. Check job properties, TGOSKITS_SCHEDULES and TGOSKITS_ATOMGIT_POLL.")
    return action


class Jenkins:
    def __init__(self, url, user, token):
        self.url = urlsplit(url.rstrip("/"))
        if (not self.url.hostname or self.url.username is not None or self.url.query or self.url.fragment
                or not (self.url.scheme == "https" or self.url.scheme == "http"
                        and self.url.hostname in ("127.0.0.1", "::1", "localhost"))):
            raise ValueError("Use HTTPS or a loopback Jenkins tunnel")
        self.auth = "Basic " + base64.b64encode(f"{user}:{token}".encode()).decode()

    def request(self, path, data=None, *, statuses=(200,), xml=False):
        cls = http.client.HTTPSConnection if self.url.scheme == "https" else http.client.HTTPConnection
        content = "application/xml" if xml else "application/x-www-form-urlencoded"
        # A lost POST response can still mean Jenkins accepted the change.
        attempts = 3 if data is None else 1
        for attempt in range(attempts):
            if attempt:
                time.sleep(2 ** attempt)
            conn = cls(self.url.hostname, self.url.port, timeout=15)
            try:
                conn.request("GET" if data is None else "POST", self.url.path + path, data,
                             {"Authorization": self.auth, "Content-Type": content})
                result = conn.getresponse()
                if result.status in statuses:
                    return result.status, result.read(), result.getheader("Location", "")
                if attempt + 1 == attempts or result.status not in (408, 429, 500, 502, 503, 504):
                    raise ValueError(f"{path}: HTTP {result.status}")
            except (OSError, http.client.HTTPException):
                if attempt + 1 == attempts:
                    raise
            finally:
                conn.close()

    def state(self, path, tree):
        return json.loads(self.request(path + "api/json?" + urlencode({"tree": tree}))[1])

    def config(self, path):
        code, data, _ = self.request(path + "config.xml", statuses=(200, 404))
        return ET.fromstring(data) if code == 200 else None

    def create(self, path, text):
        parent, name = path.rstrip("/").rsplit("job/", 1)
        self.request(parent + "createItem?name=" + name, text.encode(), statuses=(200, 201, 302), xml=True)

    def register(self, path, registered, maintenance, *, control=None):
        if job_busy(self, path, wait=True):
            raise ValueError("Job busy: " + path)
        # A queued delivery can delay registration long enough for the script to change.
        if path == WEBHOOK and webhook_state(self.config(path), webhook_script()) not in ("refresh", "unchanged"):
            raise ValueError("Cannot verify deployed webhook script")
        endpoint = "buildWithParameters" if registered else "build"
        if control and not registered:
            raise ValueError("Missing registration parameters: " + path)
        fields = {"CI_REF": REGISTER + (control or "")} if registered else {}
        data = urlencode(fields)
        location = self.request(path + endpoint + "?delay=0sec", data, statuses=(201,))[2]
        match = re.fullmatch(re.escape(self.url.path) + r"/queue/item/([0-9]+)/?", urlsplit(location).path)
        if not match:
            raise ValueError("Cannot verify registration queue item")
        queue = int(match[1])
        build = None
        # Manual audit: 10 min fetch, 65 min parallel host prep, 10 min probes, 5 min queue margin.
        deadline = time.monotonic() + (90 * 60 if maintenance else 1300)
        while time.monotonic() < deadline:
            time.sleep(10 if maintenance and build else 2)
            if build is None:
                item = self.state(f"/queue/item/{queue}/", "cancelled,executable[number]")
                if item.get("cancelled"):
                    raise ValueError("Registration cancelled")
                if not item.get("executable"):
                    continue
                build = path + str(int(item["executable"]["number"])) + "/"
                if maintenance:
                    print(f"Waiting for maintenance {self.url.geturl()}{build}console", flush=True)
            status = self.state(build, "queueId,building,result")
            if status["queueId"] != queue:
                raise ValueError("Unrelated registration build")
            if status["building"] or not status.get("result"):
                continue
            if status["result"] != ("SUCCESS" if maintenance or path == WEBHOOK else "NOT_BUILT"):
                if maintenance:
                    audit_matches(self, build, None)
                raise ValueError("Check " + build + "console")
            return build
        raise ValueError(f"Registration unconfirmed for queue {queue}, inspect Jenkins before retrying")


def target_revision(*, deploy, repo=REPO):
    def git(*args):
        env = {k: v for k, v in os.environ.items() if not k.startswith("JENKINS_")}
        return subprocess.check_output(["git", *args], cwd=ROOT, text=True, env=env, timeout=60).strip()
    if not BRANCH:
        raise ValueError("Check out a deployment branch or set TGOSKITS_BRANCH")
    if deploy:
        current = git("branch", "--show-current")
        if current != BRANCH:
            raise ValueError(f"当前分支为 {current or 'detached HEAD'}，请切换到部署分支 {BRANCH}")
        if git("status", "--porcelain", "--", "scripts/jenkins"):
            raise ValueError(f"scripts/jenkins/ 有未提交的改动，请先提交并推送到 {BRANCH} 再部署")
    ref = "refs/heads/" + BRANCH
    remote = git("ls-remote", repo, ref).split()
    if len(remote) != 2 or remote[1] != ref or not re.fullmatch("[0-9a-f]{40}", remote[0]):
        raise ValueError("Cannot determine published revision of " + BRANCH)
    if deploy and remote[0] != (head := git("rev-parse", "HEAD")):
        raise ValueError(f"{BRANCH} 本地提交 {head[:12]} 与远端提交 {remote[0][:12]} 不一致，请同步后再部署")
    if not deploy:
        try:
            changed = git("diff", "--name-only", remote[0], "--", "scripts/jenkins")
        except subprocess.CalledProcessError as exc:
            raise ValueError(f"无法核对远端 scripts/jenkins，请先获取 {BRANCH} 的最新提交") from exc
        if changed or git("status", "--porcelain", "--", "scripts/jenkins"):
            raise ValueError(f"本地 scripts/jenkins 与已发布的 {BRANCH} 不一致，无法核验部署")
    return remote[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="read remote configuration only")
    mode.add_argument("--deploy", action="store_true", help="apply and verify changes")
    mode.add_argument("--plan", action="store_true", help="offline preview (default)")
    parser.add_argument("--schedules", choices=("on", "off"), default="on" if
                        os.getenv("TGOSKITS_SCHEDULES") == "true" else "off")
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--shared", action="store_true", help="manage only the six shared daily jobs")
    scope.add_argument("--atomgit", action="store_true", help="manage only the AtomGit poller and dispatcher")
    scope.add_argument("--webhook", action="store_true", help="manage only the shared GitHub dispatcher")
    args = parser.parse_args()
    jobs = {role: path for role, path in JOBS.items() if not args.shared or role in SHARED}
    if args.atomgit:
        jobs = {role: job_path(project) for role, project in ATOM_JOBS.items()}
    if args.webhook:
        jobs = {"webhook": WEBHOOK}
    enabled = args.schedules == "on"
    items = {BASE: None, **{path.rsplit("job/", 1)[0]: None for path in jobs.values()},
             **{path: role for role, path in jobs.items()}}
    if not (args.deploy or args.check):
        print("System jobs branch:", BRANCH)
        for path, role in items.items():
            if role == "webhook":
                print(path, "inline", hashlib.sha256(webhook_script().encode()).hexdigest())
            else:
                print(path, ", ".join(parameters(role)) if role else "", schedule(role, enabled) if role else "")
        return
    revision = target_revision(deploy=args.deploy, repo=ATOM_REPO if args.atomgit else REPO)
    print(f"Target {BRANCH} revision: {revision}")
    url = os.getenv("JENKINS_URL")
    if not url:
        raise ValueError("Set JENKINS_URL to an HTTPS controller or an active loopback SSH tunnel")
    user = os.getenv("JENKINS_USER") or input("Jenkins 用户名 ")
    token = os.getenv("JENKINS_API_TOKEN") or getpass.getpass("Jenkins API token ")
    if not user or not token:
        raise ValueError("Missing Jenkins credentials")
    client = Jenkins(url, user, token)
    if not client.state("/whoAmI/", "authenticated,anonymous").get("authenticated"):
        raise ValueError("Jenkins authentication failed")
    if args.atomgit and os.getenv("TGOSKITS_ATOMGIT_POLL") == "true":
        for role in sorted(SHARED):
            xml = client.config(JOBS[role])
            if (xml is None
                    or inspect_job(xml, role, bool(xml.findall(".//hudson.triggers.TimerTrigger")))[0]):
                raise ValueError(f"Deploy shared pipeline before enabling AtomGit: {role}")
    if not (args.shared or args.atomgit or args.webhook) and client.config(WEBHOOK) is not None:
        items[WEBHOOK] = "webhook"
    pending = []
    existing = {}
    audit_action = "unchanged"
    for path, role in items.items():
        action = sync(client, path, role, enabled, apply=False, revision=revision)
        print(action, path)
        if role and action != "create":
            existing[path] = action
        if action != "unchanged":
            pending.append((path, role))
        if role == "maintenance":
            audit_action = action
    blockers, warnings = preflight(client, webhook=WEBHOOK in items, webhook_only=args.webhook,
                                   maintenance=audit_action in ("create", "refresh", "recheck"))
    upgrading = "upgrade" in existing.values()
    for path, action in existing.items():
        wait = args.deploy and not blockers and action in ("upgrade", "refresh")
        if (upgrading or action == "refresh") and job_busy(client, path, wait=wait):
            blockers.append("Job busy: " + path)
    if args.webhook and not blockers:
        print("Webhook plugins active.")
    elif not blockers and not warnings:
        print(f"Required plugins active. {len(AGENTS)} linux agents online, {EXECUTORS_PER_AGENT * len(AGENTS)} executors.")
    for warning in warnings:
        print("WARNING", warning)
    if audit_action == "busy":
        blockers.append("Maintenance busy")
    if blockers:
        for problem in blockers:
            print("ERROR", problem)
        raise SystemExit(2)
    if args.deploy:
        for path, role in pending:
            print(sync(client, path, role, enabled, apply=True, revision=revision), path, "verified", flush=True)
    elif pending or warnings:
        raise SystemExit(2)


if __name__ == "__main__":
    try:
        main()
    except (OSError, KeyError, ET.ParseError, ValueError, subprocess.SubprocessError, http.client.HTTPException) as exc:
        raise SystemExit(str(exc)) from exc
