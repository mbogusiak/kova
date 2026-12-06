#!/usr/bin/env bash
# Reproducible DB driver RAM probe for KOVA-110 (macOS & Linux).
#
# Measures:
#   1. Target `kova` binary size, statically linked DB driver symbols (`nm`),
#      and dynamically linked DB driver libraries (`otool -L` / `ldd`).
#   2. Optional live IDE process RSS/VSZ (`ps` / `/proc/<pid>/status`) and
#      runtime-mapped DB driver shared libraries (`vmmap` / `/proc/<pid>/maps`).
#   3. Active DB driver helper processes (`kova-db-worker`) and their RSS.
#
# Usage:
#   scripts/probe-db-driver-ram.sh [OPTIONS]
#
# Options:
#   --binary <path>        Path to the `kova` binary (default: ${CARGO_TARGET_DIR:-target}/debug/kova)
#   --pid <pid>            Optional PID of a running `kova` process
#   --phase <phase>        baseline | pre_database_panel_open | active_database_panel | post_hibernate
#                          (default: pre_database_panel_open)
#   --helper-name <name>   Helper process marker (default: kova-db-worker)
#   --output <path>        Write JSON report to file instead of stdout
#   --strict               Exit with code 2 when `passes_zero_ram_gate` is false
#   -h, --help             Show this help

set -euo pipefail

BINARY_PATH="${CARGO_TARGET_DIR:-target}/debug/kova"
TARGET_PID=""
PHASE="pre_database_panel_open"
HELPER_NAME="kova-db-worker"
OUTPUT_PATH=""
STRICT_MODE="0"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      BINARY_PATH="$2"
      shift 2
      ;;
    --pid)
      TARGET_PID="$2"
      shift 2
      ;;
    --phase)
      PHASE="$2"
      shift 2
      ;;
    --helper-name)
      HELPER_NAME="$2"
      shift 2
      ;;
    --output)
      OUTPUT_PATH="$2"
      shift 2
      ;;
    --strict)
      STRICT_MODE="1"
      shift
      ;;
    -h|--help)
      sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

case "$PHASE" in
  baseline|pre_database_panel_open|active_database_panel|post_hibernate) ;;
  *)
    echo "Invalid --phase: $PHASE" >&2
    exit 1
    ;;
esac

if ! command -v python3 >/dev/null 2>&1; then
  echo "error: python3 is required to format deterministic JSON output" >&2
  exit 1
fi

REPORT_JSON="$(
  BINARY_PATH="$BINARY_PATH" \
  TARGET_PID="$TARGET_PID" \
  PHASE="$PHASE" \
  HELPER_NAME="$HELPER_NAME" \
  python3 - <<'PY'
import datetime
import json
import os
import platform
import re
import subprocess
import sys

binary_path = os.environ.get("BINARY_PATH", "")
target_pid_raw = os.environ.get("TARGET_PID", "").strip()
phase = os.environ.get("PHASE", "pre_database_panel_open")
helper_name = os.environ.get("HELPER_NAME", "kova-db-worker")

sys_os = platform.system().lower()
if sys_os == "darwin":
    sys_os = "macos"
sys_arch = platform.machine().lower()
if sys_arch in ("arm64", "aarch64"):
    sys_arch = "aarch64"
elif sys_arch in ("amd64", "x86_64"):
    sys_arch = "x86_64"

notes = []


def classify_driver_image_path(path: str):
    lower = path.lower()
    fname = lower.rsplit("/", 1)[-1]
    if "libsqlite3" in fname or "sqlite3." in fname:
        return "sqlite"
    if "libpq." in fname or fname.startswith("libpq-") or fname == "libpq":
        return "postgres"
    if "libmysqlclient" in fname or "libmariadb" in fname or "libmysql." in fname:
        return "mysql"
    if "libmongoc" in fname or "libbson" in fname:
        return "mongodb"
    if "libhiredis" in fname:
        return "redis"
    return None


def classify_driver_symbol(symbol: str):
    trimmed = symbol.lstrip("_")
    if trimmed.startswith("sqlite3_") or "libsqlite3_sys" in trimmed or "rusqlite" in trimmed:
        return "sqlite"
    if (
        "tokio_postgres" in trimmed
        or "postgres_protocol" in trimmed
        or "postgres_types" in trimmed
        or trimmed.startswith("PQconnect")
        or trimmed.startswith("PQexec")
    ):
        return "postgres"
    if (
        "mysql_async" in trimmed
        or "mysql_common" in trimmed
        or trimmed.startswith("mysql_real_connect")
        or trimmed.startswith("mariadb_")
    ):
        return "mysql"
    if "mongoc_" in trimmed or "7mongodb" in trimmed or "mongodb::" in trimmed:
        return "mongodb"
    if "hiredis" in trimmed or "redis_async" in trimmed or "redis::cmd" in trimmed:
        return "redis"
    return None


def run_cmd(args):
    try:
        proc = subprocess.run(args, capture_output=True, text=True, check=False)
        return proc.returncode, proc.stdout, proc.stderr
    except OSError as exc:
        return 127, "", str(exc)


binary_size_bytes = None
static_driver_symbols = []
loaded_driver_images = []
seen_image_paths = set()

if binary_path and os.path.isfile(binary_path):
    binary_size_bytes = os.path.getsize(binary_path)

    rc, out, err = run_cmd(["nm", binary_path])
    if rc == 0:
        counts = {}
        for line in out.splitlines():
            tokens = line.strip().split()
            if not tokens:
                continue
            if len(tokens) == 1:
                sym = tokens[0]
            elif len(tokens) == 2:
                if tokens[0] == "U":
                    continue
                sym = tokens[1]
            else:
                if tokens[1] == "U":
                    continue
                sym = tokens[2]
            fam = classify_driver_symbol(sym)
            if fam is not None:
                entry = counts.setdefault(fam, [0, []])
                entry[0] += 1
                if len(entry[1]) < 8:
                    entry[1].append(sym)
        for fam in sorted(counts.keys()):
            static_driver_symbols.append(
                {
                    "family": fam,
                    "symbol_count": counts[fam][0],
                    "sample_symbols": counts[fam][1],
                }
            )
    else:
        notes.append(f"nm inspection failed (rc={rc}): {err.strip()}")

    if sys_os == "macos":
        rc, out, err = run_cmd(["otool", "-L", binary_path])
        if rc == 0:
            for line in out.splitlines()[1:]:
                stripped = line.strip()
                if not stripped:
                    continue
                lib = stripped.split(" (compatibility version", 1)[0].strip()
                fam = classify_driver_image_path(lib)
                if fam and lib not in seen_image_paths:
                    seen_image_paths.add(lib)
                    loaded_driver_images.append(
                        {"path": lib, "family": fam, "resident_bytes": None}
                    )
        else:
            notes.append(f"otool -L failed (rc={rc}): {err.strip()}")
    elif sys_os == "linux":
        rc, out, err = run_cmd(["ldd", binary_path])
        if rc == 0:
            for line in out.splitlines():
                stripped = line.strip()
                if not stripped:
                    continue
                if "=>" in stripped:
                    lhs, rhs = stripped.split("=>", 1)
                    rhs = rhs.strip()
                    cand = lhs.strip() if (not rhs or rhs.startswith("not found")) else rhs.split()[0]
                else:
                    cand = stripped.split()[0]
                fam = classify_driver_image_path(cand)
                if fam and cand not in seen_image_paths:
                    seen_image_paths.add(cand)
                    loaded_driver_images.append(
                        {"path": cand, "family": fam, "resident_bytes": None}
                    )
        else:
            notes.append(f"ldd failed (rc={rc}): {err.strip()}")
else:
    if binary_path:
        notes.append(f"binary not found at `{binary_path}`; static symbol and linked image checks skipped")
    binary_path = None

process_snap = None
if target_pid_raw:
    pid = int(target_pid_raw)
    if sys_os == "linux":
        status_path = f"/proc/{pid}/status"
        try:
            with open(status_path, "r", encoding="utf-8") as fh:
                content = fh.read()
            rss_b = None
            vsz_b = None
            for line in content.splitlines():
                if line.startswith("VmRSS:"):
                    rss_b = int(line.split()[1]) * 1024
                elif line.startswith("VmSize:"):
                    vsz_b = int(line.split()[1]) * 1024
            if rss_b is not None:
                process_snap = {
                    "pid": pid,
                    "rss_bytes": rss_b,
                    "vsz_bytes": vsz_b,
                    "os": sys_os,
                    "arch": sys_arch,
                }
        except OSError as exc:
            notes.append(f"failed reading {status_path}: {exc}")

        maps_path = f"/proc/{pid}/maps"
        try:
            with open(maps_path, "r", encoding="utf-8") as fh:
                for line in fh:
                    parts = line.split(None, 5)
                    if len(parts) < 6:
                        continue
                    path = parts[5].strip()
                    if not path or path.startswith("["):
                        continue
                    path = path.removesuffix(" (deleted)")
                    fam = classify_driver_image_path(path)
                    if fam and path not in seen_image_paths:
                        seen_image_paths.add(path)
                        loaded_driver_images.append(
                            {"path": path, "family": fam, "resident_bytes": None}
                        )
        except OSError as exc:
            notes.append(f"failed reading {maps_path}: {exc}")
    elif sys_os == "macos":
        rc, out, err = run_cmd(["ps", "-o", "rss=,vsz=", "-p", str(pid)])
        if rc == 0 and out.strip():
            cols = out.strip().split()
            if len(cols) >= 2:
                process_snap = {
                    "pid": pid,
                    "rss_bytes": int(cols[0]) * 1024,
                    "vsz_bytes": int(cols[1]) * 1024,
                    "os": sys_os,
                    "arch": sys_arch,
                }
        else:
            notes.append(f"ps for pid {pid} failed (rc={rc}): {err.strip()}")

        rc, out, err = run_cmd(["vmmap", str(pid)])
        if rc == 0:
            for line in out.splitlines():
                idx = line.find(" /")
                if idx == -1:
                    continue
                path = line[idx + 1:].strip()
                fam = classify_driver_image_path(path)
                if fam and path not in seen_image_paths:
                    seen_image_paths.add(path)
                    loaded_driver_images.append(
                        {"path": path, "family": fam, "resident_bytes": None}
                    )
        else:
            notes.append(f"vmmap skipped for pid {pid} (rc={rc}): {err.strip()}")

helper_processes = []
ps_cols = "pid=,ppid=,rss=,args=" if sys_os == "linux" else "pid=,ppid=,rss=,command="
rc, out, err = run_cmd(["ps", "-eo", ps_cols])
my_pid = os.getpid()
if rc == 0:
    for line in out.splitlines():
        parts = line.strip().split(None, 3)
        if len(parts) < 4:
            continue
        try:
            p_pid = int(parts[0])
            p_ppid = int(parts[1])
            p_rss_kib = int(parts[2])
        except ValueError:
            continue
        if p_pid == my_pid:
            continue
        cmd = parts[3]
        if helper_name and helper_name in cmd and "probe-db-driver-ram.sh" not in cmd:
            helper_processes.append(
                {
                    "pid": p_pid,
                    "ppid": p_ppid,
                    "command": cmd,
                    "rss_bytes": p_rss_kib * 1024,
                }
            )
else:
    notes.append(f"ps process scan failed (rc={rc}): {err.strip()}")

failure_reasons = []
for hit in static_driver_symbols:
    failure_reasons.append(
        f"statically linked {hit['family']} driver symbols present in main binary ({hit['symbol_count']} symbols)"
    )
for img in loaded_driver_images:
    if img["resident_bytes"] is not None:
        failure_reasons.append(
            f"loaded {img['family']} driver image `{img['path']}` ({img['resident_bytes']} B resident)"
        )
    else:
        failure_reasons.append(f"loaded {img['family']} driver image `{img['path']}`")
for hp in helper_processes:
    failure_reasons.append(
        f"active DB driver helper process pid={hp['pid']} ({hp['rss_bytes']} B RSS): {hp['command']}"
    )

passes_zero_ram_gate = len(failure_reasons) == 0
driver_specific_rss_bytes = sum(
    img["resident_bytes"] or 0 for img in loaded_driver_images
) + sum(hp["rss_bytes"] for hp in helper_processes)

report = {
    "schema_version": 1,
    "captured_at_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "host": {
        "os": sys_os,
        "arch": sys_arch,
        "kernel": platform.release(),
    },
    "phase": phase,
    "binary_path": binary_path,
    "binary_size_bytes": binary_size_bytes,
    "process": process_snap,
    "static_driver_symbols": static_driver_symbols,
    "loaded_driver_images": loaded_driver_images,
    "helper_processes": helper_processes,
    "summary": {
        "total_static_driver_symbols": sum(h["symbol_count"] for h in static_driver_symbols),
        "total_loaded_driver_images": len(loaded_driver_images),
        "total_helper_processes": len(helper_processes),
        "driver_specific_rss_bytes": driver_specific_rss_bytes,
        "passes_zero_ram_gate": passes_zero_ram_gate,
        "failure_reasons": failure_reasons,
    },
    "notes": notes,
}

print(json.dumps(report, indent=2))
PY
)"

if [[ -n "$OUTPUT_PATH" ]]; then
  mkdir -p "$(dirname "$OUTPUT_PATH")"
  printf '%s\n' "$REPORT_JSON" > "$OUTPUT_PATH"
else
  printf '%s\n' "$REPORT_JSON"
fi

if [[ "$STRICT_MODE" == "1" ]]; then
  PASSED="$(printf '%s' "$REPORT_JSON" | python3 -c 'import json,sys; print("1" if json.load(sys.stdin)["summary"]["passes_zero_ram_gate"] else "0")')"
  if [[ "$PASSED" != "1" ]]; then
    exit 2
  fi
fi
