"""Check or register only the six shared daily Jenkins jobs over HTTPS or SSH."""
import argparse
from contextlib import contextmanager
import os
import socket
import subprocess
import sys
import tempfile
from xml.etree import ElementTree as ET

import deploy


@contextmanager
def controller():
    if os.getenv("JENKINS_URL"):
        yield os.environ["JENKINS_URL"]
        return
    with tempfile.TemporaryDirectory() as directory:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        ssh = ["ssh", "-a", "-x", "-S", directory + "/master", "-oStrictHostKeyChecking=yes"]
        host = os.getenv("JENKINS_SSH_HOST")
        if not host or host.startswith("-"):
            raise ValueError("Set JENKINS_SSH_HOST or JENKINS_URL")
        env = {k: v for k, v in os.environ.items() if not k.startswith("JENKINS_")}
        subprocess.run(ssh + ["-M", "-fNT", "-oExitOnForwardFailure=yes", "-oControlPersist=no",
                              "-L", f"127.0.0.1:{port}:127.0.0.1:8080", host], check=True, env=env)
        try:
            yield f"http://127.0.0.1:{port}"
        finally:
            subprocess.run(ssh + ["-O", "exit", host], env=env, check=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--plan", action="store_true")
    mode.add_argument("--check", action="store_true", help="read-only check (default)")
    mode.add_argument("--apply", action="store_true", help="upgrade and register shared jobs")
    args = parser.parse_args()
    sys.argv = [sys.argv[0], "--shared", "--plan" if args.plan else "--deploy" if args.apply else "--check"]
    if args.plan:
        return deploy.main()
    with controller() as url:
        os.environ["JENKINS_URL"] = url
        return deploy.main()


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError, ET.ParseError) as error:
        raise SystemExit(str(error)) from error
