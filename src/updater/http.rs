use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use objc2_foundation::{
    NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSString, NSURL,
    NSURLRequestCachePolicy, NSURLResponse, NSURLSession, NSURLSessionConfiguration,
};
use parking_lot::Mutex;

use super::version::{current_arch, current_version_string};

pub struct HttpTextResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedOrigin {
    scheme: String,
    authority: String,
    host: String,
}

fn parse_origin(url: &str) -> Result<ParsedOrigin> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| anyhow!("无效的更新 URL: 缺少协议头"))?;
    let scheme = scheme.to_ascii_lowercase();
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        bail!("无效的更新 URL: 缺少主机名");
    }
    if authority.contains('@') {
        bail!("不允许包含用户凭证的 URL");
    }
    let host = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(h, _)| h.trim_start_matches('['))
            .unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    }
    .to_ascii_lowercase();
    if host.is_empty() {
        bail!("无效的更新 URL: 主机名为空");
    }
    Ok(ParsedOrigin {
        scheme,
        authority: authority.to_ascii_lowercase(),
        host,
    })
}

pub fn extract_origin_key(url: &str) -> Option<String> {
    let parsed = parse_origin(url).ok()?;
    Some(format!("{}://{}", parsed.scheme, parsed.authority))
}

pub fn validate_download_url(url: &str, custom_allowed_origin: Option<&str>) -> Result<()> {
    let parsed = parse_origin(url)?;
    if let Some(allowed) = custom_allowed_origin {
        let origin_key = format!("{}://{}", parsed.scheme, parsed.authority);
        if origin_key == allowed {
            return Ok(());
        }
    }
    if parsed.scheme != "https" {
        bail!("仅允许通过 HTTPS 下载更新包");
    }
    let trusted = parsed.host == "github.com"
        || parsed.host == "api.github.com"
        || parsed.host == "githubusercontent.com"
        || parsed.host.ends_with(".githubusercontent.com");
    if !trusted {
        bail!("拒绝从不受信任的域名下载更新: {}", parsed.host);
    }
    Ok(())
}

fn user_agent() -> String {
    format!("devicit/{} (macOS; {})", current_version_string(), current_arch())
}

fn build_request(url: &str, accept: &str, timeout_secs: f64) -> Result<objc2::rc::Retained<NSMutableURLRequest>> {
    let ns_url_str = NSString::from_str(url);
    let ns_url = NSURL::URLWithString(&ns_url_str)
        .ok_or_else(|| anyhow!("无法解析 URL: {url}"))?;
    let req = NSMutableURLRequest::requestWithURL(&ns_url);
    req.setHTTPMethod(&NSString::from_str("GET"));
    req.setCachePolicy(NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData);
    req.setTimeoutInterval(timeout_secs);
    req.setValue_forHTTPHeaderField(
        Some(&NSString::from_str(&user_agent())),
        &NSString::from_str("User-Agent"),
    );
    req.setValue_forHTTPHeaderField(
        Some(&NSString::from_str(accept)),
        &NSString::from_str("Accept"),
    );
    Ok(req)
}

fn status_code_from_response(response: *mut NSURLResponse) -> Option<u16> {
    if response.is_null() {
        return None;
    }
    let resp = unsafe { &*response };
    let http_resp = resp.downcast_ref::<NSHTTPURLResponse>()?;
    u16::try_from(http_resp.statusCode()).ok()
}

pub fn fetch_text(url: &str, timeout_secs: f64) -> Result<HttpTextResponse> {
    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    let session = NSURLSession::sessionWithConfiguration(&config);
    let req = build_request(url, "application/json, text/plain, */*", timeout_secs)?;

    let (tx, rx) = mpsc::channel::<Result<HttpTextResponse, String>>();
    let tx_slot = Arc::new(Mutex::new(Some(tx)));

    let block = RcBlock::new(
        move |data: *mut NSData, response: *mut NSURLResponse, error: *mut NSError| {
            let result = if !error.is_null() {
                let err = unsafe { &*error };
                Err(format!("网络请求失败: {}", err.localizedDescription()))
            } else {
                let status = status_code_from_response(response).unwrap_or(0);
                let bytes = if data.is_null() {
                    Vec::new()
                } else {
                    unsafe { &*data }.to_vec()
                };
                match String::from_utf8(bytes) {
                    Ok(body) => Ok(HttpTextResponse { status, body }),
                    Err(err) => Err(format!("响应内容不是有效的 UTF-8: {err}")),
                }
            };
            if let Some(sender) = tx_slot.lock().take() {
                let _ = sender.send(result);
            }
        },
    );

    let task = unsafe { session.dataTaskWithRequest_completionHandler(&req, &block) };
    task.resume();

    let wait_timeout = Duration::from_secs_f64(timeout_secs + 5.0);
    let outcome = match rx.recv_timeout(wait_timeout) {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(msg)) => Err(anyhow!(msg)),
        Err(RecvTimeoutError::Timeout) => {
            task.cancel();
            Err(anyhow!("检查更新超时"))
        }
        Err(RecvTimeoutError::Disconnected) => Err(anyhow!("检查更新被意外中断")),
    };
    session.finishTasksAndInvalidate();
    outcome
}

pub fn download_file(
    url: &str,
    dest: &Path,
    timeout_secs: f64,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建下载目录 {}", parent.display()))?;
    }
    let _ = fs::remove_file(dest);

    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    let session = NSURLSession::sessionWithConfiguration(&config);
    let req = build_request(url, "application/octet-stream, */*", timeout_secs)?;

    let (tx, rx) = mpsc::channel::<Result<u64, String>>();
    let tx_slot = Arc::new(Mutex::new(Some(tx)));
    let dest_owned: PathBuf = dest.to_path_buf();

    let block = RcBlock::new(
        move |location: *mut NSURL, response: *mut NSURLResponse, error: *mut NSError| {
            let result = if !error.is_null() {
                let err = unsafe { &*error };
                Err(format!("下载失败: {}", err.localizedDescription()))
            } else {
                let status = status_code_from_response(response).unwrap_or(0);
                if !(200..=299).contains(&status) {
                    Err(format!("下载失败: 服务器返回 HTTP {status}"))
                } else if location.is_null() {
                    Err("下载失败: 未收到临时文件路径".into())
                } else {
                    let ns_url = unsafe { &*location };
                    match ns_url.path() {
                        None => Err("下载失败: 临时文件路径无效".into()),
                        Some(path_str) => {
                            let src = PathBuf::from(path_str.to_string());
                            move_or_copy(&src, &dest_owned)
                                .map_err(|e| format!("保存更新包失败: {e}"))
                        }
                    }
                }
            };
            if let Some(sender) = tx_slot.lock().take() {
                let _ = sender.send(result);
            }
        },
    );

    let task = unsafe { session.downloadTaskWithRequest_completionHandler(&req, &block) };
    task.resume();

    let mut last_reported: Option<(u64, Option<u64>)> = None;
    let outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            task.cancel();
            session.invalidateAndCancel();
            let _ = fs::remove_file(dest);
            return Err(anyhow!("已取消下载"));
        }

        let received = task.countOfBytesReceived().max(0) as u64;
        let expected_raw = task.countOfBytesExpectedToReceive();
        let total = if expected_raw > 0 {
            Some(expected_raw as u64)
        } else {
            None
        };
        if last_reported != Some((received, total)) {
            last_reported = Some((received, total));
            on_progress(received, total);
        }

        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(Ok(bytes)) => {
                on_progress(bytes, Some(bytes));
                break Ok(bytes);
            }
            Ok(Err(msg)) => {
                if cancel.load(Ordering::Relaxed) {
                    break Err(anyhow!("已取消下载"));
                }
                break Err(anyhow!(msg));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("下载任务异常中断")),
        }
    };

    session.finishTasksAndInvalidate();
    if outcome.is_err() {
        let _ = fs::remove_file(dest);
    }
    outcome
}

fn move_or_copy(src: &Path, dest: &Path) -> Result<u64> {
    let _ = fs::remove_file(dest);
    if fs::rename(src, dest).is_err() {
        fs::copy(src, dest)?;
        let _ = fs::remove_file(src);
    }
    Ok(fs::metadata(dest)?.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_trusted_github_https_urls() {
        assert!(validate_download_url(
            "https://github.com/alexmaze/devicit/releases/download/v0.2.0/Devicit-v0.2.0-macos-arm64.zip",
            None
        )
        .is_ok());
        assert!(validate_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/foo.zip",
            None
        )
        .is_ok());
        assert!(validate_download_url(
            "https://release-assets.githubusercontent.com/foo.zip",
            None
        )
        .is_ok());
    }

    #[test]
    fn rejects_insecure_and_untrusted_urls() {
        assert!(validate_download_url(
            "http://github.com/alexmaze/devicit/releases/download/v0.2.0/foo.zip",
            None
        )
        .is_err());
        assert!(validate_download_url("https://evil.example.com/Devicit.zip", None).is_err());
        assert!(
            validate_download_url("https://github.com@evil.example.com/Devicit.zip", None).is_err()
        );
        assert!(validate_download_url("https://fakegithub.com/Devicit.zip", None).is_err());
    }

    #[test]
    fn allows_explicit_custom_test_origin_only_when_matching() {
        let origin = extract_origin_key("http://127.0.0.1:18080/latest.json");
        assert_eq!(origin.as_deref(), Some("http://127.0.0.1:18080"));
        assert!(
            validate_download_url("http://127.0.0.1:18080/Devicit.zip", origin.as_deref()).is_ok()
        );
        assert!(
            validate_download_url("http://127.0.0.1:19999/Devicit.zip", origin.as_deref()).is_err()
        );
    }
}
