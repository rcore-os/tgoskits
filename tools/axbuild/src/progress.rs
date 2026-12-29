//! Optional local event sink supplied by the host command.
use std::{fs::OpenOptions, io::Write, path::PathBuf};

pub(crate) fn report(name: &str, status: &str, total: usize) {
    let Some(dir) = std::env::var_os("TG_EXECUTION_DIR") else {
        return;
    };
    let event = serde_json::json!({"name":name,"status":status,"total":total});
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(PathBuf::from(dir).join("events.jsonl"))
    {
        let _ = file.write_all(format!("{event}\n").as_bytes());
    }
}
