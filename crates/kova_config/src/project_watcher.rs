//! Recursive filesystem watcher for open project/worktree roots.
//!
//! Uses platform-native recursive file notifications via `notify` (`FSEvents` on macOS,
//! `inotify` on Linux, `ReadDirectoryChangesW` on Windows) with debouncing and noise
//! filtering so external file creations, deletions, renames, and edits show up in the
//! Project tree automatically with near-zero idle CPU.

use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// Default debounce window for coalescing bursts of filesystem events.
pub const DEFAULT_PROJECT_FS_DEBOUNCE: Duration = Duration::from_millis(250);

const MAX_COALESCE_WINDOW: Duration = Duration::from_millis(1_200);

/// Directory names whose internal churn is ignored by the workspace watcher.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".gradle",
    "build",
    "dist",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    "__pycache__",
    ".venv",
    "venv",
    ".dart_tool",
    ".idea",
    "Pods",
    ".worktrees",
    "worktrees",
    ".kova",
    "out",
    "logs",
    "tmp",
    ".mvn",
    "coverage",
    "DerivedData",
];

/// Blocking receiver yielding `true` whenever a debounced workspace filesystem change occurs,
/// or `false` once the paired [`ProjectFsWatcher`] has been dropped.
#[derive(Debug)]
pub struct ProjectFsEventReceiver {
    rx: Mutex<mpsc::Receiver<()>>,
}

impl ProjectFsEventReceiver {
    /// Blocks the current thread (with zero CPU usage) until the next debounced filesystem
    /// change notification arrives. Returns `false` when the watcher has stopped.
    pub fn recv_blocking(&self) -> bool {
        let Ok(guard) = self.rx.lock() else {
            return false;
        };
        guard.recv().is_ok()
    }
}

/// Active recursive filesystem watcher for one project or worktree root.
///
/// Dropping this handle stops OS file notifications and terminates the debounce thread cleanly.
#[derive(Debug)]
pub struct ProjectFsWatcher {
    root: PathBuf,
    _watcher: RecommendedWatcher,
    raw_tx: Option<mpsc::Sender<()>>,
    debounce_thread: Option<JoinHandle<()>>,
}

impl ProjectFsWatcher {
    /// Starts recursively watching `root` with `debounce` coalescing.
    ///
    /// # Errors
    ///
    /// Returns [`notify::Error`] if the OS watcher cannot be created or fails to register `root`.
    pub fn watch(
        root: PathBuf,
        debounce: Duration,
    ) -> Result<(Self, Arc<ProjectFsEventReceiver>), notify::Error> {
        let (raw_tx, raw_rx) = mpsc::channel::<()>();
        let (out_tx, out_rx) = mpsc::channel::<()>();

        let root_for_filter = root.clone();
        let tx_for_notify = raw_tx.clone();
        let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res
                && is_relevant_workspace_event(&root_for_filter, &event)
            {
                let _ = tx_for_notify.send(());
            }
        })?;
        watcher.watch(&root, RecursiveMode::Recursive)?;

        let effective_debounce = debounce.max(Duration::from_millis(25));
        let debounce_thread = thread::Builder::new()
            .name("kova-project-fs-watch".to_owned())
            .spawn(move || run_debounce_loop(&raw_rx, &out_tx, effective_debounce))
            .ok();

        let handle = Self {
            root,
            _watcher: watcher,
            raw_tx: Some(raw_tx),
            debounce_thread,
        };
        let receiver = Arc::new(ProjectFsEventReceiver {
            rx: Mutex::new(out_rx),
        });
        Ok((handle, receiver))
    }

    /// Returns the root directory currently being watched.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for ProjectFsWatcher {
    fn drop(&mut self) {
        // Drop sender before joining so the debounce thread exits promptly.
        drop(self.raw_tx.take());
        // Watcher is dropped right after `drop()` completes; do not block UI thread on join.
        drop(self.debounce_thread.take());
    }
}

fn run_debounce_loop(raw_rx: &mpsc::Receiver<()>, out_tx: &mpsc::Sender<()>, debounce: Duration) {
    while raw_rx.recv().is_ok() {
        let batch_start = Instant::now();
        loop {
            let elapsed = batch_start.elapsed();
            if elapsed >= MAX_COALESCE_WINDOW {
                break;
            }
            let wait = debounce.min(MAX_COALESCE_WINDOW.saturating_sub(elapsed));
            match raw_rx.recv_timeout(wait) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if out_tx.send(()).is_err() {
            return;
        }
    }
}

/// Returns `true` when `event` represents a meaningful filesystem change inside `root`
/// (creating, removing, renaming, or modifying files outside noisy build/VCS internals).
#[must_use]
pub fn is_relevant_workspace_event(root: &Path, event: &Event) -> bool {
    let relevant_kind = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Data(_) | ModifyKind::Any)
            | EventKind::Any
    );
    if !relevant_kind {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    event
        .paths
        .iter()
        .any(|path| !is_ignored_watch_path(root, path))
}

fn is_ignored_watch_path(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut in_git = false;
    for comp in rel.components() {
        let Component::Normal(os_str) = comp else {
            continue;
        };
        let Some(name) = os_str.to_str() else {
            continue;
        };
        if in_git {
            // Allow `.git/HEAD` and `.git/index` (branch/staging changes), ignore internal churn.
            return !matches!(name, "HEAD" | "index" | "refs");
        }
        if name == ".git" {
            in_git = true;
            continue;
        }
        if IGNORED_DIRS.contains(&name) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "filesystem watcher unit tests assert deterministic notifications"
    )]

    use std::fs;
    use std::sync::mpsc;

    use notify::event::{CreateKind, DataChange, RenameMode};

    use super::*;

    #[test]
    fn filters_build_dirs_and_git_internals_while_keeping_source_and_git_index() {
        let root = Path::new("/workspace/demo");
        let create = |p: &str| Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![root.join(p)],
            attrs: notify::event::EventAttributes::default(),
        };

        assert!(is_relevant_workspace_event(root, &create("src/App.tsx")));
        assert!(is_relevant_workspace_event(root, &create("new_file.txt")));
        assert!(is_relevant_workspace_event(root, &create(".env.local")));
        assert!(is_relevant_workspace_event(root, &create(".git/index")));
        assert!(is_relevant_workspace_event(root, &create(".git/HEAD")));

        assert!(!is_relevant_workspace_event(
            root,
            &create("node_modules/pkg/index.js")
        ));
        assert!(!is_relevant_workspace_event(
            root,
            &create("target/debug/app")
        ));
        assert!(!is_relevant_workspace_event(
            root,
            &create(".git/objects/ab/12345")
        ));
        assert!(!is_relevant_workspace_event(
            root,
            &create("build/classes/Main.class")
        ));

        let access = Event {
            kind: EventKind::Access(notify::event::AccessKind::Any),
            paths: vec![root.join("src/App.tsx")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(!is_relevant_workspace_event(root, &access));

        let rename = Event {
            kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            paths: vec![root.join("renamed.rs")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(is_relevant_workspace_event(root, &rename));

        let data_mod = Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![root.join("src/lib.rs")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(is_relevant_workspace_event(root, &data_mod));
    }

    #[test]
    fn detects_newly_created_file_in_temp_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonicalize");
        let (watcher, rx) = ProjectFsWatcher::watch(root.clone(), Duration::from_millis(60))
            .expect("start watcher");

        let (done_tx, done_rx) = mpsc::channel();
        let rx_clone = Arc::clone(&rx);
        thread::spawn(move || {
            let changed = rx_clone.recv_blocking();
            let _ = done_tx.send(changed);
        });

        // Give OS watcher a tiny moment to attach before writing.
        thread::sleep(Duration::from_millis(120));
        fs::write(root.join("dropped_manually.txt"), "hello").expect("write file");

        let notified = done_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("watcher should notify on newly created file");
        assert!(notified);
        drop(watcher);
    }
}
