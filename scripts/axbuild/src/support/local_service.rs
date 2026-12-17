use std::time::Duration;

use anyhow::{Context, bail};
use tokio::time::Instant;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Makes the local ostool service reachable for a runner invocation.
///
/// Embedded callers have no `ostool` CLI executable to launch, so when no local
/// service is running, serve it in-process for the lifetime of this command.
pub(crate) async fn ensure_running() -> anyhow::Result<()> {
    if ostool_service::lifecycle::connect(false).await.is_ok() {
        return Ok(());
    }

    let service = tokio::spawn(ostool_service::lifecycle::run());
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if ostool_service::lifecycle::connect(false).await.is_ok() {
            return Ok(());
        }
        if service.is_finished() {
            return match service.await {
                Ok(Ok(())) => ostool_service::lifecycle::connect(false)
                    .await
                    .map(|_| ())
                    .context("local ostool service stopped before accepting connections"),
                Ok(Err(error)) => Err(error).context("failed to start local ostool service"),
                Err(error) => Err(error).context("local ostool service task failed"),
            };
        }
        if Instant::now() >= deadline {
            service.abort();
            bail!("timed out starting local ostool service");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
