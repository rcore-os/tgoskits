//! Real-side-effect assertion helpers shared by dimensions.
//!
//! Everything here is plain `std`: dimensions assert what actually happened on
//! disk or in a child process, never what the harness claimed.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

/// Assert that `path` contains exactly `expected`.
///
/// The error names both lengths and, on a content mismatch, the first differing
/// byte offset so a failing matrix row is diagnosable without a log dump.
pub fn assert_file_bytes(path: &Path, expected: &[u8]) -> Result<(), String> {
    let actual = fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    if actual == expected {
        return Ok(());
    }

    let common = actual
        .iter()
        .zip(expected.iter())
        .position(|(got, want)| got != want);

    match common {
        Some(index) => Err(format!(
            "{} differs at byte {index}: got 0x{:02x}, expected 0x{:02x} ({} bytes on disk, {} \
             expected)",
            path.display(),
            actual[index],
            expected[index],
            actual.len(),
            expected.len()
        )),
        None => {
            let shared = actual.len().min(expected.len());
            Err(format!(
                "{} length mismatch: {} bytes on disk, {} expected (contents agree on the first \
                 {shared} bytes)",
                path.display(),
                actual.len(),
                expected.len()
            ))
        }
    }
}

/// Run `cmd` with `sh -c` in `workdir`, capturing stdout/stderr.
///
/// Only a failure to spawn the shell is an error; a non-zero exit status is a
/// normal [`Output`] for callers to inspect.
pub fn run_shell(workdir: &Path, cmd: &str) -> Result<Output, String> {
    Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(workdir)
        .output()
        .map_err(|err| format!("spawn `sh -c {cmd}` in {}: {err}", workdir.display()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-suite-assert-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn assert_file_bytes_accepts_exact_bytes() {
        let dir = temp_dir("ok");
        let path = dir.join("data.txt");
        fs::write(&path, "你好\n").expect("write file");

        assert!(assert_file_bytes(&path, "你好\n".as_bytes()).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn assert_file_bytes_reports_first_difference_and_lengths() {
        let dir = temp_dir("mismatch");
        let path = dir.join("data.txt");
        fs::write(&path, b"abd").expect("write file");

        let err = assert_file_bytes(&path, b"abc").expect_err("contents differ");
        assert!(err.contains("byte 2"), "{err}");
        assert!(err.contains("3 bytes on disk, 3 expected"), "{err}");

        let err = assert_file_bytes(&path, b"abd!").expect_err("lengths differ");
        assert!(err.contains("3 bytes on disk, 4 expected"), "{err}");
        assert!(err.contains("first 3 bytes"), "{err}");

        let missing = dir.join("absent.txt");
        assert!(assert_file_bytes(&missing, b"x").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_shell_runs_in_workdir_and_returns_status() {
        let dir = temp_dir("shell");
        fs::write(dir.join("marker"), "in-workdir").expect("write marker");

        let output = run_shell(&dir, "cat marker").expect("spawn shell");
        assert!(output.status.success(), "exit: {}", output.status);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "in-workdir");

        let output = run_shell(&dir, "printf boom >&2; exit 3").expect("spawn shell");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stderr), "boom");

        let _ = fs::remove_dir_all(&dir);
    }
}
