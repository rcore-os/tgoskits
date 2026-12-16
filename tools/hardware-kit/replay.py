"""Independent input check for the fixed 1024 x 768 Qt fixture."""
import hashlib
import json
import subprocess
import time
import uuid


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for part in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(part)
    return sha.hexdigest()


def baseline(directory):
    return {name: digest(directory / name) for name in ("kernel.elf", "rootfs.img", "project.launch.json")}


def replay(parent, job):
    saved = json.loads((parent / "baseline.json").read_text())
    if baseline(parent) != saved:
        raise ValueError("构建输入已改变，拒绝复用历史证据")
    launch = json.loads((parent / "project.launch.json").read_text())
    project = launch["project"]
    run_id = str(uuid.uuid4())
    directory = parent.parent / run_id
    directory.mkdir()
    project.update(run_id=run_id, replay_of=parent.name, started=time.time())
    (directory / "project.json").write_text(json.dumps(project))
    request = directory / "project.launch.json"
    request.write_text(json.dumps(launch))
    with (directory / "build.log").open("w") as output:
        subprocess.run(["ostool", "studio", "--submit", request], check=True,
                       stdout=output, stderr=subprocess.STDOUT)
    handle = json.loads((directory / "project.launch.receipt.json").read_text())
    job_id = handle["job_id"]

    def send(**action):
        result = subprocess.run(["ostool", "job", "--server", "local://service/", "input", job_id],
                                input=json.dumps(action), text=True, stdout=subprocess.PIPE, check=True)
        return json.loads(result.stdout)

    def wait_for(predicate, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            status = json.loads(job("inspect", job_id))
            if status["intervened"] or status["job"]["phase"] != "running":
                raise ValueError(f"复测被干预或已退出 {status['job']}")
            if predicate(status):
                return status
            time.sleep(0.4)
        raise ValueError(f"复测超时 {job_id}")

    try:
        screen = wait_for(lambda s: s["ready"] and s["size"] == [1024, 768], 300)
        token = send(type="claim")["token"]
        # Enter the surface before pressing a button. Weston must deliver pointer
        # focus to the new Qt window before the first click.
        for x in (150, 170, 854):
            send(type="pointer", token=token, generation=screen["generation"],
                 x=x, y=326, button=None, down=False)
            time.sleep(0.55)
            if x == 150:
                continue
            for down in (True, False):
                send(type="pointer", token=token, generation=screen["generation"],
                     x=x, y=326, button="left", down=down)
                time.sleep(0.18)
        for key in ("8", "ret"):
            for down in (True, False):
                send(type="key", token=token, key=key, down=down)
                time.sleep(0.18)
        send(type="release", token=token)
        wait_for(lambda _: "QT_RESULT 7 * 8 = 56" in job("log", job_id), 15)
        log = job("log", job_id)
        events = [line.split("QT_INPUT ")[1].strip() for line in log.splitlines() if "QT_INPUT " in line]
        if events != ["mouse 7", "mouse ×", "keyboard 8", "keyboard ="]:
            raise ValueError(f"客体输入序列不匹配 {events}")
        time.sleep(1)
        job("frame", job_id, "--output", directory / "frame.png")
        (directory / "uart.log").write_text(log)
        status = wait_for(lambda _: True, 3)
        result = dict(handle, run_id=run_id, events=events, baseline=saved, guest_result=56,
                      intervened=status["intervened"])
    finally:
        job("cancel", job_id)
    terminal = json.loads(job("wait", job_id, "--until", "exit", "--json"))
    if terminal["intervened"] or terminal["job"]["cleanup_error"] or terminal["job"]["phase"] != "canceled":
        raise ValueError(f"不能确认复测清理 {terminal['job']}")
    result["cleanup"] = terminal["job"]
    (directory / "replay.json").write_text(json.dumps(result, indent=2, ensure_ascii=False))
    return result
