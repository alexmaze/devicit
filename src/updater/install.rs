use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::paths::{ensure_dir, logs_dir, updater_log_path, updates_dir};

const EXPECTED_BUNDLE_ID: &str = "dev.devicit.app";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installability {
    Ready {
        app_path: PathBuf,
        needs_admin: bool,
    },
    ReadOnlyOrTranslocated {
        app_path: PathBuf,
        reason: String,
    },
    NotBundled,
}

impl Installability {
    pub fn can_self_update(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Ready { .. } => None,
            Self::ReadOnlyOrTranslocated { reason, .. } => Some(reason.as_str()),
            Self::NotBundled => Some("当前为开发/非打包运行模式，无法原地替换应用包"),
        }
    }
}

pub fn detect_installability() -> Installability {
    let Ok(exe) = std::env::current_exe() else {
        return Installability::NotBundled;
    };
    let resolved = fs::canonicalize(&exe).unwrap_or(exe);
    classify_executable_path(&resolved)
}

pub fn classify_executable_path(exe_path: &Path) -> Installability {
    let Some(app_path) = bundle_root_from_exe(exe_path) else {
        return Installability::NotBundled;
    };

    let path_str = app_path.to_string_lossy();
    if path_str.contains("/AppTranslocation/") {
        return Installability::ReadOnlyOrTranslocated {
            app_path,
            reason: "当前运行在 macOS 隔离只读目录，请先将 Devicit.app 拖入「应用程序」后再自动更新"
                .into(),
        };
    }

    if is_path_read_only_fs(&app_path) {
        return Installability::ReadOnlyOrTranslocated {
            app_path,
            reason: "当前应用位于只读磁盘映像中，请先拖入「应用程序」后再自动更新".into(),
        };
    }

    let parent_writable = app_path.parent().map(is_writable).unwrap_or(false);
    let app_writable = is_writable(&app_path);
    Installability::Ready {
        app_path,
        needs_admin: !(parent_writable && app_writable),
    }
}

pub fn bundle_root_from_exe(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|e| e.to_str()) != Some("app") {
        return None;
    }
    Some(app_dir.to_path_buf())
}

fn is_writable(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

fn is_path_read_only_fs(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    (stat.f_flag & libc::ST_RDONLY as libc::c_ulong) != 0
}

pub fn verify_sha256(file: &Path, expected_hex: &str) -> Result<()> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("更新清单中的 SHA-256 摘要格式无效");
    }
    let output = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(file)
        .output()
        .context("无法执行 shasum 校验更新包")?;
    if !output.status.success() {
        bail!("shasum 校验命令执行失败");
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let actual = stdout
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if actual != expected {
        bail!("更新包 SHA-256 校验不匹配（文件可能已损坏或被篡改）");
    }
    Ok(())
}

fn read_plist_string(plist_path: &Path, key: &str) -> Result<String> {
    let output = Command::new("/usr/libexec/PlistBuddy")
        .arg("-c")
        .arg(format!("Print :{key}"))
        .arg(plist_path)
        .output()
        .with_context(|| format!("无法读取 Info.plist 字段 {key}"))?;
    if !output.status.success() {
        bail!("Info.plist 缺少字段 {key}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn verify_and_extract(
    zip_path: &Path,
    expected_sha256: &str,
    expected_version: &str,
    stage_dir: &Path,
) -> Result<PathBuf> {
    verify_sha256(zip_path, expected_sha256)?;

    let extract_dir = stage_dir.join("extracted");
    if extract_dir.exists() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    fs::create_dir_all(&extract_dir)?;

    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip_path)
        .arg(&extract_dir)
        .status()
        .context("无法执行 ditto 解压更新包")?;
    if !status.success() {
        bail!("解压更新包失败");
    }

    let staged_app = find_app_bundle(&extract_dir)
        .ok_or_else(|| anyhow!("更新包中未找到 Devicit.app"))?;
    let exe_path = staged_app.join("Contents/MacOS/devicit");
    if !exe_path.is_file() {
        bail!("更新包结构不完整: 缺少 Contents/MacOS/devicit");
    }

    let plist_path = staged_app.join("Contents/Info.plist");
    let bundle_id = read_plist_string(&plist_path, "CFBundleIdentifier")?;
    if bundle_id != EXPECTED_BUNDLE_ID {
        bail!("更新包 Bundle ID 不匹配: {bundle_id}");
    }

    let bundle_ver = read_plist_string(&plist_path, "CFBundleShortVersionString")?;
    let normalized_expected = expected_version.trim().trim_start_matches('v');
    let normalized_actual = bundle_ver.trim().trim_start_matches('v');
    if normalized_actual != normalized_expected {
        bail!(
            "更新包版本不匹配（期望 {normalized_expected}，实际 {normalized_actual}）"
        );
    }

    let cs = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&staged_app)
        .output()
        .context("无法执行 codesign 校验")?;
    if !cs.status.success() {
        let stderr = String::from_utf8_lossy(&cs.stderr);
        bail!("更新包代码签名校验失败: {}", stderr.trim());
    }

    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&staged_app)
        .status();

    Ok(staged_app)
}

fn find_app_bundle(extract_dir: &Path) -> Option<PathBuf> {
    let direct = extract_dir.join("Devicit.app");
    if direct.is_dir() {
        return Some(direct);
    }
    for entry in fs::read_dir(extract_dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("app") {
            return Some(path);
        }
    }
    None
}

fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn build_swap_script(staged_app: &Path, target_app: &Path, stage_dir: &Path) -> String {
    let parent_dir = target_app
        .parent()
        .unwrap_or_else(|| Path::new("/Applications"));
    let app_name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Devicit.app");
    let backup_path = parent_dir.join(format!(".{app_name}.devicit-backup"));

    format!(
        r#"#!/bin/zsh
set -euo pipefail

STAGED_APP={staged}
TARGET_APP={target}
BACKUP_APP={backup}
STAGE_DIR={stage}

rm -rf "$BACKUP_APP"
mv "$TARGET_APP" "$BACKUP_APP"

if mv "$STAGED_APP" "$TARGET_APP" 2>/dev/null; then
  :
elif /usr/bin/ditto "$STAGED_APP" "$TARGET_APP"; then
  rm -rf "$STAGED_APP"
else
  rm -rf "$TARGET_APP"
  mv "$BACKUP_APP" "$TARGET_APP"
  exit 1
fi

/usr/bin/xattr -dr com.apple.quarantine "$TARGET_APP" 2>/dev/null || true
rm -rf "$BACKUP_APP" "$STAGE_DIR"
"#,
        staged = shell_quote(&staged_app.to_string_lossy()),
        target = shell_quote(&target_app.to_string_lossy()),
        backup = shell_quote(&backup_path.to_string_lossy()),
        stage = shell_quote(&stage_dir.to_string_lossy()),
    )
}

fn build_driver_script(
    old_pid: u32,
    swap_script: &Path,
    target_app: &Path,
    needs_admin: bool,
    relaunch: bool,
) -> String {
    let target_q = shell_quote(&target_app.to_string_lossy());
    let swap_q = shell_quote(&swap_script.to_string_lossy());
    let run_swap = if needs_admin {
        let escaped_path = swap_script
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let apple_cmd = format!(
            "do shell script \"/bin/zsh \" & quoted form of \"{escaped_path}\" with administrator privileges"
        );
        format!("/usr/bin/osascript -e {}", shell_quote(&apple_cmd))
    } else {
        format!("/bin/zsh {swap_q}")
    };

    let launch_cmd = if relaunch {
        "  /usr/bin/open \"$TARGET_APP\""
    } else {
        "  :"
    };

    format!(
        r#"#!/bin/zsh
set -u

OLD_PID={old_pid}
TARGET_APP={target_q}
SWAP_SCRIPT={swap_q}

echo "[$(date '+%Y-%m-%d %H:%M:%S')] waiting for pid $OLD_PID to exit..."
exited=0
for _ in {{1..150}}; do
  if ! kill -0 "$OLD_PID" 2>/dev/null; then
    exited=1
    break
  fi
  sleep 0.1
done

if [[ "$exited" != "1" ]]; then
  echo "[$(date '+%Y-%m-%d %H:%M:%S')] old process $OLD_PID did not exit in time; aborting swap"
  exit 1
fi

echo "[$(date '+%Y-%m-%d %H:%M:%S')] applying update to $TARGET_APP"
if {run_swap}; then
  echo "[$(date '+%Y-%m-%d %H:%M:%S')] update applied successfully"
  rm -f "$SWAP_SCRIPT" "$0"
{launch_cmd}
  exit 0
else
  rc=$?
  echo "[$(date '+%Y-%m-%d %H:%M:%S')] update swap failed (exit $rc); relaunching existing app"
  rm -f "$SWAP_SCRIPT" "$0"
{launch_cmd}
  exit "$rc"
fi
"#
    )
}

pub fn spawn_apply_and_relaunch(
    staged_app: &Path,
    stage_dir: &Path,
    target_app: &Path,
    needs_admin: bool,
) -> Result<()> {
    let dir = updates_dir();
    ensure_dir(&dir)?;
    ensure_dir(&logs_dir())?;

    let pid = std::process::id();
    let swap_script_path = dir.join(format!("swap-{pid}.zsh"));
    let driver_script_path = dir.join(format!("apply-{pid}.zsh"));

    let swap_body = build_swap_script(staged_app, target_app, stage_dir);
    fs::write(&swap_script_path, swap_body)?;
    fs::set_permissions(&swap_script_path, fs::Permissions::from_mode(0o700))?;

    let driver_body = build_driver_script(pid, &swap_script_path, target_app, needs_admin, true);
    fs::write(&driver_script_path, driver_body)?;
    fs::set_permissions(&driver_script_path, fs::Permissions::from_mode(0o700))?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(updater_log_path())?;
    let log_err = log_file.try_clone()?;

    let mut cmd = Command::new("/bin/zsh");
    cmd.arg(&driver_script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    cmd.spawn().context("无法启动自动更新替换进程")?;
    Ok(())
}

pub fn cleanup_stale_staging() {
    let dir = updates_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else if path.extension().and_then(|e| e.to_str()) == Some("zsh") {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classifies_bundle_and_non_bundle_paths() {
        assert_eq!(
            classify_executable_path(Path::new("/Users/test/devicit/target/debug/devicit")),
            Installability::NotBundled
        );

        let translocated = classify_executable_path(Path::new(
            "/private/var/folders/xx/AppTranslocation/1234/d/Devicit.app/Contents/MacOS/devicit",
        ));
        assert!(matches!(
            translocated,
            Installability::ReadOnlyOrTranslocated { .. }
        ));

        let tmp = unique_temp_dir("devicit-classify");
        let app = tmp.join("Devicit.app");
        let exe = app.join("Contents/MacOS/devicit");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"bin").unwrap();

        assert_eq!(
            classify_executable_path(&exe),
            Installability::Ready {
                app_path: app,
                needs_admin: false,
            }
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn verify_sha256_accepts_matching_and_rejects_mismatch() {
        let tmp = unique_temp_dir("devicit-sha");
        let file = tmp.join("payload.bin");
        fs::write(&file, b"devicit-test").unwrap();
        // echo -n "devicit-test" | shasum -a 256
        let out = Command::new("/usr/bin/shasum")
            .args(["-a", "256"])
            .arg(&file)
            .output()
            .unwrap();
        let expected = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();

        assert!(verify_sha256(&file, &expected).is_ok());
        assert!(verify_sha256(&file, &"0".repeat(64)).is_err());
        assert!(verify_sha256(&file, "short").is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn apply_script_atomically_replaces_bundle_after_pid_exits() {
        let tmp = unique_temp_dir("devicit-swap");
        let target_app = tmp.join("Devicit.app");
        let stage_dir = tmp.join("stage");
        let staged_app = stage_dir.join("Devicit.app");

        fs::create_dir_all(target_app.join("Contents")).unwrap();
        fs::write(target_app.join("Contents/version.txt"), b"0.1.0").unwrap();

        fs::create_dir_all(staged_app.join("Contents")).unwrap();
        fs::write(staged_app.join("Contents/version.txt"), b"0.2.0").unwrap();

        let swap_script = tmp.join("swap.zsh");
        let driver_script = tmp.join("driver.zsh");
        fs::write(
            &swap_script,
            build_swap_script(&staged_app, &target_app, &stage_dir),
        )
        .unwrap();
        fs::set_permissions(&swap_script, fs::Permissions::from_mode(0o700)).unwrap();

        // Spawn a short-lived dummy process so the script exercises PID waiting.
        let mut child = Command::new("/bin/sleep").arg("0.2").spawn().unwrap();
        let old_pid = child.id();
        fs::write(
            &driver_script,
            build_driver_script(old_pid, &swap_script, &target_app, false, false),
        )
        .unwrap();
        fs::set_permissions(&driver_script, fs::Permissions::from_mode(0o700)).unwrap();

        let driver_handle = Command::new("/bin/zsh")
            .arg(&driver_script)
            .spawn()
            .unwrap();
        let _ = child.wait();
        let status = driver_handle.wait_with_output().unwrap();
        assert!(
            status.status.success(),
            "driver failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );

        let installed = fs::read_to_string(target_app.join("Contents/version.txt")).unwrap();
        assert_eq!(installed, "0.2.0");
        assert!(!stage_dir.exists());
        assert!(!swap_script.exists());
        assert!(!driver_script.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn privileged_driver_uses_osascript_admin_privileges() {
        let script = build_driver_script(
            12345,
            Path::new("/tmp/swap-12345.zsh"),
            Path::new("/Applications/Devicit.app"),
            true,
            true,
        );
        assert!(script.contains("/usr/bin/osascript -e"));
        assert!(script.contains("with administrator privileges"));
    }

    #[test]
    fn swap_script_restores_backup_when_staged_app_is_missing() {
        let tmp = unique_temp_dir("devicit-rollback");
        let target_app = tmp.join("Devicit.app");
        let stage_dir = tmp.join("stage");
        let missing_staged = stage_dir.join("DoesNotExist.app");

        fs::create_dir_all(target_app.join("Contents")).unwrap();
        fs::write(target_app.join("Contents/version.txt"), b"0.1.0-original").unwrap();

        let swap_script = tmp.join("swap.zsh");
        fs::write(
            &swap_script,
            build_swap_script(&missing_staged, &target_app, &stage_dir),
        )
        .unwrap();
        fs::set_permissions(&swap_script, fs::Permissions::from_mode(0o700)).unwrap();

        let output = Command::new("/bin/zsh")
            .arg(&swap_script)
            .output()
            .unwrap();
        assert!(!output.status.success());

        // Original bundle must be fully restored after rollback.
        let restored = fs::read_to_string(target_app.join("Contents/version.txt")).unwrap();
        assert_eq!(restored, "0.1.0-original");

        let _ = fs::remove_dir_all(&tmp);
    }
}
