use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tracing::{error, info};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

use library_organizer::config::Config;
use library_organizer::daemon::{run_daemon, run_local_dir_once, sync_pending_once};
use library_organizer::rescue::rescue_orphans;
use library_organizer::wake::WakeSignal;

#[derive(Debug, Parser)]
#[command(
    name = "library-organizer",
    version,
    about = "Lightweight daemon that syncs, SHA-256 verifies, and organizes lossless music deliveries"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run in resident daemon mode (startup sync, /wake listener, and fallback polling)
    Daemon {
        /// Path to config.toml
        #[arg(long)]
        config: PathBuf,
    },
    /// Process pending remote jobs once (or organize a local directory with _ready.json) and exit
    RunOnce {
        /// Path to config.toml
        #[arg(long)]
        config: PathBuf,
        /// Optional local directory containing a _ready.json manifest to verify and organize
        #[arg(long)]
        local_dir: Option<PathBuf>,
    },
    /// Manually rescue orphan files (covers, PDFs) using fuzzy matching (never runs automatically)
    Rescue {
        /// Source directory containing orphan non-audio files
        #[arg(long)]
        source: PathBuf,
        /// Organized library root directory
        #[arg(long)]
        dest: PathBuf,
        /// Preview matched moves without modifying files on disk
        #[arg(long)]
        dry_run: bool,
    },
}

fn init_logging(log_dir: Option<&Path>) -> Option<WorkerGuard> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    if let Some(dir) = log_dir {
        if fs::create_dir_all(dir).is_ok() {
            let file_appender = tracing_appender::rolling::daily(dir, "library-organizer.log");
            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

            let file_layer = fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(non_blocking);
            let stderr_layer = fmt::layer()
                .with_ansi(false)
                .with_target(false)
                .with_writer(std::io::stderr);

            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(file_layer)
                .with(stderr_layer)
                .try_init();
            return Some(guard);
        }
    }

    let stderr_layer = fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_writer(std::io::stderr);
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(stderr_layer)
        .try_init();
    None
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Command::Daemon {
            config: config_path,
        } => {
            let config = match Config::load(&config_path) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(err) = config.validate(true) {
                eprintln!("config validation error: {err}");
                return ExitCode::FAILURE;
            }
            let log_dir = config.effective_log_dir();
            let _log_guard = init_logging(Some(&log_dir));

            let signal = Arc::new(WakeSignal::new());
            if let Err(err) = run_daemon(&config, signal) {
                error!(error = %err, "daemon terminated with error");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Command::RunOnce {
            config: config_path,
            local_dir,
        } => {
            let config = match Config::load(&config_path) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let require_network = local_dir.is_none();
            if let Err(err) = config.validate(require_network) {
                eprintln!("config validation error: {err}");
                return ExitCode::FAILURE;
            }
            let log_dir = config.effective_log_dir();
            let _log_guard = init_logging(Some(&log_dir));

            let result = match local_dir {
                Some(dir) => run_local_dir_once(&config, &dir),
                None => sync_pending_once(&config),
            };

            match result {
                Ok(report) => {
                    info!(
                        processed = report.jobs_processed,
                        reacked = report.jobs_reacked,
                        failed = report.jobs_failed,
                        organized = report.organized_count,
                        untagged = report.untagged_count,
                        "run-once finished"
                    );
                    if report.jobs_failed > 0 {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    error!(error = %err, "run-once failed");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Rescue {
            source,
            dest,
            dry_run,
        } => {
            let _log_guard = init_logging(None);
            match rescue_orphans(&source, &dest, dry_run) {
                Ok(_) => ExitCode::SUCCESS,
                Err(err) => {
                    error!(error = %err, "rescue failed");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
