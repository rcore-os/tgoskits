//! Main ostool CLI argument parsing and command dispatch.

use std::{io::Read as _, path::PathBuf, process::ExitCode};

use anyhow::{Context as _, Result};
use clap::*;
use colored::Colorize as _;
use env_logger::Env;

use log::info;
use ostool::{
    auth::token_manager::TokenManager,
    board,
    build::{self, CargoQemuRunnerArgs, CargoRunnerKind, CargoUbootRunnerArgs},
    invocation::{Invocation, InvocationOptions},
    menuconfig::{MenuConfigHandler, MenuConfigMode},
    run::{
        qemu::{QemuConfig, RunQemuOptions},
        uboot::UbootConfig,
    },
    utils::format_local_time,
};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Cli {
    #[arg(short, long)]
    manifest: Option<PathBuf>,
    #[command(subcommand)]
    command: SubCommands,
}

#[derive(Subcommand, Debug)]
enum DeviceCommand {
    Scan,
}

#[derive(Subcommand, Debug)]
enum JobCommand {
    List,
    Status {
        id: String,
    },
    Log {
        id: String,
    },
    Cancel {
        id: String,
    },
    /// Observe the local interactive job without acquiring input.
    Attach {
        id: String,
        #[arg(long, required = true)]
        observe: bool,
    },
    Wait {
        id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long,default_value="attention",value_parser=["attention","exit"])]
        until: String,
        #[arg(long)]
        json: bool,
    },
    Frame {
        id: String,
        #[arg(long)]
        output: PathBuf,
    },
    Inspect {
        id: String,
    },
    /// Send one typed input action on stdin. Claims expire after five seconds.
    Input {
        id: String,
    },
}

async fn interactive_job(command: JobCommand) -> Result<()> {
    use std::io::Write;
    let endpoint = ostool_service::lifecycle::connect(false).await?;
    let client = endpoint.client()?;
    let id = match &command {
        JobCommand::Attach { id, .. }
        | JobCommand::Wait { id, .. }
        | JobCommand::Inspect { id }
        | JobCommand::Frame { id, .. }
        | JobCommand::Input { id } => id,
        _ => anyhow::bail!("expected interactive job"),
    };
    anyhow::ensure!(
        !id.is_empty() && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
        "invalid job ID"
    );
    let url = format!("{}/api/v1/service/interactive/{id}", endpoint.url());
    let mut offset = 0;
    loop {
        let info = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        let active = matches!(
            info["job"]["phase"].as_str(),
            Some("running" | "queued" | "canceling")
        );
        match &command {
            JobCommand::Frame { output, .. } => {
                let bytes = client
                    .get(format!("{url}/frame"))
                    .send()
                    .await?
                    .error_for_status()?
                    .bytes()
                    .await?;
                std::fs::write(output, bytes)?;
                break;
            }
            JobCommand::Input { .. } => {
                let action: serde_json::Value = serde_json::from_reader(std::io::stdin())?;
                let reply = client
                    .post(format!("{url}/input"))
                    .json(&action)
                    .send()
                    .await?
                    .error_for_status()?
                    .text()
                    .await?;
                println!("{reply}");
                break;
            }
            JobCommand::Attach { .. } => {
                let bytes = info["job"]["bytes"].as_u64().context("byte count")?;
                if bytes > offset {
                    let response = client
                        .get(format!("{url}/uart/{offset}"))
                        .send()
                        .await?
                        .error_for_status()?;
                    let start: u64 = response
                        .headers()
                        .get("x-uart-offset")
                        .context("missing UART offset")?
                        .to_str()?
                        .parse()?;
                    if start > offset {
                        eprintln!("UART gap: {} bytes", start - offset);
                    }
                    let log = response.bytes().await?;
                    std::io::stdout().write_all(&log)?;
                    offset = start + log.len() as u64;
                }
                if !active {
                    break;
                }
            }
            JobCommand::Wait { after, until, .. }
                if active
                    && (until == "exit"
                        || info["ready"] != true
                        || info["sequence"].as_u64().unwrap_or(0) <= *after) => {}
            _ => {
                println!("{info}");
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Ok(())
}

#[derive(Subcommand, Debug)]
enum ServiceCommand {
    Start,
    Status,
    Stop,
    Run,
}

#[derive(Subcommand, Debug)]
enum SubCommands {
    /// Inspect or cancel a job. Status and list use JSON, log writes raw bytes.
    Job {
        #[command(flatten)]
        server: BoardServerArgs,
        #[command(subcommand)]
        command: JobCommand,
    },
    /// Open the optional per-user Web Studio.
    Studio {
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        /// Explicit client-side address for SSH forwarding.
        #[arg(long, requires = "listen")]
        browser: Option<std::net::SocketAddr>,
        #[arg(long)]
        workspace: Option<String>,
        /// Print the private listener URL and one-use pairing ticket as JSON.
        #[arg(long, requires = "listen", conflicts_with = "doctor")]
        json: bool,
        #[arg(long)]
        doctor: bool,
        /// Submit a versioned prepared application from a native build tool.
        #[arg(long, conflicts_with_all=["doctor","listen","workspace"])]
        submit: Option<PathBuf>,
    },
    /// Discover ports through the local service.
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    /// Manage the per-user hardware service.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    Axloader {
        #[command(subcommand)]
        command: ostool::axloader::AxloaderCommand,
    },
    Build {
        /// Path to the build configuration file
        #[arg(short, long)]
        config: Option<PathBuf>,
        #[command(flatten)]
        cargo_selector: CargoSelectorArgs,
    },
    Run {
        #[command(subcommand)]
        command: RunSubCommands,
    },
    Board(BoardArgs),
    /// Authenticate with an ostool board service.
    Login(LoginArgs),
    /// Remove stored authentication credentials for an ostool board service.
    Logout(BoardServerArgs),
    /// Inspect authentication state.
    Auth(AuthArgs),
    Menuconfig {
        /// Menu configuration mode (qemu or uboot)
        #[arg(value_enum)]
        mode: Option<MenuConfigMode>,
    },
}

#[derive(Args, Debug, Default, Clone)]
struct BoardServerArgs {
    /// Complete board service URL, for example https://board.example.com
    #[arg(long)]
    server: Option<String>,
    /// Override the port in `--server` or the configured server URL.
    #[arg(long)]
    port: Option<u16>,
}

#[derive(Args, Debug)]
struct LoginArgs {
    #[command(flatten)]
    server: BoardServerArgs,
    /// Read a personal access token from standard input instead of using browser login.
    #[arg(long)]
    with_token: bool,
}

#[derive(Args, Debug)]
struct AuthArgs {
    #[command(subcommand)]
    command: AuthSubCommands,
}

#[derive(Subcommand, Debug)]
enum AuthSubCommands {
    Status(BoardServerArgs),
}

#[derive(Args, Debug)]
struct BoardArgs {
    #[command(subcommand)]
    command: BoardSubCommands,
}

#[derive(Subcommand, Debug)]
enum BoardSubCommands {
    /// Print the local registration schema as JSON.
    Schema,
    /// List board types at the configured endpoint as JSON.
    Types(BoardServerArgs),
    /// List local registrations or save a JSON registration read from stdin.
    Local {
        #[arg(long, conflicts_with = "update")]
        create: bool,
        #[arg(long)]
        update: Option<String>,
    },
    /// Register a local board from a server board TOML file.
    Setup {
        file: PathBuf,
    },
    Ls(BoardServerArgs),
    Connect(BoardConnectArgs),
    Run(BoardRunArgs),
    Config,
}

#[derive(Args, Debug)]
struct RunQemuCommand {
    /// Path to the build configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    cargo_selector: CargoSelectorArgs,
    #[command(flatten)]
    qemu: QemuArgs,
}

#[derive(Args, Debug)]
struct RunUbootCommand {
    /// Path to the build configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    cargo_selector: CargoSelectorArgs,
    #[command(flatten)]
    uboot: UbootArgs,
}

#[derive(Args, Debug, Default, Clone)]
struct CargoSelectorArgs {
    /// Override the Cargo package from the build configuration
    #[arg(long)]
    package: Option<String>,
    /// Select a Cargo binary target within the selected package
    #[arg(long, conflicts_with = "test")]
    bin: Option<String>,
    /// Select a Cargo test target within the selected package
    #[arg(long, conflicts_with = "bin")]
    test: Option<String>,
}

impl CargoSelectorArgs {
    fn is_empty(&self) -> bool {
        self.package.is_none() && self.bin.is_none() && self.test.is_none()
    }
}

fn parse_resource_wait(value: &str) -> Result<std::time::Duration, String> {
    let (number, scale) = if let Some(ms) = value.strip_suffix("ms") {
        (ms, 1)
    } else if let Some(minutes) = value.strip_suffix('m') {
        (minutes, 60000)
    } else {
        (value.strip_suffix('s').unwrap_or(value), 1000)
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .map(std::time::Duration::from_millis)
        .ok_or_else(|| "expected an integer with ms, s or m".into())
}

#[derive(Args, Debug)]
struct BoardRunArgs {
    /// Allocate this exact board ID within the selected type.
    #[arg(long, alias = "board-id")]
    board: Option<String>,
    /// Time to wait for resources (e.g. 500ms, 60s, 2m). Zero returns Busy immediately.
    #[arg(long,default_value="60s",value_parser=parse_resource_wait)]
    wait_timeout: std::time::Duration,
    /// Path to the build configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    cargo_selector: CargoSelectorArgs,
    /// Path to the board runner configuration file, defaults to `pwd/.board.toml`
    #[arg(long = "board-config")]
    board_config: Option<PathBuf>,
    /// Override board type from the board runner configuration
    #[arg(short = 'b', long)]
    board_type: Option<String>,
    #[command(flatten)]
    server: BoardServerArgs,
}

#[derive(Args, Debug)]
struct BoardConnectArgs {
    /// Board type to allocate and connect
    #[arg(short = 'b', long)]
    board_type: String,
    /// Specific board ID to allocate and connect
    #[arg(long)]
    board_id: Option<String>,
    #[command(flatten)]
    server: BoardServerArgs,
}

#[derive(Subcommand, Debug)]
enum RunSubCommands {
    Qemu(RunQemuCommand),
    Uboot(RunUbootCommand),
}

#[derive(Args, Debug, Default)]
pub struct QemuArgs {
    /// Path to the qemu configuration file
    ///
    /// Default behavior when not specified:
    /// - Cargo build system: use the target package directory
    /// - Custom build system: use the workspace directory
    /// - With architecture detected: .qemu-{arch}.toml (e.g., .qemu-aarch64.toml)
    /// - Without architecture: .qemu.toml
    #[arg(short, long)]
    qemu_config: Option<PathBuf>,
    #[arg(short, long)]
    debug: bool,
    /// Dump DTB file
    #[arg(long)]
    dtb_dump: bool,
}

#[derive(Args, Debug)]
pub struct UbootArgs {
    /// Path to the uboot configuration file, default to '.uboot.toml'
    #[arg(short, long)]
    uboot_config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    match try_main().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            report_error(&err);
            ExitCode::FAILURE
        }
    }
}

/// Parses the CLI and dispatches the selected ostool subcommand.
async fn try_main() -> Result<()> {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let Cli { manifest, command } = Cli::parse();

    match command {
        SubCommands::Service { command } => {
            use ostool_service::lifecycle;
            match command {
                ServiceCommand::Run => lifecycle::run().await?,
                ServiceCommand::Stop => lifecycle::connect(false).await?.stop().await?,
                ServiceCommand::Status | ServiceCommand::Start => {
                    let endpoint =
                        lifecycle::connect(matches!(command, ServiceCommand::Start)).await?;
                    println!("ostool service running at {}", endpoint.url());
                }
            }
        }
        SubCommands::Login(args) => {
            let global_config = board::load_board_global_config_with_notice()?;
            let endpoint = resolve_auth_endpoint(
                &global_config,
                args.server.server.as_deref(),
                args.server.port,
            )?;
            let tokens = TokenManager::new(endpoint)?;
            if args.with_token {
                let mut token = String::new();
                std::io::stdin()
                    .read_to_string(&mut token)
                    .context("failed to read personal access token from standard input")?;
                tokens.import_personal_access_token(token).await?;
            } else {
                tokens.login_device().await?;
            }
            println!("Logged in successfully.");
        }
        SubCommands::Logout(args) => {
            let global_config = board::load_board_global_config_with_notice()?;
            let endpoint =
                resolve_auth_endpoint(&global_config, args.server.as_deref(), args.port)?;
            let tokens = TokenManager::new(endpoint)?;
            tokens.logout().await?;
            println!("Logged out.");
        }
        SubCommands::Auth(args) => match args.command {
            AuthSubCommands::Status(args) => {
                let global_config = board::load_board_global_config_with_notice()?;
                let endpoint =
                    resolve_auth_endpoint(&global_config, args.server.as_deref(), args.port)?;
                let tokens = TokenManager::new(endpoint.clone())?;
                let status = tokens.status().await?;
                println!("server: {}", endpoint.base_url);
                println!("auth_mode: {:?}", endpoint.auth_mode);
                match status.kind {
                    Some(kind) => {
                        println!("credential: {kind}");
                        if let Some(expires_at) = status.expires_at {
                            println!("expires_at: {}", format_local_time(expires_at));
                        }
                        if let Some(scope) = status.scope {
                            println!("scope: {scope}");
                        }
                    }
                    None => println!("credential: none"),
                }
            }
        },
        SubCommands::Board(args) => match args.command {
            BoardSubCommands::Schema => {
                println!(
                    "{}",
                    schemars::schema_for!(ostool_service::BoardConfig).to_value()
                );
            }
            BoardSubCommands::Types(server) => {
                let config = board::load_board_global_config_with_notice()?;
                let endpoint = config.resolve_endpoint(server.server.as_deref(), server.port)?;
                println!(
                    "{}",
                    serde_json::to_string(&board::fetch_board_types_endpoint(endpoint).await?)?
                );
            }
            BoardSubCommands::Local { create, update } => {
                let local = ostool_service::lifecycle::connect(true).await?;
                let client = local.client()?;
                let url = format!("{}/api/v1/admin/boards", local.url());
                let request = if create || update.is_some() {
                    let board: ostool_service::BoardConfig =
                        serde_json::from_reader(std::io::stdin().lock())?;
                    board.validate()?;
                    if let Some(id) = update {
                        anyhow::ensure!(
                            id == board.id && !matches!(id.as_str(), "" | "." | ".."),
                            "invalid board identity"
                        );
                        let mut target = url::Url::parse(&url)?;
                        target
                            .path_segments_mut()
                            .map_err(|_| anyhow::anyhow!("invalid local endpoint"))?
                            .push(&id);
                        client.put(target).json(&board)
                    } else {
                        client.post(url).json(&board)
                    }
                } else {
                    client.get(url)
                };
                let reply = request.send().await?;
                anyhow::ensure!(
                    reply.status().is_success(),
                    "local board operation failed: {}",
                    reply.text().await?
                );
                println!("{}", reply.json::<serde_json::Value>().await?);
            }
            BoardSubCommands::Setup { file } => {
                let board: ostool_service::BoardConfig =
                    toml::from_str(&std::fs::read_to_string(file)?)?;
                let local = ostool_service::lifecycle::connect(true).await?;
                let response = local
                    .client()?
                    .post(format!("{}/api/v1/admin/boards", local.url()))
                    .json(&board)
                    .send()
                    .await?;
                anyhow::ensure!(
                    response.status().is_success(),
                    "board setup failed: {}",
                    response.text().await?
                );
                println!("Registered {}", board.id);
            }
            BoardSubCommands::Ls(server) => {
                let global_config = board::load_board_global_config_with_notice()?;
                let endpoint =
                    global_config.resolve_endpoint(server.server.as_deref(), server.port)?;
                board::list_boards_endpoint(endpoint).await?;
            }
            BoardSubCommands::Connect(args) => {
                let global_config = board::load_board_global_config_with_notice()?;
                let endpoint = global_config
                    .resolve_endpoint(args.server.server.as_deref(), args.server.port)?;
                match args.board_id.as_deref() {
                    Some(board_id) => {
                        board::connect_board_endpoint_with_board_id(
                            endpoint,
                            &args.board_type,
                            board_id,
                        )
                        .await?
                    }
                    None => board::connect_board_endpoint(endpoint, &args.board_type).await?,
                }
            }
            BoardSubCommands::Run(args) => {
                let mut invocation = init_invocation(manifest.clone())?;
                let mut loaded_build_config =
                    load_build_config(&invocation, args.config.as_deref()).await?;
                apply_cargo_selector(
                    &mut invocation,
                    &mut loaded_build_config.config,
                    loaded_build_config.path.as_path(),
                    &args.cargo_selector,
                )?;
                let board_config =
                    load_board_config(&mut invocation, args.board_config.as_deref()).await?;
                build::prepare_with_config(
                    &mut invocation,
                    &loaded_build_config.config,
                    Some(loaded_build_config.path.as_path()),
                    false,
                )
                .await?;
                let root = args
                    .board_config
                    .as_deref()
                    .and_then(std::path::Path::parent)
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(invocation.workspace_dir());
                let request = board::BoardRunRequest::new(
                    board_config.clone(),
                    board::RunBoardOptions {
                        board_type: args.board_type,
                        server: args.server.server,
                        port: args.server.port,
                    },
                )
                .with_allocation(args.board, args.wait_timeout)
                .with_session_files(root, &board_config.session_files)?;
                board::run_prepared_board_with_request(&mut invocation, request).await?;
            }
            BoardSubCommands::Config => {
                board::config()?;
            }
        },
        SubCommands::Build {
            config,
            cargo_selector,
        } => {
            let mut invocation = init_invocation(manifest)?;
            let mut loaded_build_config = load_build_config(&invocation, config.as_deref()).await?;
            apply_cargo_selector(
                &mut invocation,
                &mut loaded_build_config.config,
                loaded_build_config.path.as_path(),
                &cargo_selector,
            )?;
            build::build_with_config(
                &mut invocation,
                &loaded_build_config.config,
                Some(loaded_build_config.path.as_path()),
            )
            .await?;
        }
        SubCommands::Device {
            command: DeviceCommand::Scan,
        } => {
            let local = ostool_service::lifecycle::connect(true).await?;
            let ports = local
                .client()?
                .get(format!("{}/api/v1/admin/serial-ports", local.url()))
                .send()
                .await?
                .error_for_status()?
                .json::<serde_json::Value>()
                .await?;
            println!("{}", serde_json::to_string_pretty(&ports)?);
        }
        SubCommands::Job { server, command } => {
            use ostool_service::{
                client::BoardServerClient, global_config::LoadedBoardGlobalConfig,
            };
            use std::io::Write;
            if matches!(
                command,
                JobCommand::Attach { .. }
                    | JobCommand::Wait { .. }
                    | JobCommand::Inspect { .. }
                    | JobCommand::Frame { .. }
                    | JobCommand::Input { .. }
            ) {
                anyhow::ensure!(
                    server.server.as_deref() == Some("local://service/") && server.port.is_none(),
                    "interactive commands require --server local://service/"
                );
                return interactive_job(command).await;
            }
            let config = LoadedBoardGlobalConfig::load_or_create()?;
            let client = BoardServerClient::connect(
                config.resolve_endpoint(server.server.as_deref(), server.port)?,
            )
            .await?;
            match command {
                JobCommand::Attach { .. }
                | JobCommand::Wait { .. }
                | JobCommand::Inspect { .. }
                | JobCommand::Frame { .. }
                | JobCommand::Input { .. } => unreachable!(),
                JobCommand::List => println!("{}", serde_json::to_string(&client.jobs().await?)?),
                JobCommand::Status { id } => {
                    println!("{}", serde_json::to_string(&client.job(&id).await?)?)
                }
                JobCommand::Cancel { id } => {
                    println!("{}", serde_json::to_string(&client.cancel_job(&id).await?)?)
                }
                JobCommand::Log { id } => {
                    std::io::stdout().write_all(&client.job_log(&id).await?)?
                }
            }
        }
        SubCommands::Studio {
            listen,
            browser,
            workspace,
            json,
            doctor,
            submit,
        } => {
            if let Some(path) = submit {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Prepared {
                    version: u8,
                    elf: PathBuf,
                    config: QemuConfig,
                    project: serde_json::Value,
                }
                let input: Prepared = serde_json::from_slice(&std::fs::read(&path)?)?;
                anyhow::ensure!(input.version == 1, "unsupported Studio input");
                let mut inv = init_invocation(manifest)?;
                inv.prepare_elf_artifact(input.elf, input.config.to_bin)
                    .await?;
                let handle =
                    ostool::run::qemu::submit_interactive(&mut inv, &input.config, input.project)
                        .await?;
                std::fs::write(
                    path.with_extension("receipt.json"),
                    serde_json::to_vec(&handle)?,
                )?;
                println!("{handle}");
                return Ok(());
            }
            if doctor || listen.is_some() {
                let local = ostool_service::lifecycle::connect(true).await?;
                let client = local.client()?;
                let base = format!("{}/api/v1/service", local.url());
                if doctor {
                    let value = client
                        .get(format!("{base}/interactive"))
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<serde_json::Value>()
                        .await?;
                    println!("{value}");
                } else {
                    let info = client
                        .post(format!("{base}/workbench"))
                        .json(&serde_json::json!({"listen":listen,"browser":browser,"workspace":workspace}))
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<serde_json::Value>()
                        .await?;
                    if json {
                        println!("{info}");
                    } else {
                        eprintln!(
                            "Studio {}   One-time code (120s): {}",
                            info["url"], info["ticket"]
                        );
                    }
                }
                return Ok(());
            }
            let path = ostool_service::studio::launch().await?;
            println!(
                "Open this private file in your browser within 60 seconds: {}",
                path.display()
            );
        }
        SubCommands::Axloader { command } => ostool::axloader::execute(command).await?,
        SubCommands::Run { command } => match command {
            RunSubCommands::Qemu(args) => {
                let RunQemuCommand {
                    config,
                    cargo_selector,
                    qemu,
                } = args;
                let debug = qemu.debug;
                let dtb_dump = qemu.dtb_dump;

                let mut invocation = init_invocation(manifest.clone())?;
                let mut loaded_build_config =
                    load_build_config(&invocation, config.as_deref()).await?;
                apply_cargo_selector(
                    &mut invocation,
                    &mut loaded_build_config.config,
                    loaded_build_config.path.as_path(),
                    &cargo_selector,
                )?;
                match &loaded_build_config.config.system {
                    build::config::BuildSystem::Cargo(config) => {
                        let qemu_config = match qemu.qemu_config.as_deref() {
                            Some(path) => Some(
                                ostool::run::qemu::read_config_from_path_for_cargo(
                                    &invocation,
                                    config,
                                    path,
                                )
                                .await?,
                            ),
                            None => None,
                        };
                        let kind = CargoRunnerKind::new_qemu(CargoQemuRunnerArgs {
                            qemu: qemu_config,
                            debug,
                            dtb_dump,
                        });
                        build::cargo_run_with_config(
                            &mut invocation,
                            &loaded_build_config.config,
                            Some(loaded_build_config.path.as_path()),
                            &kind,
                        )
                        .await?;
                    }
                    build::config::BuildSystem::Custom(_) => {
                        build::prepare_with_config(
                            &mut invocation,
                            &loaded_build_config.config,
                            Some(loaded_build_config.path.as_path()),
                            false,
                        )
                        .await?;
                        let qemu_config =
                            load_qemu_config(&mut invocation, qemu.qemu_config.as_deref()).await?;
                        ostool::run::qemu::run_qemu(
                            &mut invocation,
                            &qemu_config,
                            RunQemuOptions { dtb_dump },
                        )
                        .await?;
                    }
                }
            }
            RunSubCommands::Uboot(args) => {
                let RunUbootCommand {
                    config,
                    cargo_selector,
                    uboot,
                } = args;

                let mut invocation = init_invocation(manifest.clone())?;
                let mut loaded_build_config =
                    load_build_config(&invocation, config.as_deref()).await?;
                apply_cargo_selector(
                    &mut invocation,
                    &mut loaded_build_config.config,
                    loaded_build_config.path.as_path(),
                    &cargo_selector,
                )?;
                match &loaded_build_config.config.system {
                    build::config::BuildSystem::Cargo(config) => {
                        let uboot_config = match uboot.uboot_config.as_deref() {
                            Some(path) => Some(
                                ostool::run::uboot::read_config_from_path_for_cargo(
                                    &invocation,
                                    config,
                                    path,
                                )
                                .await?,
                            ),
                            None => None,
                        };
                        let kind = CargoRunnerKind::new_uboot(CargoUbootRunnerArgs {
                            uboot: uboot_config,
                        });
                        build::cargo_run_with_config(
                            &mut invocation,
                            &loaded_build_config.config,
                            Some(loaded_build_config.path.as_path()),
                            &kind,
                        )
                        .await?;
                    }
                    build::config::BuildSystem::Custom(_) => {
                        build::prepare_with_config(
                            &mut invocation,
                            &loaded_build_config.config,
                            Some(loaded_build_config.path.as_path()),
                            false,
                        )
                        .await?;
                        let uboot_config =
                            load_uboot_config(&mut invocation, uboot.uboot_config.as_deref())
                                .await?;
                        ostool::run::uboot::run_uboot(&mut invocation, &uboot_config).await?;
                    }
                }
            }
        },
        SubCommands::Menuconfig { mode } => {
            let mut invocation = init_invocation(manifest)?;
            MenuConfigHandler::handle_menuconfig(&mut invocation, mode).await?;
        }
    }

    Ok(())
}

/// Creates the invocation state from an optional manifest argument.
fn init_invocation(manifest_arg: Option<PathBuf>) -> Result<Invocation> {
    let invocation = Invocation::new(InvocationOptions::new(
        manifest_arg.clone(),
        None,
        None,
        false,
    ))?;
    info!("Using manifest {}", invocation.manifest_path().display());
    Ok(invocation)
}

struct LoadedBuildConfig {
    config: build::config::BuildConfig,
    path: PathBuf,
}

/// Loads the build config from an explicit path or workspace default.
async fn load_build_config(
    invocation: &Invocation,
    config_path: Option<&std::path::Path>,
) -> Result<LoadedBuildConfig> {
    let path = match config_path {
        Some(path) => path.to_path_buf(),
        None => invocation.workspace_dir().join(".build.toml"),
    };
    let config = build::load_build_config_from_path(invocation, &path, false).await?;
    Ok(LoadedBuildConfig { config, path })
}

/// Applies `--package`, `--bin`, and `--test` overrides to Cargo build configs.
fn apply_cargo_selector(
    invocation: &mut Invocation,
    build_config: &mut build::config::BuildConfig,
    build_config_path: &std::path::Path,
    selector: &CargoSelectorArgs,
) -> Result<()> {
    if !selector.is_empty() {
        let build::config::BuildSystem::Cargo(cargo_config) = &mut build_config.system else {
            anyhow::bail!(
                "--package/--bin/--test can only be used with system.Cargo build configs"
            );
        };

        if let Some(package) = &selector.package {
            cargo_config.package = package.clone();
        }
        if let Some(bin) = &selector.bin {
            cargo_config.bin = Some(bin.clone());
            cargo_config.test = None;
        }
        if let Some(test) = &selector.test {
            cargo_config.bin = None;
            cargo_config.test = Some(test.clone());
        }
    }

    build::activate_build_config(invocation, build_config, Some(build_config_path))
}

/// Loads QEMU config from an explicit path or workspace default.
async fn load_qemu_config(
    invocation: &mut Invocation,
    config_path: Option<&std::path::Path>,
) -> Result<QemuConfig> {
    match config_path {
        Some(path) => ostool::run::qemu::read_config_from_path(invocation, path).await,
        None => {
            let workspace_dir = invocation.workspace_dir().to_path_buf();
            ostool::run::qemu::ensure_config_in_dir(invocation, &workspace_dir).await
        }
    }
}

/// Loads U-Boot config from an explicit path or workspace default.
async fn load_uboot_config(
    invocation: &mut Invocation,
    config_path: Option<&std::path::Path>,
) -> Result<UbootConfig> {
    match config_path {
        Some(path) => ostool::run::uboot::read_config_from_path(invocation, path).await,
        None => {
            let workspace_dir = invocation.workspace_dir().to_path_buf();
            ostool::run::uboot::ensure_config_in_dir(invocation, &workspace_dir).await
        }
    }
}

/// Loads board-run config from an explicit path or workspace default.
async fn load_board_config(
    invocation: &mut Invocation,
    config_path: Option<&std::path::Path>,
) -> Result<board::config::BoardRunConfig> {
    match config_path {
        Some(path) => board::read_run_config_from_path(invocation, path).await,
        None => {
            let workspace_dir = invocation.workspace_dir().to_path_buf();
            board::ensure_run_config_in_dir(invocation, &workspace_dir).await
        }
    }
}

/// Prints CLI errors with a structured trace.
fn report_error(err: &anyhow::Error) {
    log::error!("{err:#}");
    log::error!("Trace:\n{err:?}");

    println!("{}", format!("Error: {err:#}").red().bold());
    println!("{}", format!("\nTrace:\n{err:?}").red());
}

fn resolve_auth_endpoint(
    config: &board::global_config::LoadedBoardGlobalConfig,
    explicit_server: Option<&str>,
    explicit_port: Option<u16>,
) -> Result<board::global_config::BoardEndpoint> {
    match explicit_server {
        Some(server) => board::global_config::BoardEndpoint::new(
            server,
            explicit_port,
            board::global_config::AuthMode::Required,
        ),
        None => config.resolve_endpoint(None, explicit_port),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::Parser;
    use ostool::invocation::{Invocation, InvocationOptions};

    use super::{
        AuthArgs, AuthSubCommands, BoardArgs, BoardSubCommands, CargoSelectorArgs, Cli, LoginArgs,
        RunSubCommands, SubCommands, apply_cargo_selector, build, load_board_config,
        load_build_config, load_qemu_config, load_uboot_config,
    };

    /// Verifies build parsing accepts manifest, config, package, and bin overrides.
    #[test]
    fn parse_build_with_manifest_config_package_and_bin() {
        let cli = Cli::try_parse_from([
            "ostool",
            "--manifest",
            "examples/kernel/Cargo.toml",
            "build",
            "--config",
            "kernel.build.toml",
            "--package",
            "kernel",
            "--bin",
            "kernel-qemu",
        ])
        .unwrap();

        assert_eq!(
            cli.manifest.as_deref(),
            Some(std::path::Path::new("examples/kernel/Cargo.toml"))
        );
        match cli.command {
            SubCommands::Build {
                config,
                cargo_selector,
            } => {
                assert_eq!(
                    config.as_deref(),
                    Some(std::path::Path::new("kernel.build.toml"))
                );
                assert_eq!(cargo_selector.package.as_deref(), Some("kernel"));
                assert_eq!(cargo_selector.bin.as_deref(), Some("kernel-qemu"));
                assert!(cargo_selector.test.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_build_with_test_selector() {
        let cli = Cli::try_parse_from([
            "ostool",
            "build",
            "--config",
            "kernel.build.toml",
            "--package",
            "kernel",
            "--test",
            "axtest_kernel",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Build { cargo_selector, .. } => {
                assert_eq!(cargo_selector.package.as_deref(), Some("kernel"));
                assert!(cargo_selector.bin.is_none());
                assert_eq!(cargo_selector.test.as_deref(), Some("axtest_kernel"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// Verifies QEMU run parsing accepts build, QEMU, and Cargo selector args.
    #[test]
    fn parse_run_qemu_with_build_qemu_and_cargo_selector_args() {
        let cli = Cli::try_parse_from([
            "ostool",
            "run",
            "qemu",
            "--config",
            "kernel.build.toml",
            "--qemu-config",
            "kernel.qemu.toml",
            "--debug",
            "--dtb-dump",
            "--package",
            "kernel",
            "--bin",
            "kernel-qemu",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Run {
                command: RunSubCommands::Qemu(args),
            } => {
                assert_eq!(
                    args.config.as_deref(),
                    Some(std::path::Path::new("kernel.build.toml"))
                );
                assert_eq!(args.cargo_selector.package.as_deref(), Some("kernel"));
                assert_eq!(args.cargo_selector.bin.as_deref(), Some("kernel-qemu"));
                assert!(args.cargo_selector.test.is_none());
                assert_eq!(
                    args.qemu.qemu_config.as_deref(),
                    Some(std::path::Path::new("kernel.qemu.toml"))
                );
                assert!(args.qemu.debug);
                assert!(args.qemu.dtb_dump);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// Verifies U-Boot run parsing accepts build, U-Boot, and Cargo selector args.
    #[test]
    fn parse_run_uboot_with_build_uboot_and_cargo_selector_args() {
        let cli = Cli::try_parse_from([
            "ostool",
            "run",
            "uboot",
            "--config",
            "kernel.build.toml",
            "--uboot-config",
            "kernel.uboot.toml",
            "--package",
            "kernel",
            "--bin",
            "kernel-uboot",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Run {
                command: RunSubCommands::Uboot(args),
            } => {
                assert_eq!(
                    args.config.as_deref(),
                    Some(std::path::Path::new("kernel.build.toml"))
                );
                assert_eq!(args.cargo_selector.package.as_deref(), Some("kernel"));
                assert_eq!(args.cargo_selector.bin.as_deref(), Some("kernel-uboot"));
                assert!(args.cargo_selector.test.is_none());
                assert_eq!(
                    args.uboot.uboot_config.as_deref(),
                    Some(std::path::Path::new("kernel.uboot.toml"))
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_board_ls_with_server_args() {
        let cli = Cli::try_parse_from([
            "ostool",
            "board",
            "ls",
            "--server",
            "http://10.0.0.2",
            "--port",
            "9000",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Ls(server),
            }) => {
                assert_eq!(server.server.as_deref(), Some("http://10.0.0.2"));
                assert_eq!(server.port, Some(9000));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_root_device_login_with_server_and_port() {
        let cli = Cli::try_parse_from([
            "ostool",
            "login",
            "--server",
            "https://203.0.113.10",
            "--port",
            "8443",
        ])
        .unwrap();
        match cli.command {
            SubCommands::Login(args) => {
                assert_eq!(args.server.server.as_deref(), Some("https://203.0.113.10"));
                assert_eq!(args.server.port, Some(8443));
                assert!(!args.with_token);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_root_pat_login_and_auth_status() {
        let login = Cli::try_parse_from(["ostool", "login", "--with-token"]).unwrap();
        assert!(matches!(
            login.command,
            SubCommands::Login(LoginArgs {
                with_token: true,
                ..
            })
        ));

        let status = Cli::try_parse_from(["ostool", "auth", "status"]).unwrap();
        assert!(matches!(
            status.command,
            SubCommands::Auth(AuthArgs {
                command: AuthSubCommands::Status(_)
            })
        ));
    }

    #[test]
    fn parse_board_connect_with_short_board_type() {
        let cli = Cli::try_parse_from(["ostool", "board", "connect", "-b", "rk3568"]).unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Connect(args),
            }) => {
                assert_eq!(args.board_type, "rk3568");
                assert!(args.board_id.is_none());
                assert!(args.server.server.is_none());
                assert!(args.server.port.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_board_connect_with_long_args() {
        let cli = Cli::try_parse_from([
            "ostool",
            "board",
            "connect",
            "--board-type",
            "rk3568",
            "--board-id",
            "rk3568-2",
            "--server",
            "http://10.0.0.2",
            "--port",
            "9000",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Connect(args),
            }) => {
                assert_eq!(args.board_type, "rk3568");
                assert_eq!(args.board_id.as_deref(), Some("rk3568-2"));
                assert_eq!(args.server.server.as_deref(), Some("http://10.0.0.2"));
                assert_eq!(args.server.port, Some(9000));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_board_connect_requires_board_type() {
        let err = Cli::try_parse_from(["ostool", "board", "connect"]).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("--board-type"));
    }

    #[test]
    fn parse_board_run_defaults_to_no_overrides() {
        let cli = Cli::try_parse_from(["ostool", "board", "run"]).unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Run(args),
            }) => {
                assert!(args.config.is_none());
                assert!(args.board_config.is_none());
                assert!(args.board_type.is_none());
                assert!(args.server.server.is_none());
                assert!(args.server.port.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// Verifies board run parsing accepts build and board config overrides.
    #[test]
    fn parse_board_run_with_build_and_board_config() {
        let cli = Cli::try_parse_from([
            "ostool",
            "board",
            "run",
            "--config",
            "board.build.toml",
            "--board-config",
            "remote.board.toml",
            "--board-type",
            "rk3568",
            "--server",
            "http://10.0.0.2",
            "--port",
            "9000",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Run(args),
            }) => {
                assert_eq!(
                    args.config.as_deref(),
                    Some(std::path::Path::new("board.build.toml"))
                );
                assert_eq!(
                    args.board_config.as_deref(),
                    Some(std::path::Path::new("remote.board.toml"))
                );
                assert!(args.cargo_selector.package.is_none());
                assert!(args.cargo_selector.bin.is_none());
                assert!(args.cargo_selector.test.is_none());
                assert_eq!(args.board_type.as_deref(), Some("rk3568"));
                assert_eq!(args.server.server.as_deref(), Some("http://10.0.0.2"));
                assert_eq!(args.server.port, Some(9000));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// Verifies board run parsing accepts Cargo package and bin selectors.
    #[test]
    fn parse_board_run_with_cargo_selector_args() {
        let cli = Cli::try_parse_from([
            "ostool",
            "board",
            "run",
            "--package",
            "kernel",
            "--bin",
            "kernel-board",
        ])
        .unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Run(args),
            }) => {
                assert_eq!(args.cargo_selector.package.as_deref(), Some("kernel"));
                assert_eq!(args.cargo_selector.bin.as_deref(), Some("kernel-board"));
                assert!(args.cargo_selector.test.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn apply_cargo_selector_overrides_cargo_build_config() {
        let (_temp, mut invocation) = test_invocation();
        let mut build_config = build::config::BuildConfig {
            artifacts: Default::default(),
            system: build::config::BuildSystem::Cargo(Box::new(build::config::Cargo {
                package: "default-package".into(),
                bin: None,
                ..Default::default()
            })),
        };

        apply_cargo_selector(
            &mut invocation,
            &mut build_config,
            _temp.path().join(".build.toml").as_path(),
            &CargoSelectorArgs {
                package: Some("kernel".into()),
                bin: Some("kernel-qemu".into()),
                test: None,
            },
        )
        .unwrap();

        match &build_config.system {
            build::config::BuildSystem::Cargo(cargo) => {
                assert_eq!(cargo.package, "kernel");
                assert_eq!(cargo.bin.as_deref(), Some("kernel-qemu"));
                assert!(cargo.test.is_none());
            }
            other => panic!("unexpected build system: {other:?}"),
        }
    }

    #[test]
    fn apply_cargo_selector_rejects_custom_build_config() {
        let (_temp, mut invocation) = test_invocation();
        let mut build_config = build::config::BuildConfig {
            artifacts: Default::default(),
            system: build::config::BuildSystem::Custom(build::config::Custom {
                build_cmd: "make".into(),
                elf_path: "target/kernel.elf".into(),
                to_bin: true,
            }),
        };

        let err = apply_cargo_selector(
            &mut invocation,
            &mut build_config,
            _temp.path().join(".build.toml").as_path(),
            &CargoSelectorArgs {
                package: Some("kernel".into()),
                bin: None,
                test: None,
            },
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("--package/--bin/--test can only be used with system.Cargo")
        );
    }

    #[test]
    fn apply_cargo_selector_overrides_test_target() {
        let (_temp, mut invocation) = test_invocation();
        let mut build_config = build::config::BuildConfig {
            artifacts: Default::default(),
            system: build::config::BuildSystem::Cargo(Box::new(build::config::Cargo {
                package: "default-package".into(),
                bin: Some("old-bin".into()),
                ..Default::default()
            })),
        };

        apply_cargo_selector(
            &mut invocation,
            &mut build_config,
            _temp.path().join(".build.toml").as_path(),
            &CargoSelectorArgs {
                package: Some("kernel".into()),
                bin: None,
                test: Some("axtest_kernel".into()),
            },
        )
        .unwrap();

        match &build_config.system {
            build::config::BuildSystem::Cargo(cargo) => {
                assert_eq!(cargo.package, "kernel");
                assert!(cargo.bin.is_none());
                assert_eq!(cargo.test.as_deref(), Some("axtest_kernel"));
            }
            other => panic!("unexpected build system: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cargo_selector_updates_scope_before_board_config_load() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"kernel\"]\nresolver = \"3\"\n",
        )
        .unwrap();

        let app_dir = temp.path().join("app");
        fs::create_dir_all(app_dir.join("src")).unwrap();
        fs::write(
            app_dir.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(app_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let kernel_dir = temp.path().join("kernel");
        fs::create_dir_all(kernel_dir.join("src/bin")).unwrap();
        fs::write(
            kernel_dir.join("Cargo.toml"),
            "[package]\nname = \"kernel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(kernel_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(kernel_dir.join("src/bin/kernel-board.rs"), "fn main() {}\n").unwrap();

        fs::write(
            temp.path().join(".board.toml"),
            r#"
board_type = "kernel-board"
dtb_file = "${package}/board.dtb"
"#,
        )
        .unwrap();

        let mut invocation =
            Invocation::new(InvocationOptions::new(Some(app_dir), None, None, false)).unwrap();
        let mut build_config = build::config::BuildConfig {
            artifacts: Default::default(),
            system: build::config::BuildSystem::Cargo(Box::new(build::config::Cargo {
                package: "app".into(),
                target: "aarch64-unknown-none".into(),
                ..Default::default()
            })),
        };

        apply_cargo_selector(
            &mut invocation,
            &mut build_config,
            temp.path().join(".build.toml").as_path(),
            &CargoSelectorArgs {
                package: Some("kernel".into()),
                bin: Some("kernel-board".into()),
                test: None,
            },
        )
        .unwrap();
        let board_config = load_board_config(&mut invocation, None).await.unwrap();

        let expected = kernel_dir.join("board.dtb").display().to_string();
        assert_eq!(board_config.dtb_file.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn cargo_selector_overrides_config_package_before_activation() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"kernel\"]\nresolver = \"3\"\n",
        )
        .unwrap();

        let app_dir = temp.path().join("app");
        fs::create_dir_all(app_dir.join("src")).unwrap();
        fs::write(
            app_dir.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(app_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let kernel_dir = temp.path().join("kernel");
        fs::create_dir_all(kernel_dir.join("src/bin")).unwrap();
        fs::write(
            kernel_dir.join("Cargo.toml"),
            "[package]\nname = \"kernel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(kernel_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(kernel_dir.join("src/bin/kernel-board.rs"), "fn main() {}\n").unwrap();

        let build_config_path = temp.path().join(".build.toml");
        fs::write(
            &build_config_path,
            r#"
[system.Cargo]
package = "placeholder"
target = "aarch64-unknown-none"
features = []
log = "Info"
env = {}
args = []
pre_build_cmds = []
post_build_cmds = []
to_bin = false
disable_someboot_build_config = true
"#,
        )
        .unwrap();
        fs::write(
            temp.path().join(".board.toml"),
            r#"
board_type = "kernel-board"
dtb_file = "${package}/board.dtb"
"#,
        )
        .unwrap();
        fs::write(
            temp.path().join(".qemu.toml"),
            r#"
args = ["${package}/kernel"]
uefi = false
to_bin = false
fail_regex = []
"#,
        )
        .unwrap();
        fs::write(
            temp.path().join(".uboot.toml"),
            r#"
dtb_file = "${package}/board.dtb"
fail_regex = []
"#,
        )
        .unwrap();

        let mut invocation =
            Invocation::new(InvocationOptions::new(Some(app_dir), None, None, false)).unwrap();
        let mut loaded = load_build_config(&invocation, Some(&build_config_path))
            .await
            .unwrap();

        apply_cargo_selector(
            &mut invocation,
            &mut loaded.config,
            loaded.path.as_path(),
            &CargoSelectorArgs {
                package: Some("kernel".into()),
                bin: Some("kernel-board".into()),
                test: None,
            },
        )
        .unwrap();

        let expected_dtb = kernel_dir.join("board.dtb").display().to_string();

        let board_config = load_board_config(&mut invocation, None).await.unwrap();
        assert_eq!(board_config.board_type, "kernel-board");
        assert_eq!(
            board_config.dtb_file.as_deref(),
            Some(expected_dtb.as_str())
        );

        let qemu_config = load_qemu_config(&mut invocation, None).await.unwrap();
        assert_eq!(
            qemu_config.args,
            vec![kernel_dir.join("kernel").display().to_string()]
        );

        let uboot_config = load_uboot_config(&mut invocation, None).await.unwrap();
        assert_eq!(
            uboot_config.dtb_file.as_deref(),
            Some(expected_dtb.as_str())
        );
    }

    fn test_invocation() -> (tempfile::TempDir, Invocation) {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"kernel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("src/lib.rs"), "").unwrap();
        let invocation = Invocation::new(InvocationOptions::new(
            Some(temp.path().to_path_buf()),
            None,
            None,
            false,
        ))
        .unwrap();
        (temp, invocation)
    }

    #[test]
    fn parse_menuconfig_httpboot_command() {
        let cli = Cli::try_parse_from(["ostool", "menuconfig", "httpboot"]).unwrap();

        match cli.command {
            SubCommands::Menuconfig { mode } => {
                assert!(matches!(mode, Some(super::MenuConfigMode::Httpboot)));
            }
            other => panic!("expected menuconfig command, got {other:?}"),
        }
    }

    #[test]
    fn parse_board_config_command() {
        let cli = Cli::try_parse_from(["ostool", "board", "config"]).unwrap();

        match cli.command {
            SubCommands::Board(BoardArgs {
                command: BoardSubCommands::Config,
            }) => {}
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_run_board_is_rejected() {
        let err = Cli::try_parse_from(["ostool", "run", "board"]).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("unrecognized subcommand"));
        assert!(rendered.contains("board"));
    }
}
