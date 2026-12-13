//! Integrated end-to-end QA & guardrail regression suite for the Herdr × `IntelliJ`
//! Worktree IDE (`KOVA-116`, AC 1 & AC 3).
//!
//! Verifies:
//! 1. Multi-project and multi-worktree switching (`alpha/main`, `alpha/feat`, `beta/main`,
//!    `beta/feat`) without leaking Tabs, Git, Run/StatusBar, DB, or Agent/Mini-Herdr state.
//! 2. Dirty-worktree safety (`main BASE` protection, dirty cleanup rejection without explicit
//!    confirmation, clean cleanup atomic fallback to `main BASE`).
//! 3. DB PROD read-only enforcement (`ensure_read_only_sql` and `execute_console_sql_command`).
//! 4. No secret persistence across `DatabasesDocument`, `ConnectionProfile`, SQL redaction,
//!    and DB-Result / Run-Failure agent handoff payloads.
//! 5. Literal 0 MB pre-open DB driver RAM measurement on the `kova` binary (`KOVA-110`/`111`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "integration QA regression suite asserts exact cross-subsystem contracts"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use kova_app::agent_handoff::{AgentHandoffError, resolve_active_worktree_agent};
use kova_app::db_console::{
    execute_console_sql_command, resolve_active_worktree_agent_for_db_result,
};
use kova_app::worktree_ui::{WorktreeUiCoordinator, WorktreeUiDispatchOutcome, WorktreeUiError};
use kova_config::{
    ConnectionProfile, ConnectionScope as ConfigConnectionScope, DatabaseDialect,
    DatabasesDocument, EnvironmentTag as ConfigEnvTag, KovaPaths,
    PasswordStorage as ConfigPasswordStorage, PoolConfig, SshTunnelConfig as ConfigSshTunnelConfig,
    SslConfig as ConfigSslConfig,
};
use kova_core::sql_console::TransactionMode;
use kova_core::{
    CursorScrollState, ListeningEndpoint, PortLifecycleState, ProjectId, WorkspaceContexts,
    WorktreeContextKey, WorktreeId, WorktreePortBadge,
};
use kova_tools::db::{
    DB_DRIVERS_COMPILED_IN, DEFAULT_PREVIEW_ROW_LIMIT, DatabaseEngine, DbDriverIsolationMode,
    DbDriverLifecyclePolicy, PROBE_SCHEMA_VERSION, ProbeConfig, ProbePhase, QueryCancelHandle,
    ensure_read_only_sql, run_probe,
};
use kova_tools::git::{ChangeKind, CommitLogEntry, FileStatus};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, QualifiedTerminalRef,
    SessionAvailability, SessionBinding, SessionId, SessionKind, SessionLifecycle, SessionSnapshot,
};
use kova_ui::database::{
    ConnectionScope as UiConnectionScope, DataSourceConfig, DataSourceId, DataSourceSummary,
    DatabaseCommand, DatabaseEvent, DatabaseExplorerModel, DatabaseResultsModel, DbEngine, DbValue,
    Editability, EnvironmentTag as UiEnvTag, GridColumnMeta, PasswordStorage as UiPasswordStorage,
    QueryConsoleId, ResultSetPage, SecretRef, SshTunnelConfig as UiSshTunnelConfig,
    SslConfig as UiSslConfig, build_db_result_agent_payload, redact_sql_values,
};
use kova_ui::dock::{TabGroupModel, TabId, WorktreeEditorManager};
use kova_ui::{
    CommitPanelModel, ConnectionStatus, FinishActionKind, GitLogModel, HandoffPayload,
    LspStatusIndicator, LspStatusState, MiniHerdrPaneId, MiniHerdrPanelModel, MiniHerdrSplitMode,
    MiniHerdrTabKind, PinnedChangedFilesModel, ProjectHealthStatus, PullMainState, RunFailureInput,
    StatusBarContextSnapshot, StatusBarPortState, StatusBarState, WorktreeAccentSlot,
    WorktreeHostCommand,
};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Kova QA")
        .env("GIT_AUTHOR_EMAIL", "qa@kova.dev")
        .env("GIT_COMMITTER_NAME", "Kova QA")
        .env("GIT_COMMITTER_EMAIL", "qa@kova.dev")
        .output()
        .expect("git command should execute");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("create repo src");
    git(dir, &["init", "-b", "main"]);
    fs::write(
        dir.join("src/main.rs"),
        "fn main() { println!(\"base\"); }\n",
    )
    .expect("write main");
    git(dir, &["add", "src/main.rs"]);
    git(dir, &["commit", "-m", "initial"]);
}

fn make_session(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    worktree_root: &Path,
    session_id: &str,
    kind: SessionKind,
    lifecycle: SessionLifecycle,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(session_id),
            project_id,
            worktree_id,
            worktree_root: worktree_root.to_path_buf(),
            expected_cwd: worktree_root.to_path_buf(),
            kind,
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "core-qa-116".to_owned(),
                    generation: 1,
                },
                address: format!("t-{session_id}"),
            },
            name: Some(session_id.to_owned()),
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle,
        availability: SessionAvailability::Live,
        output_len: 0,
        pending_draft: None,
    }
}

fn claude_kind() -> SessionKind {
    SessionKind::Agent(AgentProviderSpec {
        provider: AgentProviderKind::Claude,
        template: Some("claude".to_owned()),
        argv: vec!["claude".to_owned()],
        initial_task: None,
        verified_template: true,
    })
}

fn sample_ui_source(
    id: &str,
    name: &str,
    scope: UiConnectionScope,
    env: UiEnvTag,
) -> DataSourceSummary {
    DataSourceSummary {
        config: DataSourceConfig {
            id: DataSourceId(id.to_owned()),
            name: name.to_owned(),
            engine: DbEngine::PostgreSql,
            scope,
            host: Some("127.0.0.1".to_owned()),
            port: Some(5432),
            database: Some("app".to_owned()),
            file_path: None,
            username: Some("dev".to_owned()),
            environment: env,
            read_only: env == UiEnvTag::Prod,
            ssl: UiSslConfig::default(),
            ssh: UiSshTunnelConfig::default(),
            password_storage: UiPasswordStorage::Keychain,
            secret_ref: SecretRef::Keychain(DataSourceId(id.to_owned())),
        },
        status: ConnectionStatus::Disconnected,
    }
}

fn sample_result_page(sql: &str, cell_value: &str) -> ResultSetPage {
    ResultSetPage {
        columns: vec![GridColumnMeta {
            name: "label".to_owned(),
            data_type: "TEXT".to_owned(),
            nullable: false,
            is_primary_key: true,
            is_foreign_key: false,
            is_numeric: false,
        }],
        rows: vec![vec![DbValue::Text(cell_value.to_owned())]],
        total_rows: Some(1),
        total_is_estimate: false,
        has_more: false,
        page: 1,
        page_size: DEFAULT_PREVIEW_ROW_LIMIT,
        execution_ms: 4,
        fetch_ms: 1,
        editability: Editability::ReadOnly {
            reason: "test fixture".to_owned(),
        },
        source_sql: sql.to_owned(),
    }
}

#[test]
fn project_and_worktree_switch_isolates_tabs_git_run_db_and_agent_state() {
    let temp = TempDir::new().expect("temp dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("KovaPaths");

    let repo_alpha = temp.path().join("alpha");
    let repo_beta = temp.path().join("beta");
    init_repo(&repo_alpha);
    init_repo(&repo_beta);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_alpha = coord.open_project(&repo_alpha).expect("open alpha");
    let proj_beta = coord.open_project(&repo_beta).expect("open beta");

    let created_alpha = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_alpha.clone(),
            branch: "feat/shared-task".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: Some(100),
            base_port: Some(8080),
        })
        .expect("create alpha worktree");
    let WorktreeUiDispatchOutcome::WorktreeCreated {
        active: ctx_alpha_feat,
        ..
    } = created_alpha
    else {
        panic!("expected WorktreeCreated for alpha");
    };

    let created_beta = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_beta.clone(),
            branch: "feat/shared-task".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: Some(200),
            base_port: Some(9000),
        })
        .expect("create beta worktree");
    let WorktreeUiDispatchOutcome::WorktreeCreated {
        active: ctx_beta_feat,
        ..
    } = created_beta
    else {
        panic!("expected WorktreeCreated for beta");
    };

    assert_ne!(ctx_alpha_feat.project_id, ctx_beta_feat.project_id);
    assert_ne!(ctx_alpha_feat.worktree_id, ctx_beta_feat.worktree_id);

    let key_alpha = WorktreeContextKey::from(&ctx_alpha_feat);
    let key_beta = WorktreeContextKey::from(&ctx_beta_feat);

    // 1) Tabs isolation (`WorktreeEditorManager`): identical relative path `src/main.rs` + SQL console.
    let mut editor_mgr = WorktreeEditorManager::new();
    editor_mgr.activate_worktree(&ctx_alpha_feat);
    let alpha_tab = editor_mgr
        .open_file("src/main.rs", "main.rs", "Rust")
        .expect("open main.rs in alpha");
    assert!(editor_mgr.set_content_snapshot(
        Path::new("src/main.rs"),
        "fn main() { /* unsaved alpha */ }",
        true,
    ));
    assert!(
        editor_mgr.set_cursor_scroll(Path::new("src/main.rs"), CursorScrollState::new(42, 7, 30),)
    );
    let _alpha_sql = editor_mgr
        .open_sql_tab("kova-sql://alpha/query-1.sql", "alpha.sql")
        .expect("open alpha SQL console");
    assert_eq!(
        editor_mgr
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(2)
    );

    // Switch to beta: zero tabs leaked from alpha.
    editor_mgr.activate_worktree(&ctx_beta_feat);
    assert_eq!(
        editor_mgr
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(0)
    );
    let _beta_tab = editor_mgr
        .open_file("src/main.rs", "main.rs", "Rust")
        .expect("open main.rs in beta");
    assert_eq!(
        editor_mgr
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(1)
    );
    let beta_doc_key = editor_mgr.active_document_key().expect("beta doc key");
    assert_ne!(beta_doc_key.context, key_alpha);

    // Switch back to alpha: dirty flag, cursor/scroll, and SQL console restored cleanly.
    editor_mgr.activate_worktree(&ctx_alpha_feat);
    let alpha_state = editor_mgr.active_state().expect("alpha state");
    assert_eq!(
        alpha_state.active_tabs().map(TabGroupModel::tab_count),
        Some(2)
    );
    let alpha_doc = alpha_state
        .documents
        .get(Path::new("src/main.rs"))
        .expect("alpha doc state");
    assert!(alpha_doc.is_dirty);
    assert_eq!(alpha_doc.cursor_scroll, CursorScrollState::new(42, 7, 30));
    assert_ne!(alpha_state.active_tabs().unwrap().tabs()[0].id, TabId(0));
    assert_eq!(alpha_state.active_tabs().unwrap().tabs()[0].id, alpha_tab);

    // 2) Git isolation: PinnedChangedFiles, CommitPanel, and GitLog stale epoch rejection.
    let mut pinned = PinnedChangedFilesModel::new();
    let epoch_alpha = pinned.reset_for_worktree(Some(ctx_alpha_feat.worktree_id.clone()));
    assert!(pinned.apply_status(
        Some(&ctx_alpha_feat.worktree_id),
        epoch_alpha,
        vec![FileStatus {
            path: "src/alpha_only.rs".to_owned(),
            staged: None,
            unstaged: Some(ChangeKind::Modified),
        }],
    ));
    assert_eq!(pinned.changed_count(), 1);

    let epoch_beta = pinned.reset_for_worktree(Some(ctx_beta_feat.worktree_id.clone()));
    assert!(pinned.is_empty());
    assert!(
        !pinned.apply_status(
            Some(&ctx_alpha_feat.worktree_id),
            epoch_alpha,
            vec![FileStatus {
                path: "src/stale_alpha.rs".to_owned(),
                staged: Some(ChangeKind::Added),
                unstaged: None,
            }],
        ),
        "stale alpha git status must be rejected after switch to beta"
    );
    assert!(pinned.is_empty());
    assert!(pinned.apply_status(
        Some(&ctx_beta_feat.worktree_id),
        epoch_beta,
        vec![FileStatus {
            path: "src/beta_only.rs".to_owned(),
            staged: Some(ChangeKind::Added),
            unstaged: None,
        }],
    ));
    assert_eq!(pinned.entries()[0].path, "src/beta_only.rs");

    let mut commit_panel = CommitPanelModel::new();
    let commit_epoch_a = commit_panel.reset_for_worktree(Some(ctx_alpha_feat.worktree_id.clone()));
    assert!(commit_panel.apply_status_for(
        Some(&ctx_alpha_feat.worktree_id),
        commit_epoch_a,
        "feat/shared-task".to_owned(),
        vec![FileStatus {
            path: "src/alpha_only.rs".to_owned(),
            staged: None,
            unstaged: Some(ChangeKind::Modified),
        }],
    ));
    let commit_epoch_b = commit_panel.reset_for_worktree(Some(ctx_beta_feat.worktree_id.clone()));
    assert_eq!(commit_panel.entries(), []);
    assert!(!commit_panel.apply_status_for(
        Some(&ctx_alpha_feat.worktree_id),
        commit_epoch_a,
        "feat/shared-task".to_owned(),
        vec![FileStatus {
            path: "src/stale.rs".to_owned(),
            staged: None,
            unstaged: Some(ChangeKind::Modified),
        }],
    ));
    assert!(commit_panel.apply_status_for(
        Some(&ctx_beta_feat.worktree_id),
        commit_epoch_b,
        "feat/shared-task".to_owned(),
        vec![FileStatus {
            path: "src/beta_only.rs".to_owned(),
            staged: Some(ChangeKind::Added),
            unstaged: None,
        }],
    ));
    assert_eq!(commit_panel.entries()[0].path, "src/beta_only.rs");

    let mut git_log = GitLogModel::new();
    let log_epoch_a = git_log.reset_for_worktree(Some(ctx_alpha_feat.worktree_id.clone()));
    let entry_a = CommitLogEntry {
        id: "aaaaaaa1111111".to_owned(),
        short_id: "aaaaaaa".to_owned(),
        summary: "alpha commit".to_owned(),
        author: "QA".to_owned(),
        email: "qa@kova.dev".to_owned(),
        time_seconds: 1_700_000_000,
        utc_offset_seconds: 0,
        parent_ids: Vec::new(),
        refs: vec!["feat/shared-task".to_owned()],
    };
    assert!(git_log.apply_page_for(
        Some(&ctx_alpha_feat.worktree_id),
        log_epoch_a,
        0,
        vec![entry_a.clone()],
        50
    ));
    let _log_epoch_b = git_log.reset_for_worktree(Some(ctx_beta_feat.worktree_id.clone()));
    assert_eq!(git_log.entries(), []);
    assert!(!git_log.apply_page_for(
        Some(&ctx_alpha_feat.worktree_id),
        log_epoch_a,
        0,
        vec![entry_a],
        50
    ));
    assert_eq!(git_log.entries(), []);

    // 3) Run / StatusBar isolation: atomic switch + stale update rejection.
    let alpha_badge = WorktreePortBadge {
        worktree_id: ctx_alpha_feat.worktree_id.clone(),
        run_id: 101,
        service_label: "Alpha API".to_owned(),
        configured_offset: 100,
        configured_port: Some(8180),
        active_port: Some(8180),
        open_url: Some("http://127.0.0.1:8180/".to_owned()),
        state: PortLifecycleState::Listening {
            endpoint: ListeningEndpoint {
                scheme: "http".to_owned(),
                host: "127.0.0.1".to_owned(),
                port: 8180,
                path: "/".to_owned(),
            },
        },
    };
    let mut status_bar = StatusBarState::default();
    status_bar.switch_context(StatusBarContextSnapshot {
        context: key_alpha.clone(),
        worktree_path: ctx_alpha_feat.worktree_root.clone(),
        worktree_slot: WorktreeAccentSlot::Wt1,
        git_branch: "feat/shared-task".to_owned(),
        project_health: ProjectHealthStatus::Running,
        port_state: StatusBarPortState::from_badge(Some(&alpha_badge)),
        lsp_status: LspStatusState::ready("jdt.ls"),
        active_project_ram_mb: Some(320),
        sleeping_projects: 1,
        config_toml_path: Some(repo_alpha.join("kova.toml")),
    });
    assert_eq!(status_bar.port_state.confirmed_port(), Some(8180));
    assert!(status_bar.is_lsp_ready());

    // Switch to beta: port & LSP reset cleanly, and stale alpha updates are ignored.
    status_bar.switch_context(StatusBarContextSnapshot {
        context: key_beta.clone(),
        worktree_path: ctx_beta_feat.worktree_root.clone(),
        worktree_slot: WorktreeAccentSlot::Wt2,
        git_branch: "feat/shared-task".to_owned(),
        project_health: ProjectHealthStatus::Active,
        port_state: StatusBarPortState::None,
        lsp_status: LspStatusState::new(LspStatusIndicator::Indexing, Some("tsserver".to_owned())),
        active_project_ram_mb: Some(110),
        sleeping_projects: 1,
        config_toml_path: Some(repo_beta.join("kova.toml")),
    });
    assert_eq!(status_bar.port_state.confirmed_port(), None);
    assert!(!status_bar.is_lsp_ready());
    assert!(
        !status_bar.apply_pull_main_for_context(
            &key_alpha,
            PullMainState::Succeeded("stale alpha pull".to_owned()),
        ),
        "stale alpha Pull main update must be rejected when beta is active"
    );
    assert_eq!(status_bar.pull_main_state, PullMainState::Idle);

    // 4) DB isolation: project-scoped explorer sources + per-worktree DB Results.
    let mut db_explorer = DatabaseExplorerModel::new();
    let beta_source = sample_ui_source(
        "beta-pg",
        "Beta Postgres",
        UiConnectionScope::Project {
            project_id: proj_beta.as_str().to_owned(),
        },
        UiEnvTag::Staging,
    );
    db_explorer.set_sources(vec![
        sample_ui_source(
            "alpha-pg",
            "Alpha Postgres",
            UiConnectionScope::Project {
                project_id: proj_alpha.as_str().to_owned(),
            },
            UiEnvTag::Dev,
        ),
        beta_source.clone(),
        sample_ui_source(
            "shared-ro",
            "Shared Analytics",
            UiConnectionScope::Global,
            UiEnvTag::Prod,
        ),
    ]);
    db_explorer.set_active_project(Some(proj_alpha.as_str()));
    let alpha_visible: Vec<&str> = db_explorer
        .visible_sources()
        .iter()
        .map(|s| s.summary.config.id.0.as_str())
        .collect();
    assert_eq!(alpha_visible, vec!["alpha-pg", "shared-ro"]);

    db_explorer.set_active_project(Some(proj_beta.as_str()));
    let beta_visible: Vec<&str> = db_explorer
        .visible_sources()
        .iter()
        .map(|s| s.summary.config.id.0.as_str())
        .collect();
    assert_eq!(beta_visible, vec!["beta-pg", "shared-ro"]);

    let mut db_results_alpha = DatabaseResultsModel::new();
    db_results_alpha.apply_event(DatabaseEvent::QueryStarted {
        query_id: 1,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(ctx_alpha_feat.worktree_id.clone()),
        tab_title: "alpha-orders".to_owned(),
        source_id: DataSourceId("alpha-pg".to_owned()),
        source_name: "Alpha Postgres".to_owned(),
        engine: DbEngine::PostgreSql,
        environment: UiEnvTag::Dev,
        sql: "SELECT 'alpha-row'".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    db_results_alpha.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 1,
        page: sample_result_page("SELECT 'alpha-row'", "alpha-row"),
    });
    assert_eq!(
        db_results_alpha
            .active_tab()
            .and_then(|t| t.worktree_id.as_ref()),
        Some(&ctx_alpha_feat.worktree_id)
    );

    let mut db_results_beta = DatabaseResultsModel::new();
    db_results_beta.apply_event(DatabaseEvent::QueryStarted {
        query_id: 2,
        console_id: Some(QueryConsoleId(2)),
        worktree_id: Some(ctx_beta_feat.worktree_id.clone()),
        tab_title: "beta-orders".to_owned(),
        source_id: DataSourceId("beta-pg".to_owned()),
        source_name: "Beta Postgres".to_owned(),
        engine: DbEngine::PostgreSql,
        environment: UiEnvTag::Staging,
        sql: "SELECT 'beta-row'".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    db_results_beta.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 2,
        page: sample_result_page("SELECT 'beta-row'", "beta-row"),
    });
    let beta_result_tab = db_results_beta.active_tab().expect("beta result tab");
    assert_eq!(
        beta_result_tab.worktree_id.as_ref(),
        Some(&ctx_beta_feat.worktree_id)
    );

    // 5) Agent / Mini-Herdr isolation + cross-project & blocked handoff rejection.
    let mut mini_herdr = MiniHerdrPanelModel::new();
    let alpha_agent = make_session(
        proj_alpha.clone(),
        ctx_alpha_feat.worktree_id.clone(),
        &ctx_alpha_feat.worktree_root,
        "agent-alpha",
        claude_kind(),
        SessionLifecycle::Blocked {
            kind: Some(BlockedKind::Permission),
            summary: Some("Approve migration on alpha?".to_owned()),
        },
    );
    let beta_agent = make_session(
        proj_beta.clone(),
        ctx_beta_feat.worktree_id.clone(),
        &ctx_beta_feat.worktree_root,
        "agent-beta",
        claude_kind(),
        SessionLifecycle::Working,
    );

    mini_herdr.set_active_worktree(key_alpha.clone());
    mini_herdr.ingest_sessions(&key_alpha, std::slice::from_ref(&alpha_agent));
    mini_herdr.set_split_mode(MiniHerdrSplitMode::Vertical);
    mini_herdr.set_pane_scroll(MiniHerdrPaneId::Primary, 5, false);
    mini_herdr.select_tab(MiniHerdrTabKind::Shell);

    mini_herdr.set_active_worktree(key_beta.clone());
    mini_herdr.ingest_sessions(&key_beta, std::slice::from_ref(&beta_agent));
    assert_eq!(
        mini_herdr.active_state().unwrap().split_mode,
        MiniHerdrSplitMode::Single
    );
    assert_eq!(
        mini_herdr.active_state().unwrap().active_tab,
        MiniHerdrTabKind::Agent
    );

    mini_herdr.set_active_worktree(key_alpha);
    assert_eq!(
        mini_herdr.active_state().unwrap().split_mode,
        MiniHerdrSplitMode::Vertical
    );
    assert_eq!(
        mini_herdr.active_state().unwrap().active_tab,
        MiniHerdrTabKind::Shell
    );
    assert_eq!(
        mini_herdr
            .active_state()
            .unwrap()
            .primary_pane
            .scroll_offset,
        5
    );

    // Cross-project handoff must be rejected (payload targeting alpha while beta is active).
    let mut sessions_by_wt = BTreeMap::new();
    sessions_by_wt.insert(
        (proj_alpha.clone(), ctx_alpha_feat.worktree_id.clone()),
        vec![alpha_agent],
    );
    sessions_by_wt.insert(
        (proj_beta.clone(), ctx_beta_feat.worktree_id.clone()),
        vec![beta_agent],
    );

    let alpha_handoff = HandoffPayload::assemble_run_failure(&RunFailureInput {
        project_id: proj_alpha,
        worktree_id: ctx_alpha_feat.worktree_id.clone(),
        project_root: repo_alpha,
        worktree_root: ctx_alpha_feat.worktree_root.clone(),
        command_or_profile: "cargo test".to_owned(),
        args: vec!["--password".to_owned(), "alpha_secret_pw".to_owned()],
        exit_code: Some(101),
        signal: None,
        log_lines: vec!["NullPointerException".to_owned()],
        port: Some(8180),
        env: BTreeMap::from([("API_TOKEN".to_owned(), "tok_alpha_secret".to_owned())]),
    });
    assert!(!alpha_handoff.formatted_prompt.contains("alpha_secret_pw"));
    assert!(!alpha_handoff.formatted_prompt.contains("tok_alpha_secret"));

    let cross_proj_err =
        resolve_active_worktree_agent(Some(&ctx_beta_feat), &sessions_by_wt, &alpha_handoff)
            .expect_err("cross-project handoff must be blocked");
    assert!(matches!(
        cross_proj_err,
        AgentHandoffError::CrossProjectDeliveryBlocked { .. }
    ));

    // Blocked agent in alpha must also refuse unsolicited handoff delivery.
    let blocked_err =
        resolve_active_worktree_agent(Some(&ctx_alpha_feat), &sessions_by_wt, &alpha_handoff)
            .expect_err("blocked agent must reject handoff");
    assert!(matches!(
        blocked_err,
        AgentHandoffError::AgentBlockedForHuman { .. }
    ));

    // DB result handoff to beta's live working agent succeeds, while cross-project fails.
    let beta_db_payload = build_db_result_agent_payload(
        proj_beta,
        ctx_beta_feat.worktree_id.clone(),
        beta_result_tab,
        Some(&beta_source.config),
    );
    assert!(
        resolve_active_worktree_agent_for_db_result(
            Some(&ctx_beta_feat),
            &sessions_by_wt,
            &beta_db_payload
        )
        .is_ok()
    );
    assert!(matches!(
        resolve_active_worktree_agent_for_db_result(
            Some(&ctx_alpha_feat),
            &sessions_by_wt,
            &beta_db_payload
        ),
        Err(AgentHandoffError::CrossProjectDeliveryBlocked { .. })
    ));
}

#[test]
fn dirty_worktree_safety_protects_main_base_and_uncommitted_changes() {
    let temp = TempDir::new().expect("temp dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("KovaPaths");
    let repo_dir = temp.path().join("safety-repo");
    init_repo(&repo_dir);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_id = coord.open_project(&repo_dir).expect("open repo");
    let main_wt_id = coord.contexts().projects[&proj_id]
        .main_worktree_id()
        .expect("main BASE id");

    // 1) main BASE is strictly protected from Finish cleanup.
    let main_err = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id.clone(),
            worktree_id: main_wt_id.clone(),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: true,
        })
        .expect_err("main BASE must be protected");
    assert!(matches!(
        main_err,
        WorktreeUiError::MainBaseProtected { .. }
    ));

    // 2) Dirty linked worktree cannot be deleted without explicit confirm_dirty.
    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_id.clone(),
            branch: "feat/dirty-guard".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .expect("create task worktree");
    let WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } = created else {
        panic!("expected WorktreeCreated");
    };
    fs::write(active.worktree_root.join("uncommitted.txt"), "wip\n").expect("write dirty file");

    let dirty_err = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id.clone(),
            worktree_id: active.worktree_id.clone(),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: false,
        })
        .expect_err("dirty worktree must require confirmation");
    assert!(matches!(
        dirty_err,
        WorktreeUiError::DirtyConfirmationRequired { .. }
    ));
    assert!(active.worktree_root.exists());

    // 3) Once cleaned, removal succeeds and atomically falls back to main BASE.
    fs::remove_file(active.worktree_root.join("uncommitted.txt")).expect("clean dirty file");
    let finished = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id,
            worktree_id: active.worktree_id,
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: false,
        })
        .expect("clean worktree cleanup succeeds");
    let WorktreeUiDispatchOutcome::FinishCompleted {
        result,
        active: post_active,
        bar_snapshot,
    } = finished
    else {
        panic!("expected FinishCompleted");
    };
    assert!(result.succeeded);
    assert!(!active.worktree_root.exists());
    assert_eq!(
        post_active.as_ref().map(|a| &a.worktree_id),
        Some(&main_wt_id)
    );
    assert_eq!(bar_snapshot.active_worktree_id, main_wt_id);
}

#[tokio::test]
async fn db_prod_readonly_and_no_secret_persistence_guardrails() {
    // 1) DB PROD read-only SQL enforcement.
    for blocked_sql in [
        "INSERT INTO orders (id) VALUES (1)",
        "UPDATE orders SET status = 'paid'",
        "DELETE FROM orders WHERE id = 1",
        "DROP TABLE orders",
        "ALTER TABLE orders ADD COLUMN x INT",
        "TRUNCATE TABLE orders",
    ] {
        assert!(
            ensure_read_only_sql(true, blocked_sql).is_err(),
            "PROD read-only guard must block: {blocked_sql}"
        );
    }
    for allowed_sql in ["SELECT * FROM orders LIMIT 10", "EXPLAIN SELECT 1"] {
        assert!(
            ensure_read_only_sql(true, allowed_sql).is_ok(),
            "PROD read-only guard must allow: {allowed_sql}"
        );
    }

    // Host-side execute_console_sql_command enforces PROD read-only before touching worker.
    let temp = TempDir::new().expect("temp dir");
    let wt_dir = temp.path().join("wt-prod");
    fs::create_dir_all(&wt_dir).expect("wt dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("cfg"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("KovaPaths");
    let wt_id = WorktreeId::from_root(&wt_dir, &paths).expect("WorktreeId");

    let engine = DatabaseEngine::in_memory();
    let prod_profile = ConnectionProfile {
        id: "prod-orders".to_owned(),
        name: "Prod Orders".to_owned(),
        dialect: DatabaseDialect::Sqlite,
        scope: ConfigConnectionScope::Global,
        host: None,
        port: None,
        database: None,
        file_path: Some(temp.path().join("prod.sqlite")),
        username: None,
        environment: ConfigEnvTag::Prod,
        read_only: false, // PROD tag itself MUST enforce read-only even if flag is false.
        ssl: ConfigSslConfig::default(),
        ssh: ConfigSshTunnelConfig::default(),
        pool: PoolConfig::default(),
        password_storage: ConfigPasswordStorage::Keychain,
    };
    assert!(prod_profile.effective_read_only());
    engine
        .upsert_profile(&prod_profile, None)
        .await
        .expect("upsert prod profile");

    let cancel = QueryCancelHandle::new();
    let events = execute_console_sql_command(
        &engine,
        &DatabaseCommand::ExecuteSql {
            console_id: QueryConsoleId(1),
            execution_id: 99,
            worktree_id: Some(wt_id.clone()),
            source_id: DataSourceId("prod-orders".to_owned()),
            schema: None,
            sql: "DELETE FROM orders".to_owned(),
            transaction_mode: TransactionMode::Auto,
            max_rows: DEFAULT_PREVIEW_ROW_LIMIT,
            is_explain: false,
        },
        &cancel,
    )
    .await;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        DatabaseEvent::QueryStarted {
            query_id: 99,
            worktree_id,
            ..
        } if worktree_id.as_ref() == Some(&wt_id)
    ));
    assert!(matches!(
        &events[1],
        DatabaseEvent::QueryFailed {
            query_id: 99,
            error,
            ..
        } if error.message.to_ascii_lowercase().contains("read-only")
    ));

    // 2) No secret persistence across DatabasesDocument, SQL redaction, and handoff payloads.
    let raw_secret = "s3cr3t_p4ssw0rd_KOVA_116";
    let raw_token = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";

    let mut doc = DatabasesDocument::default_template().expect("default databases template");
    doc.upsert_profile(&prod_profile)
        .expect("upsert profile in DatabasesDocument");
    let serialized_doc = doc.to_toml_string();
    assert!(!serialized_doc.contains(raw_secret));
    assert!(!serialized_doc.contains("password ="));

    let sensitive_sql = format!(
        "SELECT * FROM users WHERE password = '{raw_secret}' AND api_token = '{raw_token}'"
    );
    let (redacted_sql, redacted_count) = redact_sql_values(&sensitive_sql);
    assert!(redacted_count >= 2);
    assert!(!redacted_sql.contains(raw_secret));
    assert!(!redacted_sql.contains(raw_token));

    let ui_cfg = DataSourceConfig::from_connection_profile(&prod_profile);
    let mut results = DatabaseResultsModel::new();
    results.apply_event(DatabaseEvent::QueryStarted {
        query_id: 100,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(wt_id.clone()),
        tab_title: "Sensitive Query".to_owned(),
        source_id: ui_cfg.id.clone(),
        source_name: ui_cfg.name.clone(),
        engine: DbEngine::Sqlite,
        environment: UiEnvTag::Prod,
        sql: sensitive_sql.clone(),
        editable_target: None,
        is_explain: false,
    });
    results.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 100,
        page: sample_result_page(&sensitive_sql, &format!("Bearer {raw_token}")),
    });
    let tab = results.active_tab().expect("active tab");
    let payload = build_db_result_agent_payload(
        ProjectId::from_root(&wt_dir, &paths).expect("pid"),
        wt_id,
        tab,
        Some(&ui_cfg),
    );
    assert!(!payload.formatted_prompt.contains(raw_secret));
    assert!(!payload.formatted_prompt.contains(raw_token));
    assert!(payload.redaction_count > 0);
}

#[test]
fn zero_mb_db_driver_ram_guardrail_matches_kova_110_and_111() {
    // 1) Default lifecycle policy enforces out-of-process isolated helper.
    let policy = DbDriverLifecyclePolicy::default();
    assert_eq!(
        policy.isolation_mode,
        DbDriverIsolationMode::IsolatedHelperProcess
    );
    assert!(policy.validate().is_ok());

    // 2) Manifest guardrail: neither kova_app nor kova_ui may activate `db-drivers`.
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    for rel in ["crates/kova_app/Cargo.toml", "crates/kova_ui/Cargo.toml"] {
        let content = fs::read_to_string(workspace_root.join(rel)).expect("read Cargo.toml");
        assert!(
            !content.contains("db-drivers"),
            "{rel} must never enable `db-drivers` feature"
        );
    }

    // 3) Live KOVA-110/111 memory probe against the compiled `kova` IDE binary.
    let kova_bin = PathBuf::from(env!("CARGO_BIN_EXE_kova"));
    assert!(kova_bin.exists(), "kova binary must exist at {kova_bin:?}");

    let mut config = ProbeConfig::new(ProbePhase::PreDatabasePanelOpen);
    config.binary_path = Some(kova_bin);
    config.pid = None;
    config.inspect_process_maps = false;
    config.helper_process_name = "kova-db-worker-nonexistent-qa-marker".to_owned();

    let report = run_probe(&config).expect("KOVA-110/111 probe should succeed");
    assert_eq!(report.schema_version, PROBE_SCHEMA_VERSION);
    assert!(report.binary_size_bytes.unwrap_or(0) > 0);

    if DB_DRIVERS_COMPILED_IN {
        // Under `--workspace --all-features`, Cargo unifies `kova_tools/db-drivers`; confirm the
        // probe actively catches statically linked drivers instead of false-passing.
        assert!(
            !report.passes_zero_ram_gate(),
            "probe must detect statically linked drivers when db-drivers is unified"
        );
    } else {
        // Production / default `kova_app` build MUST pass literal 0 MB driver RAM gate.
        assert!(
            report.passes_zero_ram_gate(),
            "kova binary must pass literal 0 MB driver RAM gate, failures: {:?}",
            report.failure_reasons()
        );
        assert_eq!(report.total_static_driver_symbols(), 0);
        assert_eq!(report.loaded_driver_images.len(), 0);
        assert_eq!(report.driver_specific_rss_bytes(), 0);
    }
}
