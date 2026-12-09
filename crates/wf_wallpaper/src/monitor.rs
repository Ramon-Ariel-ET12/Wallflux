//! Monitor discovery via the Hyprland control tool.
//!
//! Original implementation: runs `hyprctl monitors -j` and parses the JSON
//! with `serde_json` (no shell pipelines, no `jq`). Pure parsing is separated
//! from process execution so tests use recorded fixtures.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MonitorError {
    #[error("hyprctl failed: {0}")]
    Command(String),
    #[error("cannot parse monitor list: {0}")]
    Parse(String),
}

/// One output as reported by the compositor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Active workspace id.
    pub workspace: i32,
}

#[derive(Debug, Deserialize)]
struct ActiveWorkspace {
    #[serde(default)]
    id: i32,
}

#[derive(Debug, Deserialize)]
struct MonitorJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default, rename = "activeWorkspace")]
    active_workspace: Option<ActiveWorkspace>,
}

/// Parse `hyprctl monitors -j` output. Entries without a name are skipped.
pub fn parse_monitors_json(text: &str) -> Result<Vec<Monitor>, MonitorError> {
    let raw: Vec<MonitorJson> =
        serde_json::from_str(text).map_err(|e| MonitorError::Parse(e.to_string()))?;
    Ok(raw
        .into_iter()
        .filter(|m| !m.name.is_empty())
        .map(|m| Monitor {
            name: m.name,
            width: m.width,
            height: m.height,
            workspace: m.active_workspace.map(|w| w.id).unwrap_or(0),
        })
        .collect())
}

/// Query the live compositor. Fails with [`MonitorError::Command`] when
/// `hyprctl` is missing or the session is not reachable.
pub fn discover() -> Result<Vec<Monitor>, MonitorError> {
    // One fork+exec of `hyprctl` plus a JSON parse; a workspace switch needs
    // exactly one, so a trace of these is the way to spot a regression.
    if std::env::var_os("WALLFLUX_DEBUG").is_some() {
        eprintln!("wallflux: discover (hyprctl monitors -j)");
    }
    let out = std::process::Command::new("hyprctl")
        .args(["monitors", "-j"])
        .output()
        .map_err(|e| MonitorError::Command(e.to_string()))?;
    if !out.status.success() {
        return Err(MonitorError::Command(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    parse_monitors_json(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"[
        {"name": "DP-1", "width": 2560, "height": 1440,
         "activeWorkspace": {"id": 3}},
        {"name": "", "width": 0, "height": 0},
        {"name": "HDMI-1", "width": 1920, "height": 1080}
    ]"#;

    #[test]
    fn parses_fixture() {
        let mons = parse_monitors_json(FIXTURE).unwrap();
        assert_eq!(mons.len(), 2);
        assert_eq!(mons[0].name, "DP-1");
        assert_eq!(mons[0].workspace, 3);
        assert_eq!(mons[1].workspace, 0);
    }

    #[test]
    fn invalid_json_errors() {
        assert!(parse_monitors_json("nope").is_err());
    }

    #[test]
    fn empty_list_ok() {
        assert!(parse_monitors_json("[]").unwrap().is_empty());
    }
}
