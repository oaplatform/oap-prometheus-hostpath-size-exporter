//! Exports the disk usage of one or more hostPath directories as Prometheus metrics.

use std::process::ExitCode;

use hostpath_size_exporter::flags::FlagError;
use hostpath_size_exporter::{config, service};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match config::load(&args) {
        Ok(cfg) => service::run(&until_signal(), cfg).await,
        Err(FlagError::Help) => {
            print!("{}", config::help());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!(
                "hostpath-size-exporter: {e}\nRun 'hostpath-size-exporter --help' for usage."
            );
            ExitCode::from(2)
        }
    }
}

/// A token that is cancelled when the process is asked to stop.
fn until_signal() -> CancellationToken {
    let token = CancellationToken::new();
    let stop = token.clone();
    tokio::spawn(async move {
        stop_signal().await;
        stop.cancel();
    });
    token
}

#[cfg(unix)]
async fn stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(not(unix))]
async fn stop_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}
