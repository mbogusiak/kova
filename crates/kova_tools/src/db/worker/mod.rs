//! Isolated out-of-process database driver worker (`kova-db-worker`) IPC & lifecycle (`KOVA-111`).

pub mod protocol;
#[cfg(feature = "db-drivers")]
pub mod server;
pub mod supervisor;

pub use protocol::{
    MAX_IPC_FRAME_BYTES, RpcEnvelope, RpcReply, WORKER_BIN_ENV_VAR, WORKER_PROTOCOL_VERSION,
    WireSecrets, WorkerRequest, WorkerResponse, WorkerStatusSnapshot, read_frame, write_frame,
};
#[cfg(feature = "db-drivers")]
pub use server::{run_worker_loop, run_worker_stdio};
pub use supervisor::{
    DbWorkerState, DbWorkerSupervisor, HibernateOutcome, MemoryBudgetCheck, resolve_worker_binary,
};
