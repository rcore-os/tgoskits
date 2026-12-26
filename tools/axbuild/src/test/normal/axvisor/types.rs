use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use ostool::{
    build::config::Cargo,
    run::{ShellCheckStep, qemu::QemuConfig},
};
use serde::Deserialize;

use crate::{
    context::ResolvedAxvisorRequest,
    execution::{board as board_test, case::TestQemuCase, qemu as test_qemu},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AxvisorQemuCase {
    pub(crate) selected_checks: Option<Vec<String>>,
    pub(crate) case: TestQemuCase,
    pub(crate) build_group: String,
    pub(crate) build_config_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedAxvisorQemuCase {
    pub(crate) case: AxvisorQemuCase,
    pub(crate) qemu: QemuConfig,
    pub(crate) request: ResolvedAxvisorRequest,
    pub(crate) cargo: Cargo,
}

impl test_qemu::BuildConfigRef for PreparedAxvisorQemuCase {
    fn build_group(&self) -> &str {
        &self.case.build_group
    }

    fn build_config_path(&self) -> &Path {
        &self.case.build_config_path
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardTestGroup {
    pub(crate) selected_checks: Option<Vec<String>>,
    pub(crate) name: String,
    pub(crate) board_name: String,
    pub(crate) build_config: PathBuf,
    pub(crate) board_test_config_path: PathBuf,
}

impl board_test::BoardTestGroupInfo for BoardTestGroup {
    fn name(&self) -> &str {
        &self.name
    }

    fn board_name(&self) -> &str {
        &self.board_name
    }
}

/// AxVisor runtime fields that do not belong to the native QEMU configuration.
#[derive(Deserialize)]
pub(super) struct AxvisorCheckConfig {
    pub(super) host_http_probe: Option<AxvisorHttpProbeConfig>,
    #[serde(default)]
    pub(super) case_cleanup_steps: Vec<CaseCleanupStep>,
    #[serde(default = "default_cleanup_timeout")]
    pub(super) cleanup_timeout: u64,
}

pub(super) struct CaseCleanupStep {
    pub(super) step: ShellCheckStep,
    pub(super) after_shell_cmd: Option<String>,
}

impl<'de> Deserialize<'de> for CaseCleanupStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        let mut fields = toml::Table::deserialize(deserializer)?;
        let after_shell_cmd = fields
            .remove("after_shell_cmd")
            .map(toml::Value::try_into)
            .transpose()
            .map_err(D::Error::custom)?;
        let step = toml::Value::Table(fields)
            .try_into()
            .map_err(D::Error::custom)?;
        Ok(Self {
            step,
            after_shell_cmd,
        })
    }
}

pub(super) const CLEANUP_FIELDS: [&str; 2] = ["case_cleanup_steps", "cleanup_timeout"];

fn default_cleanup_timeout() -> u64 {
    5
}

/// Host-side probe configuration for the AxVisor management HTTP control plane.
///
/// Direction is the reverse of the generic [`HostHttpServerConfig`](crate::execution::case::HostHttpServerConfig):
/// instead of the host serving fixtures to the guest, the host acts as a
/// *client* that probes the axum management API running *inside* the guest,
/// over QEMU user-mode networking hostfwd
/// (`-netdev user,hostfwd=tcp::<host_port>-:<guest_port>`). The *test content*
/// — the concrete requests, fixtures, and assertions — lives with the tests/system
/// case as an executable probe asset (see [`probe_script`](Self::probe_script));
/// the generic runner only orchestrates: forward the port, execute the asset,
/// collect its exit code, and report the result. This config is
/// AxVisor-specific: it carries the timeouts and probe-asset name the runner
/// passes on, so it lives in the AxVisor test layer rather than the generic
/// test layer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AxvisorHttpProbeConfig {
    /// QEMU network device used for the management connection. Keep the
    /// existing virtio default; hardware-driver cases can select e.g. e1000.
    #[serde(default = "default_probe_nic_model")]
    pub(crate) nic_model: String,
    /// Guest-side port the in-guest HTTP server binds to. The harness forwards a
    /// freshly picked host port to it via hostfwd, so the two never collide.
    #[serde(default = "default_probe_guest_port")]
    pub(crate) guest_port: u16,
    /// Total seconds the probe may spend retrying the initial TCP connect before
    /// giving up (guest boot + network init). Must be less than the QEMU case
    /// `timeout` so a broken server fails on the probe, not on the QEMU timeout.
    /// Passed to the probe asset as `AXVISOR_HTTP_CONNECT_TIMEOUT`.
    #[serde(default = "default_probe_connect_timeout_secs")]
    pub(crate) connect_timeout_secs: u64,
    /// Per-request HTTP timeout so a hung in-guest server fails a single request
    /// fast and the probe asset's poll loops can retry instead of blocking the
    /// runner thread forever. Passed to the probe asset as
    /// `AXVISOR_HTTP_REQUEST_TIMEOUT`.
    #[serde(default = "default_probe_request_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
    /// Executable probe asset, resolved against the case directory. It owns all
    /// concrete requests/assertions for the case, so new HTTP scenarios or
    /// API-contract changes edit the case asset rather than this crate. The
    /// runner spawns it once the forwarded port is reachable and treats the
    /// exit code as the verdict (0 = pass). Defaults to `http_probe.py`.
    #[serde(default = "default_probe_script")]
    pub(crate) probe_script: PathBuf,
    /// Optional fixture directory relative to the check definition directory.
    #[serde(default)]
    pub(crate) asset_dir: Option<PathBuf>,
    /// Case-owned profile inputs. Runner-owned endpoint variables take priority.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

/// Default probe-asset file name inside the case directory.
pub(crate) const DEFAULT_PROBE_SCRIPT: &str = "http_probe.py";

fn default_probe_nic_model() -> String {
    "virtio-net-pci".to_string()
}

fn default_probe_guest_port() -> u16 {
    8080
}

fn default_probe_script() -> PathBuf {
    PathBuf::from(DEFAULT_PROBE_SCRIPT)
}

fn default_probe_connect_timeout_secs() -> u64 {
    120
}

fn default_probe_request_timeout_secs() -> u64 {
    5
}
