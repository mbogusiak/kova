//! Headless integration tests for `kova_ui::mini_herdr` (`KOVA-103`):
//! - Agent/Shell tabs, Claude/Codex/Gemini/Shell launch menu, strict Run/Test/Debug exclusion
//! - No global AI chat outside a worktree context
//! - Per-worktree split layout, scroll offset, and ANSI output persistence across switches
//! - Active-context `@project` / `@file` / `@db:source/table` mention completion & scoping
//! - `File:line` detection and physical worktree routing

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert with clear panic messages"
)]

use std::path::PathBuf;

use kova_core::{ProjectId, WorktreeContextKey, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, QualifiedTerminalRef,
    SessionAvailability, SessionBinding, SessionId, SessionKind, SessionLifecycle, SessionSnapshot,
};
use kova_ui::database::ConnectionScope;
use kova_ui::{
    AnsiColor, BlockedDecision, ConnectionStatus, DataSourceConfig, DataSourceId,
    DataSourceSummary, DatabaseExplorerModel, DbEngine, EnvironmentTag, FileLinkError, LoadState,
    MentionContext, MentionKind, MentionResolutionError, MiniHerdrHostCommand, MiniHerdrLaunchItem,
    MiniHerdrPaneId, MiniHerdrPanelModel, MiniHerdrSplitMode, MiniHerdrTabKind, PasswordStorage,
    SchemaMeta, SchemaObjects, SslConfig, TableMeta, build_db_mention_sources, complete_mentions,
    detect_file_links, resolve_file_line_in_worktree, resolve_mention_in_context,
};

fn test_paths() -> kova_config::KovaPaths {
    let base = std::env::temp_dir().join(format!("kova-103-ui-ids-{}", std::process::id()));
    kova_config::KovaPaths::from_roots(base.join("cfg"), base.join("data"), base.join("cache"))
        .unwrap()
}

fn pid(name: &str) -> ProjectId {
    let dir = std::env::temp_dir()
        .join(format!("kova-103-ui-ids-{}", std::process::id()))
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    ProjectId::from_root(&dir, &test_paths()).unwrap()
}

fn wid(name: &str) -> WorktreeId {
    let dir = std::env::temp_dir()
        .join(format!("kova-103-ui-ids-{}", std::process::id()))
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    WorktreeId::from_root(&dir, &test_paths()).unwrap()
}

fn wt_key(project: &str, wt: &str) -> WorktreeContextKey {
    WorktreeContextKey::new(pid(project), wid(wt))
}

fn make_session(
    project: &str,
    wt: &str,
    id: &str,
    kind: SessionKind,
    lifecycle: SessionLifecycle,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(id),
            project_id: pid(project),
            worktree_id: wid(wt),
            worktree_root: PathBuf::from(format!("/tmp/{project}/{wt}")),
            expected_cwd: PathBuf::from(format!("/tmp/{project}/{wt}")),
            kind,
            name: None,
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "local".to_owned(),
                    generation: 1,
                },
                address: format!("t-{id}"),
            },
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle,
        availability: SessionAvailability::Live,
        output_len: 0,
        pending_draft: None,
    }
}

fn agent_kind(provider: AgentProviderKind) -> SessionKind {
    SessionKind::Agent(AgentProviderSpec {
        provider,
        template: Some("agent".to_owned()),
        argv: vec!["agent".to_owned()],
        initial_task: None,
        verified_template: true,
    })
}

fn make_db_source(id: &str, name: &str, scope: ConnectionScope) -> DataSourceSummary {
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
            environment: EnvironmentTag::Dev,
            read_only: false,
            ssl: SslConfig::default(),
            ssh: kova_ui::SshTunnelConfig::default(),
            password_storage: PasswordStorage::default(),
            secret_ref: kova_ui::SecretRef::Prompt,
        },
        status: ConnectionStatus::Connected {
            server_version: Some("PostgreSQL 16".to_owned()),
        },
    }
}

#[test]
fn no_global_ai_chat_and_strict_agent_shell_menu() {
    let mut panel = MiniHerdrPanelModel::new();
    // Without an active worktree context, launching or submitting is impossible (no global chat).
    assert!(panel.active_state().is_none());
    assert!(panel.launch_item(MiniHerdrLaunchItem::Claude).is_none());
    assert!(panel.submit_composer().is_none());

    // Launch menu strictly exposes Claude, Codex, Gemini, Shell — never Run/Test/Debug.
    let menu_labels: Vec<&str> = MiniHerdrLaunchItem::ALL.iter().map(|i| i.label()).collect();
    assert_eq!(menu_labels, vec!["Claude", "Codex", "Gemini", "Shell"]);
    for forbidden in ["Run", "Test", "Debug"] {
        assert!(!menu_labels.contains(&forbidden));
    }
    let tab_labels: Vec<&str> = MiniHerdrTabKind::ALL.iter().map(|t| t.label()).collect();
    assert_eq!(tab_labels, vec!["Agent", "Shell"]);
}

#[test]
fn per_worktree_state_split_scroll_and_ansi_output_persist_across_switches() {
    let mut panel = MiniHerdrPanelModel::new();
    let wt_a = wt_key("proj-1", "wt-a");
    let wt_b = wt_key("proj-1", "wt-b");

    panel.set_active_worktree(wt_a.clone());
    panel.ingest_sessions(
        &wt_a,
        &[
            make_session(
                "proj-1",
                "wt-a",
                "agent-a",
                agent_kind(AgentProviderKind::Claude),
                SessionLifecycle::Working,
            ),
            make_session(
                "proj-1",
                "wt-a",
                "shell-a",
                SessionKind::Shell,
                SessionLifecycle::Idle,
            ),
        ],
    );
    panel.apply_session_output(
        &wt_a,
        &SessionId::new("agent-a"),
        "\x1b]7501;state=working\x07\x1b[1;34mBuilding\x1b[0m\nsrc/lib.rs:10\nline2\nline3",
    );
    panel.set_split_mode(MiniHerdrSplitMode::Vertical);
    panel.set_pane_scroll(MiniHerdrPaneId::Primary, 2, false);
    panel.select_tab(MiniHerdrTabKind::Shell);

    // Switch to worktree B: isolated state.
    panel.set_active_worktree(wt_b.clone());
    panel.ingest_sessions(
        &wt_b,
        &[make_session(
            "proj-1",
            "wt-b",
            "agent-b",
            agent_kind(AgentProviderKind::Gemini),
            SessionLifecycle::Idle,
        )],
    );
    panel.apply_session_output(&wt_b, &SessionId::new("agent-b"), "only-in-b");
    assert_eq!(
        panel.active_state().unwrap().split_mode,
        MiniHerdrSplitMode::Single
    );
    assert_eq!(
        panel.active_state().unwrap().active_tab,
        MiniHerdrTabKind::Agent
    );

    // Output arrives for inactive worktree A while viewing B.
    panel.append_session_output(&wt_a, &SessionId::new("agent-a"), "\nbackground-line");

    // Switch back to worktree A: tab, split, scroll, and ANSI output are intact.
    panel.set_active_worktree(wt_a);
    let state_a = panel.active_state().unwrap();
    assert_eq!(state_a.active_tab, MiniHerdrTabKind::Shell);
    assert_eq!(state_a.split_mode, MiniHerdrSplitMode::Vertical);
    assert_eq!(state_a.primary_pane.scroll_offset, 2);
    assert!(!state_a.primary_pane.follow_tail);

    let agent_a = state_a.sessions.get(&SessionId::new("agent-a")).unwrap();
    assert_eq!(agent_a.parsed_lines.len(), 5);
    assert_eq!(agent_a.parsed_lines[0].plain, "Building");
    assert_eq!(
        agent_a.parsed_lines[0].spans[0].style.fg,
        Some(AnsiColor::Indexed16(4))
    );
    assert_eq!(agent_a.parsed_lines[4].plain, "background-line");
}

#[test]
fn db_and_file_mentions_resolve_strictly_against_active_project_and_worktree() {
    // Configure DatabaseExplorerModel with sources for two different projects.
    let mut explorer = DatabaseExplorerModel::new();
    explorer.upsert_source(make_db_source(
        "pg-alpha",
        "alpha-local",
        ConnectionScope::Project {
            project_id: "proj-alpha".to_owned(),
        },
    ));
    explorer.upsert_source(make_db_source(
        "pg-beta",
        "beta-prod",
        ConnectionScope::Project {
            project_id: "proj-beta".to_owned(),
        },
    ));
    // Attach introspected table metadata to alpha-local.
    let alpha_id = DataSourceId("pg-alpha".to_owned());
    explorer.apply_event(kova_ui::DatabaseEvent::SchemasLoaded {
        source_id: alpha_id.clone(),
        schemas: vec![SchemaMeta {
            name: "public".to_owned(),
            objects_state: LoadState::Loaded(SchemaObjects {
                tables: vec![TableMeta {
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    estimated_rows: Some(42),
                    columns_state: LoadState::NotLoaded,
                }],
                ..SchemaObjects::default()
            }),
        }],
    });
    explorer.set_active_project(Some("proj-alpha"));

    let db_sources = build_db_mention_sources(&explorer);
    assert_eq!(db_sources.len(), 1);
    assert_eq!(db_sources[0].name, "alpha-local");
    assert_eq!(db_sources[0].tables, vec!["public.orders"]);

    let ctx = MentionContext {
        worktree_key: wt_key("proj-alpha", "wt-feat"),
        project_name: "alpha".to_owned(),
        worktree_branch: "feat/KOVA-103".to_owned(),
        worktree_root: PathBuf::from("/tmp/alpha-feat"),
        files: vec!["src/service.rs".to_owned()],
        db_sources,
    };

    // Active-context completions succeed.
    let db_candidates = complete_mentions("explain @db:alpha-local/ord", 27, &ctx);
    assert_eq!(db_candidates.len(), 1);
    assert_eq!(
        db_candidates[0].insert_text,
        "@db:alpha-local/public.orders"
    );

    let resolved_db = resolve_mention_in_context("@db:alpha-local/public.orders", &ctx).unwrap();
    assert_eq!(resolved_db.kind, MentionKind::Db);
    assert!(resolved_db.summary.contains("Context reference"));

    // Cross-project DB source is rejected.
    let err_db = resolve_mention_in_context("@db:beta-prod/public.users", &ctx);
    assert!(matches!(
        err_db,
        Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::Db,
            ..
        })
    ));

    // Active worktree file resolves; other worktree file and traversal are rejected.
    assert!(resolve_mention_in_context("@file:src/service.rs", &ctx).is_ok());
    assert!(matches!(
        resolve_mention_in_context("@file:other_wt/secret.rs", &ctx),
        Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::File,
            ..
        })
    ));
    assert!(matches!(
        resolve_mention_in_context("@file:../main/src/service.rs", &ctx),
        Err(MentionResolutionError::PathTraversalRejected { .. })
    ));

    // Active project resolves; foreign project is rejected.
    assert!(resolve_mention_in_context("@project:alpha", &ctx).is_ok());
    assert!(matches!(
        resolve_mention_in_context("@project:beta", &ctx),
        Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::Project,
            ..
        })
    ));
}

#[test]
fn file_line_detection_and_blocked_yn_commands() {
    let base = std::env::temp_dir().join(format!("kova-103-ui-integration-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let main_root = base.join("main");
    let feat_root = base.join("feat-103");
    std::fs::create_dir_all(main_root.join("src")).unwrap();
    std::fs::create_dir_all(feat_root.join("src")).unwrap();
    std::fs::write(main_root.join("src/lib.rs"), "// main\n").unwrap();
    std::fs::write(feat_root.join("src/lib.rs"), "// feat\n").unwrap();

    let key = wt_key("proj-1", "wt-feat");
    let links = detect_file_links("failed at src/lib.rs:24:3 (see https://docs.rs:443)");
    assert_eq!(links.len(), 1);

    let resolved = resolve_file_line_in_worktree(&key, &feat_root, &links[0]).unwrap();
    assert!(resolved.absolute_path.ends_with("feat-103/src/lib.rs"));
    assert_eq!(resolved.line, 24);
    assert_eq!(resolved.column, 3);

    // Reject link pointing at main BASE when active worktree is feat-103.
    let main_links =
        detect_file_links(&format!("at {}:10", main_root.join("src/lib.rs").display()));
    assert_eq!(main_links.len(), 1);
    let err = resolve_file_line_in_worktree(&key, &feat_root, &main_links[0]);
    assert!(matches!(
        err,
        Err(FileLinkError::OutsideWorktreeRoot { .. })
    ));

    // Blocked Y/N emits explicit RespondBlocked command.
    let mut panel = MiniHerdrPanelModel::new();
    panel.set_active_worktree(key.clone());
    panel.ingest_sessions(
        &key,
        &[make_session(
            "proj-1",
            "wt-feat",
            "s-blocked",
            agent_kind(AgentProviderKind::Codex),
            SessionLifecycle::Blocked {
                kind: Some(BlockedKind::Permission),
                summary: Some("Apply patch?".to_owned()),
            },
        )],
    );
    let cmd = panel.respond_blocked(&SessionId::new("s-blocked"), BlockedDecision::Deny);
    assert_eq!(
        cmd,
        Some(MiniHerdrHostCommand::RespondBlocked {
            project_id: pid("proj-1"),
            worktree_id: wid("wt-feat"),
            session_id: SessionId::new("s-blocked"),
            decision: BlockedDecision::Deny,
        })
    );
    drop(std::fs::remove_dir_all(&base));
}
