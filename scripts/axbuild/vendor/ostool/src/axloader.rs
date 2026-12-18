//! Command-line input for the local axloader service.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use clap::Subcommand;
use tokio::sync::{mpsc, oneshot};

use crate::sterm::{AsyncTerminal, TerminalConfig};
#[derive(Debug, Subcommand)]
pub enum AxloaderCommand {
    /// Automatically discover/configure the UART and boot a kernel through axloader.
    Run {
        #[arg(long)]
        device: String,
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initramfs: Option<PathBuf>,
        #[arg(long)]
        cmdline: Option<String>,
    },
    /// Explicitly allow direct network boot without a serial tunnel.
    Continue {
        #[arg(long)]
        device: String,
    },
}

pub async fn execute(command: AxloaderCommand) -> anyhow::Result<()> {
    use ostool_service::axloader::Request;
    let request = match command {
        AxloaderCommand::Run {
            device,
            kernel,
            initramfs,
            cmdline,
        } => Request::Run {
            device,
            kernel: kernel.canonicalize()?,
            initramfs: initramfs.map(|p| p.canonicalize()).transpose()?,
            cmdline,
        },
        AxloaderCommand::Continue { device } => Request::Continue { device },
    };
    let (tx, rx) = mpsc::channel(256);
    let (input, output) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let attachment = tokio::spawn(crate::run::attachment::run(
        "axloader",
        request,
        tx,
        output,
        stopped,
        Arc::new(Mutex::new(Vec::new())),
    ));
    let result = AsyncTerminal::new(TerminalConfig::default())
        .run_with_write_ack(rx, input, |_, _| {})
        .await;
    let _ = stop.send(());
    let outcome = attachment.await?;
    result?;
    outcome.map(drop)
}
