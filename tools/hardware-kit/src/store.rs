//! All plan changes and their event records share one immediate transaction.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    NodeCommand,
    plan::Plan,
    workspace::{Workspace, load, now, registry},
};

fn event(db: &Connection, plan: &str, node: Option<&str>, kind: &str, message: &str) -> Result<()> {
    db.execute(
        "INSERT INTO events VALUES(NULL,?,?,?,?,?)",
        params![now(), plan, node, kind, message],
    )?;
    Ok(())
}

pub(crate) fn apply(db: &Connection, plan: &Plan, create: bool) -> Result<()> {
    let pid = &plan.plan_id;
    let last: Option<String> = db
        .query_row(
            "SELECT body FROM plans WHERE id=? ORDER BY rev DESC LIMIT 1",
            [pid],
            |r| r.get(0),
        )
        .optional()?;
    let old = last
        .as_deref()
        .map(serde_json::from_str::<Plan>)
        .transpose()?;
    ensure!(
        create == old.is_none()
            && old
                .as_ref()
                .is_none_or(|p| p.revision.checked_add(1) == Some(plan.revision)),
        "计划版本冲突，当前版本 {:?}",
        old.as_ref().map(|p| p.revision)
    );
    let previous: HashMap<_, _> = old
        .iter()
        .flat_map(|p| &p.steps)
        .map(|s| (&s.id, s))
        .collect();
    let active: HashSet<_> = plan.steps.iter().map(|s| &s.id).collect();
    let history = db
        .prepare("SELECT node FROM progress WHERE plan=?")?
        .query_map([pid], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    for step in old
        .iter()
        .flat_map(|p| &p.steps)
        .filter(|s| !active.contains(&s.id))
    {
        db.execute(
            "UPDATE progress SET status='superseded' WHERE plan=? AND node=?",
            params![pid, step.id],
        )?;
        event(db, pid, Some(&step.id), "superseded", &step.title)?;
    }
    for step in &plan.steps {
        let id = &step.id;
        for prior in step.replaces.iter().flatten() {
            ensure!(
                history.contains(prior) && !active.contains(prior),
                "replaces 只能引用本计划已经移除的节点"
            );
        }
        if let Some(before) = previous.get(id) {
            if before.needs != step.needs
                || before.requires != step.requires
                || before.acceptance != step.acceptance
            {
                db.execute(
                    "UPDATE progress SET status='pending',message='' WHERE plan=? AND node=?",
                    [pid, id],
                )?;
                event(
                    db,
                    pid,
                    Some(id),
                    "pending",
                    "依赖或验收条件变更，需重新确认",
                )?;
            }
        } else {
            ensure!(!history.contains(id), "已移除 ID 不可复用 {id}");
            db.execute("INSERT INTO progress VALUES(?,?,'pending','')", [pid, id])?;
        }
    }
    db.execute(
        "INSERT INTO plans VALUES(?,?,?)",
        params![pid, plan.revision, serde_json::to_string(plan)?],
    )?;
    event(
        db,
        pid,
        None,
        if create { "create" } else { "apply" },
        &format!("v{} · {}", plan.revision, plan.goal),
    )
}

pub(crate) fn change(ws: &Workspace, command: NodeCommand) -> Result<Value> {
    let target = match &command {
        NodeCommand::Update { target, .. } | NodeCommand::Attach { target, .. } => target,
    };
    let (pid, node) = (&target.plan, &target.node);
    let wid = ws.id.to_string();
    ws.write(|db| {
        let body: String = db
            .query_row(
                "SELECT body FROM plans WHERE id=? ORDER BY rev DESC LIMIT 1",
                [pid],
                |r| r.get(0),
            )
            .context("未知计划")?;
        ensure!(
            serde_json::from_str::<Plan>(&body)?
                .steps
                .iter()
                .any(|s| s.id == *node),
            "未知节点或节点已移除"
        );
        match &command {
            NodeCommand::Update {
                status, message, ..
            } => {
                let value = status.to_possible_value().context("无效状态")?;
                let name = value.get_name();
                db.execute(
                    "UPDATE progress SET status=?,message=? WHERE plan=? AND node=?",
                    [name, message, pid, node],
                )?;
                event(db, pid, Some(node), name, message)?;
            }
            NodeCommand::Attach { source, .. } => {
                if let Some(file) = &source.file {
                    let path = file.canonicalize()?;
                    ensure!(
                        path.starts_with(&ws.root) && path.is_file(),
                        "证据必须是当前工作区内的普通文件"
                    );
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .context("无效文件名")?;
                    let mut bytes = Vec::new();
                    const LIMIT: u64 = 4 * 1024 * 1024;
                    File::open(&path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= LIMIT as usize, "单份证据上限 4 MiB");
                    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, &bytes));
                    if db.execute(
                        "INSERT OR IGNORE INTO evidence(workspace,plan,node,name,digest,content) \
                         VALUES(?,?,?,?,?,?)",
                        params![wid, pid, node, name, digest, bytes],
                    )? != 0
                    {
                        event(db, pid, Some(node), "evidence", name)?;
                    }
                } else {
                    let run = source.run.context("缺少运行 ID")?.to_string();
                    let path = ws.runs().join(&run);
                    let project = load(path.join("project.json"))?;
                    ensure!(
                        project["workspace"] == wid && project["run_id"] == run,
                        "运行不属于当前工作区"
                    );
                    let receipt = load(path.join("project.launch.receipt.json"))?;
                    let job = receipt["job_id"].as_str().context("缺少作业 ID")?;
                    if db.execute(
                        "INSERT OR IGNORE INTO runs VALUES(?,?,?,?,?)",
                        [&wid, pid, node, &run, job],
                    )? != 0
                    {
                        event(db, pid, Some(node), "attach", &run)?;
                    }
                }
            }
        }
        Ok(json!({"plan": pid, "node": node}))
    })
}

// Only project explicit scalar columns. Evidence blobs are read separately.
fn rows(db: &Connection, query: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(query)?;
    let mut cursor = stmt.query(args)?;
    let mut values = Vec::new();
    while let Some(row) = cursor.next()? {
        let mut value = json!({});
        for (i, key) in row.as_ref().column_names().iter().enumerate() {
            value[*key] = match row.get_ref(i)? {
                ValueRef::Text(v) => json!(std::str::from_utf8(v)?),
                ValueRef::Real(v) => json!(v),
                ValueRef::Integer(v) => json!(v),
                ValueRef::Null => Value::Null,
                ValueRef::Blob(_) => anyhow::bail!("快照不支持二进制列"),
            };
        }
        values.push(value);
    }
    Ok(values)
}

pub(crate) fn snapshot(db: &Connection, id: Uuid) -> Result<Value> {
    let wid = id.to_string();
    let mut plans = Vec::new();
    let mut stmt = db.prepare(
        "SELECT body FROM plans JOIN (SELECT id,MAX(rev) rev FROM plans GROUP BY id) \
         USING(id,rev) ORDER BY id",
    )?;
    for body in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let mut p: Value = serde_json::from_str(&body?)?;
        let states = db
            .prepare("SELECT node,status,message FROM progress WHERE plan=?")?
            .query_map([p["plan_id"].as_str().context("无效计划")?], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        for s in p["steps"].as_array_mut().context("缺少步骤")? {
            let (status, message) = states
                .get(s["id"].as_str().context("缺少节点 ID")?)
                .context("缺少节点状态")?;
            s["status"] = json!(status);
            s["message"] = json!(message);
        }
        plans.push(p);
    }
    let events = rows(db, "SELECT * FROM events ORDER BY seq DESC", [])?;
    let links = rows(db, "SELECT * FROM runs WHERE workspace=?", [&wid])?;
    let files = rows(
        db,
        "SELECT id,plan,node,name,digest,length(content) AS size FROM evidence WHERE workspace=? \
         ORDER BY id DESC",
        [&wid],
    )?;
    Ok(json!({"workspace": wid, "plans": plans, "events": events, "links": links, "files": files}))
}

pub(crate) fn context(db: &Connection, ws: &Workspace, reference: &str) -> Result<Value> {
    let pattern = regex::Regex::new(
        r"^tgos://workspace/([a-f0-9-]{36})/plan/([a-z][a-z0-9_-]*)/(node|stage)/([a-z][a-z0-9_-]*)(?:\?rev=([0-9]+))?$",
    )?;
    let m = pattern.captures(reference).context("任务引用格式错误")?;
    let other = Uuid::parse_str(&m[1])?;
    if other != ws.id {
        let path = registry()
            .ok()
            .and_then(|p| fs::read_to_string(p.join(format!("{other}.path"))).ok())
            .unwrap_or_else(|| other.to_string());
        anyhow::bail!("工作区不匹配，目标为 {path}");
    }
    let pid = &m[2];
    let key = if &m[3] == "stage" { "stage" } else { "id" };
    let rev = m.get(5).map(|r| r.as_str().parse::<i64>()).transpose()?;
    let data = snapshot(db, ws.id)?;
    let plan = data["plans"]
        .as_array()
        .context("缺少计划")?
        .iter()
        .find(|p| p["plan_id"] == pid)
        .context("计划不存在")?;
    let select = |p: &Value| {
        p["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s[key] == m[4])
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut history = Vec::new();
    let mut ids = HashSet::new();
    let mut stmt = db.prepare("SELECT body FROM plans WHERE id=? ORDER BY rev DESC")?;
    for row in stmt.query_map([pid], |r| r.get::<_, String>(0))? {
        let p: Value = serde_json::from_str(&row?)?;
        let steps = select(&p);
        if !steps.is_empty() {
            ids.extend(steps.iter().map(|s| s["id"].clone()));
            history.push(json!({"revision": p["revision"], "steps": steps}));
        }
    }
    ensure!(!history.is_empty(), "找不到引用的节点或阶段");
    let replaced_by: Vec<_> = plan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| {
            s["replaces"]
                .as_array()
                .is_some_and(|r| r.iter().any(|id| ids.contains(id)))
        })
        .map(|s| &s["id"])
        .collect();
    let related = |field: &str| {
        data[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["plan"] == pid && ids.contains(&v["node"]))
            .collect::<Vec<_>>()
    };
    Ok(json!({
        "workspace": ws.id,
        "plan": plan,
        "selected": select(plan),
        "history": history,
        "replaced_by": replaced_by,
        "revision_changed": rev.is_some_and(|r|plan["revision"]!=r),
        "events": related("events"),
        "files": related("files"),
        "links": related("links")
    }))
}
