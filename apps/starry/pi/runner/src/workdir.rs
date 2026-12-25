//! Isolated workdir guard and offline Pi CLI configuration helpers.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};

pub const MOCK_PROVIDER: &str = "mock-anthropic";
pub const MOCK_MODEL: &str = "mock-claude";

pub struct WorkdirGuard(PathBuf);

impl WorkdirGuard {
    pub fn create(override_root: Option<PathBuf>, default_prefix: &str) -> Result<Self, String> {
        let abs = match override_root {
            Some(root) => {
                let abs = if root.is_absolute() {
                    root
                } else {
                    std::env::current_dir()
                        .map_err(|e| format!("current_dir: {e}"))?
                        .join(root)
                };
                fs::create_dir(&abs).map_err(|e| {
                    if e.kind() == ErrorKind::AlreadyExists {
                        format!("refusing to use existing workdir {}", abs.display())
                    } else {
                        format!("create {}: {e}", abs.display())
                    }
                })?;
                abs
            }
            None => Self::create_unique_in(Path::new("/var/tmp"), default_prefix)?,
        };
        let guard = Self(abs);
        for sub in ["home", "work"] {
            let p = guard.0.join(sub);
            fs::create_dir(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        }
        Ok(guard)
    }

    pub fn home_dir(&self) -> PathBuf {
        self.0.join("home")
    }

    pub fn work_dir(&self) -> PathBuf {
        self.0.join("work")
    }

    fn create_unique_in(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", parent.display()))?;
        let pid = std::process::id();
        for seq in 0..64u32 {
            let candidate = parent.join(format!("{prefix}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create {}: {e}", candidate.display())),
            }
        }
        Err(format!(
            "failed to allocate unique workdir under {}",
            parent.display()
        ))
    }
}

impl Drop for WorkdirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn write_mock_models_json(
    home_dir: &Path,
    base_url: &str,
    api_key: &str,
) -> Result<(), String> {
    let agent_dir = home_dir.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir)
        .map_err(|e| format!("create {}: {e}", agent_dir.display()))?;
    let models_json = format!(
        r#"{{
  "providers": {{
    "{MOCK_PROVIDER}": {{
      "baseUrl": "{base_url}",
      "api": "anthropic-messages",
      "apiKey": "{api_key}",
      "models": [
        {{
          "id": "{MOCK_MODEL}",
          "name": "Mock Claude",
          "reasoning": false,
          "input": ["text"],
          "contextWindow": 128000,
          "maxTokens": 8192
        }}
      ]
    }}
  }}
}}
"#
    );
    let path = agent_dir.join("models.json");
    fs::write(&path, models_json).map_err(|e| format!("write {}: {e}", path.display()))
}

pub fn configure_offline_pi_cmd(
    pi_bin: &str,
    home_dir: &Path,
    work_dir: &Path,
    base_url: &str,
    api_key: &str,
) -> Result<Command, String> {
    write_mock_models_json(home_dir, base_url, api_key)?;
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/sbin".into());
    let mut cmd = Command::new(pi_bin);
    cmd.current_dir(work_dir);
    for key in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("PATH", path_env)
        .env("HOME", home_dir)
        .env("PI_OFFLINE", "1")
        .env("ANTHROPIC_API_KEY", api_key)
        .env("NO_COLOR", "1");

    cmd.args([
        "--provider",
        MOCK_PROVIDER,
        "--model",
        MOCK_MODEL,
        "--api-key",
        api_key,
        "--offline",
        "--no-session",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-context-files",
    ]);
    Ok(cmd)
}

pub fn shell_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}
