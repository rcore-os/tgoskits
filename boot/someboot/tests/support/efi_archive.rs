use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) struct EfiArchive {
    directory: TemporaryDirectory,
}

impl EfiArchive {
    pub(crate) fn build(target: &str, features: &str) -> Self {
        let directory = TemporaryDirectory::new(target);
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let workspace_manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        run_output(
            Command::new(cargo)
                .args([
                    "build",
                    "--quiet",
                    "--package",
                    "someboot",
                    "--lib",
                    "--target",
                    target,
                    "--no-default-features",
                    "--features",
                    features,
                    "--target-dir",
                ])
                .arg(&directory.0)
                .arg("--manifest-path")
                .arg(workspace_manifest),
            &format!("compile someboot for {target} with {features}"),
        );
        // Multiple feature configurations can export the same entry symbol.
        // Only look for the archive produced by this invocation.
        Self { directory }
    }

    pub(crate) fn path(&self, crate_name: &str) -> PathBuf {
        find_archive(&self.directory.0, crate_name)
    }
}

struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    fn new(target: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must follow the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "someboot-efi-handoff-{target}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path)
            .unwrap_or_else(|error| panic!("create isolated target directory {path:?}: {error}"));
        Self(path)
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn find_archive(target_directory: &Path, crate_name: &str) -> PathBuf {
    let prefix = format!("lib{crate_name}-");
    let mut directories = vec![target_directory.to_path_buf()];
    let mut archives = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).expect("read isolated build directory") {
            let entry = entry.expect("read an archive directory entry");
            let path = entry.path();
            if entry.file_type().expect("read archive file type").is_dir() {
                directories.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".rlib"))
            {
                archives.push(path);
            }
        }
    }
    assert_eq!(
        archives.len(),
        1,
        "expected one {crate_name} archive under {target_directory:?}, found {archives:?}"
    );
    archives.pop().expect("the requested archive must exist")
}

fn run_output(command: &mut Command, operation: &str) -> String {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to {operation}: {error}"));
    assert!(
        output.status.success(),
        "failed to {operation}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("tool output must be UTF-8")
}
