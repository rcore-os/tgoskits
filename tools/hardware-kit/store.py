"""Local workspace identity, immutable plan revisions and transactional progress."""

import contextlib
import fcntl
import hashlib
import io
import json
import os
import re
import sqlite3
import time
import uuid
import zipfile
from pathlib import Path

KIT = Path(__file__).resolve().parent
ROOT = KIT.parents[1]
HOME = ROOT / ".tgos/studio"
REG = Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state")) / "tgos-studio"
RUNS = ROOT / "target/hardware/runs"
STATES = [
    "pending",
    "running",
    "waiting",
    "blocked",
    "verifying",
    "completed",
    "failed",
    "skipped",
    "superseded",
]
ID = r"[a-z][a-z0-9_-]*"


def write(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False))
    tmp.replace(path)


@contextlib.contextmanager
def lock(path):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with path.open("a") as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        yield


def identity():
    with lock(HOME / "identity.lock"):
        file = HOME / "workspace.json"
        info = json.loads(file.read_text()) if file.exists() else {}
        stat = HOME.stat()
        key = [stat.st_dev, stat.st_ino]
        if info.get("key") != key:
            info = {"id": str(uuid.uuid4()), "key": key}
            write(file, info)
        return info["id"]


@contextlib.contextmanager
def database(change=False):
    db = sqlite3.connect(HOME / "studio.db", timeout=10)
    db.row_factory = sqlite3.Row
    try:
        db.executescript("""
        CREATE TABLE IF NOT EXISTS plans(id TEXT, rev INTEGER, body TEXT, PRIMARY KEY(id,rev));
        CREATE TABLE IF NOT EXISTS progress(plan TEXT,node TEXT,status TEXT,message TEXT,PRIMARY KEY(plan,node));
        CREATE TABLE IF NOT EXISTS runs(workspace TEXT,plan TEXT,node TEXT,run TEXT,job TEXT,PRIMARY KEY(workspace,plan,node,run));
        CREATE TABLE IF NOT EXISTS evidence(
            id INTEGER PRIMARY KEY, workspace TEXT, plan TEXT, node TEXT,
            name TEXT, digest TEXT, content BLOB,
            UNIQUE(workspace,plan,node,name,digest));
        CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY,ts REAL,plan TEXT,node TEXT,kind TEXT,message TEXT);
        """)
        with db:
            db.execute("BEGIN IMMEDIATE" if change else "BEGIN")
            yield db
    finally:
        db.close()


def event(db, plan, node, kind, message):
    db.execute(
        "INSERT INTO events VALUES(NULL,?,?,?,?,?)",
        (time.time(), plan, node, kind, message),
    )


def current(db, pid):
    row = db.execute(
        "SELECT body FROM plans WHERE id=? ORDER BY rev DESC LIMIT 1", (pid,)
    ).fetchone()
    if not row:
        raise ValueError(f"未知计划 {pid}")
    return json.loads(row[0])


def apply(db, plan, create):
    import check

    check.validate(
        plan, check.Draft202012Validator(check.load(KIT / "spec/plan.schema.json"))
    )
    pid = plan["plan_id"]
    last = db.execute("SELECT MAX(rev) FROM plans WHERE id=?", (pid,)).fetchone()[0]
    if create != (last is None) or last is not None and plan["revision"] != last + 1:
        raise ValueError(f"计划版本冲突，当前版本 {last}")
    old = current(db, pid) if last else {"steps": []}
    previous = {n["id"]: n for n in old["steps"]}
    nodes = {n["id"]: n for n in plan["steps"]}
    retired = {
        row[0] for row in db.execute("SELECT node FROM progress WHERE plan=?", (pid,))
    } - nodes.keys()
    for node in nodes.values():
        if set(node.get("replaces", [])) - retired:
            raise ValueError("replaces 只能引用本计划已经移除的节点")
    for nid in previous.keys() - nodes.keys():
        db.execute(
            "UPDATE progress SET status='superseded' WHERE plan=? AND node=?",
            (pid, nid),
        )
        event(db, pid, nid, "superseded", previous[nid]["title"])
    for nid, node in nodes.items():
        if nid not in previous:
            try:
                db.execute("INSERT INTO progress VALUES(?,?,'pending','')", (pid, nid))
            except sqlite3.IntegrityError as error:
                raise ValueError(f"已移除 ID 不可复用 {nid}") from error
        elif any(
            previous[nid][k] != node[k] for k in ("needs", "requires", "acceptance")
        ):
            db.execute(
                "UPDATE progress SET status='pending',message='' WHERE plan=? AND node=?",
                (pid, nid),
            )
            event(db, pid, nid, "pending", "依赖或验收条件变更，需重新确认")
    db.execute(
        "INSERT INTO plans VALUES(?,?,?)",
        (pid, plan["revision"], json.dumps(plan, ensure_ascii=False)),
    )
    event(
        db,
        pid,
        None,
        "create" if create else "apply",
        f"v{plan['revision']} · {plan['goal']}",
    )


def change(db, a, wid):
    p = current(db, a.plan)
    if a.node not in {n["id"] for n in p["steps"]}:
        raise ValueError("未知节点或节点已移除")
    if a.verb == "update":
        db.execute(
            "UPDATE progress SET status=?,message=? WHERE plan=? AND node=?",
            (a.status, a.message, a.plan, a.node),
        )
        event(db, a.plan, a.node, a.status, a.message)
    elif a.file:
        path = a.file.resolve(strict=True)
        if not path.is_relative_to(ROOT) or not path.is_file():
            raise ValueError("证据必须是当前工作区内的普通文件")
        with path.open("rb") as stream:
            raw = stream.read(4 * 1024 * 1024 + 1)
        if len(raw) > 4 * 1024 * 1024:
            raise ValueError("单份证据上限 4 MiB")
        digest = hashlib.sha256(raw).hexdigest()
        if db.execute(
            "INSERT OR IGNORE INTO evidence(workspace,plan,node,name,digest,content) VALUES(?,?,?,?,?,?)",
            (wid, a.plan, a.node, path.name, digest, raw),
        ).rowcount:
            event(db, a.plan, a.node, "evidence", path.name)
    else:
        run = str(uuid.UUID(a.run))
        path = RUNS / run
        project = json.loads((path / "project.json").read_text())
        if project["workspace"] != wid or project["run_id"] != run:
            raise ValueError("运行不属于当前工作区")
        job = json.loads((path / "project.launch.receipt.json").read_text())["job_id"]
        db.execute(
            "INSERT OR IGNORE INTO runs VALUES(?,?,?,?,?)",
            (wid, a.plan, a.node, run, job),
        )
        event(db, a.plan, a.node, "attach", run)


def snapshot(db, wid):
    plans = []
    links = [
        dict(r) for r in db.execute("SELECT * FROM runs WHERE workspace=?", (wid,))
    ]
    for row in db.execute("SELECT DISTINCT id FROM plans ORDER BY id"):
        p = current(db, row[0])
        states = {
            r["node"]: r
            for r in db.execute("SELECT * FROM progress WHERE plan=?", (row[0],))
        }
        for n in p["steps"]:
            r = states[n["id"]]
            n.update(status=r["status"], message=r["message"])
        plans.append(p)
    events = [dict(r) for r in db.execute("SELECT * FROM events ORDER BY seq DESC")]
    files = [
        dict(r)
        for r in db.execute(
            "SELECT id,plan,node,name,digest,length(content) AS size FROM evidence WHERE workspace=? ORDER BY id DESC",
            (wid,),
        )
    ]
    return {
        "workspace": wid,
        "plans": plans,
        "events": events,
        "links": links,
        "files": files,
    }


def context(db, wid, ref):
    m = re.fullmatch(
        rf"tgos://workspace/([a-f0-9-]{{36}})/plan/({ID})/(node|stage)/({ID})(?:\?rev=(\d+))?",
        ref,
    )
    if not m:
        raise ValueError("任务引用格式错误")
    other, pid, kind, nid, rev = m.groups()
    if other != wid:
        path = REG / (str(uuid.UUID(other)) + ".path")
        raise ValueError(
            "工作区不匹配，目标为 " + (path.read_text() if path.exists() else other)
        )
    data = snapshot(db, wid)
    p = next((p for p in data["plans"] if p["plan_id"] == pid), None)
    if not p:
        raise ValueError("计划不存在")

    def matches(n):
        return n.get("stage" if kind == "stage" else "id") == nid

    history = []
    for row in db.execute(
        "SELECT body FROM plans WHERE id=? ORDER BY rev DESC", (pid,)
    ):
        version = json.loads(row[0])
        original = [n for n in version["steps"] if matches(n)]
        if original:
            history.append({"revision": version["revision"], "steps": original})
    if not history:
        raise ValueError("找不到引用的节点或阶段")
    nodes = [n for n in p["steps"] if matches(n)]
    ids = {n["id"] for v in history for n in v["steps"]}
    return {
        "workspace": wid,
        "plan": p,
        "selected": nodes,
        "history": history,
        "replaced_by": [
            n["id"] for n in p["steps"] if ids.intersection(n.get("replaces", []))
        ],
        "revision_changed": bool(rev and int(rev) != p["revision"]),
        "events": [e for e in data["events"] if e["plan"] == pid and e["node"] in ids],
        "files": [f for f in data["files"] if f["plan"] == pid and f["node"] in ids],
        "links": [e for e in data["links"] if e["plan"] == pid and e["node"] in ids],
    }


def export(db, wid, fmt):
    data = snapshot(db, wid)
    data["export_version"] = 2
    data["event_seq"] = data["events"][0]["seq"] if data["events"] else 0
    raw = json.dumps(data, indent=2, ensure_ascii=False).encode()
    if fmt == "json":
        return raw
    lines = [
        "# TGOS Studio",
        wid,
        f"导出 v2 · 事件 {data['event_seq']} · {len(data['files'])} 份文件",
    ]
    for p in data["plans"]:
        lines.extend(["## " + p["plan_id"], p["goal"]])
        for n in p["steps"]:
            lines.extend(
                [
                    "### " + n["title"],
                    n["status"] + " · " + n["message"],
                    n["acceptance"],
                ]
            )
            lines.extend(
                r["run"]
                for r in data["links"]
                if r["plan"] == p["plan_id"] and r["node"] == n["id"]
            )
            lines.extend(
                f"{f['name']} · {f['size']} B · SHA-256 {f['digest']} · evidence/{f['id']}.bin"
                for f in data["files"]
                if f["plan"] == p["plan_id"] and f["node"] == n["id"]
            )
    md = "\n\n".join(lines).encode()
    if fmt == "md":
        return md
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("report.md", md)
        z.writestr("report.json", raw)
        for row in db.execute("SELECT * FROM plans"):
            z.writestr(f"plans/{row['id']}-{row['rev']}.json", row["body"])
        for row in db.execute(
            "SELECT id,content FROM evidence WHERE workspace=?", (wid,)
        ):
            z.writestr(f"evidence/{row['id']}.bin", row["content"])
        for run in {r["run"] for r in data["links"]}:
            for name in ("replay.json", "uart.log", "frame.png", "report.json"):
                path = RUNS / run / name
                if path.is_file() and path.resolve() == path:
                    z.write(path, f"{run}/{name}")
    return buf.getvalue()
