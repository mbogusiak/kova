//! Isolated database driver helper process (`kova-db-worker`, `KOVA-111`).
//!
//! Spawned lazily on first Database panel connection by `DbWorkerSupervisor` and
//! hibernated/reaped on panel close or idle timeout so the main `kova` process
//! carries literally `0 B` of DB driver RAM before first use and after hibernation.

use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match kova_tools::db::worker::run_worker_stdio().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
