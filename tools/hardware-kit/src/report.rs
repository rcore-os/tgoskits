//! Export a consistent read transaction, including historical plan revisions.
use std::{
    collections::BTreeSet,
    fs,
    io::{Cursor, Write},
};

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{Value, json};
use uuid::Uuid;
use zip::{ZipWriter, write::SimpleFileOptions};

use crate::{Format, store, workspace::Workspace};

fn markdown(data: &Value) -> Result<String> {
    let mut lines = vec![
        "# TGOS Studio".to_string(),
        data["workspace"].as_str().context("缺少工作区")?.to_owned(),
        format!(
            "导出 v2 · 事件 {} · {} 份文件",
            data["event_seq"],
            data["files"].as_array().context("缺少附件")?.len()
        ),
    ];
    for p in data["plans"].as_array().context("缺少计划")? {
        lines.push(format!("## {}", p["plan_id"].as_str().context("无效计划")?));
        lines.push(p["goal"].as_str().context("缺少目标")?.to_owned());
        for s in p["steps"].as_array().context("缺少步骤")? {
            lines.push(format!("### {}", s["title"].as_str().context("缺少标题")?));
            lines.push(format!(
                "{} · {}",
                s["status"].as_str().context("缺少状态")?,
                s["message"].as_str().context("缺少进度")?
            ));
            lines.push(s["acceptance"].as_str().context("缺少验收条件")?.to_owned());
            let matches = |v: &&Value| v["plan"] == p["plan_id"] && v["node"] == s["id"];
            for link in data["links"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(matches)
            {
                lines.push(link["run"].as_str().context("无效运行")?.to_owned());
            }
            for f in data["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(matches)
            {
                lines.push(format!(
                    "{} · {} B · SHA-256 {} · evidence/{}.bin",
                    f["name"].as_str().context("缺少文件名")?,
                    f["size"],
                    f["digest"].as_str().context("缺少摘要")?,
                    f["id"]
                ));
            }
        }
    }
    Ok(lines.join("\n\n"))
}

pub(crate) fn export(db: &Connection, ws: &Workspace, format: Format) -> Result<Vec<u8>> {
    let mut data = store::snapshot(db, ws.id)?;
    data["export_version"] = json!(2);
    data["event_seq"] = json!(data["events"][0]["seq"].as_i64().unwrap_or(0));
    if matches!(format, Format::Json) {
        return Ok(serde_json::to_vec_pretty(&data)?);
    }
    let md = markdown(&data)?;
    if matches!(format, Format::Md) {
        return Ok(md.into_bytes());
    }
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    zip.start_file("report.md", options)?;
    zip.write_all(md.as_bytes())?;
    zip.start_file("report.json", options)?;
    serde_json::to_writer_pretty(&mut zip, &data)?;
    let mut stmt = db.prepare("SELECT id,rev,body FROM plans ORDER BY id,rev")?;
    let mut plans = stmt.query([])?;
    while let Some(row) = plans.next()? {
        let id: String = row.get(0)?;
        let rev: i64 = row.get(1)?;
        zip.start_file(format!("plans/{id}-{rev}.json"), options)?;
        zip.write_all(row.get_ref(2)?.as_str()?.as_bytes())?;
    }
    let mut stmt = db.prepare("SELECT id,content FROM evidence WHERE workspace=? ORDER BY id")?;
    let mut files = stmt.query([ws.id.to_string()])?;
    while let Some(row) = files.next()? {
        let id: i64 = row.get(0)?;
        zip.start_file(format!("evidence/{id}.bin"), options)?;
        zip.write_all(row.get_ref(1)?.as_blob()?)?;
    }
    let runs = data["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["run"].as_str())
        .collect::<BTreeSet<_>>();
    for run in runs {
        let run = Uuid::parse_str(run)?.to_string();
        for file in ["replay.json", "uart.log", "frame.png", "report.json"] {
            let path = ws.runs().join(&run).join(file);
            if path.is_file() && path.canonicalize()? == path {
                zip.start_file(format!("{run}/{file}"), options)?;
                std::io::copy(&mut fs::File::open(path)?, &mut zip)?;
            }
        }
    }
    Ok(zip.finish()?.into_inner())
}
