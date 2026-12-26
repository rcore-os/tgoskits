"""Contract for bootstrapping and refreshing existing Jenkins jobs in place."""
import json
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock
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
    def test_preflight_artifacts_are_only_shared_with_controller(self):
        xml = configured("preflight")
        self.assertFalse(deploy.policies_match(xml, "preflight"))
        prop = ET.SubElement(xml.find("properties"), "hudson.plugins.copyartifact.CopyArtifactPermissionProperty")
        entry = ET.SubElement(ET.SubElement(prop, "projectNameList"), "string")
        entry.text = "tgoskits-ci"
        self.assertTrue(deploy.policies_match(xml, "preflight"))
        entry.text = "*"
        self.assertFalse(deploy.policies_match(xml, "preflight"))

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
        cron = ET.SubElement(current.find("properties"), "hudson.triggers.TimerTrigger")
        spec = ET.SubElement(cron, "spec")
        spec.text = deploy.schedule("ci", True)
        client = Mock()
        client.config.side_effect = lambda path: ET.fromstring(ET.tostring(current))
        self.assertEqual(deploy.sync(client, job, "ci", True, apply=True), "unchanged")
        duplicate = ET.fromstring(ET.tostring(definitions.find("*[name='TEST_SCOPE']")))
        duplicate.find("choices/string").text = "sg2002"
        definitions.insert(0, duplicate)
        with self.assertRaisesRegex(ValueError, "Duplicate.*TEST_SCOPE"):
            deploy.sync(client, job, "ci", True, apply=True)
        client.register.assert_not_called()
        definitions.remove(duplicate)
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

    def test_recheck_interrupted_maintenance_without_recreating_job(self):
        job = deploy.JOBS["maintenance"]
        current = configured("maintenance")
        client = Mock()
        client.config.return_value = current
        client.state.return_value = dict(inQueue=False, lastBuild=dict(number=6, building=False, result="ABORTED"))
        revision = "a" * 40
        client.register.return_value = job + "7/"
        reports = {name: dict(node=name, audit_sha=revision) for name in deploy.AGENTS}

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
        client.state.return_value["lastBuild"]["number"] = 7
        self.assertEqual(sync(), "unchanged")
        last = deploy.AGENTS[-1]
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
        nodes[-2]["offline"] = True
        self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        nodes[-2]["offline"] = False
        for node in nodes:
            if node["displayName"].startswith("qcls2-"):
                node["assignedLabels"] = []
        self.assertTrue(deploy.preflight(client, maintenance=True)[0])
        client.register.assert_not_called()
