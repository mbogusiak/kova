//! Headless integration tests for the `KOVA-110` / `KOVA-111` DB driver memory probe.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert probe invariants directly"
)]

use std::path::PathBuf;

use kova_tools::db::{
    DEFAULT_HELPER_PROCESS_NAME, DbDriverIsolationMode, DbDriverLifecyclePolicy,
    DbMemoryProbeReport, DriverFamily, PROBE_SCHEMA_VERSION, ProbeConfig, ProbePhase,
    memory_probe::{
        classify_driver_image_path, classify_driver_symbol, parse_ldd_libraries,
        parse_nm_driver_symbols, parse_otool_libraries, parse_proc_maps_images,
        parse_proc_status_memory, parse_ps_helper_processes, parse_vmmap_images,
    },
    run_probe,
};

#[cfg(feature = "db-drivers")]
#[test]
fn probe_detects_statically_linked_drivers_when_db_drivers_feature_enabled() {
    // When compiled with `--features db-drivers` (like `kova-db-worker`), driver symbols
    // are statically linked and the probe MUST detect them and fail the literal 0 MB gate.
    let current_exe = std::env::current_exe().expect("current_exe path");
    let mut config = ProbeConfig::new(ProbePhase::PreDatabasePanelOpen);
    config.binary_path = Some(current_exe);
    config.pid = Some(std::process::id());
    config.inspect_process_maps = false;

    let report = run_probe(&config).expect("live probe should succeed");
    assert_eq!(report.schema_version, PROBE_SCHEMA_VERSION);
    assert!(report.binary_size_bytes.unwrap_or(0) > 0);
    assert!(
        !report.passes_zero_ram_gate(),
        "db-drivers-enabled binary must fail the literal 0 MB gate"
    );
    assert!(
        report
            .static_driver_symbols
            .iter()
            .any(|hit| hit.symbol_count > 0),
        "expected statically linked DB driver symbols in db-drivers binary, got: {:?}",
        report.static_driver_symbols
    );
    assert_ne!(report.failure_reasons(), Vec::<String>::new());

    // Verify JSON roundtrip.
    let json = report.to_json_pretty().expect("serialize report");
    let decoded: DbMemoryProbeReport =
        serde_json::from_str(&json).expect("deserialize report roundtrip");
    assert_eq!(decoded, report);
}

#[cfg(not(feature = "db-drivers"))]
#[test]
fn default_kova_tools_build_passes_literal_zero_ram_gate() {
    // Default `kova_tools` (used by `kova_app` / `kova`) MUST contain literally 0
    // static DB driver symbols and 0 loaded DB driver images before DB panel open.
    let current_exe = std::env::current_exe().expect("current_exe path");
    let mut config = ProbeConfig::new(ProbePhase::PreDatabasePanelOpen);
    config.binary_path = Some(current_exe);
    config.pid = Some(std::process::id());
    config.inspect_process_maps = false;
    config.helper_process_name = "kova-db-worker-nonexistent-test-marker".to_owned();

    let report = run_probe(&config).expect("live probe should succeed");
    assert_eq!(report.schema_version, PROBE_SCHEMA_VERSION);
    assert!(
        report.passes_zero_ram_gate(),
        "default kova_tools build must pass literal 0 MB gate, failures: {:?}",
        report.failure_reasons()
    );
    assert_eq!(report.total_static_driver_symbols(), 0);
    assert_eq!(report.loaded_driver_images.len(), 0);
    assert_eq!(report.driver_specific_rss_bytes(), 0);

    let json = report.to_json_pretty().expect("serialize report");
    let decoded: DbMemoryProbeReport =
        serde_json::from_str(&json).expect("deserialize report roundtrip");
    assert_eq!(decoded, report);
}

#[test]
fn probe_passes_zero_ram_gate_for_clean_non_db_binary() {
    let clean_bin = [PathBuf::from("/bin/echo"), PathBuf::from("/usr/bin/true")]
        .into_iter()
        .find(|p| p.exists())
        .expect("expected a standard POSIX utility binary");

    let mut config = ProbeConfig::new(ProbePhase::Baseline);
    config.binary_path = Some(clean_bin);
    config.pid = None;
    config.helper_process_name = "kova-db-worker-nonexistent-test-marker".to_owned();

    let report = run_probe(&config).expect("probe on clean binary");
    assert!(
        report.passes_zero_ram_gate(),
        "clean system binary should pass literal 0 MB gate, failures: {:?}",
        report.failure_reasons()
    );
    assert_eq!(report.total_static_driver_symbols(), 0);
    assert_eq!(report.driver_specific_rss_bytes(), 0);
}

#[test]
fn cross_platform_parsers_and_lifecycle_policy_contract() {
    let policy = DbDriverLifecyclePolicy::default();
    assert_eq!(
        policy.isolation_mode,
        DbDriverIsolationMode::IsolatedHelperProcess
    );
    assert!(policy.validate().is_ok());

    assert_eq!(
        classify_driver_image_path("/usr/lib/libsqlite3.dylib"),
        Some(DriverFamily::Sqlite)
    );
    assert_eq!(
        classify_driver_image_path("/usr/lib/x86_64-linux-gnu/libpq.so.5"),
        Some(DriverFamily::Postgres)
    );
    assert_eq!(
        classify_driver_image_path("/usr/lib/libSystem.B.dylib"),
        None
    );

    assert_eq!(
        classify_driver_symbol("_sqlite3_open_v2"),
        Some(DriverFamily::Sqlite)
    );
    assert_eq!(classify_driver_symbol("_kova_ui_render"), None);

    let (rss, vsz) =
        parse_proc_status_memory("VmSize:\t 512000 kB\nVmRSS:\t 64000 kB\n").expect("proc status");
    assert_eq!(rss, 64_000 * 1024);
    assert_eq!(vsz, Some(512_000 * 1024));

    assert_eq!(
        parse_otool_libraries("bin:\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"),
        Vec::new()
    );
    assert_eq!(
        parse_ldd_libraries("\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"),
        Vec::new()
    );
    assert_eq!(
        parse_proc_maps_images("00400000-00401000 r-xp 0 00:00 0 /bin/echo\n"),
        Vec::new()
    );
    assert_eq!(
        parse_vmmap_images("__TEXT 0-1 [ 16K 16K 0K 0K] r-x/r-x /usr/lib/libSystem.B.dylib\n"),
        Vec::new()
    );
    assert_eq!(parse_nm_driver_symbols("00001000 T _main\n", 4), Vec::new());
    assert_eq!(
        parse_ps_helper_processes("  10 1 1024 /bin/sh\n", DEFAULT_HELPER_PROCESS_NAME, None),
        Vec::new()
    );
}
