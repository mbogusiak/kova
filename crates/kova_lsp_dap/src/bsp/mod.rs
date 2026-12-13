//! Build Server Protocol client for Gradle / Maven (`KOVA-040`).
//!
//! - [`client`]: `.bsp/*.json` discovery, [`BspClient`] lifecycle (`build/initialize`,
//!   `workspace/buildTargets`, `buildTarget/compile`, `buildTarget/test`, `build/shutdown`),
//! - [`events`]: the [`BspEventMapper`] adapter from `build/task*`, `build/logMessage` and
//!   `build/publishDiagnostics` notifications to [`BspEvent`]s,
//! - [`runner`]: [`run_tests`], choosing BSP or the build tool command line with the
//!   `TEST-*.xml` fallback.

pub mod client;
pub mod events;
pub mod js_test;
pub mod project_run;
pub mod runner;

pub use client::{
    BSP_VERSION, BspClient, BspConnectionDetails, BspTestParams, BuildTarget,
    BuildTargetCapabilities, BuildTargetIdentifier, select_test_targets, test_params_json,
};
pub use events::{BspEvent, BspEventMapper, BspMessageLevel, BspStatusCode};
pub use js_test::{
    JsTestFramework, JsTestOutputParser, build_js_test_command, detect_js_test_framework,
    plan_js_test_command, resolve_node_package_root,
};
pub use project_run::{RunControl, STOP_GRACE, run_project};
pub use runner::{
    BuildBackend, BuildRequest, TestBackend, TestRunRequest, apply_submodule_scope,
    module_report_dirs, plan_build_backend, plan_test_backend, resolve_submodule_for_file,
    run_build, run_over_bsp, run_tests, run_with_backend,
};
