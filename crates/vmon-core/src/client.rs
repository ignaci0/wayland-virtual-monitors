use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const IPC_TIMEOUT: Duration = Duration::from_secs(5);

use anyhow::{bail, Context, Result};

use crate::config::{VirtualMonitorRect, DEFAULT_SOCKET_PATH};
use crate::ipc::{
    read_message, write_message, DisplayStatus, IpcRequest, IpcResponse, LayoutSummary,
    OutputStatus, SplitDirection,
};

#[derive(Debug, Clone)]
pub struct DaemonStatus {
    pub physical_card: String,
    pub physical_connector: String,
    pub physical_width: u32,
    pub physical_height: u32,
    pub physical_refresh_hz: u32,
    pub active_layout: String,
    pub hermes_card: String,
    pub hermes_render_node: String,
    pub presents_total: u64,
    pub max_outputs: u32,
    pub outputs: Vec<OutputStatus>,
    pub displays: Vec<DisplayStatus>,
}

/// Pure-Rust in-process IPC client shared by `vmonctl` and `vmon-gui`.
/// Requires zero privilege escalation for all live layout & status operations.
#[derive(Debug, Clone)]
pub struct VmonClient {
    socket_path: PathBuf,
}

impl Default for VmonClient {
    fn default() -> Self {
        Self::new(DEFAULT_SOCKET_PATH)
    }
}

impl VmonClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn send(&self, req: &IpcRequest) -> Result<IpcResponse> {
        let mut stream = UnixStream::connect(&self.socket_path).with_context(|| {
            format!(
                "failed to connect to vmon-presenter at {} (is the daemon running?)",
                self.socket_path.display()
            )
        })?;
        stream
            .set_read_timeout(Some(IPC_TIMEOUT))
            .context("set IPC read timeout")?;
        stream
            .set_write_timeout(Some(IPC_TIMEOUT))
            .context("set IPC write timeout")?;
        write_message(&mut stream, req)?;
        read_message(&mut stream)
    }

    pub fn status(&self) -> Result<DaemonStatus> {
        match self.send(&IpcRequest::Status)? {
            IpcResponse::Status {
                physical_card,
                physical_connector,
                physical_width,
                physical_height,
                physical_refresh_hz,
                active_layout,
                hermes_card,
                hermes_render_node,
                presents_total,
                max_outputs,
                outputs,
                mut displays,
            } => {
                if displays.is_empty() && !physical_connector.is_empty() {
                    displays.push(DisplayStatus {
                        id: physical_connector.clone(),
                        physical_card: physical_card.clone(),
                        physical_connector: physical_connector.clone(),
                        physical_width,
                        physical_height,
                        physical_refresh_hz,
                        active_layout: active_layout.clone(),
                        hermes_card: hermes_card.clone(),
                        hermes_render_node: hermes_render_node.clone(),
                        presents_total,
                        max_outputs,
                        passthrough: outputs.len() == 1 && active_layout == "fullscreen",
                        cpu_fallback_active: false,
                        outputs: outputs.clone(),
                    });
                }
                Ok(DaemonStatus {
                    physical_card,
                    physical_connector,
                    physical_width,
                    physical_height,
                    physical_refresh_hz,
                    active_layout,
                    hermes_card,
                    hermes_render_node,
                    presents_total,
                    max_outputs,
                    outputs,
                    displays,
                })
            }
            IpcResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected IPC response: {other:?}"),
        }
    }

    pub fn list_layouts_for(&self, display: Option<&str>) -> Result<(String, Vec<LayoutSummary>)> {
        match self.send(&IpcRequest::ListLayouts {
            display: display.map(str::to_string),
        })? {
            IpcResponse::Layouts {
                active_layout,
                layouts,
                ..
            } => Ok((active_layout, layouts)),
            IpcResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected IPC response: {other:?}"),
        }
    }

    pub fn set_layout_for(&self, name: impl Into<String>, display: Option<&str>) -> Result<String> {
        self.expect_ok(&IpcRequest::SetLayout {
            name: name.into(),
            display: display.map(str::to_string),
        })
    }

    pub fn apply_custom_for(
        &self,
        monitors: Vec<VirtualMonitorRect>,
        name: Option<&str>,
        display: Option<&str>,
    ) -> Result<String> {
        let name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.expect_ok(&IpcRequest::ApplyCustom {
            monitors,
            name,
            display: display.map(str::to_string),
        })
    }

    pub fn split_monitor_for(
        &self,
        target: impl Into<String>,
        direction: SplitDirection,
        ratio: Option<f32>,
        display: Option<&str>,
    ) -> Result<String> {
        self.expect_ok(&IpcRequest::SplitMonitor {
            target: target.into(),
            direction,
            ratio,
            display: display.map(str::to_string),
        })
    }

    pub fn reload_config(&self) -> Result<String> {
        self.expect_ok(&IpcRequest::ReloadConfig)
    }

    pub fn shutdown(&self) -> Result<String> {
        self.expect_ok(&IpcRequest::Shutdown)
    }

    fn expect_ok(&self, req: &IpcRequest) -> Result<String> {
        match self.send(req)? {
            IpcResponse::Ok { message } => Ok(message),
            IpcResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected IPC response: {other:?}"),
        }
    }
}
