"""Check routing before dispatch and the common Trigger contract."""

import json
from pathlib import Path
import subprocess
import sys
import textwrap
import unittest


class WorkflowTrigger(unittest.TestCase):
    def test_routing_and_dispatch(self):
        workflow = (Path(__file__).resolve().parents[2] / ".github/workflows/jenkins-ci.yml").read_text()
        self.assertNotIn("  gate:", workflow)
        self.assertNotIn("--route-push", workflow)
        self.assertNotIn("CI Configuration", workflow)
        self.assertNotIn("mirror", workflow)
        self.assertIn("branches: [main, dev]", workflow.split("  pull_request:")[0])
        route = workflow.split("  route:\n", 1)[1].split("  external:", 1)[0]
        trigger = workflow.split("  test:\n", 1)[1]
        for job in (route, trigger):
            self.assertIn("github.event_name == 'workflow_dispatch'", job)
            self.assertNotIn("github.event_name == 'push'", job)
        self.assertIn("needs: route", trigger)
        publish = workflow.split("  publish_images:\n", 1)[1].split("\n  test:", 1)[0]
        self.assertIn("uses: ./.github/workflows/container-publish.yml", publish)
        self.assertIn("github.event_name == 'push'", publish)
        self.assertIn("run: bash tools/ci/ci_resolve_since.sh", workflow)
        self.assertIn("since_ref: ${{ steps.since.outputs.since_ref }}", workflow)
        self.assertIn("TEST_BASE_SHA: ${{ needs.route.outputs.since_ref }}", trigger)
        for marker in ("Jenkins / On demand", "Webhook dispatch", "Direct dispatch",
                       "github_gate.py --trigger", "actions: read", "runs-on: ubuntu-latest",
                       "vars.JENKINS_WEBHOOK != 'true' && secrets.JENKINS_API_TOKEN"):
            self.assertIn(marker, trigger)
        self.assertIn("github.event.pull_request.head.repo.full_name != github.repository", workflow)
        workflow = (Path(__file__).resolve().parents[2] / ".github/workflows/jenkins-external-pr.yml").read_text()
        self.assertIn("    paths:", workflow)
        self.assertIn("tools/containers/**", workflow)
        self.assertIn("github.event.pull_request.base.sha", workflow)
        self.assertIn("inputs.external", workflow)
        step = workflow.split("- name: Validate route", 1)[1].split("\n  verify_base:", 1)[0]
        script = textwrap.dedent(step.split("run: |", 1)[1])

        def accepts(checks, images=None):
            env = dict(GITHUB_EVENT_NAME="pull_request", EXTERNAL="true", CHECKS=json.dumps(checks),
                       IMAGES=json.dumps(images if images is not None else dict(missing=[], derived=[])))
            return subprocess.run([sys.executable, "-c", script], env=env, capture_output=True).returncode == 0

        plan = dict(hosted=[{"id": "lint"}], portable=[{"id": "boot"}])
        self.assertTrue(accepts(plan))
        self.assertFalse(accepts(plan, {}))
        for key in plan:
            self.assertFalse(accepts(dict(plan, **{key: []})))
