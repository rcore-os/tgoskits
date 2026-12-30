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
        return axbuild::run().await;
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
