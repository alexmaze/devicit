use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;

use crate::prefs::Prefs;

static SERVER_STARTED: AtomicBool = AtomicBool::new(false);

pub const DEFAULT_ADB_PORT: u16 = 5555;
const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVERY_CMD_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const PAIR_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const PUSH_USB_TIMEOUT: Duration = Duration::from_secs(15);
const PUSH_NETWORK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
struct DeviceMeta {
    friendly_name: Option<String>,
    hardware_id: Option<String>,
}

#[derive(Default)]
struct AdbCache {
    sdk: HashMap<String, u32>,
    pushed_server: HashSet<String>,
    device_meta: HashMap<String, DeviceMeta>,
}

fn adb_cache() -> &'static Mutex<AdbCache> {
    static CACHE: OnceLock<Mutex<AdbCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AdbCache::default()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    Device,
    Unauthorized,
    Offline,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct AdbDevice {
    pub serial: String,
    pub state: DeviceState,
    pub usb: bool,
    pub model: String,
    pub product: String,
    pub friendly_name: String,
    pub hardware_id: Option<String>,
}

impl AdbDevice {
    pub fn display_name(&self) -> String {
        if !self.friendly_name.is_empty() {
            self.friendly_name.clone()
        } else if !self.model.is_empty() {
            self.model.clone()
        } else if !self.product.is_empty() {
            self.product.clone()
        } else {
            self.serial.clone()
        }
    }

    #[allow(dead_code)]
    pub fn can_mirror(&self) -> bool {
        matches!(self.state, DeviceState::Device)
    }

    pub fn reason(&self) -> &'static str {
        match self.state {
            DeviceState::Device => "可投屏",
            DeviceState::Unauthorized => {
                if self.usb {
                    "请在手机上允许 USB 调试"
                } else {
                    "请在手机上允许无线调试授权"
                }
            }
            DeviceState::Offline => "设备离线",
            DeviceState::Other(_) => "设备状态不可用",
        }
    }
}

pub(crate) fn run_command_timeout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
) -> Result<Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("无法执行 {label}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("{label} 超时（{}s）", timeout.as_secs());
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).with_context(|| format!("等待 {label} 失败"));
            }
        }
    };
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

pub fn normalize_endpoint(raw: &str, default_port: u16) -> Result<String> {
    let mut s = raw.trim().replace('：', ":");
    for prefix in ["adb connect ", "adb pair ", "hdc tconn "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    if s.is_empty() {
        bail!("请输入设备 IP 地址或 IP:端口");
    }
    if s.chars().any(char::is_whitespace) {
        bail!("地址格式无效，请不要包含空格");
    }
    if let Some(rest) = s.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            bail!("IPv6 地址缺少右括号 ]");
        };
        if host.is_empty() || host.parse::<IpAddr>().is_err() {
            bail!("IPv6 地址格式无效");
        }
        let port = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            bail!("IPv6 端口格式无效，请使用 [ip]:端口");
        };
        return Ok(format!("[{host}]:{port}"));
    }

    if let Some((host, port_str)) = s.rsplit_once(':') {
        if host.contains(':') {
            if s.parse::<IpAddr>().is_ok() {
                return Ok(format!("[{s}]:{default_port}"));
            }
            bail!("地址格式无效，IPv6 请使用 [ip]:端口");
        }
        if host.is_empty() {
            bail!("请输入有效的 IP 或主机名");
        }
        let port = parse_port(port_str)?;
        Ok(format!("{host}:{port}"))
    } else {
        Ok(format!("{s}:{default_port}"))
    }
}

fn parse_port(port_str: &str) -> Result<u16> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow!("端口号无效（需为 1-65535）"))?;
    if port == 0 {
        bail!("端口号不能为 0");
    }
    Ok(port)
}

pub(crate) fn parse_ipv4_from_ip_output(output: &str) -> Option<String> {
    let is_usable = |ip: Ipv4Addr| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local();

    for line in output.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if pair[0] == "src" {
                if let Ok(ip) = pair[1].parse::<Ipv4Addr>() {
                    if is_usable(ip) {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.split("inet addr:").nth(1) {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(ip) = tok.parse::<Ipv4Addr>() {
                    if is_usable(ip) {
                        return Some(ip.to_string());
                    }
                }
            }
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if pair[0] == "inet" {
                let candidate = pair[1].split('/').next().unwrap_or("");
                if let Ok(ip) = candidate.parse::<Ipv4Addr>() {
                    if is_usable(ip) {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn is_usb_device(serial: &str, tokens: &[&str]) -> bool {
    if tokens.iter().any(|p| p.starts_with("usb:")) {
        return true;
    }
    if serial.contains(':') || serial.contains("._adb") {
        return false;
    }
    true
}

pub fn find_adb(prefs: &Prefs) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = &prefs.adb_path {
        candidates.push(path.clone());
    }
    if let Ok(path) = which("adb") {
        candidates.push(path);
    }
    if let Ok(home) = std::env::var("ANDROID_HOME") {
        candidates.push(PathBuf::from(home).join("platform-tools/adb"));
    }
    if let Ok(home) = std::env::var("ANDROID_SDK_ROOT") {
        candidates.push(PathBuf::from(home).join("platform-tools/adb"));
    }
    let user_home = crate::paths::home_dir();
    candidates.push(user_home.join("Library/Android/sdk/platform-tools/adb"));
    candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
    candidates.push(PathBuf::from("/usr/local/bin/adb"));

    for path in candidates {
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("找不到 adb。请安装 Android platform-tools，或手动选择 adb。")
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

pub fn run_adb_timeout(
    adb: &Path,
    serial: Option<&str>,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    let mut cmd = Command::new(adb);
    if let Some(serial) = serial {
        cmd.arg("-s").arg(serial);
    }
    cmd.args(args);
    let label = format!("adb {}", args.join(" "));
    let output = run_command_timeout(&mut cmd, timeout, &label)?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        bail!(
            "adb {} 失败: {}",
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

pub fn run_adb(adb: &Path, serial: Option<&str>, args: &[&str]) -> Result<String> {
    run_adb_timeout(adb, serial, args, DEFAULT_CMD_TIMEOUT)
}

pub fn parse_connect_output(output: &str, endpoint: &str) -> Result<String> {
    let trimmed = output.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("already connected to") || lower.contains("connected to") {
        return Ok(endpoint.to_string());
    }
    if trimmed.is_empty() {
        bail!("adb connect {endpoint} 未返回结果");
    }
    if lower.contains("connection refused") {
        bail!("连接被拒绝（{endpoint}），请确认手机已开启无线调试且端口正确");
    }
    if lower.contains("no route to host") || lower.contains("host is down") {
        bail!("无法访问 {endpoint}，请确认手机与电脑在同一局域网");
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        bail!("连接 {endpoint} 超时，请检查 IP、端口和局域网状态");
    }
    bail!("连接 {endpoint} 失败: {trimmed}");
}

pub fn pretty_pair_error(raw: &str, endpoint: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("protocol fault")
        || lower.contains("couldn't read status message")
        || lower.contains("handshake")
    {
        return format!(
            "无线配对握手失败（{endpoint}）：请确认手机仍停留在配对码弹窗、局域网互通，且 VPN / 代理 TUN 未拦截设备 IP"
        );
    }
    if lower.contains("wrong password")
        || lower.contains("incorrect")
        || lower.contains("authentication")
    {
        return "配对码错误或已失效，请在手机上重新打开「使用配对码配对设备」后重试".into();
    }
    if lower.contains("connection refused") {
        return format!(
            "配对端口被拒绝（{endpoint}）：请确认手机未关闭配对码弹窗，且输入的是「配对端口」而非调试端口"
        );
    }
    if lower.contains("timed out") || lower.contains("timeout") || trimmed.contains("超时") {
        return format!(
            "无线配对超时（{endpoint}）：请确认电脑与手机在同一局域网，且 VPN / 代理 TUN 未拦截设备 IP"
        );
    }
    if lower.contains("no route to host")
        || lower.contains("host is down")
        || lower.contains("unreachable")
    {
        return format!("无法访问 {endpoint}：请确认电脑与手机在同一局域网且未被 Wi-Fi 隔离");
    }
    if trimmed.is_empty() {
        return format!("配对 {endpoint} 失败，请检查配对地址与 6 位配对码");
    }
    format!("无线配对失败: {trimmed}")
}

pub fn parse_pair_output(output: &str, endpoint: &str) -> Result<String> {
    let trimmed = output.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("successfully paired") {
        return Ok(trimmed.to_string());
    }
    bail!("{}", pretty_pair_error(trimmed, endpoint));
}

fn verify_connected_state(adb: &Path, endpoint: &str) -> Result<()> {
    let mut last_state = String::new();
    for attempt in 0..4 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(350));
        }
        match run_adb_timeout(adb, Some(endpoint), &["get-state"], Duration::from_secs(2)) {
            Ok(out) => {
                let state = out.trim();
                if state == "device" || state == "unauthorized" {
                    return Ok(());
                }
                last_state = state.to_string();
            }
            Err(err) => {
                let msg = err.to_string();
                let lower = msg.to_ascii_lowercase();
                if lower.contains("unauthorized") {
                    return Ok(());
                }
                last_state = msg;
            }
        }
    }
    if last_state.to_ascii_lowercase().contains("offline") {
        bail!(
            "TCP 端口已连通但设备仍处于离线状态（{endpoint}）：请检查 VPN / 代理 TUN 是否拦截了设备 IP，或确认手机无线调试仍处于开启状态"
        );
    }
    Ok(())
}

pub fn connect(adb: &Path, raw_endpoint: &str) -> Result<String> {
    let endpoint = normalize_endpoint(raw_endpoint, DEFAULT_ADB_PORT)?;
    let out = match run_adb_timeout(adb, None, &["connect", &endpoint], CONNECT_CMD_TIMEOUT) {
        Ok(out) => out,
        Err(err) => {
            let msg = err.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("protocol fault") || lower.contains("couldn't read status") {
                bail!(
                    "连接 {endpoint} 握手异常：请确认局域网互通，且 VPN / 代理 TUN 未拦截设备 IP"
                );
            }
            return Err(err);
        }
    };
    let lower = out.to_ascii_lowercase();
    let connected = if lower.contains("already connected to") {
        let state = run_adb_timeout(adb, Some(&endpoint), &["get-state"], Duration::from_secs(3))
            .ok()
            .map(|s| s.trim().to_string());
        if state.as_deref() == Some("device") {
            return Ok(endpoint);
        }
        // ADB keeps stale TCP transports in `offline` even when `adb connect` says
        // `already connected`; disconnect first to force a fresh handshake.
        let _ = disconnect(adb, &endpoint);
        thread::sleep(Duration::from_millis(150));
        let retry_out = run_adb_timeout(adb, None, &["connect", &endpoint], CONNECT_CMD_TIMEOUT)?;
        parse_connect_output(&retry_out, &endpoint)?
    } else {
        parse_connect_output(&out, &endpoint)?
    };
    verify_connected_state(adb, &connected)?;
    Ok(connected)
}

pub fn disconnect(adb: &Path, endpoint: &str) -> Result<()> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Ok(());
    }
    let _ = run_adb_timeout(adb, None, &["disconnect", endpoint], Duration::from_secs(5))?;
    Ok(())
}

pub fn pair(adb: &Path, raw_endpoint: &str, code: &str) -> Result<String> {
    let code = code.trim();
    if code.is_empty() {
        bail!("请输入手机上显示的 6 位配对码");
    }
    let endpoint = raw_endpoint.trim().replace('：', ":");
    if !endpoint.contains(':') {
        bail!("无线配对需填写完整 IP:配对端口（如 192.168.1.10:37123）");
    }
    let endpoint = normalize_endpoint(&endpoint, DEFAULT_ADB_PORT)?;
    match run_adb_timeout(adb, None, &["pair", &endpoint, code], PAIR_CMD_TIMEOUT) {
        Ok(out) => parse_pair_output(&out, &endpoint),
        Err(err) => bail!("{}", pretty_pair_error(&err.to_string(), &endpoint)),
    }
}

pub fn device_wifi_ip(adb: &Path, serial: &str) -> Result<String> {
    let out = run_adb_timeout(
        adb,
        Some(serial),
        &[
            "shell",
            "ip -4 route get 1.1.1.1 2>/dev/null; ip -4 addr show wlan0 2>/dev/null; ip -4 addr show 2>/dev/null",
        ],
        Duration::from_secs(5),
    )?;
    parse_ipv4_from_ip_output(&out)
        .ok_or_else(|| anyhow!("无法获取手机 Wi-Fi IP，请确认手机已连接到与电脑相同的局域网"))
}

pub fn switch_to_tcpip(adb: &Path, usb_serial: &str, port: u16) -> Result<String> {
    let ip = device_wifi_ip(adb, usb_serial)?;
    let port_str = port.to_string();
    run_adb_timeout(
        adb,
        Some(usb_serial),
        &["tcpip", &port_str],
        Duration::from_secs(8),
    )?;
    let endpoint = format!("{ip}:{port}");
    let mut last_err = anyhow!("连接 {endpoint} 失败");
    for attempt in 0..6 {
        thread::sleep(Duration::from_millis(if attempt == 0 { 650 } else { 500 }));
        match connect(adb, &endpoint) {
            Ok(connected) => return Ok(connected),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

pub fn list_devices(adb: &Path) -> Result<Vec<AdbDevice>> {
    if !SERVER_STARTED.load(Ordering::Relaxed) {
        if run_adb_timeout(adb, None, &["start-server"], Duration::from_secs(6)).is_ok() {
            SERVER_STARTED.store(true, Ordering::Relaxed);
        }
    }
    let output = match run_adb_timeout(adb, None, &["devices", "-l"], DISCOVERY_CMD_TIMEOUT) {
        Ok(out) => out,
        Err(_) => {
            SERVER_STARTED.store(false, Ordering::Relaxed);
            let _ = run_adb_timeout(adb, None, &["start-server"], Duration::from_secs(6));
            let out = run_adb_timeout(adb, None, &["devices", "-l"], DISCOVERY_CMD_TIMEOUT)?;
            SERVER_STARTED.store(true, Ordering::Relaxed);
            out
        }
    };
    let mut devices = Vec::new();
    for line in output.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let serial = match parts.next() {
            Some(s) => s.to_string(),
            None => continue,
        };
        let state_raw = parts.next().unwrap_or("").to_string();
        let rest: Vec<&str> = parts.collect();
        let usb = is_usb_device(&serial, &rest);
        let model = rest
            .iter()
            .find_map(|p| p.strip_prefix("model:"))
            .unwrap_or("")
            .replace('_', " ");
        let product = rest
            .iter()
            .find_map(|p| p.strip_prefix("product:"))
            .unwrap_or("")
            .to_string();
        let state = match state_raw.as_str() {
            "device" => DeviceState::Device,
            "unauthorized" => DeviceState::Unauthorized,
            "offline" => DeviceState::Offline,
            other => DeviceState::Other(other.to_string()),
        };
        devices.push(AdbDevice {
            serial,
            state,
            usb,
            model,
            product,
            friendly_name: String::new(),
            hardware_id: None,
        });
    }
    let ready: HashSet<String> = devices
        .iter()
        .filter(|d| matches!(d.state, DeviceState::Device))
        .map(|d| d.serial.clone())
        .collect();
    {
        let mut cache = adb_cache().lock();
        cache.sdk.retain(|s, _| ready.contains(s.as_str()));
        cache.pushed_server.retain(|s| ready.contains(s.as_str()));
        cache
            .device_meta
            .retain(|s, _| ready.contains(s.as_str()));
    }
    for device in &mut devices {
        if matches!(device.state, DeviceState::Device) {
            let meta = resolve_device_meta(adb, &device.serial);
            if let Some(name) = meta.friendly_name {
                device.friendly_name = name;
            }
            device.hardware_id = meta.hardware_id;
        }
    }
    Ok(devices)
}

fn is_valid_prop_value(candidate: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let lower = candidate.to_ascii_lowercase();
    !(matches!(lower.as_str(), "null" | "unknown" | "none" | "n/a")
        || lower.contains("exception")
        || lower.contains("error")
        || lower.contains("not found")
        || lower.contains("inaccessible")
        || lower.contains("permission denied")
        || lower.starts_with("cmd:"))
}

pub fn parse_friendly_name_output(output: &str) -> Option<String> {
    for raw in output.lines() {
        let candidate = raw.trim();
        if candidate.starts_with("__SERIAL__=") {
            continue;
        }
        if is_valid_prop_value(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

pub fn parse_device_meta_output(output: &str) -> (Option<String>, Option<String>) {
    let mut hardware_id = None;
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(val) = line.strip_prefix("__SERIAL__=") {
            let val = val.trim();
            if is_valid_prop_value(val) {
                hardware_id = Some(val.to_string());
            }
            break;
        }
    }
    let friendly = parse_friendly_name_output(output);
    (friendly, hardware_id)
}

fn resolve_device_meta(adb: &Path, serial: &str) -> DeviceMeta {
    if let Some(cached) = adb_cache().lock().device_meta.get(serial).cloned() {
        return cached;
    }
    let probe = "echo __SERIAL__=$(getprop ro.serialno); \
                 getprop ro.product.marketname; \
                 getprop ro.product.odm.marketname; \
                 getprop ro.product.vendor.marketname; \
                 getprop ro.config.marketing_name; \
                 getprop ro.vivo.market.name; \
                 settings get global device_name 2>/dev/null; \
                 getprop persist.sys.device_name";
    let Ok(out) = run_adb_timeout(adb, Some(serial), &["shell", probe], DISCOVERY_CMD_TIMEOUT)
    else {
        return DeviceMeta::default();
    };
    let (friendly_name, hardware_id) = parse_device_meta_output(&out);
    let resolved = DeviceMeta {
        friendly_name,
        hardware_id,
    };
    adb_cache()
        .lock()
        .device_meta
        .insert(serial.to_string(), resolved.clone());
    resolved
}

pub fn cached_friendly_name(serial: &str) -> Option<String> {
    adb_cache()
        .lock()
        .device_meta
        .get(serial)
        .and_then(|meta| meta.friendly_name.clone())
}

pub fn choose_session_name(
    cached_friendly: Option<&str>,
    fallback_name: &str,
    stream_name: Option<&str>,
    serial: &str,
) -> String {
    if let Some(name) = cached_friendly.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    if let Some(name) = stream_name.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    let fallback = fallback_name.trim();
    if !fallback.is_empty() {
        fallback.to_string()
    } else {
        serial.to_string()
    }
}

pub fn sdk_int(adb: &Path, serial: &str) -> Result<u32> {
    if let Some(&cached) = adb_cache().lock().sdk.get(serial) {
        return Ok(cached);
    }
    let out = run_adb_timeout(
        adb,
        Some(serial),
        &["shell", "getprop", "ro.build.version.sdk"],
        Duration::from_secs(6),
    )?;
    let sdk: u32 = out
        .trim()
        .parse()
        .map_err(|_| anyhow!("无法读取 Android API 版本"))?;
    adb_cache().lock().sdk.insert(serial.to_string(), sdk);
    Ok(sdk)
}

pub fn is_server_pushed(serial: &str) -> bool {
    adb_cache().lock().pushed_server.contains(serial)
}

pub fn invalidate_server_push(serial: &str) {
    adb_cache().lock().pushed_server.remove(serial);
}

pub fn get_setting(adb: &Path, serial: &str, namespace: &str, key: &str) -> Result<String> {
    let out = run_adb_timeout(
        adb,
        Some(serial),
        &["shell", "settings", "get", namespace, key],
        Duration::from_secs(6),
    )?;
    Ok(out.trim().to_string())
}

pub fn put_setting(
    adb: &Path,
    serial: &str,
    namespace: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    run_adb_timeout(
        adb,
        Some(serial),
        &["shell", "settings", "put", namespace, key, value],
        Duration::from_secs(6),
    )?;
    Ok(())
}

pub fn push_server(adb: &Path, serial: &str, local: &Path, is_network: bool) -> Result<()> {
    if adb_cache().lock().pushed_server.contains(serial) {
        return Ok(());
    }
    let timeout = if is_network {
        PUSH_NETWORK_TIMEOUT
    } else {
        PUSH_USB_TIMEOUT
    };
    run_adb_timeout(
        adb,
        Some(serial),
        &[
            "push",
            local.to_str().unwrap(),
            "/data/local/tmp/scrcpy-server.jar",
        ],
        timeout,
    )?;
    adb_cache().lock().pushed_server.insert(serial.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        choose_session_name, is_usb_device, normalize_endpoint, parse_connect_output,
        parse_device_meta_output, parse_friendly_name_output, parse_ipv4_from_ip_output,
        parse_pair_output, pretty_pair_error,
    };

    #[test]
    fn parse_friendly_name_prefers_marketname_then_global_device_name() {
        assert_eq!(
            parse_friendly_name_output("\n\n\n\n\nRedmi Note 12 Turbo\n\n"),
            Some("Redmi Note 12 Turbo".into())
        );
        assert_eq!(
            parse_friendly_name_output("Xiaomi 14 Pro\n\n\n\n\nMy Phone\n"),
            Some("Xiaomi 14 Pro".into())
        );
        assert_eq!(
            parse_friendly_name_output("\nnull\nunknown\nSecurityException: denied\nGalaxy S24\n"),
            Some("Galaxy S24".into())
        );
        assert_eq!(parse_friendly_name_output("\nnull\nunknown\n"), None);
    }

    #[test]
    fn parse_device_meta_extracts_serial_and_friendly_name() {
        let out = "__SERIAL__=2da16aee\n\nXiaomi 14 Pro\nMy Phone\n";
        let (friendly, hw) = parse_device_meta_output(out);
        assert_eq!(friendly.as_deref(), Some("Xiaomi 14 Pro"));
        assert_eq!(hw.as_deref(), Some("2da16aee"));
    }

    #[test]
    fn is_usb_device_detects_tcp_and_mdns_wireless_serials() {
        assert!(is_usb_device("2da16aee", &["usb:1-1", "product:houji"]));
        assert!(!is_usb_device("192.168.1.10:5555", &["product:houji"]));
        assert!(!is_usb_device(
            "adb-2da16aee-abc123._adb-tls-connect._tcp",
            &["product:houji", "transport_id:3"]
        ));
        assert!(!is_usb_device("[fe80::1]:5555", &[]));
    }

    #[test]
    fn normalize_endpoint_handles_defaults_fullwidth_and_ipv6() {
        assert_eq!(
            normalize_endpoint("192.168.1.10", 5555).unwrap(),
            "192.168.1.10:5555"
        );
        assert_eq!(
            normalize_endpoint("  192.168.1.10：37215  ", 5555).unwrap(),
            "192.168.1.10:37215"
        );
        assert_eq!(
            normalize_endpoint("adb connect 10.0.0.8:5555", 5555).unwrap(),
            "10.0.0.8:5555"
        );
        assert_eq!(
            normalize_endpoint("[fe80::1]:5555", 5555).unwrap(),
            "[fe80::1]:5555"
        );
        assert!(normalize_endpoint("", 5555).is_err());
        assert!(normalize_endpoint("192.168.1.10:0", 5555).is_err());
        assert!(normalize_endpoint("192.168.1.10:99999", 5555).is_err());
    }

    #[test]
    fn parse_connect_and_pair_outputs() {
        assert_eq!(
            parse_connect_output("connected to 192.168.1.10:5555\n", "192.168.1.10:5555").unwrap(),
            "192.168.1.10:5555"
        );
        assert!(
            parse_connect_output(
                "failed to connect to '192.168.1.10:5555': Connection refused\n",
                "192.168.1.10:5555"
            )
            .is_err()
        );
        assert!(
            parse_pair_output(
                "Successfully paired to 192.168.1.10:37123 [guid=adb-xxx]\n",
                "192.168.1.10:37123"
            )
            .is_ok()
        );
        assert!(
            parse_pair_output(
                "Failed: Wrong password or connection was dropped.\n",
                "192.168.1.10:37123"
            )
            .is_err()
        );
        let proto_msg = pretty_pair_error(
            "adb pair 10.26.184.32:40273 814397 失败: error: protocol fault (couldn't read status message): Undefined error: 0",
            "10.26.184.32:40273",
        );
        assert!(proto_msg.contains("TUN"));
        assert!(proto_msg.contains("配对码弹窗"));
        let wrong_pw = pretty_pair_error(
            "Failed: Wrong password or connection was dropped.",
            "10.26.184.32:40273",
        );
        assert!(wrong_pw.contains("配对码错误"));
    }

    #[test]
    fn parse_ipv4_from_route_ip_addr_and_ifconfig() {
        assert_eq!(
            parse_ipv4_from_ip_output("1.1.1.1 via 192.168.1.1 dev wlan0 src 192.168.1.42 uid 2000\n"),
            Some("192.168.1.42".into())
        );
        assert_eq!(
            parse_ipv4_from_ip_output("    inet 127.0.0.1/8 scope host lo\n    inet 10.0.2.15/24 brd 10.0.2.255 scope global wlan0\n"),
            Some("10.0.2.15".into())
        );
        assert_eq!(
            parse_ipv4_from_ip_output("wlan0     Link encap:Ethernet\n          inet addr:192.168.50.88  Bcast:192.168.50.255  Mask:255.255.255.0\n"),
            Some("192.168.50.88".into())
        );
        assert_eq!(parse_ipv4_from_ip_output("inet 127.0.0.1/8\n"), None);
    }

    #[test]
    fn choose_session_name_keeps_friendly_name_over_raw_scrcpy_model() {
        assert_eq!(
            choose_session_name(
                Some("Redmi Note 12 Turbo"),
                "Redmi Note 12 Turbo",
                Some("23049RAD8C"),
                "2da16aee"
            ),
            "Redmi Note 12 Turbo"
        );
        assert_eq!(
            choose_session_name(None, "23049RAD8C", Some("Pixel 8 Pro"), "abc123"),
            "Pixel 8 Pro"
        );
        assert_eq!(
            choose_session_name(None, "23049RAD8C", Some(""), "abc123"),
            "23049RAD8C"
        );
    }
}
