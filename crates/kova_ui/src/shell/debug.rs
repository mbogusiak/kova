//! Debugger integration of the [`WorkspaceShell`] (`KOVA-041`): gutter breakpoints, the
//! `JetBrains` debugger shortcuts, the *Debugger* bottom dock, the execution point in the editor
//! and the *Evaluate Expression* (`Alt+F8`) dialog.
//!
//! The shell turns user actions into [`DebugCommand`]s for the host [`DebugCommandSink`]
//! (`kova_app` → `kova_lsp_dap::dap`) and applies the [`DebugUpdate`]s it reports.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    AnyElement, Context, Div, IntoElement, ParentElement, Styled, Window, div, px, relative,
};

use kova_config::RunConfigKind;
use kova_core::{BuildSystemKind, WorktreeId};
use kova_syntax::{EntryPoint, EntryPointKind};

use super::{Palette, WorkspaceShell};
use crate::debugger::evaluate_modal::{self, EvaluateButton, EvaluateKeyOutcome};
use crate::debugger::{
    DebugCommand, DebugCommandSink, DebugStateHandoffRequest, DebugStateHandoffSink, DebugStep,
    DebugTargetKind, DebugUpdate, DebuggerAction, DebuggerColors, DebuggerHandler, DebuggerModel,
    DebuggerStatus, debugger_panel,
};
use crate::dock::{DockToolId, FocusedRegion};
use crate::document::StatusKind;
use crate::editor::DebugGutter;
use crate::keymap::DebugShellAction;

impl WorkspaceShell {
    /// Installs the host executor of debug sessions (`KOVA-041`).
    pub fn set_debug_sink(&mut self, sink: DebugCommandSink) {
        self.debug_sink = Some(sink);
    }

    /// Installs the sink receiving typed *Send Debug State* requests for `KOVA-106` (`KOVA-104`).
    pub fn set_debug_state_handoff_sink(&mut self, sink: DebugStateHandoffSink) {
        self.debug_state_handoff_sink = Some(sink);
    }

    /// Emits a typed [`DebugStateHandoffRequest`] to the installed sink (if any) and returns it.
    ///
    /// Does not build handoff payloads, redact secrets, or send to Herdr (`KOVA-106` owns those).
    #[must_use]
    pub fn emit_debug_state_handoff(&self) -> Option<DebugStateHandoffRequest> {
        let request = self
            .debugger
            .build_handoff_request(self.active_worktree_id())?;
        if let Some(sink) = &self.debug_state_handoff_sink {
            sink(request.clone());
        }
        Some(request)
    }

    /// Debugger state.
    #[must_use]
    pub const fn debugger(&self) -> &DebuggerModel {
        &self.debugger
    }

    /// Absolute path of a document key (project-relative when a project is open).
    pub(super) fn debug_abs_path(&self, key: &Path) -> PathBuf {
        match self.project.root() {
            Some(root) if key.is_relative() => root.join(key),
            _ => key.to_path_buf(),
        }
    }

    /// Document key of an absolute source path reported by the adapter.
    fn debug_doc_key(&self, path: &Path) -> PathBuf {
        self.project
            .root()
            .and_then(|root| path.strip_prefix(root).ok())
            .map_or_else(|| path.to_path_buf(), Path::to_path_buf)
    }

    /// Sends commands to the host; without a host, a start fails visibly.
    pub(super) fn send_debug(&mut self, commands: impl IntoIterator<Item = DebugCommand>) {
        let session_id = self.debugger.session_id();
        for command in commands {
            if let Some(sink) = &self.debug_sink {
                sink(session_id, command);
            } else if let DebugCommand::Start(ref req) = command {
                let message = match req.target_kind {
                    DebugTargetKind::NodeScript
                    | DebugTargetKind::JsTest
                    | DebugTargetKind::ReactBrowser => {
                        "js-debug adapter is not installed or no debugger host is attached: \
                         install `vscode-js-debug` into Kova's Omakase cache, set \
                         KOVA_JS_DEBUG_PATH, or set KOVA_NODE_DAP_ADAPTER=host:port."
                            .to_owned()
                    }
                    _ => "No debugger host attached: start Kova with `kova <project-dir>`."
                        .to_owned(),
                };
                self.debugger.apply(
                    session_id,
                    DebugUpdate::Status(DebuggerStatus::Terminated {
                        message: Some(message),
                    }),
                );
            }
        }
    }

    /// Toggles a breakpoint on 0-based buffer `row` of the document `key`.
    pub(super) fn toggle_breakpoint_at(
        &mut self,
        key: &Path,
        row: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let file = self.debug_abs_path(key);
        let line = u32::try_from(row + 1).unwrap_or(u32::MAX);
        let command = self.debugger.toggle_breakpoint(&file, line);
        self.send_debug(command);
        self.refresh_debug_gutters(cx);
        cx.notify();
    }

    /// Pushes breakpoints and the execution point into every open editor.
    pub(super) fn refresh_debug_gutters(&mut self, cx: &mut Context<'_, Self>) {
        let execution = self.debugger.execution_point();
        let mut updates = Vec::new();
        for pane in self.panes.values() {
            for tab in pane.tabs.tabs() {
                let (Some(key), Some(editor)) = (tab.path.as_ref(), pane.editors.get(&tab.id))
                else {
                    continue;
                };
                let file = self.debug_abs_path(key);
                let gutter = DebugGutter {
                    breakpoints: self.debugger.gutter_icons(&file),
                    execution_row: execution
                        .as_ref()
                        .filter(|location| location.path == file)
                        .map(|location| (location.line as usize).saturating_sub(1)),
                };
                updates.push((editor.clone(), gutter));
            }
        }
        for (editor, gutter) in updates {
            editor.update(cx, |editor, cx| editor.set_debug_gutter(gutter, cx));
        }
    }

    /// Runs a keymap debugger command.
    pub(super) fn run_debug_action(
        &mut self,
        action: DebugShellAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            DebugShellAction::ToggleBreakpoint => {
                let target = self.active_document_key().zip(
                    self.active_editor()
                        .map(|editor| editor.read(cx).caret_row()),
                );
                if let Some((key, row)) = target {
                    self.toggle_breakpoint_at(&key, row, cx);
                }
            }
            DebugShellAction::StepOver => self.debug_step(DebugStep::Over, cx),
            DebugShellAction::StepInto => self.debug_step(DebugStep::Into, cx),
            DebugShellAction::StepOut => self.debug_step(DebugStep::Out, cx),
            DebugShellAction::Resume => {
                let command = self.debugger.resume_command();
                self.send_debug(command);
            }
            DebugShellAction::EvaluateExpression => self.open_evaluate(cx),
            DebugShellAction::DebugContext => self.start_debug_session(window, cx),
            DebugShellAction::Stop => self.stop_active_run_action(cx),
        }
        cx.notify();
    }

    fn debug_step(&mut self, kind: DebugStep, cx: &mut Context<'_, Self>) {
        if let Some(command) = self.debugger.step_command(kind) {
            self.send_debug([command]);
        } else {
            self.set_notice(
                StatusKind::Info,
                "Stepping needs a suspended debug session".to_owned(),
                cx,
            );
        }
    }

    fn open_evaluate(&mut self, cx: &mut Context<'_, Self>) {
        let selection = self
            .active_editor()
            .and_then(|editor| editor.read(cx).primary_selection_text());
        self.debugger.open_evaluate(selection.as_deref());
        self.keymap.reset();
    }

    /// Handles the editor tab bar `Debug` (`🐞`) button (`KOVA-131`): when a `NodeScript` run
    /// configuration is selected, launches the matching `js-debug` session (React browser,
    /// Vitest/Jest test runner, or Node script); otherwise falls back to context debugging.
    pub(super) fn debug_selected_configuration_or_context(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(idx) = self.tab_bar_run_widget.selected_index()
            && let Some(config) = self.run_configs.get(idx).cloned()
            && config.kind == RunConfigKind::NodeScript
        {
            let script = config
                .task
                .as_deref()
                .unwrap_or(&config.name)
                .trim()
                .to_owned();
            if !script.is_empty() {
                self.start_debug_for_node_script(&script, cx);
                return;
            }
        }
        self.run_debug_action(DebugShellAction::DebugContext, window, cx);
    }

    fn resolve_react_dev_server_port(&self, root: &Path, script: Option<&str>) -> u16 {
        if let Some(port) = self
            .active_port_badge
            .as_ref()
            .and_then(|badge| badge.active_port.or(badge.configured_port))
        {
            return port;
        }
        let active_wt = self.active_worktree_id();
        if let Some(port) = self
            .port_config_for_project_run(root, active_wt.as_ref(), script)
            .and_then(|cfg| cfg.configured_port().ok().flatten())
        {
            return port;
        }
        let scripts = kova_core::parse_package_json_scripts(root);
        let matched = script
            .and_then(|name| scripts.iter().find(|s| s.name == name))
            .or_else(|| {
                ["dev", "start"]
                    .into_iter()
                    .find_map(|name| scripts.iter().find(|s| s.name == name))
            });
        kova_core::detect_node_dev_base_port(root, matched.map(|s| s.command.as_str()))
    }

    fn start_debug_for_node_script(&mut self, script: &str, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            return;
        };
        self.save_dirty_project_files(cx);
        let active_file = self
            .active_document_key()
            .map(|key| self.debug_abs_path(&key));
        let build_system = BuildSystemKind::detect(&root);
        let worktree_id = self.active_worktree_id();

        let (label, target, kind, target_file) =
            if kova_core::is_dev_server_script(script) && build_system == BuildSystemKind::React {
                let port = self.resolve_react_dev_server_port(&root, Some(script));
                (
                    format!("Debug {script} (localhost:{port})"),
                    format!("http://localhost:{port}"),
                    DebugTargetKind::ReactBrowser,
                    active_file,
                )
            } else if is_js_test_script(&root, script) {
                (
                    format!("Debug {script}"),
                    String::new(),
                    DebugTargetKind::JsTest,
                    active_file.filter(|path| is_js_test_file(path)),
                )
            } else {
                (
                    format!("Debug {script}"),
                    script.to_owned(),
                    DebugTargetKind::NodeScript,
                    active_file,
                )
            };

        let command = self.debugger.start_target_in_worktree(
            worktree_id,
            label,
            target,
            kind,
            target_file,
            None,
            Some(root),
        );
        self.dock_layout.bottom_open = Some(DockToolId::Debug);
        self.send_debug([command]);
        self.refresh_debug_gutters(cx);
        cx.notify();
    }

    /// Starts debugging the entry point at the caret (`main`, test class/method, or Node/React/Dart
    /// script).
    fn start_debug_session(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        let entry = self
            .active_editor()
            .and_then(|editor| editor.read(cx).debug_entry_point());
        let path = self.active_document_key();
        if let Some(entry) = entry {
            self.start_debug_for_entry_point(&entry, path, cx);
            return;
        }
        if let Some(doc_key) = path
            && let Some(kind) = detect_script_debug_target(&doc_key)
        {
            self.save_dirty_project_files(cx);
            let abs_file = self.debug_abs_path(&doc_key);
            let label = abs_file.file_name().map_or_else(
                || doc_key.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let target = if kind == DebugTargetKind::JsTest {
                String::new()
            } else {
                abs_file.display().to_string()
            };
            let command = self.debugger.start_target_in_worktree(
                self.active_worktree_id(),
                label,
                target,
                kind,
                Some(abs_file),
                None,
                self.project.root_owned(),
            );
            self.dock_layout.bottom_open = Some(DockToolId::Debug);
            self.send_debug([command]);
            self.refresh_debug_gutters(cx);
            return;
        }
        if let Some(root) = self.project.root_owned() {
            match BuildSystemKind::detect(&root) {
                BuildSystemKind::React => {
                    let port = self.resolve_react_dev_server_port(&root, None);
                    self.save_dirty_project_files(cx);
                    let command = self.debugger.start_target_in_worktree(
                        self.active_worktree_id(),
                        format!("Debug React (localhost:{port})"),
                        format!("http://localhost:{port}"),
                        DebugTargetKind::ReactBrowser,
                        None,
                        None,
                        Some(root),
                    );
                    self.dock_layout.bottom_open = Some(DockToolId::Debug);
                    self.send_debug([command]);
                    self.refresh_debug_gutters(cx);
                    return;
                }
                BuildSystemKind::Node => {
                    let scripts = kova_core::parse_package_json_scripts(&root);
                    let default_script = ["dev", "start", "test"]
                        .into_iter()
                        .find(|name| scripts.iter().any(|s| s.name == *name))
                        .unwrap_or("start");
                    self.start_debug_for_node_script(default_script, cx);
                    return;
                }
                _ => {}
            }
        }
        self.set_notice(
            StatusKind::Info,
            "Nothing to debug here: place the caret in a `main` method or a test".to_owned(),
            cx,
        );
    }

    /// Starts a debug session for an explicit `entry` (`main` class, `JUnit`/`Spock` test, or
    /// `Dart` test).
    pub(super) fn start_debug_for_entry_point(
        &mut self,
        entry: &EntryPoint,
        file_path: Option<PathBuf>,
        cx: &mut Context<'_, Self>,
    ) {
        let target = entry.qualified_target();
        let worktree_id = self.active_worktree_id();
        let command = match entry.kind {
            EntryPointKind::JvmTestClass | EntryPointKind::JvmTestMethod => {
                self.save_dirty_project_files(cx);
                let label = super::test_label(&target);
                let abs_file = file_path.map(|path| self.debug_abs_path(&path));
                self.debugger.start_target_in_worktree(
                    worktree_id,
                    label,
                    target,
                    DebugTargetKind::JvmTest,
                    abs_file,
                    None,
                    self.project.root_owned(),
                )
            }
            EntryPointKind::DartTest => {
                self.save_dirty_project_files(cx);
                let label = super::test_label(&target);
                let abs_file = file_path.map(|path| self.debug_abs_path(&path));
                self.debugger.start_target_in_worktree(
                    worktree_id,
                    label,
                    target,
                    DebugTargetKind::DartTest,
                    abs_file,
                    None,
                    self.project.root_owned(),
                )
            }
            EntryPointKind::JavaMain | EntryPointKind::KotlinMain => {
                let label = target.rsplit('.').next().unwrap_or(&target).to_owned();
                self.debugger.start_target_in_worktree(
                    worktree_id,
                    label,
                    target,
                    DebugTargetKind::MainClass,
                    file_path.map(|path| self.debug_abs_path(&path)),
                    None,
                    self.project.root_owned(),
                )
            }
            EntryPointKind::HttpRequest => {
                self.set_notice(
                    StatusKind::Info,
                    "HTTP requests cannot be debugged; use Send".to_owned(),
                    cx,
                );
                return;
            }
            EntryPointKind::SqlStatement => {
                self.set_notice(
                    StatusKind::Info,
                    "SQL statements cannot be debugged; use Run".to_owned(),
                    cx,
                );
                return;
            }
            EntryPointKind::JsTestSuite | EntryPointKind::JsTestCase => {
                self.save_dirty_project_files(cx);
                let label = super::test_label(&target);
                let abs_file = file_path.map(|path| self.debug_abs_path(&path));
                self.debugger.start_target_in_worktree(
                    worktree_id,
                    label,
                    target,
                    DebugTargetKind::JsTest,
                    abs_file,
                    None,
                    self.project.root_owned(),
                )
            }
        };
        self.dock_layout.bottom_open = Some(DockToolId::Debug);
        self.send_debug([command]);
        self.refresh_debug_gutters(cx);
    }

    /// Applies an update reported by the host for `session_id` scoped to `worktree_id`.
    pub fn apply_debug_update(
        &mut self,
        worktree_id: Option<&WorktreeId>,
        session_id: u64,
        update: DebugUpdate,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                let follow_up = snapshot.debugger.apply(session_id, update);
                if let Some(sink) = &self.debug_sink {
                    for command in follow_up {
                        sink(session_id, command);
                    }
                }
            }
            return;
        }
        let reveal = matches!(update, DebugUpdate::Stack { .. });
        let suspended = matches!(
            update,
            DebugUpdate::Status(DebuggerStatus::Suspended { .. })
        );
        let follow_up = self.debugger.apply(session_id, update);
        self.send_debug(follow_up);
        if suspended {
            self.dock_layout.bottom_open = Some(DockToolId::Debug);
        }
        if reveal {
            self.reveal_execution_point(window, cx);
        }
        self.refresh_debug_gutters(cx);
        cx.notify();
    }

    fn reveal_execution_point(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(location) = self.debugger.execution_point() else {
            return;
        };
        let key = self.debug_doc_key(&location.path);
        self.open_path(&key, Some((location.line as usize, 1)), window, cx);
    }

    /// Handles a click inside the *Debugger* dock.
    fn handle_debugger_action(
        &mut self,
        action: &DebuggerAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.dock_layout.focus(FocusedRegion::BottomPanel);
        match action {
            DebuggerAction::Resume => {
                let command = self.debugger.resume_command();
                self.send_debug(command);
            }
            DebuggerAction::Step(kind) => self.debug_step(*kind, cx),
            DebuggerAction::Stop => self.send_debug([DebugCommand::Stop]),
            DebuggerAction::OpenEvaluate => self.open_evaluate(cx),
            DebuggerAction::SelectThread(index) => {
                let command = self.debugger.select_thread(*index);
                self.send_debug(command);
            }
            DebuggerAction::SelectFrame(index) => {
                let commands = self.debugger.select_frame(*index);
                self.send_debug(commands);
                self.reveal_execution_point(window, cx);
                self.refresh_debug_gutters(cx);
            }
            DebuggerAction::ToggleVariable(index) => {
                let command = self.debugger.toggle_variable(*index);
                self.send_debug(command);
            }
            DebuggerAction::LoadMore(index) => {
                let command = self.debugger.load_more(*index);
                self.send_debug(command);
            }
            DebuggerAction::RemoveWatch(index) => self.debugger.remove_watch(*index),
            DebuggerAction::ToggleVariableSelection(index) => {
                self.debugger.toggle_variable_selection(*index);
            }
            DebuggerAction::SendDebugState => {
                if self.emit_debug_state_handoff().is_none() {
                    self.set_notice(
                        StatusKind::Info,
                        "Start or suspend a debug session before sending debug state".to_owned(),
                        cx,
                    );
                } else {
                    self.open_debug_state_handoff_preview(cx);
                }
            }
            DebuggerAction::JumpToBreakpoint { file, line } => {
                let key = self.debug_doc_key(file);
                self.open_path(&key, Some((*line as usize, 1)), window, cx);
            }
            DebuggerAction::RemoveBreakpoint { file, line } => {
                let command = self.debugger.toggle_breakpoint(file, *line);
                self.send_debug(command);
                self.refresh_debug_gutters(cx);
            }
        }
        cx.notify();
    }

    /// Routes a key to the open *Evaluate Expression* dialog. Returns `false` when closed.
    pub(super) fn handle_evaluate_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(modal) = self.debugger.evaluate_modal_mut() else {
            return false;
        };
        let mods = keystroke.modifiers;
        let text = if mods.control || mods.platform {
            None
        } else {
            keystroke.key_char.as_deref()
        };
        match modal.handle_key(&keystroke.key, text) {
            EvaluateKeyOutcome::Consumed => {}
            EvaluateKeyOutcome::Close => self.debugger.close_evaluate(),
            EvaluateKeyOutcome::Submit => {
                let command = self.debugger.evaluate_command();
                self.send_debug(command);
            }
        }
        cx.notify();
        true
    }

    fn debugger_colors(p: Palette) -> DebuggerColors {
        DebuggerColors::islands_dark(
            p.text_primary,
            p.text_secondary,
            p.text_muted,
            p.hover,
            p.active,
            p.border_subtle,
            p.island,
        )
    }

    fn debugger_handler(cx: &Context<'_, Self>) -> DebuggerHandler {
        Rc::new(cx.listener(|this, action: &DebuggerAction, window, cx| {
            this.handle_debugger_action(action, window, cx);
        }))
    }

    /// Body of the *Debugger* bottom tab.
    pub(super) fn render_debug_body(&self, p: Palette, cx: &Context<'_, Self>) -> AnyElement {
        let colors = Self::debugger_colors(p);
        if matches!(self.debugger.status(), DebuggerStatus::Idle)
            && self.debugger.breakpoints().is_empty()
        {
            return debugger_panel::render_empty(colors).into_any_element();
        }
        let handler = Self::debugger_handler(cx);
        div()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(debugger_panel::render_toolbar(
                &self.debugger,
                colors,
                &handler,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .w(relative(0.32))
                            .h_full()
                            .border_r_1()
                            .border_color(colors.border)
                            .child(debugger_panel::render_threads_and_frames(
                                &self.debugger,
                                colors,
                                &handler,
                            )),
                    )
                    .child(
                        div()
                            .w(relative(0.40))
                            .h_full()
                            .border_r_1()
                            .border_color(colors.border)
                            .child(debugger_panel::render_variables_and_watches(
                                &self.debugger,
                                colors,
                                &handler,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .child(debugger_panel::render_console(&self.debugger, colors)),
                    ),
            )
            .into_any_element()
    }

    /// The *Evaluate Expression* overlay, while open.
    pub(super) fn render_evaluate_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Div> {
        let modal = self.debugger.evaluate_modal()?;
        let evaluate = cx.listener(|this, (): &(), _window, cx| {
            let command = this.debugger.evaluate_command();
            this.send_debug(command);
            cx.notify();
        });
        let close = cx.listener(|this, (): &(), _window, cx| {
            this.debugger.close_evaluate();
            cx.notify();
        });
        let on_evaluate: EvaluateButton = Rc::new(move |window, cx| evaluate(&(), window, cx));
        let on_close: EvaluateButton = Rc::new(move |window, cx| close(&(), window, cx));
        Some(evaluate_modal::render(
            modal,
            self.debugger.selected_frame().map(|f| f.name.as_str()),
            Self::debugger_colors(p),
            on_evaluate,
            on_close,
        ))
    }
}

fn detect_script_debug_target(path: &Path) -> Option<DebugTargetKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => {
            if is_js_test_file(path) {
                Some(DebugTargetKind::JsTest)
            } else {
                Some(DebugTargetKind::NodeScript)
            }
        }
        "dart" => {
            let is_test = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_test.dart"));
            Some(if is_test {
                DebugTargetKind::DartTest
            } else {
                DebugTargetKind::DartApp
            })
        }
        _ => None,
    }
}

fn is_js_test_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.contains(".test.") || lower.contains(".spec.")
}

fn is_js_test_script(root: &Path, script: &str) -> bool {
    let lower_name = script.to_ascii_lowercase();
    if lower_name == "test" || lower_name.starts_with("test:") {
        return true;
    }
    kova_core::parse_package_json_scripts(root)
        .into_iter()
        .find(|entry| entry.name == script)
        .is_some_and(|entry| {
            let cmd = entry.command.to_ascii_lowercase();
            cmd.contains("vitest") || cmd.contains("jest")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_js_ts_tsx_jsx_script_and_test_debug_targets() {
        assert_eq!(
            detect_script_debug_target(Path::new("src/App.tsx")),
            Some(DebugTargetKind::NodeScript)
        );
        assert_eq!(
            detect_script_debug_target(Path::new("src/index.ts")),
            Some(DebugTargetKind::NodeScript)
        );
        assert_eq!(
            detect_script_debug_target(Path::new("src/Card.jsx")),
            Some(DebugTargetKind::NodeScript)
        );
        assert_eq!(
            detect_script_debug_target(Path::new("src/Button.test.tsx")),
            Some(DebugTargetKind::JsTest)
        );
        assert_eq!(
            detect_script_debug_target(Path::new("src/utils.spec.ts")),
            Some(DebugTargetKind::JsTest)
        );
    }
}
