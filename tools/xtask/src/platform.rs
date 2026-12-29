//! Export the platform and its local dependency closure into a fresh workspace.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use toml::{Table, Value};

const HELLO_WORLD: &str = "arceos-helloworld";
const ARCEOS_RUNNER: &str = "apps/arceos/runner";

#[derive(Parser)]
#[command(name = "cargo xtask platform")]
struct Options {
    #[command(subcommand)]
    command: PlatformCommand,
}

#[derive(Subcommand)]
enum PlatformCommand {
    /// Copy a buildable official platform and its unpublished dependencies.
    Export {
        #[arg(long, default_value = "axplat-dyn", value_parser = ["axplat-dyn"])]
        platform: String,
        #[arg(long, value_enum)]
        kernel: Kernel,
        /// ArceOS application library included in the exported project.
        #[arg(long)]
        package: Option<String>,
        /// New directory. Existing projects are never overwritten.
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Kernel {
    Arceos,
    Starry,
    Axvisor,
}

pub fn run(root: &Path, arguments: impl Iterator<Item = OsString>) -> Result<()> {
    let options = Options::parse_from(std::iter::once("platform".into()).chain(arguments));
    let PlatformCommand::Export {
        platform,
        kernel,
        package,
        output,
    } = options.command;
    let (name, app) = match kernel {
        Kernel::Arceos => (
            "arceos",
            Some(package.unwrap_or_else(|| HELLO_WORLD.into())),
        ),
        Kernel::Starry | Kernel::Axvisor => {
            ensure!(
                package.is_none(),
                "--package only selects an ArceOS application"
            );
            (
                if matches!(kernel, Kernel::Starry) {
                    "starry"
                } else {
                    "axvisor"
                },
                None,
            )
        }
    };
    ensure!(!output.exists(), "{} already exists", output.display());
    let runner_app = app.as_deref().filter(|app| *app != HELLO_WORLD);
    let entry = if runner_app.is_some() {
        PathBuf::from(ARCEOS_RUNNER)
    } else {
        PathBuf::from(format!("platforms/{platform}/bin/{name}"))
    };
    let mut image = manifest(&root.join(&entry))?;
    if let Some(app) = &app {
        select_application(&mut image, app)?;
    }

    let mut workspace = manifest(root)?;
    let mut packages = BTreeMap::new();
    let mut inherited = BTreeSet::new();
    collect_packages(
        root,
        &workspace,
        &entry,
        image,
        &mut packages,
        &mut inherited,
    )?;
    let tools = PathBuf::from("tools/axbuild");
    collect_packages(
        root,
        &workspace,
        &tools,
        manifest(&root.join(&tools))?,
        &mut packages,
        &mut inherited,
    )?;
    inherited.extend(["axbuild".to_owned(), "tokio".to_owned()]);
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let dest = stage.path();
    copy_sources(root, dest, &entry, name, &packages)?;
    write_workspace(dest, &mut workspace, &entry, &packages, &inherited)?;
    if let Some(app) = runner_app {
        fs::write(
            dest.join(&entry).join("src/application.rs"),
            format!("pub use {}::run;\n", app.replace('-', "_")),
        )?;
    }
    fs::rename(dest, &output)?;
    println!("{}  {}", output.display(), entry.display());
    Ok(())
}

fn manifest(directory: &Path) -> Result<Table> {
    let path = directory.join("Cargo.toml");
    fs::read_to_string(&path)?
        .parse()
        .with_context(|| path.display().to_string())
}

fn select_application(image: &mut Table, app: &str) -> Result<()> {
    let selected = format!("app-{app}");
    let features = image["features"]
        .as_table_mut()
        .context("missing features")?;
    ensure!(
        features.contains_key(&selected),
        "unknown application {app}"
    );
    features.retain(|name, _| !name.starts_with("app-") || name == selected);
    features.insert(
        "default".into(),
        Value::Array(vec![Value::String(selected)]),
    );
    image["dependencies"]
        .as_table_mut()
        .context("missing dependencies")?
        .retain(|name, entry| {
            name == app || entry.get("optional").and_then(Value::as_bool) != Some(true)
        });
    Ok(())
}

// Preserve relative paths and workspace inheritance, including target-specific
// manifests. Cargo resolves optional and development dependencies when locking.
fn collect_packages(
    root: &Path,
    workspace: &Table,
    path: &Path,
    package: Table,
    packages: &mut BTreeMap<PathBuf, Table>,
    inherited: &mut BTreeSet<String>,
) -> Result<()> {
    if packages.contains_key(path) {
        return Ok(());
    }
    let mut pending = BTreeSet::new();
    let targets = package
        .get("target")
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(Value::as_table));
    for config in std::iter::once(&package).chain(targets) {
        for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
            let Some(entries) = config.get(key).and_then(Value::as_table) else {
                continue;
            };
            for (name, value) in entries {
                let (base, source) =
                    if value.get("workspace").and_then(Value::as_bool) == Some(true) {
                        inherited.insert(name.clone());
                        (
                            root.to_path_buf(),
                            &workspace["workspace"]["dependencies"][name],
                        )
                    } else {
                        (root.join(path), value)
                    };
                if let Some(local) = source.get("path").and_then(Value::as_str) {
                    pending.insert(
                        base.join(local)
                            .canonicalize()?
                            .strip_prefix(root)?
                            .to_path_buf(),
                    );
                }
            }
        }
    }
    packages.insert(path.to_path_buf(), package);
    for dependency in pending {
        if !packages.contains_key(&dependency) {
            let package = manifest(&root.join(&dependency))?;
            collect_packages(root, workspace, &dependency, package, packages, inherited)?;
        }
    }
    Ok(())
}

fn copy_sources(
    root: &Path,
    dest: &Path,
    entry: &Path,
    kernel: &str,
    packages: &BTreeMap<PathBuf, Table>,
) -> Result<()> {
    let listing = Command::new("git")
        .args(["ls-files", "-z", "--"])
        .args(packages.keys())
        .args([
            "rust-toolchain.toml",
            "Cargo.lock",
            "tools/targets",
            "LICENSE*",
        ])
        .current_dir(root)
        .output()?;
    ensure!(
        listing.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    // The runner gets a pruned selector below; Hello World needs none.
    let application = (kernel == "arceos").then(|| entry.join("src/application.rs"));
    for file in listing.stdout.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        let path = Path::new(std::str::from_utf8(file)?);
        if application.as_deref() == Some(path) || !belongs_to_entry(path, kernel, packages) {
            continue;
        }
        let source = root.join(path).canonicalize()?;
        ensure!(
            source.starts_with(root),
            "source outside checkout: {}",
            path.display()
        );
        let target = dest.join(path);
        fs::create_dir_all(target.parent().context("missing package directory")?)?;
        fs::copy(&source, &target).with_context(|| source.display().to_string())?;
    }
    Ok(())
}

// The platform library contains sibling binaries and board presets. Copy
// shared hardware and firmware, but only the selected system's sources.
fn belongs_to_entry(path: &Path, kernel: &str, packages: &BTreeMap<PathBuf, Table>) -> bool {
    let Ok(relative) = path.strip_prefix("platforms/axplat-dyn") else {
        return true;
    };
    if relative.starts_with("bin") || relative.starts_with("adapters") {
        return path
            .ancestors()
            .take_while(|p| *p != Path::new("platforms/axplat-dyn"))
            .any(|p| packages.contains_key(p));
    }
    if let Ok(board) = relative.strip_prefix("boards")
        && let Some(owner) = board.iter().nth(1)
        && matches!(owner.to_str(), Some("arceos" | "starry" | "axvisor"))
    {
        return owner == kernel;
    }
    true
}

fn write_workspace(
    dest: &Path,
    workspace: &mut Table,
    entry: &Path,
    packages: &BTreeMap<PathBuf, Table>,
    inherited: &BTreeSet<String>,
) -> Result<()> {
    let settings = workspace["workspace"]
        .as_table_mut()
        .context("missing workspace")?;
    settings.remove("metadata");
    settings.remove("exclude");
    settings.insert(
        "members".into(),
        Value::Array(
            packages
                .keys()
                .map(|p| Value::String(p.display().to_string()))
                .chain([Value::String("tools/xtask".into())])
                .collect(),
        ),
    );
    settings.insert(
        "default-members".into(),
        Value::Array(vec![Value::String(entry.display().to_string())]),
    );
    settings["dependencies"]
        .as_table_mut()
        .context("missing workspace dependencies")?
        .retain(|name, _| inherited.contains(name));
    fs::write(dest.join("Cargo.toml"), toml::to_string(workspace)?)?;
    fs::write(
        dest.join(entry).join("Cargo.toml"),
        toml::to_string(&packages[entry])?,
    )?;
    fs::create_dir_all(dest.join(".cargo"))?;
    fs::write(
        dest.join(".cargo/config.toml"),
        "[alias]\nxtask = \"run -p platform-build --\"\n",
    )?;
    fs::create_dir_all(dest.join("tools/xtask/src"))?;
    fs::write(
        dest.join("tools/xtask/Cargo.toml"),
        r#"[package]
name = "platform-build"
edition.workspace = true
version = "0.1.0"
publish = false

[dependencies]
axbuild.workspace = true
tokio = { workspace = true, features = ["full"] }
"#,
    )?;
    fs::write(
        dest.join("tools/xtask/src/main.rs"),
        r#"#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    axbuild::run().await?;
    Ok(())
}
"#,
    )?;
    Ok(())
}
