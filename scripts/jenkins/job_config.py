"""Construct and validate Jenkins job definitions without changing the controller."""

import base64
import hashlib
import io
import os
import posixpath
import re
import subprocess
import zipfile
from functools import lru_cache
from pathlib import Path
from xml.etree import ElementTree as ET

from planning.layout import MAINTENANCE, PROJECTS, TEST_JOBS, TEST_SCOPES, job_path

ROOT = Path(__file__).resolve().parents[2]
REPO = "https://github.com/rcore-os/tgoskits.git"
ATOM_REPO = "https://gitcode.com/rcore-os/tgoskits.git"
# Only SCM-backed system jobs and publication checks need a branch.
BRANCH = os.getenv("TGOSKITS_BRANCH") or subprocess.run(
    ["git", "branch", "--show-current"], cwd=ROOT, capture_output=True, text=True,
).stdout.strip()
if BRANCH and (not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_./-]*", BRANCH)
               or subprocess.run(["git", "check-ref-format", "refs/heads/" + BRANCH]).returncode):
    raise ValueError("Invalid TGOSKITS_BRANCH")
BOOTSTRAP = "scripts/jenkins/pipelines/bootstrap.groovy"
INLINE_CLASS = "org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition"
FOLDER = "com.cloudbees.hudson.plugins.folder.Folder"
ATOM_JOBS = {role: "TGOSKits/System/tgoskits-" + role for role in ("atomgit-dispatch", "atomgit-poll")}
SHARED = {"ci", *(path.split("tgoskits-")[-1] for path in PROJECTS.values())}
NIGHTLY = {"starry-apps", "axvisor-nightly", "benchmarks"}
INLINE = SHARED | NIGHTLY
JOBS = {path.split("tgoskits-")[-1]: job_path(path)
        for path in (MAINTENANCE, *TEST_JOBS)}
CRON = {"ci": "0 0", "starry-apps": "0 2", "axvisor-nightly": "20 3",
        "benchmarks": "40 5", "maintenance": "0 10"}


def parameters(role):
    if role == "maintenance":
        return {}
    string = ("String", [])
    result = dict(CI_REF=string)
    if role in SHARED:
        result.update(CI_SOURCE=("Choice", ["github", "atomgit"]),
                      TEST_SCOPE=("Choice", list(TEST_SCOPES)))
        if role != "ci":
            result.update(CHECK_ID=string, PARENT_BUILD=string)
    if role == "starry-apps":
        result.update(APPS=string, ARCHES=string, RUN_CLIPPY_ALL=("Boolean", []))
    return result


def schedule(role, enabled):
    if role == "atomgit-poll":
        return "TZ=Asia/Shanghai\nH/2 * * * *" if os.getenv("TGOSKITS_ATOMGIT_POLL") == "true" else ""
    return "TZ=Asia/Shanghai\n" + CRON[role] + " * * *" if enabled and role in CRON else ""


def set_inline(xml, script):
    entry = xml.find("definition")
    entry.clear()
    entry.set("class", INLINE_CLASS)
    ET.SubElement(entry, "script").text = script
    ET.SubElement(entry, "sandbox").text = "true"


def definition(role):
    xml = ET.fromstring(scm_definition(role))
    if role in INLINE:
        xml.find("description").text = "TGOSKits CI"
        set_inline(xml, (ROOT / BOOTSTRAP).read_text())
    return ET.tostring(xml, encoding="unicode")


def scm_definition(role):
    if not role:
        return f"<{FOLDER}><properties/></{FOLDER}>"
    repo = ATOM_REPO if role.startswith("atomgit-") else REPO
    script = "system/maintenance" if role == "maintenance" else "pipeline"
    if role in ATOM_JOBS:
        script = "system/atomgit"
    return f"""<flow-definition><description>TGOSKits CI {BRANCH}</description><properties/>
<definition class="org.jenkinsci.plugins.workflow.cps.CpsScmFlowDefinition">
<scm class="hudson.plugins.git.GitSCM"><configVersion>2</configVersion>
<userRemoteConfigs><hudson.plugins.git.UserRemoteConfig><url>{repo}</url></hudson.plugins.git.UserRemoteConfig></userRemoteConfigs>
<branches><hudson.plugins.git.BranchSpec><name>*/{BRANCH}</name></hudson.plugins.git.BranchSpec></branches>
<extensions/></scm><scriptPath>scripts/jenkins/pipelines/{script}.groovy</scriptPath>
<lightweight>true</lightweight></definition><triggers/><disabled>false</disabled></flow-definition>"""


def policies_match(xml, role):
    rotation = xml.find("./properties/jenkins.model.BuildDiscarderProperty/strategy")
    if (rotation is None or rotation.get("class") not in ("hudson.tasks.LogRotator", "logRotator")
            or rotation.findtext("daysToKeep") != "14" or rotation.findtext("numToKeep") != "30"
            or rotation.findtext("artifactDaysToKeep", "-1") != "-1"
            or rotation.findtext("artifactNumToKeep") != ("30" if role == "ci" else "10")
            or rotation.findtext("removeLastBuild", "false") != "false"):
        return False
    serial = xml.find("./properties/org.jenkinsci.plugins.workflow.job.properties.DisableConcurrentBuildsJobProperty")
    exclusive = role in ATOM_JOBS or role in NIGHTLY or role == "maintenance"
    if (serial is not None) != exclusive:
        return False
    abort = "true" if role == "atomgit-dispatch" else "false"
    if serial is not None and serial.findtext("abortPrevious", "false") != abort:
        return False
    permissions = xml.findall("./properties/hudson.plugins.copyartifact.CopyArtifactPermissionProperty")
    if role in ("preflight", "maintenance"):
        expected = ["../Common/tgoskits-ci" if role == "maintenance" else "tgoskits-ci"]
    elif role == "ci":
        expected = sorted(posixpath.relpath(project, "TGOSKits/Common") for project in PROJECTS.values())
    else:
        return not permissions
    return len(permissions) == 1 and sorted(
        n.text or "" for n in permissions[0].findall("./projectNameList/string")
    ) == expected


def inspect_scm(xml, role):
    expected = ET.fromstring(scm_definition(role))
    if xml.tag != expected.tag:
        raise ValueError("Unmanaged item type")
    if not role:
        return
    paths = ("definition/scriptPath", "definition/scm/userRemoteConfigs/*/url",
             "definition/scm/branches/*/name")
    if (xml.findtext("disabled") == "true"
            or any([n.text for n in xml.findall(key)] != [n.text for n in expected.findall(key)]
                   for key in paths)
            or any(xml.find(key) is None or xml.find(key).get("class") != expected.find(key).get("class")
                   for key in ("definition", "definition/scm"))):
        raise ValueError(f"Unmanaged SCM, script or disabled job: {role}")
    # Parameter refresh cannot change the SCM configuration.
    remotes = xml.findall("definition/scm/userRemoteConfigs/*")
    if len(remotes) != 1 or remotes[0].findtext("name", "").strip() not in ("", "origin"):
        raise ValueError(f"Expected a single SCM remote named origin: {role}")
    refspec = remotes[0].findtext("refspec", "").strip()
    if refspec and refspec.removeprefix("+") != "refs/heads/*:refs/remotes/origin/*":
        raise ValueError(f"Expected the default SCM refspec or +refs/heads/*:refs/remotes/origin/*: {role}")


def inspect_job(xml, role, enabled):
    if role not in INLINE:
        inspect_scm(xml, role)
        if not role:
            return False, False
    else:
        entry = xml.find("definition")
        if (xml.tag != "flow-definition" or xml.findtext("disabled") == "true" or entry is None
                or entry.get("class") != INLINE_CLASS or entry.findtext("sandbox") != "true"
                or entry.findtext("script", "").strip() != (ROOT / BOOTSTRAP).read_text().strip()):
            raise ValueError(f"Unmanaged bootstrap or disabled job: {role}")
    fields = {}
    defaults_ok = True
    for field in xml.findall("./properties/hudson.model.ParametersDefinitionProperty/parameterDefinitions/*"):
        name = field.findtext("name")
        if name in fields:
            raise ValueError(f"Duplicate Jenkins parameter {name} in {role}")
        # Registration must deliver the literal sentinel to the existing job.
        if name == "CI_REF" and field.tag != "hudson.model.StringParameterDefinition":
            raise ValueError(f"Expected a Jenkins string parameter for CI_REF in {role}")
        kind = field.tag.split(".")[-1].removesuffix("ParameterDefinition")
        fields[name] = kind, [item.text for item in field.findall("./choices//string")]
        if kind in ("String", "Boolean"):
            defaults_ok &= (field.findtext("defaultValue") or "") == ("false" if kind == "Boolean" else "")
    timers = []
    for trigger in xml.findall("./triggers/*") + xml.findall("./properties/*/triggers/*"):
        if trigger.tag != "hudson.triggers.TimerTrigger":
            raise ValueError(f"Unmanaged trigger {trigger.tag} in {role}. Review it before deployment.")
        timers.append(trigger.findtext("spec"))
    cron = schedule(role, enabled)
    drift = (fields != parameters(role) or not defaults_ok or timers != ([cron] if cron else [])
             or not policies_match(xml, role))
    if fields and "CI_REF" not in fields and "EXPECTED_SHA" not in fields:
        raise ValueError("Unexpected job parameters, cannot safely request registration")
    return drift, bool(fields)


@lru_cache(maxsize=1)
def bootstrap_history(root, branch):
    """Match only versions shipped on the checked-out first-parent history."""
    def git(*args):
        return subprocess.check_output(["git", "--no-replace-objects", *args],
                                       cwd=root, text=True, timeout=15)

    revisions = git("log", "--first-parent", "--no-renames", "--diff-filter=AM",
                    "--format=%H", "HEAD", "--", BOOTSTRAP)
    return frozenset(git("show", f"{sha}:{BOOTSTRAP}").replace("@CONTROL_BRANCH@", branch).strip()
                     for sha in revisions.splitlines())


# Squashing the two integration branches removes these published scripts from Git history.
PUBLISHED_BOOTSTRAPS = {
    "9e5b6733fbca012a1259e4bb1d35514ed1122591a111dc7605c720ca0fa6f258",  # repository event PR target
    "91f00adbbde97ca3b1b9543f2c83fdde86f37dd29a25f3ee940e758346c4c73f",  # 356cc2ede / 056bef996
    "02169634921c3a88fb17a0e4f19ba3741fc2e336c9bbfc9e42b499cfeb804d27",  # pre-Checks bootstrap
    "a4ba0fb812cbfaac50e29fb5becdd2390b367c2aa5bba47bbd3f0d585cc498a7",  # 106095564 / 333a19403
    "37b51f3d891556aaf28a3f188f90ca838d411d51d8105720376afffa218e0a9e",  # a29a81463
    "58691a23e75728956132bd58df74ecffe90736e3b0e9fb352a651db96badb215",  # 9115a3d0c
    "a0f9aa1764948b7c28e8ae6227097fb809c117621832f7f089331fdc95d251e7",  # 02b0a51a5
    "d67616c0c540542f3164926baa6a220848cc8ef87c0eac2bec2cc28a75713f87",  # 6ea0814e5
    "a25b41cfecca8fe4406efd242fb6a4f0d3fa94a719cce23da5d837f805b30b8f",  # d05839b06 / 4ec8b7036
    "a0eca62f194b578f7769f61cc6b46355c985b5e347b63cde2a56a9edf3021983",  # 1946ca98f / 3b75b560d
    "d11a874afc1b5c04581d365f2a1cb055225989f0d0fad83ed7ebda71a49bb47f",  # 4711eda4a / a6f686cd7
    "3978da24ca1bd767b27b7582a24f26ca63036fd5df53cd3848e438e537834b94",  # unified incremental selection
}


def inline_upgrade(xml, role):
    if role not in INLINE:
        return None
    scripts = xml.findall("definition/script")
    if len(xml.findall("definition")) != 1 or len(scripts) > 1:
        raise ValueError(f"Unmanaged bootstrap: {role}")
    script = scripts[0] if scripts else None
    target = (ROOT / BOOTSTRAP).read_text()
    current = (script.text or "").strip() if script is not None else ""
    if current == target.strip():
        return None
    before = ET.tostring(xml, encoding="utf-8")
    if b"********" in before:
        raise ValueError(f"Redacted job: {role}")
    updated = ET.fromstring(before)
    if script is None and role in NIGHTLY:
        inspect_scm(xml, role)
        if (xml.findall("definition/scm/extensions/*")
                or xml.findtext("definition/scm/userRemoteConfigs/*/credentialsId", "").strip()
                or xml.findtext("definition/lightweight") != "true"):
            raise ValueError(f"Unmanaged nightly SCM: {role}")
        set_inline(updated, target)
        return updated
    digest = hashlib.sha256(current.encode()).hexdigest()
    if not current or (digest not in PUBLISHED_BOOTSTRAPS and current not in bootstrap_history(ROOT, BRANCH)):
        raise ValueError(f"Unmanaged bootstrap: {role} (SHA-256 {digest}). Check local Git history and Jenkins customizations.")
    updated.find("definition/script").text = target
    return updated


def seed_registration(xml, role):
    # Jenkins ignores undeclared parameters on the first registration build.
    props = xml.find("properties")
    prop = props.find("hudson.model.ParametersDefinitionProperty")
    if prop is None:
        prop = ET.SubElement(props, "hudson.model.ParametersDefinitionProperty")
        ET.SubElement(prop, "parameterDefinitions")
    fields = prop.find("parameterDefinitions")
    if fields is None:
        raise ValueError(f"Missing parameter definitions: {role}")
    if fields.find("*[name='CI_REF']") is not None:
        return False
    field = ET.SubElement(fields, "hudson.model.StringParameterDefinition")
    ET.SubElement(field, "name").text = "CI_REF"
    ET.SubElement(field, "defaultValue")
    return True


HOOK_FIELDS = {
    "HOOK_BEFORE": "$.before", "HOOK_DEFAULT": "$.repository.default_branch",
    "HOOK_CHECK_NAME": "$.check_run.name",
    "HOOK_REF": "$.ref", "HOOK_AFTER": "$.after", "HOOK_PR": "$.pull_request.number",
    "HOOK_HEAD": "$.pull_request.head.sha", "HOOK_BASE": "$.pull_request.base.sha",
    "HOOK_PREVIOUS": "$.changes.base.ref.from", "HOOK_UPDATED": "$.pull_request.updated_at",
    "HOOK_TARGET": "$.pull_request.base.ref", "HOOK_FORK": "$.pull_request.head.repo.full_name",
    "HOOK_CHECK": "$.check_run.id", "HOOK_REQUEST": "$.check_run.external_id",
    "HOOK_SENDER": "$.sender.login", "HOOK_IDENTIFIER": "$.requested_action.identifier",
    "HOOK_FINISHED": "$.check_run.completed_at",
    "HOOK_REPO": "$.repository.full_name", "HOOK_ACTION": "$.action",
    "HOOK_NAME": "$.workflow_job.name", "HOOK_RUN": "$.workflow_job.run_id",
    "HOOK_ATTEMPT": "$.workflow_job.run_attempt", "HOOK_JOB": "$.workflow_job.id",
}
HOOK_FILTER = {
    "regexpFilterText": ("$HOOK_REPO|$HOOK_ACTION$HOOK_PREVIOUS|$HOOK_REF|$HOOK_AFTER|$HOOK_TARGET|$HOOK_FORK|"
                         "$HOOK_ATTEMPT|$HOOK_NAME|$HOOK_CHECK"),
    "regexpFilterExpression": (
        r"^rcore-os/tgoskits[|](?:"
        r"[|]refs/heads/(?:dev|main|jenkins-test|feat/ci-jenkins-qemu)[|](?!0{40})[a-f0-9]{40}[|]{5}|"
        r"(?:opened|synchronize|reopened|edited[^|]+)[|]{2}(?:[a-f0-9]{40})?[|](?:dev|main|jenkins-test|feat/ci-jenkins-qemu)"
        r"[|]rcore-os/tgoskits[|]{3}|"
        r"in_progress[|]{5}(?:[1-9][0-9]*[|]Jenkins / On demand|"
        r"(?:[2-9]|[1-9][0-9]+)[|]Verify Preflight)[|]|"
        r"(?:requested_action|rerequested)[|]{7}[1-9][0-9]*)$"),
    "tokenCredentialId": "tgoskits-hook-token",
}
WEBHOOK_TEMPLATE = "scripts/jenkins/pipelines/system/webhook.groovy"
TRIGGER_PROPERTY = "org.jenkinsci.plugins.workflow.job.properties.PipelineTriggersJobProperty"


def webhook_script():
    """Build a deterministic zip application from the reviewed dispatcher only."""
    base = ROOT / "scripts/jenkins"
    files = ("github/dispatch.py", "github/repository.py", "github/check_replay.py",
             "github/github_api.py", "github/check_state.py", "github/jenkins_client.py",
             "github/github_bridge.py", "planning/layout.py", "reports/build_report.py")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for name in ("planning", "reports"):
            archive.writestr(zipfile.ZipInfo(name + "/__init__.py"), b"")
        for path in files:
            name = "__main__.py" if path == "github/dispatch.py" else path.removeprefix("github/")
            source = (base / path).read_bytes()
            compile(source, path, "exec")
            archive.writestr(zipfile.ZipInfo(name), source, compress_type=zipfile.ZIP_DEFLATED)
    payload = base64.b64encode(buf.getvalue()).decode("ascii")
    template = (ROOT / WEBHOOK_TEMPLATE).read_text()
    if len(payload) >= 65535:
        raise ValueError("Oversized webhook application")
    fields = ", ".join(f"[key: {key!r}, value: {value!r}]" for key, value in HOOK_FIELDS.items())
    filters = ", ".join(f"{key}: {value!r}" for key, value in HOOK_FILTER.items())
    renderer = base64.b64encode((base / "pipelines/common/checks.groovy").read_bytes()).decode("ascii")
    for marker, value in (("@CHECK_RENDERER@", renderer), ("@DISPATCH_ZIP@", payload), ("@HOOK_FIELDS@", fields), ("@HOOK_FILTER@", filters)):
        if template.count(marker) != 1:
            raise ValueError("Invalid webhook template: " + marker)
        template = template.replace(marker, value)
    return template


def trigger_matches(trigger):
    variables = trigger.findall("genericVariables/*")
    if any(v.findtext("expressionType", "JSONPath") != "JSONPath"
           or v.findtext("regexpFilter") or v.findtext("defaultValue") for v in variables):
        return False
    fields = [(v.findtext("key"), v.findtext("value")) for v in variables]
    return (trigger.findtext("silentResponse") == "true"
            and len(fields) == len(HOOK_FIELDS) and dict(fields) == HOOK_FIELDS
            and all(trigger.findtext(k) == v for k, v in HOOK_FILTER.items()))


def webhook_state(xml, script):
    if xml is None:
        return "create"
    entry = xml.find("definition")
    triggers = xml.findall(".//triggers/*")
    if (xml.tag != "flow-definition" or len(xml.findall("definition")) != 1
            or xml.findtext("disabled", "false") != "false" or xml.findall(".//parameterDefinitions/*")
            or b"********" in ET.tostring(xml)):
        raise ValueError("Unmanaged webhook job: check job type, disabled state, parameters and masked configuration")
    if any(t.tag != "org.jenkinsci.plugins.gwt.GenericTrigger" or t.findtext("token")
           or t.findtext("tokenCredentialId") != HOOK_FILTER["tokenCredentialId"]
           or any(t.findtext(k) == "true" for k in ("printPostContent", "printContributedVariables"))
           for t in triggers):
        raise ValueError("Unmanaged webhook trigger: check trigger type, credential reference and logging")
    if len(triggers) > 1:
        # Only collapse identical sibling properties installed by the dispatcher.
        groups = xml.findall("properties/" + TRIGGER_PROPERTY)
        if (len(xml.findall("properties")) != 1 or len(groups) != len(triggers)
                or any(len(g) != 1 or len(g.findall("triggers/*")) != 1 for g in groups)
                or not trigger_matches(triggers[0])
                or len({ET.tostring(g).rstrip() for g in groups}) != 1):
            raise ValueError(f"Unmanaged webhook triggers: {len(triggers)} entries are not identical managed properties")
    old = entry.findtext("script", "")
    if entry.get("class") == INLINE_CLASS and entry.findtext("sandbox") == "true":
        header, _, body = old.partition("\n")
        digest = hashlib.sha256(body.encode()).hexdigest()
        if re.fullmatch(r"// TGOSKits webhook [0-9a-f]{40} " + digest, header):
            if body == script and len(triggers) <= 1:
                return "unchanged" if triggers and trigger_matches(triggers[0]) else "refresh"
            return "upgrade"
    # Older installations may have kept a pre-created job's empty description.
    branches = [e.text for e in entry.findall("scm/branches/*/name")]
    description = xml.findtext("description", "")
    managed = len(branches) == 1 and re.fullmatch("[0-9a-f]{40}", branches[0] or "") and (
        description == "TGOSKits GitHub workflow_job dispatcher " + branches[0]
        or (not description and triggers and trigger_matches(triggers[0])))

    if (entry.get("class") == "org.jenkinsci.plugins.workflow.cps.CpsScmFlowDefinition"
            and entry.findtext("scriptPath") == WEBHOOK_TEMPLATE
            and entry.findtext("lightweight", "false") == "false"
            and entry.find("scm[@class='hudson.plugins.git.GitSCM']") is not None
            and not entry.findall("scm/extensions/*")
            and [e.text for e in entry.findall("scm/userRemoteConfigs/*/url")] == [REPO]
            and managed):
        return "upgrade"
    raise ValueError("Unmanaged webhook definition")


def webhook_definition(xml, revision, script):
    if xml is None:
        xml = ET.fromstring("<flow-definition><description>TGOSKits webhook</description>"
                            "<properties/><definition/><disabled>false</disabled></flow-definition>")
    elif xml.findtext("description", "").startswith("TGOSKits GitHub workflow_job dispatcher "):
        xml.find("description").text = "TGOSKits webhook"
    if len(xml.findall(".//triggers/*")) > 1:
        props = xml.find("properties")
        for duplicate in props.findall(TRIGGER_PROPERTY)[1:]:
            props.remove(duplicate)
    digest = hashlib.sha256(script.encode()).hexdigest()
    set_inline(xml, f"// TGOSKits webhook {revision} {digest}\n{script}")
    return xml
