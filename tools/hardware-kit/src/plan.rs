//! The schema owns the wire format. Validate references and propagate blockers
//! in dependency order, including forward references, without recursion.
use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    schema_version: u32,
    pub plan_id: String,
    pub revision: i64,
    pub target: Target,
    pub goal: String,
    routes: Vec<String>,
    facts: Vec<Fact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stages: Option<Vec<Stage>>,
    pub steps: Vec<Step>,
    #[serde(skip)]
    pub blocked: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Target {
    id: String,
    pub kind: String,
    pub preset: String,
    identity: String,
}

#[derive(Serialize, Deserialize)]
struct Fact {
    id: String,
    status: String,
    source: String,
}

#[derive(Serialize, Deserialize)]
struct Stage {
    id: String,
    title: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Step {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Vec<String>>,
    pub needs: Vec<String>,
    pub requires: Vec<String>,
    pub acceptance: String,
}

fn index<'a>(items: impl Iterator<Item = &'a String>) -> Result<HashSet<&'a str>> {
    let mut ids = HashSet::new();
    for id in items {
        ensure!(ids.insert(id.as_str()), "重复 ID {id}");
    }
    Ok(ids)
}

impl Plan {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let schema: Value = serde_json::from_str(include_str!("../spec/plan.schema.json"))?;
        let validator = jsonschema::validator_for(&schema).map_err(|e| anyhow::anyhow!("{e}"))?;
        let raw: Value = serde_json::from_slice(bytes)?;
        validator
            .validate(&raw)
            .map_err(|e| anyhow::anyhow!("{} {e}", e.instance_path()))?;
        // Deserialize from the original bytes to reject duplicate struct keys.
        let mut plan: Self = serde_json::from_slice(bytes)?;
        plan.blocked = plan.check_graph()?;
        Ok(plan)
    }

    fn check_graph(&self) -> Result<BTreeSet<String>> {
        let ids = index(self.steps.iter().map(|s| &s.id))?;
        let facts = index(self.facts.iter().map(|s| &s.id))?;
        let stages = index(self.stages.iter().flatten().map(|s| &s.id))?;
        let missing: HashSet<_> = self
            .facts
            .iter()
            .filter(|f| f.status != "supported")
            .map(|f| &f.id)
            .collect();
        let mut pending = Vec::new();
        let mut dependents: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut ready = Vec::new();
        for (i, step) in self.steps.iter().enumerate() {
            if let Some(stage) = &step.stage {
                ensure!(stages.contains(stage.as_str()), "未定义阶段 {stage}");
            }
            for fact in &step.requires {
                ensure!(facts.contains(fact.as_str()), "未定义事实 {fact}");
            }
            for need in &step.needs {
                ensure!(ids.contains(need.as_str()), "未定义节点 {need}");
                dependents.entry(need).or_default().push(i);
            }
            pending.push(step.needs.len());
            if step.needs.is_empty() {
                ready.push(i);
            }
        }
        let mut blocked = BTreeSet::new();
        while let Some(i) = ready.pop() {
            let step = &self.steps[i];
            if step.requires.iter().any(|r| missing.contains(r))
                || step.needs.iter().any(|n| blocked.contains(n.as_str()))
            {
                blocked.insert(step.id.clone());
            }
            for &j in dependents.get(step.id.as_str()).into_iter().flatten() {
                pending[j] -= 1;
                if pending[j] == 0 {
                    ready.push(j);
                }
            }
        }
        ensure!(pending.iter().all(|&n| n == 0), "循环依赖");
        Ok(blocked)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    #[test]
    fn check_references_and_reject_execution_fields() {
        let example = include_bytes!("../examples/qemu-input.json");
        let base: Value = serde_json::from_slice(example).unwrap();
        assert!(Plan::load(example).unwrap().blocked.is_empty());
        let board = Plan::load(include_bytes!("../examples/opi-usb.json")).unwrap();
        assert!(board.blocked.contains("loopback"));
        let first = &base["steps"][0]["id"];
        for (path, value) in [
            ("/steps/0/needs", json!(["unknown-step"])),
            ("/steps/0/requires", json!(["unknown-fact"])),
            (
                "/steps/0/needs",
                json!([base["steps"].as_array().unwrap().last().unwrap()["id"]]),
            ),
            ("/steps/0/needs", json!([first])),
            ("/steps/1/id", first.clone()),
            ("/facts/1/id", base["facts"][0]["id"].clone()),
            ("/steps/1/needs", json!([first, first])),
            ("/revision", json!(0)),
            ("/routes", json!(["R5"])),
            ("/facts/0/status", json!("verified")),
            ("/steps/0/acceptance", json!("  ")),
        ] {
            let mut plan = base.clone();
            *plan.pointer_mut(path).unwrap() = value;
            assert!(
                Plan::load(&serde_json::to_vec(&plan).unwrap()).is_err(),
                "{path}"
            );
        }
        for (parent, key, value) in [
            ("/steps/0", "command", json!("echo")),
            ("/steps/0", "x", json!(42)),
            ("/steps/0", "status", json!("verified")),
            ("/target", "approved", json!(true)),
            ("/steps/0", "stage", json!("unknown")),
        ] {
            let mut plan = base.clone();
            plan.pointer_mut(parent).unwrap()[key] = value;
            assert!(
                Plan::load(&serde_json::to_vec(&plan).unwrap()).is_err(),
                "{key}"
            );
        }
        let duplicate = String::from_utf8_lossy(example).replacen('{', r#"{"revision": 3,"#, 1);
        assert!(Plan::load(duplicate.as_bytes()).is_err());
    }
}
