"""Launch a CI check in a disposable container on the local agent."""

from contextlib import ExitStack, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "cache"))
from cargo_cache import compiler_cache, downloads, npm_downloads
from input_cache import IMAGE_CONFIG, SOCKET, build_inputs, checked_images, encode, mount_inputs
from git_reference import object_mount


@contextmanager
def image_registry(sock=SOCKET):
    """Bridge the host's immutable catalog and its verified downloads to axbuild."""
    config = Path.cwd() / IMAGE_CONFIG
    if os.getenv("CI_EVENT") == "pull_request" or config.exists() or not sock.is_socket():
        yield
        return
    if config.resolve() != config:
        raise ValueError("Unsafe image config path")
    data = None
    index_lock = threading.Lock()
    archives = set()

    def local_index(items):
        entries = []
        for item in items:
            name = item["url"].rsplit("/", 1)[-1]
            path = f"/{item['sha256']}/{name}"
            archives.add(path)
            entries.append(dict(item, url=f"http://127.0.0.1:{server.server_port}{path}"))
        return encode(entries)

    class Registry(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path in archives:
                self.archive()
                return
            if self.path != "/images.toml":
                self.send_error(404)
                return
            nonlocal data
            with index_lock:
                if data is None:
                    data = self.fetch_index()
                    if data is None:
                        return
            self.send_index(data)

        def fetch_index(self):
            try:
                with socket.socket(socket.AF_UNIX) as client, client.makefile("rb") as stream:
                    client.settimeout(90)
                    client.connect(str(sock))
                    client.sendall(b"INDEX\n")
                    reply = stream.read()
            except OSError:
                reply = b""
            if reply == b"NO_SPACE\n":
                self.send_error(507, "Insufficient space for cached index")
                return
            if wait := re.fullmatch(rb"RETRY ([0-9]+)\n", reply):
                self.send_response(429)
                self.send_header("Retry-After", wait[1].decode())
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            try:
                page = tomllib.loads(reply.decode())
                if page.get("includes") or not page.get("images"):
                    raise ValueError("Expected a non-empty merged image index")
                items = checked_images(page["images"])
            except ValueError:
                self.send_error(503, "Image index temporarily unavailable on this host")
                return
            return local_index(items)

        def send_index(self, payload):
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def archive(self):
            # Only a digest crosses the host boundary. axbuild verifies the result again.
            with socket.socket(socket.AF_UNIX) as client, client.makefile("rb") as stream:
                try:
                    client.settimeout(1500)
                    client.connect(str(sock))
                    client.sendall((self.path.split("/")[1] + "\n").encode())
                    header = stream.readline(32)
                except OSError:
                    header = b""
                if header == b"NO_SPACE\n":
                    self.send_error(507, "Insufficient space for cached image")
                    return
                if not re.fullmatch(rb"[0-9]+\n", header):
                    # Keep axbuild retries on the host's shared download lease.
                    self.send_error(503, "Image temporarily unavailable on this host")
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(int(header)))
                self.end_headers()
                shutil.copyfileobj(stream, self.wfile, 1024 * 1024)

    config.parent.mkdir(parents=True, exist_ok=True)
    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.1,), daemon=True)
        thread.start()
        try:
            with config.open("x") as fp:
                fp.write(f'registry = "http://127.0.0.1:{server.server_port}/images.toml"\n'
                         'download_dir = "/tmp/tgosimages"\n'
                         'extract_dir = "target/axbuild/rootfs"\n')
            try:
                yield
            finally:
                config.unlink(missing_ok=True)
        finally:
            server.shutdown()
            thread.join()


def inside(args):
    for directory in (Path.cwd() / "target", Path(os.environ["CARGO_HOME"]),
                      Path(os.getenv("OUT") or os.environ["HOME"])):
        try:
            with tempfile.NamedTemporaryFile(dir=directory, prefix=".jenkins-write."):
                pass
        except OSError as error:
            raise SystemExit(f"CI write failed: agent={os.getenv('NODE_NAME')} "
                             f"user={os.getuid()}:{os.getgid()} path={directory}: {error}")
    os.execv(sys.executable, [sys.executable, *args])


def image_id(image, starry_image=None):
    from docker_images import ensure, inspect
    from layout import IMAGE_REPOS, valid_image_reference

    try:
        if os.getenv("CONTROL_DIR"):
            if starry_image:
                return ensure(starry_image, image)
            for role, repo in IMAGE_REPOS.items():
                if valid_image_reference(repo, image):
                    return ensure(role, image)
        if identifier := inspect(image):
            return identifier
        raise ValueError("Image is not cached")
    except (OSError, ValueError, IndexError, subprocess.SubprocessError) as exc:
        raise SystemExit(f"Cannot prepare image on {os.getenv('NODE_NAME', 'local')}: {image}: {exc}") from exc


def prepare_image():
    control = Path(os.environ["CONTROL_DIR"])
    row = json.loads((control / "record.json").read_text())
    image = row["container_image"]
    identifier = image_id(image, row.get("starry_image"))
    (control / "prepared-image").write_text(f"{image} {identifier}")


def task_options(workspace, image):
    # Only the trusted, per-check control directory can supply the prepared ID.
    control = os.getenv("CONTROL_DIR")
    receipt = Path(control) / "prepared-image" if control else None
    if receipt and receipt.is_file():
        expected, _, digest = receipt.read_text().partition(" ")
        if expected != image or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError("Invalid prepared Docker image ID")
    else:
        digest = image_id(image)
    if control:
        (Path(control) / "image-id").write_text(digest)
    print(f"Jenkins Docker image: {image} {digest}", file=sys.stderr)
    options = ["--pull=never", "--device=/dev/kvm",
               "--label", f"org.tgoskits.jenkins.workspace={workspace}",
               "--label", "org.tgoskits.jenkins.owner=" + os.getenv("BUILD_TAG", "")]
    objects = object_mount(workspace)
    if objects:
        options.extend(["--mount", objects])
    return options, digest


def launch_nix(image, command):
    """Keep the Nix image's user, entrypoint and isolated toolchain."""
    workspace = Path.cwd()
    base, digest = task_options(workspace, image)
    options = [*base,
               "--env", "GIT_CONFIG_COUNT=1", "--env", "GIT_CONFIG_KEY_0=safe.directory",
               "--env", "GIT_CONFIG_VALUE_0=/workspace",
               "--env", "NIX_CONFIG=experimental-features = nix-command flakes\nsandbox = false",
               "--volume", f"{workspace}:/workspace", "--workdir", "/workspace"]
    return managed_run(options, [digest, "sh", "-lc", "set -e\n" + command], (mount_inputs(workspace, images=False),))


def launch(args):
    image = os.environ["MATRIX_IMAGE"]
    node = os.getenv("NODE_NAME", "local")
    workspace = Path.cwd()
    isolated = os.getenv("CI_EVENT") == "pull_request"
    control = Path(os.environ["CONTROL_DIR"]) if os.getenv("CONTROL_DIR") else None
    if control and (control.resolve() != control or control.is_relative_to(workspace)
                    or workspace.is_relative_to(control) or not control.is_dir()):
        raise ValueError("Expected an independent control directory")
    if isolated and not control:
        raise ValueError("PR checks require trusted control files")
    home = workspace / "target/jenkins/board-home"
    if home.resolve() != home:
        raise ValueError("Unsafe container home")
    (home / ".cargo").mkdir(parents=True, exist_ok=True)
    security = subprocess.check_output(["docker", "info", "--format", "{{json .SecurityOptions}}"], text=True)
    host = f"{os.getuid()}:{os.getgid()}"
    rootless = '"name=rootless"' in security
    user = "0:0" if rootless else host
    print(f"CI identity: agent={node} host={host} container={user}", file=sys.stderr)
    print(f"CI environment: docker run --pull=never --device=/dev/kvm {image} (agent {node})", file=sys.stderr)
    base, digest = task_options(workspace, image)
    options = [*base,
               "--user", user, "--cap-drop=ALL", "--security-opt=no-new-privileges",
               "--mount", f"type=bind,src={workspace},dst={workspace}", "--workdir", str(workspace),
               "-e", f"HOME={home}", "-e", f"CARGO_HOME={home}/.cargo"]
    # Docker --user drops supplementary groups. Rootless uses a separate GID namespace.
    if not rootless and Path("/dev/kvm").exists():
        gid = Path("/dev/kvm").stat().st_gid
        if gid in os.getgroups():
            options.extend(["--group-add", str(gid)])
    # xtask creates a matching execution and service directory for each QEMU run.
    keys = ["OSTOOL_SERVER", "NODE_NAME", "OUT", "SINCE_REF",
            "CI_EVENT", "CI_REF", "TEST_SCOPE", "PLAN_BUILD", "PLAN_SHA", "PLAN_REQUEST",
            "PLAN_PHASE", "CHECK_ID", "STARRY_APK_REGION", "STARRY_APK_MIRROR"]
    if not os.getenv("MATRIX_PHASE"):
        keys.extend(["TGOSKITS_STANDARD_DIGEST", "TGOSKITS_LVZ_DIGEST", "TG_STARRY_IMAGES"])
    if jobs := os.getenv("CARGO_BUILD_JOBS"):
        if not re.fullmatch(r"[1-9][0-9]*", jobs):
            raise ValueError("CARGO_BUILD_JOBS must be a positive integer")
        keys.append("CARGO_BUILD_JOBS")
    if os.getenv("MATRIX_WIFI") == "true" and not isolated:
        keys.extend(["STARRY_WIFI_SSID", "STARRY_WIFI_PASSWORD"])
    for key in keys:
        if key in os.environ:
            options.extend(["-e", key])
    entry = "scripts/jenkins/runtime/docker_run.py"
    if control:
        options.extend(["--mount", f"type=bind,src={control},dst={control},readonly"])
        entry = str(control / entry)
    command = ["--entrypoint", "python3", digest, entry, "--inside", *args]
    mounts = [build_inputs(workspace, os.getenv("MATRIX_PHASE"))]
    if not isolated:
        mounts.extend([downloads(workspace, home / ".cargo"), compiler_cache()])
        if os.getenv("MATRIX_PHASE") == "axvisor":
            mounts.append(npm_downloads(workspace))
    return managed_run(options, command, mounts)


def managed_run(options, command, mounts=()):
    """Retain all leases until the container's cancellation path has finished."""
    preparing = True
    cancelled = 0

    def cancel(signum, frame):
        nonlocal cancelled
        if cancelled:
            return
        cancelled = 130 if signum == signal.SIGINT else 143
        # Interrupt blocking downloads and lock waits. Once Docker may be
        # running, let run_container stop it before releasing any mounts.
        if preparing:
            raise SystemExit(cancelled)

    with ExitStack() as stack:
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            previous = signal.signal(sig, cancel)
            stack.callback(signal.signal, sig, previous)
        for mount in mounts:
            options.extend(stack.enter_context(mount))
        preparing = False
        status = run_container([*options, *command], lambda: cancelled)
    return cancelled or status


def container_id(path):
    """Only accept a complete ID published in this invocation's private file."""
    try:
        raw = path.read_bytes().strip()
    except OSError:
        return None
    return raw.decode("ascii") if re.fullmatch(rb"[0-9a-f]{64}", raw) else None


def stop_container(cid):
    # A failed inspect cannot distinguish an absent container from a daemon
    # outage. Stop by exact ID and confirm --rm with a successful empty listing.
    for attempt in range(3):
        if attempt:
            time.sleep(0.25 * attempt)
        try:
            subprocess.run(["docker", "stop", "--time", "3", cid], timeout=5,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except (OSError, subprocess.TimeoutExpired):
            # Docker may have completed the stop despite a lost response.
            pass
        try:
            result = subprocess.run(["docker", "ps", "-aq", "--no-trunc", "--filter", "id=" + cid],
                                    timeout=2, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            if result.returncode == 0 and not result.stdout.strip():
                return
        except (OSError, subprocess.TimeoutExpired):
            pass
    print(f"WARNING: Could not confirm removal of container {cid} after 3 attempts", file=sys.stderr)


def run_container(args, cancelled):
    # Keep the container ID outside the mounted checkout. A signal can arrive
    # before Docker has created the container or written the ID file.
    with tempfile.TemporaryDirectory() as state:
        path = Path(state) / "cid"
        if cancelled():
            return cancelled()
        child = subprocess.Popen(["docker", "run", "--rm", "--cidfile", str(path), *args],
                                 start_new_session=True)
        while child.poll() is None and not cancelled():
            time.sleep(0.1)
        if cancelled() or child.returncode:
            for _ in range(20):
                if child.poll() is not None or container_id(path):
                    break
                time.sleep(0.1)
            cid = container_id(path)
            if cid:
                stop_container(cid)
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
            if not cid:
                # The CLI may have written the ID while it was shutting down.
                cid = container_id(path)
                if cid:
                    stop_container(cid)
                elif cancelled() or path.exists():
                    print("WARNING: Could not confirm container cleanup without a complete ID", file=sys.stderr)
        return child.returncode


if __name__ == "__main__":
    if sys.argv[1:] == ["--prepare-image"]:
        sys.exit(prepare_image())
    if sys.argv[1] == "--inside":
        inside(sys.argv[2:])
    sys.exit(launch(sys.argv[1:]))
