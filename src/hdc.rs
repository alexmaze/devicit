use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::prefs::Prefs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetState {
    Connected,
    Unauthorized,
    Offline,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct HdcTarget {
    pub serial: String,
    pub usb: bool,
    pub state: TargetState,
    pub extra: String,
}

pub fn find_hdc(prefs: &Prefs) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = &prefs.hdc_path {
        candidates.push(path.clone());
    }
    if let Ok(path) = which("hdc") {
        candidates.push(path);
    }
    if let Ok(home) = std::env::var("HARMONY_HOME") {
        candidates.push(PathBuf::from(&home).join("toolchains/hdc"));
        candidates.push(PathBuf::from(home).join("openharmony/toolchains/hdc"));
    }
    if let Ok(home) = std::env::var("OHOS_SDK_HOME") {
        candidates.push(PathBuf::from(home).join("toolchains/hdc"));
    }
    candidates.push(PathBuf::from(
        "/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc",
    ));
    candidates.push(
        crate::paths::home_dir()
            .join("Library/Huawei/Sdk/openharmony/toolchains/hdc"),
    );
    candidates.push(PathBuf::from("/opt/homebrew/bin/hdc"));
    candidates.push(PathBuf::from("/usr/local/bin/hdc"));

    for path in candidates {
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("找不到 hdc。请安装 DevEco Studio / HarmonyOS command-line-tools，或手动选择 hdc。")
}

fn which(name: &str) -> Result<PathBuf> {
    let output = Command::new("/usr/bin/which").arg(name).output()?;
    if !output.status.success() {
        bail!("not found");
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        bail!("not found");
    }
    Ok(PathBuf::from(path))
}

pub fn run_hdc(hdc: &Path, serial: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(hdc);
    if let Some(serial) = serial {
        cmd.arg("-t").arg(serial);
    }
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = cmd
        .output()
        .with_context(|| format!("无法执行 hdc {}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        bail!(
            "hdc {} 失败: {}",
            args.join(" "),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        );
    }
    Ok(stdout)
}

pub fn list_targets(hdc: &Path) -> Result<Vec<HdcTarget>> {
    let output = run_hdc(hdc, None, &["list", "targets", "-v"])?;
    Ok(parse_targets(&output))
}

pub fn parse_targets(output: &str) -> Vec<HdcTarget> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.eq_ignore_ascii_case("[empty]") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        let serial = parts[0].to_string();
        let conn = parts.get(1).copied().unwrap_or("USB");
        let state_raw = parts.get(2).copied().unwrap_or("Connected");
        let extra = parts.get(3..).unwrap_or(&[]).join(" ");
        let usb = !conn.eq_ignore_ascii_case("TCP") && !serial.contains(':');
        let state = match state_raw.to_ascii_lowercase().as_str() {
            "connected" | "device" | "ready" => TargetState::Connected,
            "unauthorized" | "unauth" => TargetState::Unauthorized,
            "offline" => TargetState::Offline,
            other => TargetState::Other(other.to_string()),
        };
        devices.push(HdcTarget {
            serial,
            usb,
            state,
            extra,
        });
    }
    devices
}

pub fn shell(hdc: &Path, serial: &str, command: &str) -> Result<String> {
    run_hdc(hdc, Some(serial), &["shell", command])
}

pub fn shell_args(hdc: &Path, serial: &str, args: &[&str]) -> Result<String> {
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push("shell");
    all.extend_from_slice(args);
    run_hdc(hdc, Some(serial), &all)
}

pub fn file_send(hdc: &Path, serial: &str, local: &Path, remote: &str) -> Result<()> {
    run_hdc(
        hdc,
        Some(serial),
        &[
            "file",
            "send",
            local.to_str().unwrap_or_default(),
            remote,
        ],
    )?;
    Ok(())
}

pub fn fport(hdc: &Path, serial: &str, local: &str, remote: &str) -> Result<()> {
    run_hdc(hdc, Some(serial), &["fport", local, remote])?;
    Ok(())
}

pub fn fport_rm(hdc: &Path, serial: &str, local: &str, remote: &str) -> Result<()> {
    run_hdc(hdc, Some(serial), &["fport", "rm", local, remote])?;
    Ok(())
}

pub fn parse_param_output(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("[fail]")
        || lower.starts_with("[error]")
        || lower.contains("[fail]")
        || lower.contains("fail")
        || lower.contains("not found")
    {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn param(hdc: &Path, serial: &str, key: &str) -> Result<String> {
    let out = shell(hdc, serial, &format!("param get {key}"))?;
    parse_param_output(&out)
        .ok_or_else(|| anyhow::anyhow!("hdc param get {key} 无效响应: {}", out.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_verbose_usb_target() {
        let devices = parse_targets("7GK0226804002234\t\tUSB\tConnected\tlocalhost\n");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].serial, "7GK0226804002234");
        assert!(devices[0].usb);
        assert_eq!(devices[0].state, TargetState::Connected);
    }

    #[test]
    fn parse_empty_and_unauthorized() {
        assert!(parse_targets("[Empty]\n").is_empty());
        let devices = parse_targets("ABC USB Unauthorized localhost\n");
        assert_eq!(devices[0].state, TargetState::Unauthorized);
    }

    #[test]
    fn parse_param_output_rejects_hdc_failures_and_keeps_valid_names() {
        assert_eq!(
            parse_param_output("[Fail][E000004]:The communication channel is closed\n"),
            None
        );
        assert_eq!(
            parse_param_output("Get parameter \"const.product.name\" fail\n"),
            None
        );
        assert_eq!(parse_param_output("   \n"), None);
        assert_eq!(
            parse_param_output("HUAWEI Mate 60 Pro\n"),
            Some("HUAWEI Mate 60 Pro".into())
        );
        assert_eq!(parse_param_output("ALN-AL00\r\n"), Some("ALN-AL00".into()));
    }
}
