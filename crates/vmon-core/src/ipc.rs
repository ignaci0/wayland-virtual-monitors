use std::io::{Read, Write};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{card_basename, VirtualMonitorRect};

const MAX_IPC_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SplitDirection {
    /// Split horizontally into top and bottom monitors.
    Horizontal,
    /// Split vertically into left and right monitors.
    Vertical,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum IpcRequest {
    Status,
    ListLayouts {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
    },
    SetLayout {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
    },
    ApplyCustom {
        monitors: Vec<VirtualMonitorRect>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
    },
    SplitMonitor {
        target: String,
        direction: SplitDirection,
        #[serde(default)]
        ratio: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
    },
    ReloadConfig,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputStatus {
    pub index: u32,
    pub name: String,
    pub rect: VirtualMonitorRect,
    pub active_frames: u64,
    pub cursor_visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayStatus {
    pub id: String,
    pub physical_card: String,
    pub physical_connector: String,
    pub physical_width: u32,
    pub physical_height: u32,
    pub physical_refresh_hz: u32,
    pub active_layout: String,
    pub hermes_card: String,
    pub hermes_render_node: String,
    pub presents_total: u64,
    #[serde(default)]
    pub max_outputs: u32,
    #[serde(default)]
    pub passthrough: bool,
    #[serde(default)]
    pub cpu_fallback_active: bool,
    pub outputs: Vec<OutputStatus>,
}

/// Resolve a display selector (`id`, `/dev/dri/cardN:connector`, `cardN:connector`, or unique
/// `connector`) against live daemon `DisplayStatus` entries.
pub fn find_display_status_index(displays: &[DisplayStatus], selector: &str) -> Result<usize> {
    let sel = selector.trim();
    for (i, d) in displays.iter().enumerate() {
        if d.id == sel {
            return Ok(i);
        }
        if format!("{}:{}", d.physical_card, d.physical_connector) == sel {
            return Ok(i);
        }
        if let Some(base) = card_basename(&d.physical_card) {
            if format!("{base}:{}", d.physical_connector) == sel {
                return Ok(i);
            }
        }
    }
    let conn_matches: Vec<usize> = displays
        .iter()
        .enumerate()
        .filter(|(_, d)| d.physical_connector == sel)
        .map(|(i, _)| i)
        .collect();
    match conn_matches.len() {
        1 => Ok(conn_matches[0]),
        0 => bail!("unknown display '{sel}'"),
        _ => bail!("ambiguous connector '{sel}'; qualify with card name (e.g. 'card1:{sel}')"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayoutSummary {
    pub name: String,
    pub description: String,
    pub monitor_count: usize,
    pub active: bool,
    #[serde(default)]
    pub monitors: Vec<VirtualMonitorRect>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum IpcResponse {
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
    Status {
        physical_card: String,
        physical_connector: String,
        physical_width: u32,
        physical_height: u32,
        physical_refresh_hz: u32,
        active_layout: String,
        hermes_card: String,
        hermes_render_node: String,
        presents_total: u64,
        #[serde(default)]
        max_outputs: u32,
        outputs: Vec<OutputStatus>,
        #[serde(default)]
        displays: Vec<DisplayStatus>,
    },
    Layouts {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        active_layout: String,
        layouts: Vec<LayoutSummary>,
    },
}

pub fn write_message<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<()> {
    let payload = serde_json::to_vec(msg).context("serialize IPC message")?;
    if payload.len() > MAX_IPC_MESSAGE_BYTES {
        bail!("IPC message too large ({} bytes)", payload.len());
    }
    let len = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len).context("write IPC length prefix")?;
    writer.write_all(&payload).context("write IPC payload")?;
    writer.flush().context("flush IPC stream")?;
    Ok(())
}

pub fn read_message<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<T> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .context("read IPC length prefix")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_IPC_MESSAGE_BYTES {
        bail!("invalid IPC frame length: {len}");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).context("read IPC payload")?;
    let msg = serde_json::from_slice(&buf).context("deserialize IPC message")?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_ipc_request_and_response() {
        let req = IpcRequest::SetLayout {
            name: "dual-16x9-right".to_string(),
            display: Some("card1:DP-1".to_string()),
        };
        let mut buf = Vec::new();
        write_message(&mut buf, &req).unwrap();

        let mut cursor = Cursor::new(buf);
        let decoded: IpcRequest = read_message(&mut cursor).unwrap();
        assert_eq!(req, decoded);

        let resp = IpcResponse::Ok {
            message: "switched".to_string(),
        };
        let mut rbuf = Vec::new();
        write_message(&mut rbuf, &resp).unwrap();
        let mut rcursor = Cursor::new(rbuf);
        let rdecoded: IpcResponse = read_message(&mut rcursor).unwrap();
        assert_eq!(resp, rdecoded);

        let named = IpcRequest::ApplyCustom {
            monitors: vec![VirtualMonitorRect {
                name: "main".to_string(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 0,
            }],
            name: Some("90s".to_string()),
            display: Some("card1:HDMI-A-2".to_string()),
        };
        let mut nbuf = Vec::new();
        write_message(&mut nbuf, &named).unwrap();
        let mut ncursor = Cursor::new(nbuf);
        let ndecoded: IpcRequest = read_message(&mut ncursor).unwrap();
        assert_eq!(named, ndecoded);

        // Omitting `display` remains accepted.
        let legacy_json = br#"{"cmd":"apply-custom","monitors":[{"name":"main","x":0,"y":0,"width":1920,"height":1080}]}"#;
        let legacy: IpcRequest = serde_json::from_slice(legacy_json).unwrap();
        assert!(matches!(
            legacy,
            IpcRequest::ApplyCustom {
                name: None,
                display: None,
                ..
            }
        ));
    }

    #[test]
    fn find_display_status_index_matches_id_card_connector_and_detects_ambiguity() {
        let make = |id: &str, card: &str, conn: &str| DisplayStatus {
            id: id.into(),
            physical_card: card.into(),
            physical_connector: conn.into(),
            physical_width: 1920,
            physical_height: 1080,
            physical_refresh_hz: 60,
            active_layout: "fullscreen".into(),
            hermes_card: "/dev/dri/card2".into(),
            hermes_render_node: "/dev/dri/renderD129".into(),
            presents_total: 0,
            max_outputs: 4,
            passthrough: false,
            cpu_fallback_active: false,
            outputs: Vec::new(),
        };
        let list = vec![
            make("primary", "/dev/dri/card1", "DP-1"),
            make("secondary", "/dev/dri/card0", "DP-1"),
        ];
        assert_eq!(find_display_status_index(&list, "primary").unwrap(), 0);
        assert_eq!(find_display_status_index(&list, "card0:DP-1").unwrap(), 1);
        assert_eq!(
            find_display_status_index(&list, "/dev/dri/card1:DP-1").unwrap(),
            0
        );
        assert!(find_display_status_index(&list, "DP-1").is_err());
    }
}
