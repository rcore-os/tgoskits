//! Identity follows a moved directory, but a copied directory gets a new UUID.
use std::{
    env,
    fs::{self, File},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Workspace {
    pub root: PathBuf,
    pub home: PathBuf,
    pub id: Uuid,
}

pub(crate) fn registry() -> Result<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
        .context("缺少用户状态目录")?;
    Ok(base.join("tgos-studio"))
}

pub(crate) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn load(path: impl AsRef<Path>) -> Result<Value> {
    let path = path.as_ref();
    serde_json::from_reader(File::open(path).with_context(|| path.display().to_string())?)
        .with_context(|| path.display().to_string())
}

pub(crate) fn save(path: impl AsRef<Path>, value: &impl serde::Serialize) -> Result<()> {
    let path = path.as_ref();
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("缺少父目录")?)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.persist(path)?;
    Ok(())
}

pub(crate) fn lock(dir: &Path, name: &str) -> Result<File> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)?;
    let file = File::options()
        .create(true)
        .append(true)
        .open(dir.join(name))?;
    file.lock()?;
    Ok(file)
}

impl Workspace {
    pub fn open() -> Result<Self> {
        let cwd = env::current_dir()?;
        let root = cwd
            .ancestors()
            .find(|p| {
                // An installed runtime must survive removal of the source package.
                p.join("tools/hardware-kit").is_dir()
                    || p.join(".tgos/studio/workspace.json").is_file()
            })
            .context("请在 TGOSKits 工作区内运行")?
            .to_owned();
        let home = root.join(".tgos/studio");
        let _guard = lock(&home, "identity.lock")?;
        let path = home.join("workspace.json");
        let meta = home.metadata()?;
        let key = json!([meta.dev(), meta.ino()]);
        let prior = if path.try_exists()? {
            load(&path)?
        } else {
            Value::Null
        };
        let id = if prior["key"] == key {
            serde_json::from_value(prior["id"].clone())?
        } else {
            let id = Uuid::new_v4();
            save(path, &json!({"id": id, "key": key}))?;
            id
        };
        Ok(Self { root, home, id })
    }

    pub fn runs(&self) -> PathBuf {
        self.root.join("target/hardware/runs")
    }

    pub fn read<T>(&self, op: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transaction(TransactionBehavior::Deferred, op)
    }

    pub fn write<T>(&self, op: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transaction(TransactionBehavior::Immediate, op)
    }

    fn transaction<T>(
        &self,
        behavior: TransactionBehavior,
        op: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut db = Connection::open(self.home.join("studio.db"))?;
        db.busy_timeout(Duration::from_secs(10))?;
        let tx = db.transaction_with_behavior(behavior)?;
        tx.execute_batch(include_str!("schema.sql"))?;
        let result = op(&tx)?;
        tx.commit()?;
        Ok(result)
    }
}
