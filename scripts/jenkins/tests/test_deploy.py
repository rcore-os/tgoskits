"""Contract for bootstrapping and refreshing existing Jenkins jobs in place."""
from contextlib import redirect_stdout
import io
import json
import re
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from xml.etree import ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import deploy


def configured(role):
    xml = ET.fromstring(deploy.definition(role))
    props = xml.find("properties")
    ET.SubElement(props, "jenkins.model.BuildDiscarderProperty").append(ET.fromstring("""
      <strategy class="hudson.tasks.LogRotator">
        <daysToKeep>14</daysToKeep><numToKeep>30</numToKeep>
        <artifactDaysToKeep>-1</artifactDaysToKeep><artifactNumToKeep>10</artifactNumToKeep>
      </strategy>"""))
    if role == "maintenance":
        ET.SubElement(props, "org.jenkinsci.plugins.workflow.job.properties.DisableConcurrentBuildsJobProperty")
    if role in ("maintenance", "ci"):
        permission = ET.SubElement(props, "hudson.plugins.copyartifact.CopyArtifactPermissionProperty")
        entries = ET.SubElement(permission, "projectNameList")
        if role == "maintenance":
            ET.SubElement(entries, "string").text = "../Common/tgoskits-ci"
        else:
            for path in deploy.PROJECTS.values():
                ET.SubElement(entries, "string").text = path.replace("TGOSKits/Common/", "").replace("TGOSKits/", "../")
    return xml


class DeployTest(unittest.TestCase):
    def test_pipeline_bootstrap_matches_deployment(self):
        root = deploy.ROOT / "jenkins/pipelines"
        main = (root / "pipeline.groovy").read_text()
        maintenance = (root / "system/maintenance.groovy").read_text()
        pool = "linux && (" + " || ".join(deploy.AGENTS) + ")"
        for script in (main, maintenance):
            self.assertIn(f"String agentPool = '{pool}'", script)
            self.assertNotRegex(script, r"(?:temporaryNode|auditNode)\('linux'")
        for role, cron in deploy.CRON.items():
            if role == "maintenance":
                self.assertIn(f"{cron} * * *", maintenance)
            else:
                self.assertIn(f"'tgoskits-{role}': '{cron} * * *'", main)
        for role in ("ci", "starry-apps", "workspace"):
            for name, (kind, choices) in deploy.parameters(role).items():
                if kind == "Choice":
                    self.assertIn(f"choice(name: '{name}', choices: {choices})", main)
                else:
                    self.assertIn(f"name: '{name}'", main)
        tree = (root / "jobs.groovy").read_text()
        projects = {f"TGOSKits/{folder}/tgoskits-{role}"
                    for folder, roles in re.findall(r"^    (\w+): \[(.+)\]", tree, re.M)
                    for role in re.findall(r"'([a-z-]+)'", roles)}
        self.assertEqual(projects, {*deploy.TEST_JOBS, deploy.MAINTENANCE})
        for phase, path in deploy.PROJECTS.items():
            relative = path.replace("TGOSKits/Common/", "").replace("TGOSKits/", "../")
            self.assertIn(f"'{relative}': '{phase}'", main)

    def test_preflight_artifacts_are_only_shared_with_controller(self):
        xml = configured("preflight")
        self.assertFalse(deploy.policies_match(xml, "preflight"))
        prop = ET.SubElement(xml.find("properties"), "hudson.plugins.copyartifact.CopyArtifactPermissionProperty")
        entry = ET.SubElement(ET.SubElement(prop, "projectNameList"), "string")
        entry.text = "tgoskits-ci"
        self.assertTrue(deploy.policies_match(xml, "preflight"))
        entry.text = "*"
        self.assertFalse(deploy.policies_match(xml, "preflight"))

    def test_failed_audit_stops_bootstrap_before_test_jobs(self):
        client = Mock()
        created = {}
        client.state.return_value = {"authenticated": True}
        client.config.side_effect = created.get
        client.create.side_effect = lambda path, xml: created.update({path: ET.fromstring(xml)})
        client.register.side_effect = ValueError("audit failed")
        with (patch.object(sys, "argv", ["deploy.py", "--deploy"]),
              patch.dict(deploy.os.environ, JENKINS_URL="http://localhost", JENKINS_USER="test",
                         JENKINS_API_TOKEN="test"),
              patch.object(deploy, "target_revision", return_value="a" * 40),
              patch.object(deploy, "Jenkins", return_value=client),
              patch.object(deploy, "preflight", return_value=([], [])),
              redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "audit failed")):
            deploy.main()
        self.assertEqual(set(created).intersection(deploy.JOBS.values()), {deploy.JOBS["maintenance"]})
        client.register.assert_called_once_with(deploy.JOBS["maintenance"], False, True)

    def test_update_existing_job_without_triggering_tests(self):
        job = deploy.JOBS["ci"]
        current = configured("ci")
        fields = ET.SubElement(current.find("properties"), "hudson.model.ParametersDefinitionProperty")
        definitions = ET.SubElement(fields, "parameterDefinitions")
        for name, (kind, values) in deploy.parameters("ci").items():
            element = ET.SubElement(definitions, "hudson.model." + kind + "ParameterDefinition")
            ET.SubElement(element, "name").text = name
            if kind == "Choice":
                choices = ET.SubElement(element, "choices")
                for value in values:
                    ET.SubElement(choices, "string").text = value
        prop = ET.SubElement(current.find("properties"),
                             "org.jenkinsci.plugins.workflow.job.properties.PipelineTriggersJobProperty")
        triggers = ET.SubElement(prop, "triggers")
        cron = ET.SubElement(triggers, "hudson.triggers.TimerTrigger")
        spec = ET.SubElement(cron, "spec")
        spec.text = deploy.schedule("ci", True)
        client = Mock()
        client.config.side_effect = lambda path: ET.fromstring(ET.tostring(current))
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=True), "unchanged")
        for parent in (triggers, current.find("triggers")):
            extra = ET.SubElement(parent, "hudson.triggers.SCMTrigger")
            with self.assertRaisesRegex(ValueError, "SCMTrigger"):
                deploy.sync(client, job, "ci", False, apply=True)
            client.register.assert_not_called()
            parent.remove(extra)
        duplicate = ET.fromstring(ET.tostring(definitions.find("*[name='TEST_SCOPE']")))
        duplicate.find("choices/string").text = "sg2002"
        definitions.insert(0, duplicate)
        with self.assertRaisesRegex(ValueError, "Duplicate.*TEST_SCOPE"):
            deploy.sync(client, job, "ci", True, apply=True)
        client.register.assert_not_called()
        definitions.remove(duplicate)
        marker = definitions.find("*[name='EXPECTED_SHA']")
        original = marker.tag
        for kind in ("hudson.model.BooleanParameterDefinition", "other.StringParameterDefinition"):
            with self.subTest(kind=kind):
                marker.tag = kind
                with self.assertRaisesRegex(ValueError, "EXPECTED_SHA"):
                    deploy.sync(client, job, "ci", True, apply=True)
                client.register.assert_not_called()
        marker.tag = original
        remote = current.find("definition/scm/userRemoteConfigs/*")
        name = ET.SubElement(remote, "name")
        refspec = ET.SubElement(remote, "refspec")
        all_heads = "+refs/heads/*:refs/remotes/origin/*"
        for remote_name, fetch in (("upstream", ""), ("origin", all_heads.replace("origin", "upstream")),
                                   ("origin", all_heads.replace("*", "jenkins-test"))):
            with self.subTest(remote=remote_name, refspec=fetch):
                name.text, refspec.text = remote_name, fetch
                with self.assertRaisesRegex(ValueError, "SCM"):
                    deploy.sync(client, job, "ci", True, apply=True)
        name.text, refspec.text = "origin", all_heads
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=True), "unchanged")
        client.register.assert_not_called()
        permission = current.find(".//projectNameList")
        extra = ET.SubElement(permission, "string")
        extra.text = "*"
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=False), "refresh")
        permission.remove(extra)
        rotation = current.find(".//artifactNumToKeep")
        rotation.text = "-1"
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=False), "refresh")
        rotation.text = "10"
        missing = definitions[-1]
        definitions.remove(missing)
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=False), "refresh")
        client.register.assert_not_called()
        client.register.side_effect = lambda *args: definitions.append(missing)
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=True), "refresh")
        client.register.assert_called_once_with(job, True, False)
        client.create.assert_not_called()
        spec.text = "0 1 * * *"
        client.register.side_effect = None
        with self.assertRaisesRegex(ValueError, "drift"):
            deploy.sync(client, job, "ci", True, apply=True)
        current.find("definition/scriptPath").text = "someone-else.groovy"
        with self.assertRaisesRegex(ValueError, "Unmanaged"):
            deploy.sync(client, job, "ci", True, apply=True)
        self.assertEqual(client.register.call_count, 2)

    def test_failed_registration_reports_nodes_without_accepting_unstable_build(self):
        client = deploy.Jenkins("http://localhost", "user", "test")
        job = deploy.JOBS["maintenance"]
        client.state = Mock(side_effect=[
            dict(inQueue=False, builds=[]), dict(executable=dict(number=8)),
            dict(queueId=14, building=False, result="UNSTABLE"),
        ])

        def request(path, *args, **kwargs):
            if args:
                return 201, b"", "/queue/item/14/"
            self.assertTrue(path.startswith(job + "8/artifact/health-"))
            node = path.rsplit("health-", 1)[1][:-5]
            if node == deploy.AGENTS[0]:
                raise TimeoutError("first node")
            return 200, json.dumps(dict(node=node, audit_sha="a" * 40, blockers=["disk full"], warnings=[])), ""

        client.request = request
        with patch.object(deploy.time, "sleep"), redirect_stdout(io.StringIO()) as log:
            with self.assertRaisesRegex(ValueError, "8/console"):
                client.register(job, False, True)
        self.assertIn(f"{deploy.AGENTS[0]}: TimeoutError", log.getvalue())
        self.assertIn(f"ERROR {deploy.AGENTS[-1]}: disk full", log.getvalue())
        with self.assertRaises(TimeoutError):
            deploy.audit_matches(client, job + "8/", "a" * 40)

    def test_recheck_interrupted_maintenance_without_recreating_job(self):
        job = deploy.JOBS["maintenance"]
        current = configured("maintenance")
        client = Mock()
        client.config.return_value = current
        client.state.return_value = dict(inQueue=False, lastBuild=dict(number=6, building=False, result="ABORTED"))
        revision = "a" * 40
        client.register.return_value = job + "7/"
        reports = {name: dict(node=name, audit_sha=revision, warnings=[], blockers=[], host_check=False, kvm_api=12,
                              standard_reference="ghcr.io/rcore-os/tgoskits-container:latest",
                              lvz_reference="ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest",
                              standard="sha256:" + "1" * 64, lvz="sha256:" + "2" * 64)
                   for name in deploy.AGENTS}
        for index, pool in enumerate(deploy.HOSTS.values()):
            for name in pool:
                reports[name]["docker_daemon"] = f"{index:012x}"
            reports[pool[0]].update(host_check=True, reference=revision,
                                    standard_qemu="QEMU emulator version 9", lvz_qemu="QEMU emulator version 9")

        def artifact(path, **kwargs):
            name = path.rsplit("health-", 1)[-1].removesuffix(".json")
            if path.startswith(job + "6/") or name not in reports:
                return 404, b"", ""
            self.assertTrue(path.startswith(job + "7/artifact/"))
            return 200, json.dumps(reports[name]).encode(), ""

        client.request.side_effect = artifact

        def sync(*, apply=False):
            return deploy.sync(client, job, "maintenance", False, apply=apply, revision=revision)

        self.assertEqual(sync(), "recheck")
        client.register.assert_not_called()
        client.register.side_effect = ValueError("audit failed")
        with self.assertRaisesRegex(ValueError, "audit failed"):
            sync(apply=True)
        client.register.side_effect = None
        self.assertEqual(sync(apply=True), "recheck")
        client.register.assert_called_with(job, False, True)
        client.create.assert_not_called()
        client.state.return_value["lastBuild"].update(result="SUCCESS")
        self.assertEqual(sync(), "recheck")
        build = client.state.return_value["lastBuild"]
        build["number"] = 7
        self.assertEqual(sync(), "recheck")
        now = int(deploy.time.time())
        with patch.object(deploy.time, "time", return_value=now):
            for age in (86400, -1, 7 * 86400):
                build["timestamp"] = (now - age) * 1000
                self.assertEqual(sync(), "recheck")
            build["timestamp"] = now * 1000
            self.assertEqual(sync(), "unchanged")
            self.assertIn("timestamp", client.state.call_args.args[1])
        last = deploy.AGENTS[-1]
        first = deploy.AGENTS[0]
        for change in (dict(host_check=False), dict(host_check=1), dict(reference="b" * 40)):
            with self.subTest(change=change), patch.dict(reports[first], change):
                self.assertEqual(sync(), "recheck")
        with patch.dict(reports[last], host_check=True, reference=revision):
            self.assertEqual(sync(), "recheck")
        with patch.dict(reports, {n: dict(r, lvz=r["standard"]) for n, r in reports.items()}):
            with self.subTest(alias=True):
                self.assertEqual(sync(), "recheck")
        for change in (dict(lvz_qemu=""), dict(standard_qemu=None), dict(git_pending=True)):
            with self.subTest(incomplete=change), patch.dict(reports[first], change):
                self.assertEqual(sync(), "recheck")
                with self.assertRaisesRegex(ValueError, "audit"):
                    sync(apply=True)
        for image in ("standard", "lvz"):
            field = image + "_reference"
            pinned = reports[first][field].removesuffix(":latest") + "@sha256:" + "e" * 64
            with patch.dict(reports[last], {field: pinned}), self.subTest(mixed=image):
                self.assertEqual(sync(), "recheck")
            with patch.dict(reports, {n: dict(r, **{field: pinned}) for n, r in reports.items()}):
                self.assertEqual(sync(), "unchanged")
            for value in (None, "bad", "sha256:" + "3" * 64):
                with self.subTest(image=image, value=value), patch.dict(reports[last], {image: value}):
                    self.assertEqual(sync(), "recheck")
                    with self.assertRaisesRegex(ValueError, "audit"):
                        sync(apply=True)
            with patch.dict(reports, {n: dict(r, **{image: "bad"}) for n, r in reports.items()}):
                self.assertEqual(sync(), "recheck")
        for version in (None, 11, "12"):
            with self.subTest(kvm_api=version), patch.dict(reports[last], kvm_api=version):
                self.assertEqual(sync(), "recheck")
        for daemon in (None, "", reports[first]["docker_daemon"]):
            with self.subTest(daemon=daemon), patch.dict(reports[last], docker_daemon=daemon):
                self.assertEqual(sync(), "recheck")
        with patch.dict(reports, {n: dict(r, docker_daemon="a" * 12) for n, r in reports.items()}):
            self.assertEqual(sync(), "recheck")
            with self.assertRaisesRegex(ValueError, "audit"):
                sync(apply=True)
        reports[last]["warnings"] = ["missing NixOS"]
        with redirect_stdout(io.StringIO()) as log:
            self.assertEqual(sync(), "unchanged")
        self.assertIn(f"WARNING {last}: missing NixOS", log.getvalue())
        reports[first]["blockers"] = ["Docker unavailable"]
        client.state.return_value["lastBuild"].update(result="UNSTABLE")
        with redirect_stdout(io.StringIO()) as log:
            self.assertEqual(sync(), "recheck")
        self.assertIn(f"ERROR {first}: Docker unavailable", log.getvalue())
        client.state.return_value["lastBuild"].update(result="SUCCESS")
        with redirect_stdout(io.StringIO()) as log:
            self.assertEqual(sync(), "recheck")
            with self.assertRaisesRegex(ValueError, "audit"):
                sync(apply=True)
        self.assertIn(f"ERROR {first}: Docker unavailable", log.getvalue())
        self.assertIn(f"WARNING {last}: missing NixOS", log.getvalue())
        for invalid in (None, "bad", [1]):
            reports[first]["blockers"] = invalid
            self.assertEqual(sync(), "recheck")
        reports[first]["blockers"] = []
        reports[last]["warnings"] = []
        reports[last]["audit_sha"] = "b" * 40
        self.assertEqual(sync(), "recheck")
        with self.assertRaisesRegex(ValueError, "audit_sha"):
            sync(apply=True)
        reports[last]["audit_sha"] = revision
        reports[last]["node"] = deploy.AGENTS[0]
        self.assertEqual(sync(), "recheck")
        del reports[last]
        self.assertEqual(sync(), "recheck")
        client.state.return_value["inQueue"] = True
        self.assertEqual(sync(), "busy")
        with self.assertRaisesRegex(ValueError, "already queued"):
            sync(apply=True)
        client.state.return_value["inQueue"] = False
        props = current.find("properties")
        permission = props.find("hudson.plugins.copyartifact.CopyArtifactPermissionProperty")
        permission.find("projectNameList/string").text = "*"
        self.assertEqual(sync(), "refresh")
        props.remove(permission)
        self.assertEqual(sync(), "refresh")

    def test_preflight_reports_unavailable_workers_and_plugins(self):
        nodes = [dict(displayName=f"qcls{host}-{slot:02}", assignedLabels=[dict(name="linux")],
                      offline=False, numExecutors=4) for host in (1, 2) for slot in range(1, 5)]
        client = Mock()
        plugins = []

        def state(path, fields):
            return {"/computer/": {"computer": nodes}, "/pluginManager/": {"plugins": plugins}}[path]

        client.state.side_effect = state
        nodes[0].update(offline=True)
        nodes[1].update(assignedLabels=[])
        nodes[2].update(numExecutors=1)
        blockers, warnings = deploy.preflight(client)
        self.assertIn("copyartifact", " ".join(blockers))
        errors = " ".join(warnings)
        for key in ("qcls1-01", "qcls1-02", "qcls1-03"):
            self.assertIn(key, errors)
        self.assertNotIn("qcls2-01", errors)
        plugins.extend(dict(shortName=name, active=True) for name in deploy.REQUIRED_PLUGINS)
        for node in nodes:
            node.update(offline=True)
        self.assertTrue(deploy.preflight(client)[0])
        nodes[1].update(offline=False)
        nodes[2].update(offline=False, numExecutors=0)
        nodes.append(dict(displayName="other", assignedLabels=[dict(name="linux")], offline=False, numExecutors=4))
        self.assertTrue(deploy.preflight(client)[0])
        nodes[2].update(numExecutors=1)
        blockers, warnings = deploy.preflight(client)
        self.assertFalse(blockers)
        self.assertTrue(warnings)
        self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        for node in nodes:
            node.update(offline=False, numExecutors=1, assignedLabels=[dict(name="linux")])
        self.assertFalse(deploy.preflight(client, maintenance=True)[0])
        with patch.dict(nodes[0], assignedLabels=[]):
            self.assertFalse(deploy.preflight(client)[0])
            self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        nodes[-2]["offline"] = True
        self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        nodes[-2]["offline"] = False
        for node in nodes:
            if node["displayName"].startswith("qcls2-"):
                node["assignedLabels"] = []
        self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        client.register.assert_not_called()
