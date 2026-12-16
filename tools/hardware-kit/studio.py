"""Linux per-checkout Studio. Only local CLI commands mutate plan state."""

import argparse
import asyncio
import errno
import json
import os
import secrets
import socket
import subprocess
import sys
import time
from pathlib import Path

from aiohttp import ClientError, ClientSession, ClientTimeout, web

import store as s

DIST = s.KIT / "web/dist"
HOST = "127.0.0.1"


def live(info):
    try:
        fields = Path(f"/proc/{info['pid']}/stat").read_text().rsplit(")", 1)[1].split()
        return fields[0] != "Z" and fields[19] == info["start"]
    except (FileNotFoundError, ProcessLookupError):
        return False


def instances():
    for file in s.REG.glob("*.json"):
        info = json.loads(file.read_text())
        if live(info):
            yield info


def describe(i):
    with s.database() as db:
        data = s.snapshot(db, i["id"])
    return dict(
        i,
        plans=len(data["plans"]),
        running=sum(
            n["status"] == "running" for p in data["plans"] for n in p["steps"]
        ),
    )


def bind(port, previous):
    candidates = [port] if port else [previous or 7840, *range(7840, 8840)]
    for n in candidates:
        sock = socket.socket()
        try:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind((HOST, n))
            sock.listen()
            return sock
        except OSError as e:
            sock.close()
            if port or e.errno != errno.EADDRINUSE:
                raise
    raise ValueError("可用端口不足，请指定 --port")


def pair_file(wid):
    return s.REG / (wid + ".ticket")


def start(args, wid, old):
    if not (DIST / "index.html").is_file():
        raise ValueError("先执行 cd tools/hardware-kit/web && npm ci && npm run build")
    port = args.port
    if args.listen:
        port = address(args.listen)
    browser = address(args.browser) if args.browser else None
    if old and (port and port != old["port"] or browser and browser != old["browser"]):
        raise ValueError("工作区已启动，如需修改端口请使用 restart")
    info = old
    if not old:
        pref = s.HOME / "port"
        with bind(port, int(pref.read_text()) if pref.exists() else None) as sock:
            actual = sock.getsockname()[1]
            info = {
                "id": wid,
                "root": str(s.ROOT),
                "name": s.ROOT.name,
                "port": actual,
                "browser": browser or actual,
                "mapped": bool(browser),
                "since": time.time(),
            }
            read, ready = os.pipe()
            with (s.HOME / "studio.log").open("a") as log:
                proc = subprocess.Popen(
                    [
                        sys.executable,
                        "-B",
                        __file__,
                        "serve",
                        json.dumps(info),
                        str(sock.fileno()),
                        str(ready),
                    ],
                    pass_fds=(sock.fileno(), ready),
                    stdin=subprocess.DEVNULL,
                    stdout=log,
                    stderr=log,
                    start_new_session=True,
                )
            os.close(ready)
            with os.fdopen(read) as f:
                if f.read() != "ok":
                    raise ValueError(f"启动失败，检查 {s.HOME}/studio.log")
            info.update(
                pid=proc.pid,
                start=Path(f"/proc/{proc.pid}/stat")
                .read_text()
                .rsplit(")", 1)[1]
                .split()[19],
            )
            s.write(s.REG / (wid + ".json"), info)
            pref.write_text(str(actual))
    ticket = secrets.token_urlsafe(24)
    s.write(pair_file(wid), {"ticket": ticket, "expires": time.time() + 120})
    return dict(
        info,
        url=f"http://{HOST}:{info['browser']}/",
        ticket=ticket,
        ssh=f"ssh -N -o ExitOnForwardFailure=yes -L {HOST}:{info['browser']}:{HOST}:{info['port']} linux-dev",
    )


def address(value):
    host, _, number = value.partition(":")
    if host != HOST or not 1 <= int(number) <= 65535:
        raise ValueError("仅支持 127.0.0.1:PORT")
    return int(number)


def manage():
    p = argparse.ArgumentParser(prog="cargo xtask studio")
    p.add_argument(
        "action",
        nargs="?",
        default="start",
        choices=["start", "list", "stop", "status", "restart"],
    )
    port = p.add_mutually_exclusive_group()
    port.add_argument("--port", type=int)
    port.add_argument("--listen")
    p.add_argument("--browser")
    p.add_argument("--json", action="store_true")
    a = p.parse_args()
    if a.port is not None and not 1 <= a.port <= 65535:
        raise ValueError("无效端口")
    wid = s.identity()
    with s.lock(s.REG / "instances.lock"):
        (s.REG / (wid + ".path")).write_text(str(s.ROOT))
        all_live = list(instances())
        old = next((i for i in all_live if i["id"] == wid), None)
        if (
            old
            and old["root"] != str(s.ROOT)
            and a.action not in ("restart", "stop", "list")
        ):
            raise ValueError("工作区已移动，请使用 studio restart")
        if a.action == "list":
            result = []
            for i in all_live:
                db = Path(i["root"]) / ".tgos/studio/studio.db"
                if db.is_file():
                    import sqlite3

                    with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
                        i["plans"] = conn.execute(
                            "select count(distinct id) from plans"
                        ).fetchone()[0]
                        i["running"] = conn.execute(
                            "select count(*) from progress where status='running'"
                        ).fetchone()[0]
                result.append(i)
            return result
        if a.action == "status":
            return describe(old) if old else {"running": False}
        if old and a.action in ("stop", "restart"):
            import signal

            fd = os.pidfd_open(old["pid"])
            try:
                if live(old):
                    signal.pidfd_send_signal(fd, signal.SIGTERM)
            finally:
                os.close(fd)
            for _ in range(100):
                if not live(old):
                    break
                time.sleep(0.05)
            else:
                raise ValueError("等待 Studio 关闭超时")
            if not a.browser and old["mapped"]:
                a.browser = f"{HOST}:{old['browser']}"
            old = None
        if a.action == "stop":
            return {"stopped": True}
        return start(a, wid, old)


class Devices:
    """Exchange a private ticket per browser actor; never proxy arbitrary URLs."""

    def __init__(self, wid, client):
        self.wid = wid
        self.client = client
        self.address = None
        self.lock = asyncio.Lock()
        self.retry = 0

    async def connect(self, actor):
        async with self.lock:
            if actor.get("device"):
                return
            if time.monotonic() < self.retry:
                raise web.HTTPServiceUnavailable()
            self.retry = time.monotonic() + 8
            proc = await asyncio.create_subprocess_exec(
                "ostool",
                "studio",
                "--listen",
                self.address or HOST + ":0",
                "--workspace",
                self.wid,
                "--json",
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
            try:
                output, _ = await asyncio.wait_for(proc.communicate(), 12)
            except TimeoutError:
                proc.kill()
                await proc.wait()
                raise
            if proc.returncode:
                self.address = None
                raise web.HTTPServiceUnavailable()
            info = json.loads(output)
            host = info["url"].removeprefix("http://").rstrip("/")
            address(host)
            self.address = host
            url = "http://" + host
            async with self.client.post(
                url + "/pair",
                json=info["ticket"],
                headers={"Origin": url},
                allow_redirects=False,
            ) as response:
                response.raise_for_status()
                actor["device"] = (url, await response.json())
            self.retry = 0

    async def proxy(self, r):
        actor = r["actor"]
        try:
            await self.connect(actor)
            url, key = actor["device"]
            headers = {
                "Authorization": "Bearer " + key,
                "Origin": url,
                "Content-Type": "application/json",
            }
            path = "/jobs"
            if "id" in r.match_info:
                path += "/" + r.match_info["id"] + "/" + r.match_info["action"]
            async with self.client.request(
                r.method,
                url + path,
                headers=headers,
                data=await r.read(),
                allow_redirects=False,
            ) as resp:
                if resp.status == 401:
                    actor.pop("device", None)
                    raise web.HTTPServiceUnavailable()
                if path == "/jobs" and resp.status == 200:
                    data = await resp.json()
                    if data["workspace"] != self.wid:
                        raise web.HTTPForbidden()
                    return web.json_response(data)
                return web.Response(
                    status=resp.status,
                    body=await resp.read(),
                    content_type=resp.content_type,
                )
        except (TimeoutError, OSError, ClientError, ValueError):
            actor.pop("device", None)
            raise web.HTTPServiceUnavailable() from None


async def serve(info, fd, ready):
    wid = info["id"]
    host = f"{HOST}:{info['browser']}"
    actors = {}
    branch = (
        await asyncio.to_thread(
            subprocess.run,
            ["git", "branch", "--show-current"],
            cwd=s.ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
    ).stdout.strip()
    with s.database():
        pass

    @web.middleware
    async def guard(r, handler):
        identity_file = s.HOME / "workspace.json"
        if (
            not identity_file.exists()
            or json.loads(identity_file.read_text())["id"] != wid
        ):
            raise web.HTTPConflict()
        origin = r.headers.get("Origin")
        if (
            r.host != host
            or (origin is not None or r.method == "POST")
            and origin != "http://" + host
        ):
            raise web.HTTPForbidden()
        if r.path.startswith("/api/") and r.path != "/api/pair":
            actor = actors.get(r.headers.get("Authorization", ""))
            if not actor or actor["expires"] <= time.time():
                raise web.HTTPUnauthorized()
            r["actor"] = actor
        response = await handler(r)
        response.headers.update(
            {
                "Cache-Control": "no-store",
                "X-Frame-Options": "DENY",
                "X-Content-Type-Options": "nosniff",
            }
        )
        return response

    async def pair(r):
        token = (await r.text()).strip()
        file = pair_file(wid)
        with s.lock(s.REG / "instances.lock"):
            ticket = json.loads(file.read_text()) if file.exists() else {}
            if ticket.get("expires", 0) <= time.time() or not secrets.compare_digest(
                token.encode(), ticket["ticket"].encode()
            ):
                raise web.HTTPUnauthorized()
            file.unlink()
        key = secrets.token_urlsafe(32)
        for prior in list(actors):
            if actors[prior]["expires"] <= time.time():
                del actors[prior]
        actors["Bearer " + key] = {"expires": time.time() + 28800}
        return web.json_response(key)

    async def state(r):
        with s.database() as db:
            data = s.snapshot(db, wid)
        others = [
            {"id": i["id"], "name": i["name"], "port": i["browser"]}
            for i in instances()
            if not info["mapped"] or i["mapped"]
        ]
        return web.json_response(
            dict(data, name=info["name"], branch=branch, instances=others)
        )

    async def events(r):
        response = web.StreamResponse(
            headers={"Content-Type": "text/event-stream", "Cache-Control": "no-store"}
        )
        await response.prepare(r)
        last = -1
        ticks = 0
        while r["actor"]["expires"] > time.time():
            with s.database() as db:
                seq = db.execute("SELECT IFNULL(MAX(seq),0) FROM events").fetchone()[0]
            if seq != last or ticks % 20 == 0:
                await response.write(f"id: {seq}\ndata: {seq}\n\n".encode())
                last = seq
            ticks += 1
            await asyncio.sleep(0.6)
        return response

    async def evidence(r):
        with s.database() as db:
            row = db.execute(
                "SELECT content FROM evidence WHERE workspace=? AND id=?",
                (wid, r.match_info["id"]),
            ).fetchone()
        if row is None:
            raise web.HTTPNotFound()
        return web.Response(
            body=row[0],
            content_type="application/octet-stream",
            headers={"Content-Disposition": "attachment"},
        )

    async def download(r):
        def bundle():
            with s.database() as db:
                return s.export(db, wid, r.match_info["fmt"])

        return web.Response(body=await asyncio.to_thread(bundle))

    async def index(r):
        return web.FileResponse(DIST / "index.html")

    stop = asyncio.Event()
    import signal

    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stop.set)
    async with ClientSession(timeout=ClientTimeout(total=8)) as client:
        devices = Devices(wid, client)
        app = web.Application(middlewares=[guard], client_max_size=16384)
        app.add_routes(
            [
                web.get("/", index),
                web.static("/assets", DIST / "assets"),
                web.post("/api/pair", pair),
                web.get("/api/state", state),
                web.get("/api/evidence/{id:[0-9]+}", evidence),
                web.get("/api/events", events),
                web.get("/api/export/{fmt:zip|md|json}", download),
                web.get("/api/jobs", devices.proxy),
                web.get("/api/jobs/{id:[a-f0-9-]+}/{action:frame|uart}", devices.proxy),
                web.post(
                    "/api/jobs/{id:[a-f0-9-]+}/{action:input|cancel}", devices.proxy
                ),
            ]
        )
        runner = web.AppRunner(
            app, access_log=None, shutdown_timeout=0.5, handler_cancellation=True
        )
        await runner.setup()
        await web.SockSite(runner, socket.socket(fileno=fd)).start()
        os.write(ready, b"ok")
        os.close(ready)
        await stop.wait()
        await runner.cleanup()


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1:2] == ["serve"]:
        asyncio.run(serve(json.loads(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])))
    else:
        try:
            print(json.dumps(manage(), ensure_ascii=False, indent=2))
        except (ValueError, OSError) as error:
            sys.exit(str(error))
