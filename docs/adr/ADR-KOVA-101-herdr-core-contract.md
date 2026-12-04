# ADR KOVA-101: Kova integration boundary with Herdr Core

- Status: Proposed; independent review pending
- Date: 2026-12-04
- Evidence: read-only `hc --skill`, `hc schema`, and `hc ls`; independent QA also checked `hc templates` (empty in that environment). Schema identifies `herdr-core` 0.1.23.

## Context

KOVA-092 provides stable `ProjectId` and `WorktreeId` values derived from canonical physical roots, plus an atomic active-context switch (`crates/kova_core/src/project/workspace.rs`). Kova currently has its own `PtySession`/`TerminalDock`; these are Kova terminal primitives, not Herdr panes or agent sessions. No Herdr adapter or Herdr dependency exists in the product code at this revision.

The current Herdr Core contract is terminal-oriented. `hc --skill` says Core keeps persistent terminals and does not arrange windows. The OpenRPC schema from `hc schema` exposes JSON-RPC 2.0 methods including `terminal.run/list/get/read/send/wait/keys/interrupt/kill`, `events.subscribe`, and `rpc.discover`. Its protocol generation is returned by `hello`. `hc ls` observes the shared live-terminal inventory, not a Kova-private inventory.

This evidence is tied to Core 0.1.23. It does not establish support from older `herdr` binaries or from Herdr.app's separate layout API.

## Decision

Kova's future adapter will target only the documented Herdr Core contract and must check protocol generation/capabilities before use. It will not use undocumented endpoints or treat terminal screen text as agent status. Provider-specific launching is not claimed until the installed template/provider mapping is verified.

An adapter binding is keyed by Kova `ProjectId` + `WorktreeId` and a qualified Core/terminal identity. It stores the canonical worktree root and validates the terminal `cwd` against that root before sending input or stopping a process. `hc` terminal addresses such as `t7` are not globally unique across cores; a remote `machine/t7` must retain its machine/Core qualifier. Optional labels such as `kova.project_id` and `kova.worktree_id` are discovery hints only: Core treats labels as free-form metadata, not an authorization boundary.

Prefer structured `argv` to shell `line` for launches. `terminal.run.env` overrides the Core environment; it is not an environment allowlist or a clean environment. The current manual says new programs receive the Core's login environment and explicit API overrides still apply. Therefore inherited-secret isolation is **unknown/blocked**, and passing only Kova's allowlisted overrides is insufficient to claim isolation. Do not start provider agents until a supported sanitization/isolation mechanism is verified and passes the security gate below. Kova must not itself add project secrets, the IDE environment, or credentials to `env`; persist no remote credentials. Only terminals created and recorded by Kova may receive send/interrupt/kill calls; do not act on unrelated entries from `terminal.list`/`hc ls`.

## Capability matrix from the observed Core schema

| Capability | Evidence and contract | State |
|---|---|---|
| List | `terminal.list` lists live terminals, optionally by labels; `all` includes finished terminals. | Confirmed, generic terminal scope |
| Start | `terminal.run` accepts `argv` or a shell line, explicit `cwd`, environment overrides, name, labels, and parent/lifetime options. A template name can launch a command with an initial task; its result reports whether the template's first message was sent. | Generic process start confirmed. QA found `hc templates` empty; no Claude/Codex/Gemini/Shell provider templates are confirmed. Provider start is unsupported/blocked until an exact template/command is verified. Current manual requires Codex templates to use `--no-daemon`. |
| Send / read / stream | `terminal.send`, `terminal.keys`, and `terminal.read` operate on a qualified terminal address; `terminal.attach` opens a raw stream on a framed connection. `send` waits for a quiet draft window (normally about 3 s, up to the configured/user-draft limit). | Confirmed generically; calls can wait, so Kova must run them asynchronously off the UI thread. Stream loss requires reattach, not rebinding |
| Status | Programs report OSC 7501 states (`idle`, `working`, `done`, `blocked`, `error`). A terminal with no report has null status/unreported state. `events.subscribe` gives a snapshot, ordered changes, heartbeat, and a fresh snapshot after a missed-event gap. | Confirmed only when the program reports; status is program-owned, not provider-normalized, and can clear when a shell returns to foreground. Never infer from screen text |
| Environment isolation | `terminal.run.env` is an override map; `hc --skill` says a new program gets the Core login environment plus explicit API overrides. | Inherited environment is not isolated by the documented API. **Unknown/blocked** until a supported sanitization mechanism is verified and a synthetic inherited-secret test passes. |
| Blocked | `blocked` and optional kind (`permission`, `question`, `auth`) are observable. | Detection confirmed; no dedicated safe approve/answer method is present. `terminal.send` refuses while blocked unless `force`; Kova must not use `force` to bypass a permission decision. Automated Y/N response is unsupported pending a safe API/product decision. |
| Stop | `terminal.interrupt` sends esc when status is reported, otherwise Ctrl+C, and never escalates. `terminal.kill` hangs up, then terminates/kills. | Generic stop primitives confirmed; no agent-specific stop. Use interrupt first; kill only after explicit user confirmation and ownership validation. |
| Split | No `terminal.split` or `agent.*` method appears in the Core schema. Core documents that it does not arrange windows. | Unsupported by Core. If Mini-Herdr needs side-by-side presentation, decide whether Kova renders two terminal streams locally or a separate Herdr.app API is required; do not report Core split support. |
| Resume / keep | `terminal.keep` can recover using OSC 7577 when available, otherwise replace with a shell. | Unknown for agents. Keep disabled until an agent-specific resume is verified; a replacement shell must not masquerade as the original agent. |

## Per-operation failure and unavailable-Core contract

The following maps the Core 0.1.23 schema errors to safe Kova boundary states. JSON-RPC/transport loss has no operation result; map it to `CoreUnavailable`, keep the binding/draft as stale, and never retry a mutating call automatically. A returned empty list is distinct from an unavailable Core. All retries are explicit and idempotency-aware.

| Operation | Schema errors / timeout evidence | Kova reaction |
|---|---|---|
| `hello` / capability discovery | `unsupported_generation`; socket/transport unavailable | `IncompatibleCore` or `CoreUnavailable`; disable controls and show observed Core version. |
| `terminal.list` | No method-specific errors listed; transport may be unavailable | `CoreUnavailable` on connection failure; retain last snapshot as stale, never show it as a fresh empty list. |
| `terminal.run` | `invalid_params`, `name_taken`, `spawn_failed`, `unavailable`, `invalid_template`, `not_found`, `machine_unknown`, `config`; a wait timeout can return `spawn_pending` while spawn may still finish | Map to `InvalidRequest`, `NameConflict`, `StartFailed`, `CoreUnavailable`, or `UnsupportedTemplate` as appropriate. For `spawn_pending`, preserve returned address/name and inspect it; do not launch a duplicate. Check `first_message.sent`; false means delivery is unconfirmed. |
| `terminal.get` / `terminal.read` | `not_found`, `machine_unknown` | Mark the binding `TerminalMissing` or `MachineUnavailable`; preserve metadata/output cache, don't silently bind another terminal. Transport loss maps to `CoreUnavailable`. |
| `terminal.send` | `not_found`, `machine_unknown`, `finished`, `unavailable`, `blocked`, `status_mismatch`, `invalid_params`, `config`, `cancelled`; optional `wait` timeout is a check-in | Keep unsent text on `cancelled`/`unavailable`; refresh state on `status_mismatch` without auto-resend; surface `blocked` for human review; `finished`/missing becomes terminal unavailable. Never use `force`. A wait timeout is `Pending`, not delivery failure or success. |
| `terminal.keys` | `not_found`, `machine_unknown`, `finished`, `unavailable`, `invalid_params` | Do not replay key sequences automatically; report current binding state and preserve user-visible input intent. |
| `terminal.wait` | `not_found`, `machine_unknown`, `invalid_params`, `needs_target`, `config`, `unavailable`; timeout returns a check-in with `ended: false` and current status | Map to `CoreUnavailable`/`TerminalMissing` or `Pending`; do not block UI or interpret timeout as done. |
| `terminal.attach` / `events.subscribe` | Attach: `not_found`, `machine_unknown`, `finished`, `unavailable`, `needs_framed`. Subscribe: `not_found`, `machine_unknown`. Stream/socket can end independently. | Reconnect and resnapshot the same qualified Core/terminal; don't create another terminal. `finished` is terminal state; `needs_framed` is client protocol/configuration error. |
| `terminal.interrupt` | `not_found`, `machine_unknown`, `finished`, `unavailable`, `invalid_params`; timeout only bounds observation of effect | Return `StopRequested`/`StopUnconfirmed`; refresh status. Never escalate automatically to kill. |
| `terminal.kill` | `not_found`, `machine_unknown`, `unavailable` | Only after explicit user confirmation and ownership validation. On unavailable, retain `StopUnconfirmed`; don't forget or replace the binding. |

Schema-level absence of an error does not guarantee availability: every operation must also handle a disconnected Core, malformed response, and unsupported protocol generation as a boundary failure.

## Proposed adapter lifecycle contract

1. Discover the documented Core version and protocol generation; fail closed if required methods are absent or incompatible.
2. Resolve a Kova-owned binding by `(ProjectId, WorktreeId, Core identity, terminal address)`. Verify ownership, canonical root, and expected `cwd` before any state-changing request.
3. Start only a verified template/provider in a terminal with an explicit worktree root and minimal environment. Record the returned address before exposing controls, and check `first_message.sent` before reporting task delivery. Do not equate Kova's active terminal with the user's focused Herdr terminal.
4. Consume Core status/events. Map missing OSC 7501 reports to `Unknown/Unreported`; preserve `blocked` and `error`; resnapshot after `missed` events or reconnect.
5. On `blocked`, stop automatic input and request user intervention. `send --force` is prohibited. On Stop, request interrupt; only a separate confirmed destructive action may call kill.
6. On terminal loss, mark the binding unavailable and preserve its last observed metadata. Do not silently substitute a shell or bind another terminal to the same worktree.

All Core requests that may wait for readiness, draft quiescence, output, or stream data must be dispatched asynchronously; rendering and input handling must never wait on a Core call.

## Explicitly unknown / decision-required

- `hc templates` was checked and returned an empty inventory in the QA environment. The supported provider mapping for Claude, Codex, Gemini, and Shell remains unconfirmed; re-check the inventory in the implementation environment. No providers were launched.
- The exact supported Codex template and invocation remain unknown; the manual's `--no-daemon` constraint is confirmed and must be preserved.
- Whether a safe provider-level approve/answer or stop API exists outside the documented Core schema.
- Whether Mini-Herdr split means a Kova UI split of terminal streams or a Herdr.app layout operation. Core cannot provide the latter.
- Whether provider terminals report OSC 7501 consistently and can resume through OSC 7577.
- Whether the documented Core can provide a genuinely sanitized child environment. `env` overrides alone do not prove this; no provider start is allowed until an isolation mechanism is verified.
- The desired terminal lifetime when Kova closes, a project hibernates, or a worktree is removed. Do not enable `outlive_parent`/`keep` until this is decided and tested.

Any required item remaining unknown at implementation time is reported as unsupported/blocked; it is not replaced with guessed endpoints or status parsing.

## Safe test plan (for KOVA-102 implementation and separate QA)

Testing must use a dedicated `HC_SESSION` and scratch XDG/state directories, as required by `hc --skill`. Never use the user's current Core/session for mutating tests; never stop or restart the shared Core. Use no real provider credentials and do not launch paid agents in automated smoke.

1. **Schema conformance (read-only):** capture `hc --skill`, `hc schema`, and version; assert required methods/fields and record capability differences. Assert `terminal.split`/`agent.*` are absent unless a later Core schema explicitly adds them.
2. **Project/worktree binding:** fixture roots A/B use KOVA-092 IDs. A fake terminal records `cwd`, labels and input. Assert only the binding with matching Core identity, WorktreeId, canonical root and `cwd` receives input; same relative paths in different worktrees never cross-route.
3. **Generic lifecycle fixture:** in the isolated session, start a harmless local fake terminal using argv and explicit cwd; verify returned address, list/get/read, send, attach/re-attach after stream loss, event snapshot/status changes, interrupt, exit and stale-address errors. Remove only the test terminal after it finishes.
4. **Status/error cases:** fake OSC 7501 `idle/working/done/blocked/error` and no-report terminals. Verify null becomes Unknown, `missed` triggers a resnapshot, blocked send returns `blocked`, and no call uses `force`.
5. **Environment security gate:** in an isolated Core only, launch a fixture with a harmless sentinel in the Core login environment and verify whether a child can read it despite empty/minimal `terminal.run.env` overrides. Current docs predict inheritance; treat a visible sentinel as a failing isolation test. Do not use real secrets. Provider starts remain blocked until a supported mechanism prevents inherited sensitive values and the test passes.
6. **Safety/error matrix:** fixture wrong root, unknown/unowned terminal, name collision, spawn failure, unavailable Core, unsupported generation, machine unavailable, timeout/check-in, blocked/status mismatch/cancelled send, finished terminal, and remote address qualification. Verify each row maps to a non-success boundary state. No `terminal.kill` outside a disposable fixture.
7. **Unsupported gates:** provider mapping stays blocked until the implementation environment exposes a verified template/command mapping and a separately authorized isolated smoke passes. The QA environment's empty inventory is evidence for that environment only. Blocked approval and split stay blocked until a supported API or approved Kova-local presentation contract exists. Keep/resume remains off until the resumed process can be proven to be the same agent.

The spike's implementation commit contains this contract/test plan only. The production adapter belongs to the dependent implementation task after this ADR is independently reviewed and accepted.
