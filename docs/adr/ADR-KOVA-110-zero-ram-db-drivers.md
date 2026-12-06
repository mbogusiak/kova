# ADR KOVA-110: Literal 0 MB RAM Architecture for Database Drivers

- **Status:** Accepted (pending independent QA probe validation before `KOVA-111`)
- **Date:** 2026-12-06
- **Epic:** E19 — Database Workspace & Resource Lifecycle
- **Depends on:** `KOVA-066`, `KOVA-067`, `KOVA-069`, `KOVA-107`
- **Unlocks:** `KOVA-111` (Isolated DB driver helper implementation & packaging)
- **Measurement artifact:** `docs/measurements/KOVA-110-db-driver-ram-baseline.json`
- **Reproducible probe:** `scripts/probe-db-driver-ram.sh` & `crates/kova_tools/src/db/memory_probe.rs`

---

## 1. Context and Literal Requirement

Kova's Zero-Bloat Core doctrine sets a **literal** resource requirement for database support:

> **"DB drivers use 0 MB RAM until the Database panel is first opened."**

Reducing this criterion to "no connection pool is initialized" or "no TCP socket is opened" is **explicitly unacceptable**. If database driver code (`rusqlite` / bundled `libsqlite3`, `tokio-postgres`, `mysql_async`, or future `mongodb`/`redis` drivers) is compiled into or dynamically mapped into the main `kova` process before the Database panel is opened, the requirement is **not met**.

This spike measures the current baseline, compares the three viable architectures, defines a reproducible cross-platform measurement probe, and specifies the lifecycle, IPC, and error-handling contract for `KOVA-111`.

---

## 2. Empirical Baseline & Pre-Open Measurement

### 2.1 Measured Environment

- **Host:** macOS `aarch64` (Darwin Kernel `27.0.0`)
- **Target binary:** `kova` debug build (`143,240,176` bytes / `136.6 MiB`; `__TEXT = 65,208,320 B`, `__DATA = 65,536 B`)
- **Probe invocation:**
  ```bash
  scripts/probe-db-driver-ram.sh \
    --binary "$CARGO_TARGET_DIR/debug/kova" \
    --phase pre_database_panel_open \
    --output docs/measurements/KOVA-110-db-driver-ram-baseline.json
  ```

### 2.2 Baseline Results (`docs/measurements/KOVA-110-db-driver-ram-baseline.json`)

| Surface | Observed Pre-Open Value | Literal 0 MB Gate |
|---|---|---|
| Statically linked `mysql` driver symbols (`mysql_async`, `mysql_common`) | **414 symbols** | **FAIL** |
| Statically linked `sqlite` driver symbols (`rusqlite`) | **41 symbols** | **FAIL** |
| Statically linked `postgres` driver symbols (`tokio_postgres`, `postgres_protocol`) | **26 symbols** | **FAIL** |
| Total statically linked DB driver symbols in `kova` | **481 symbols** | **FAIL** |
| Dynamically linked / mapped DB driver images (`otool -L` / `vmmap` / `ldd` / `/proc/maps`) | `0` images (`0 B`) | PASS (only because drivers are static) |
| Active DB driver helper processes (`kova-db-worker`) | `0` processes (`0 B` RSS) | PASS |
| **Overall literal 0 MB gate (`passes_zero_ram_gate`)** | **`false`** (strict exit code `2`) | **FAIL** |

To also capture live process RSS and runtime mapped pages on a running IDE instance (both macOS and Linux), QA runs:

```bash
# macOS & Linux: pass the live PID of `kova` before opening the Database panel
scripts/probe-db-driver-ram.sh \
  --binary /path/to/kova \
  --pid <KOVA_PID> \
  --phase pre_database_panel_open \
  --strict
```

On Linux (`x86_64` / `aarch64`), the probe reads `/proc/<pid>/status` (`VmRSS`, `VmSize`) and `/proc/<pid>/maps` plus `ldd` and `nm`. On macOS (`aarch64` / `x86_64`), it uses `ps -o rss=,vsz=`, `otool -L`, `vmmap <pid>`, and `nm`.

---

## 3. Architecture Comparison

| Criterion | A. Static Linking (Current) | B. Dynamic Library (`dlopen` / `dlclose`) | C. Isolated Driver Helper Process (`kova-db-worker`) |
|---|---|---|---|
| **Pre-open driver RAM** | **FAILS** — `481` driver symbols embedded in `kova` (`__TEXT` / `__DATA` pages mapped with binary). | ~`0 B` before first `dlopen` (requires separate `.dylib`/`.so` build). | **Literal `0 B`** — 0 driver symbols in `kova`, 0 loaded driver images, 0 helper processes. |
| **Post-hibernate / unload RAM reclamation** | **FAILS** — impossible to unload statically linked segments. | **UNRELIABLE / FAILS** — `dlclose` is frequently a no-op on macOS `dyld` and glibc/musl when TLS, `NODELETE`, or Rust global allocator pages exist. | **Literal `0 B`** — OS kernel reclaims 100% of helper address space upon process exit & `waitpid` reap. |
| **Workspace `unsafe_code = "deny"`** | Compatible | **VIOLATES** — requires `unsafe` FFI (`libloading`/`dlopen`, C ABI shims). | **100% Safe Rust** — standard `tokio::process::Command` + IPC. |
| **Crash / OOM isolation** | None — driver panic or C `libsqlite3` fault kills IDE. | None — shared address space; driver crash kills IDE. | **Full OS process isolation** — helper crash surfaces cleanly in Database panel; editor stays alive. |
| **18-crate workspace guardrail (`headless_guardrail`)** | 18 crates | Requires extra `cdylib` crate(s) (violates 18-crate guardrail unless restructured). | **Preserves 18 crates** — `kova-db-worker` is a feature-gated `[[bin]]` target inside `kova_tools`. |
| **Startup latency on first panel open** | 0 ms | ~5–20 ms (`dlopen`) | ~10–35 ms (local binary spawn + IPC handshake), strictly off UI thread. |
| **Verdict** | **FAILS REQUIREMENT (RECORDED)** | **REJECTED** | **ACCEPTED** |

### Explicit Record on Static Linking

**Static linking fails the KOVA-110 literal 0 MB requirement** and is formally disqualified. Having zero open connections or zero initialized `PoolManager` entries does not eliminate statically linked driver code, symbol tables, or mapped executable/read-only pages in `kova`.

---

## 4. Chosen Architecture: Isolated Driver Helper Process (`kova-db-worker`)

### 4.1 Crate & Feature Boundary (Preserving Strictly 18 Workspace Crates)

1. `crates/kova_tools/Cargo.toml` gates `rusqlite`, `tokio-postgres`, and `mysql_async` behind an optional Cargo feature `db-drivers` (off for `kova_app` / `kova`).
2. `crates/kova_tools` declares a binary target `[[bin]] name = "kova-db-worker"` with `required-features = ["db-drivers"]`.
3. `kova_app` (`kova`) depends on `kova_tools` **without** `db-drivers`, using only the lightweight headless DB client/protocol/model/config types and the helper supervisor.
4. Result: the `kova` binary contains **0** `sqlite3`/`rusqlite`, `tokio_postgres`/`postgres_protocol`, or `mysql_async`/`mysql_common` symbols and **0** dynamically linked DB driver libraries.
5. Workspace member count remains **strictly 18 crates**, satisfying `crates/kova_core/tests/headless_guardrail.rs`.

### 4.2 Packaging & Discovery

- **macOS (`scripts/package-macos-app.sh`):** bundle `kova-db-worker` in `Kova.app/Contents/MacOS/kova-db-worker` next to `kova`.
- **Linux (`scripts/package-linux-tarball.sh`):** place `kova-db-worker` next to `kova` in `bin/`.
- **Development (`cargo`):** resolve sibling binary next to `std::env::current_exe()` first, with optional override via `KOVA_DB_WORKER_BIN` for testing.

### 4.3 IPC & Secret Boundary

- **Transport:** Private per-session IPC (inherited stdin/stdout pipes or `0600` Unix domain socket in `KovaPaths` runtime directory) carrying length-prefixed framed messages (JSON-RPC or `postcard` with explicit `protocol_version` handshake).
- **Zero-secret process boundary:**
  - Database passwords, SSH passphrases, and private key contents are **never** passed via command-line arguments (`argv`) or inherited environment variables (`env`).
  - The main process resolves `ConnectionSecrets` on demand from the OS keychain (`SecretStore`) and transmits them solely inside the authenticated IPC `connect` / `test_connection` request.
  - Both processes wrap secret strings in `zeroize::Zeroizing<String>` and wipe them on drop.
- **Unchanged surfaces:** `KOVA-091` Add Data Source clipboard support and `KOVA-107` project-scoped profiles, non-secret discovery, PROD read-only enforcement, and DDL routing remain completely unchanged; non-secret profile listing (`databases.toml`) and discovery run in-process without spawning `kova-db-worker`.

---

## 5. Lifecycle, Unload & Hibernate Semantics

Lifecycle behavior is configured via `kova_config::DbDriverLifecyclePolicy` (`isolation_mode = "isolated_helper_process"`):

| Field | Allowed Range | Default | Semantics |
|---|---|---|---|
| `isolation_mode` | `isolated_helper_process` | `isolated_helper_process` | Enforces out-of-process driver execution. |
| `idle_hibernate_secs` | `30..=86400` | `300` (5 min) | Idle duration with no active queries/transactions before auto-hibernation. |
| `shutdown_grace_ms` | `100..=30000` | `2000` (2 s) | Grace window after RPC `shutdown` before escalating to `SIGTERM`/`SIGKILL`. |
| `startup_timeout_ms` | `500..=60000` | `5000` (5 s) | Max wait for helper spawn + `hello` protocol handshake. |
| `hibernate_on_panel_close` | `bool` | `true` | Immediately hibernate when the Database panel closes and no pinned transaction is active. |
| `max_helper_rss_mib` | `Option<16..=4096>` | `Some(256)` | Soft resident-memory budget; exceeding it emits a UI warning and recycles the worker at the next idle boundary. |

### State Machine

```text
  [Dormant: 0 B driver RAM]
        │  (User first opens Database panel & triggers connection/introspection)
        ▼
  [Starting] ──(startup_timeout_ms / spawn error / protocol mismatch)──▶ [Unavailable]
        │  (hello handshake OK)
        ▼
  [Active] ◀──(query / introspect / SSH tunnel / pool)
        │  (panel closed && hibernate_on_panel_close, OR idle >= idle_hibernate_secs,
        │   AND no uncommitted pinned transaction)
        ▼
  [Hibernating]
        │  1. Send RPC `shutdown` (worker closes pools & SSH tunnels)
        │  2. Wait up to `shutdown_grace_ms` for clean exit
        │  3. Escalate: `SIGTERM` -> wait 500 ms -> `SIGKILL`
        │  4. `waitpid` reap; verify PID gone -> OS reclaims 100% RAM
        ▼
  [Dormant: 0 B driver RAM]
```

- **Active transaction protection:** If a pinned Query Console holds an uncommitted transaction (`TransactionMode::Manual`), automatic idle hibernation or panel-close hibernation is deferred (or prompts the user to commit/rollback) rather than silently dropping uncommitted work. Explicit user "Hibernate / Unload DB Drivers" rolls back and terminates the helper.
- **Orphan prevention:** The helper monitors its IPC channel for EOF (parent crash/exit) and exits cleanly within `shutdown_grace_ms` so no orphaned `kova-db-worker` processes linger after `kova` exits.

---

## 6. Error Matrix

| Failure Mode | Detection | Kova Reaction |
|---|---|---|
| `kova-db-worker` binary missing or non-executable | `spawn()` returns `NotFound` / `PermissionDenied` | Transition to `Unavailable`; display actionable error in Database panel; never fall back to static/in-process drivers. |
| Protocol version mismatch | `hello` response `protocol_version != expected` | Terminate worker immediately, reap PID, report `IncompatibleWorker` error. |
| Startup handshake timeout | Exceeds `startup_timeout_ms` | Kill + reap worker, surface `StartupTimeout` with retry action. |
| Worker crash / OOM mid-query | IPC EOF / non-zero exit status | Fail in-flight queries with `WorkerCrashed`, clear stale pool handles, transition to `Dormant`, allow one-click reconnect without restarting IDE. |
| Hung shutdown during hibernate | Worker still alive after `shutdown_grace_ms` | Escalate `SIGTERM` -> `SIGKILL`, `waitpid` reap, log diagnostic, confirm `0` helper processes remain. |
| Helper exceeds `max_helper_rss_mib` | Periodic `probe_process_memory(worker_pid)` check | Emit non-blocking warning banner and schedule graceful recycle when idle. |

---

## 7. Measurable Probe Contract & QA Sign-Off Gate for `KOVA-111`

Before `KOVA-111` may begin, independent QA must validate the probe itself using the following checklist:

1. **Probe detects static-linking failure (current baseline):**
   - Run `scripts/probe-db-driver-ram.sh --binary "$CARGO_TARGET_DIR/debug/kova" --phase pre_database_panel_open --strict`.
   - Confirm exit code is `2`, `summary.passes_zero_ram_gate == false`, and `static_driver_symbols` lists `mysql`, `postgres`, and `sqlite`.
2. **Probe passes on a clean non-DB binary:**
   - Run `scripts/probe-db-driver-ram.sh --binary /bin/echo --phase baseline --strict` (with no `kova-db-worker` running).
   - Confirm exit code is `0`, `summary.passes_zero_ram_gate == true`, `total_static_driver_symbols == 0`, `total_loaded_driver_images == 0`, `total_helper_processes == 0`.
3. **Headless Rust probe tests pass:**
   - `cargo test -p kova_config --locked`
   - `cargo test -p kova_tools --test db_memory_probe_headless --locked`
   - `cargo test -p kova_tools --lib --locked memory_probe`
4. **Target post-`KOVA-111` acceptance gates (to be enforced in `KOVA-111` CI):**
   - **Pre-open (`pre_database_panel_open`):** `scripts/probe-db-driver-ram.sh --binary <kova> --pid <kova_pid> --strict` exits `0` (`0` static symbols, `0` loaded driver images, `0` helper processes, `0 B` driver-specific RSS).
   - **Active (`active_database_panel`):** `1` `kova-db-worker` process reported with non-zero RSS; `kova` main process still has `0` static driver symbols and `0` loaded driver images.
   - **Post-hibernate (`post_hibernate`):** after panel close/hibernate, `scripts/probe-db-driver-ram.sh --binary <kova> --pid <kova_pid> --phase post_hibernate --strict` exits `0` (`0` helper processes, `0 B` driver-specific RSS).
