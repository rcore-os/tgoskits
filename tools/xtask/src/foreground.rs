//! Host the foreground QEMU transport inside the invocation, including on clean CI workers.
use std::{env, future::Future, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use ostool_service::lifecycle;
use tokio::time;

pub fn private_service() -> bool {
    env::var_os("TG_EXECUTION_DIR").is_some_and(|dir| {
        env::var_os("OSTOOL_SERVICE_DIR").as_deref()
            == Some(PathBuf::from(dir).join("service").as_os_str())
    })
}

pub async fn run<T>(execute: impl Future<Output = Result<T>>) -> Result<T> {
    // The service publishes its endpoint atomically after binding. Don't let the SDK
    // attempt to start a separate CLI while the listener is being initialized.
    let metadata = lifecycle::directory()?.join("endpoint.json");
    // Nested QEMU invocations (e.g. the LoongArch loader smoke test) inherit
    // the parent's private directory. Only its owner starts and stops the service.
    if metadata.is_file() && lifecycle::connect(false).await.is_ok() {
        return execute.await;
    }
    let mut service = tokio::spawn(lifecycle::run());
    let ready = async {
        loop {
            if metadata.is_file()
                && let Ok(endpoint) = lifecycle::connect(false).await
            {
                return endpoint;
            }
            time::sleep(Duration::from_millis(40)).await;
        }
    };
    let endpoint = tokio::select! {
        result = &mut service => {
            result??;
            anyhow::bail!("QEMU service exited before startup")
        }
        endpoint = time::timeout(Duration::from_secs(15),ready) =>
            endpoint.context("QEMU service startup timed out")?,
    };
    let result = execute.await;
    let stop = endpoint.stop().await;
    let value = result?;
    stop?;
    service.await??;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nested_tasks_preserve_results_and_service() -> Result<()> {
        const CHILD: &str = "TG_XTASK_FOREGROUND_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            // The service directory is process-wide. Never borrow the user's service
            // or change the environment of other tests running in parallel.
            let root = tempfile::tempdir()?;
            let output = tokio::process::Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "foreground::tests::nested_tasks_preserve_results_and_service",
                ])
                .env(CHILD, "1")
                .env("OSTOOL_SERVICE_DIR", root.path().join("service"))
                .output()
                .await?;
            root.close()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let owner = run(async {
            let code = run(async { Ok(37) }).await?;
            let failure = run::<()>(async { anyhow::bail!("nested task failed") }).await;
            lifecycle::connect(false).await?;
            Ok((code, failure))
        });
        let (code, failure) = time::timeout(Duration::from_secs(30), owner).await??;
        assert_eq!(code, 37);
        assert_eq!(failure.unwrap_err().to_string(), "nested task failed");
        assert!(!lifecycle::directory()?.join("endpoint.json").try_exists()?);
        Ok(())
    }
}
