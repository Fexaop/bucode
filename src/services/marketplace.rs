//! Open VSX marketplace search and VSIX download helpers.
//!
//! The HTTP transport shells out to `curl` so bucode does not pull in a full
//! TLS/HTTP stack. `BUCODE_OPENVSX_URL` overrides the registry base (useful for
//! tests or self-hosted Open VSX instances).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

pub const DEFAULT_OPENVSX_URL: &str = "https://open-vsx.org";

const CONNECT_TIMEOUT_SECS: &str = "10";
const SEARCH_TIMEOUT_SECS: &str = "15";
const DOWNLOAD_TIMEOUT_SECS: &str = "180";
/// Open VSX search asks for 20 rows; cap hostile/huge responses well above
/// that while keeping memory and UI work bounded.
const MAX_SEARCH_RESULTS: usize = 100;
const MAX_SEARCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_VSIX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CURL_STDOUT_BYTES: usize = 64 * 1024;
const MAX_CURL_STDERR_BYTES: usize = 16 * 1024;

pub fn default_base_url() -> String {
    std::env::var("BUCODE_OPENVSX_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OPENVSX_URL.to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarketplaceExtension {
    pub namespace: String,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub version: String,
    pub download_count: u64,
    pub average_rating: Option<f64>,
    pub download_url: Option<String>,
    pub icon_url: Option<String>,
}

impl MarketplaceExtension {
    pub fn id(&self) -> String {
        let namespace = self.namespace.trim();
        let name = self.name.trim();
        if namespace.is_empty() {
            name.to_string()
        } else {
            format!("{namespace}.{name}")
        }
    }

    pub fn publisher(&self) -> &str {
        if self.namespace.trim().is_empty() {
            ""
        } else {
            self.namespace.trim()
        }
    }
}

fn normalize_base_url(base_url: &str) -> &str {
    base_url.trim().trim_end_matches('/')
}

fn is_http_url(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn validate_http_url(url: &str) -> Result<(), String> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("invalid marketplace URL: {url}"));
    }
    let scheme_len = if url
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        8
    } else if url
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        7
    } else {
        return Err(format!("unsupported marketplace URL: {url}"));
    };
    let rest = &url[scheme_len..];
    if rest.is_empty() || rest.starts_with('/') {
        return Err(format!("invalid marketplace URL: {url}"));
    }
    Ok(())
}

fn percent_encode(input: &str, space_as_plus: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else if space_as_plus && byte == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn url_encode_query(query: &str) -> String {
    percent_encode(query, true)
}

pub fn search_url(base_url: &str, query: &str) -> String {
    format!(
        "{}/api/-/search?query={}&size=20&sortBy=downloadCount&sortOrder=desc",
        normalize_base_url(base_url),
        url_encode_query(query)
    )
}

fn text_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn parse_search_response(value: &Value, base_url: &str) -> Vec<MarketplaceExtension> {
    let base_url = normalize_base_url(base_url);
    let items: &[Value] = value
        .get("extensions")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for item in items.iter().take(MAX_SEARCH_RESULTS) {
        let namespace = text_field(item, "namespace");
        let name = text_field(item, "name");
        if name.is_empty() {
            continue;
        }
        let display_name = {
            let display = text_field(item, "displayName");
            if display.is_empty() {
                name.clone()
            } else {
                display
            }
        };
        let description = text_field(item, "description");
        let version = text_field(item, "version");
        let download_count = item
            .get("downloadCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let average_rating = item
            .get("averageRating")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite());
        let files = item.get("files");
        let download_url = files
            .and_then(|f| f.get("download"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if is_http_url(s) {
                    s.to_string()
                } else {
                    format!("{base_url}/{}", s.trim_start_matches('/'))
                }
            })
            .or_else(|| {
                if version.is_empty() {
                    None
                } else {
                    let id = if namespace.is_empty() {
                        name.clone()
                    } else {
                        format!("{namespace}.{name}")
                    };
                    Some(format!(
                        "{}/api/{}/{}/{}/file/{}-{}.vsix",
                        base_url,
                        percent_encode(&namespace, false),
                        percent_encode(&name, false),
                        percent_encode(&version, false),
                        percent_encode(&id, false),
                        percent_encode(&version, false),
                    ))
                }
            });
        let icon_url = files
            .and_then(|f| f.get("icon"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(MarketplaceExtension {
            namespace,
            name,
            display_name,
            description,
            version,
            download_count,
            average_rating,
            download_url,
            icon_url,
        });
    }
    out
}

/// Run curl with the common safety flags and a bounded stdout capture.
/// `--max-filesize` makes curl abort early; the bounded pipe read here keeps
/// memory bounded even if a response is streamed without a Content-Length.
fn run_curl(args: &[String], max_stdout: usize) -> Result<Vec<u8>, String> {
    let mut command = Command::new("curl");
    command
        // Ignore the user's ~/.curlrc so aliases/options cannot change
        // protocol or timeout behavior.
        .arg("--disable")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--globoff",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("curl stdout unavailable".to_string());
    };
    let Some(mut stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("curl stderr unavailable".to_string());
    };
    let (read_result, stdout_buf, stderr_buf, wait_result) = std::thread::scope(|scope| {
        let stderr_thread = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr
                .by_ref()
                .take(MAX_CURL_STDERR_BYTES as u64)
                .read_to_end(&mut buf);
            // Keep draining stderr so a chatty child cannot block on a full
            // pipe while we wait for it.
            let mut sink = std::io::sink();
            let _ = std::io::copy(&mut stderr, &mut sink);
            buf
        });
        let mut buf = Vec::new();
        let read = stdout
            .by_ref()
            .take(max_stdout as u64 + 1)
            .read_to_end(&mut buf);
        let overflow = match &read {
            Ok(_) => buf.len() > max_stdout,
            Err(_) => true,
        };
        if overflow {
            let _ = child.kill();
        }
        let status = child.wait();
        let stderr_buf = stderr_thread.join().unwrap_or_default();
        (read, buf, stderr_buf, status)
    });
    read_result.map_err(|e| format!("read curl output: {e}"))?;
    if stdout_buf.len() > max_stdout {
        return Err(format!("response exceeds {} bytes", max_stdout));
    }
    let status = wait_result.map_err(|e| format!("wait curl: {e}"))?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("curl failed with status {status}")
        } else {
            msg.to_string()
        });
    }
    Ok(stdout_buf)
}

/// Search Open VSX for extensions matching `query`.
pub fn search(base_url: &str, query: &str) -> Result<Vec<MarketplaceExtension>, String> {
    let url = search_url(base_url, query);
    validate_http_url(&url)?;
    let stdout = run_curl(
        &[
            "--connect-timeout".to_string(),
            CONNECT_TIMEOUT_SECS.to_string(),
            "--max-time".to_string(),
            SEARCH_TIMEOUT_SECS.to_string(),
            "--max-filesize".to_string(),
            MAX_SEARCH_RESPONSE_BYTES.to_string(),
            "--".to_string(),
            url,
        ],
        MAX_SEARCH_RESPONSE_BYTES,
    )?;
    let value: Value = serde_json::from_slice(&stdout)
        .map_err(|e| format!("invalid marketplace response: {e}"))?;
    Ok(parse_search_response(&value, base_url))
}

/// Create a fresh private (0700) directory next to `dest` for the in-progress
/// download. `mkdir` is atomic and fails if a file/symlink already occupies the
/// name, so a predictable sibling `.part` file cannot be pre-created or
/// replaced with a symlink before curl opens it.
fn create_private_download_dir(dest: &Path) -> Result<PathBuf, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    for _ in 0..128 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(
            ".bucode-download-{}-{}-{}",
            std::process::id(),
            n,
            nanos
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&tmp) {
            Ok(()) => return Ok(tmp),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("create {}: {error}", tmp.display()));
            }
        }
    }
    Err(format!(
        "cannot create a download directory in {}",
        parent.display()
    ))
}

/// Download a VSIX from `url` to `dest`.
pub fn download_vsix(url: &str, dest: &Path) -> Result<(), String> {
    validate_http_url(url)?;
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    // Download into a fresh private directory next to `dest` and rename on
    // success so a failed transfer never leaves a partial/empty VSIX at `dest`
    // and another user cannot pre-place a file/symlink at the temp path.
    let tmp_dir = create_private_download_dir(dest)?;
    let tmp = tmp_dir.join("download.vsix");
    let finish = |result: Result<(), String>| {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir(&tmp_dir);
        result
    };
    let result = run_curl(
        &[
            "--connect-timeout".to_string(),
            CONNECT_TIMEOUT_SECS.to_string(),
            "--max-time".to_string(),
            DOWNLOAD_TIMEOUT_SECS.to_string(),
            "--max-filesize".to_string(),
            MAX_VSIX_BYTES.to_string(),
            "--output".to_string(),
            tmp.to_string_lossy().into_owned(),
            "--".to_string(),
            url.to_string(),
        ],
        MAX_CURL_STDOUT_BYTES,
    );
    if let Err(err) = result {
        return finish(Err(err));
    }
    let meta = match std::fs::symlink_metadata(&tmp) {
        Ok(meta) if meta.file_type().is_file() => meta,
        Ok(_) => {
            return finish(Err("download did not produce a regular file".into()));
        }
        Err(e) => {
            return finish(Err(format!("download did not produce a file: {e}")));
        }
    };
    if meta.len() == 0 {
        return finish(Err("downloaded VSIX is empty".into()));
    }
    if meta.len() > MAX_VSIX_BYTES {
        return finish(Err(format!(
            "downloaded VSIX exceeds size limit ({MAX_VSIX_BYTES} bytes)"
        )));
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        return finish(Err(format!("finalize {}: {e}", dest.display())));
    }
    finish(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_open_vsx_search_url() {
        let url = search_url("https://open-vsx.org/", "python tools");
        assert_eq!(
            url,
            "https://open-vsx.org/api/-/search?query=python+tools&size=20&sortBy=downloadCount&sortOrder=desc"
        );
    }

    #[test]
    fn encodes_search_query_and_normalizes_base_url() {
        let url = search_url(" http://127.0.0.1:9000/// ", "a&b=c +%é");
        assert_eq!(
            url,
            "http://127.0.0.1:9000/api/-/search?query=a%26b%3Dc+%2B%25%C3%A9&size=20&sortBy=downloadCount&sortOrder=desc"
        );
    }

    #[test]
    fn parses_search_results_and_constructs_download_url() {
        let value = json!({
            "extensions": [{
                "namespace": "acme",
                "name": "hello",
                "displayName": "Hello Tools",
                "description": "A demo",
                "version": "1.2.3",
                "downloadCount": 42,
                "averageRating": 4.5
            }]
        });
        let items = parse_search_response(&value, "http://127.0.0.1:9000");
        assert_eq!(items.len(), 1);
        let ext = &items[0];
        assert_eq!(ext.id(), "acme.hello");
        assert_eq!(ext.display_name, "Hello Tools");
        assert_eq!(ext.download_count, 42);
        assert_eq!(ext.average_rating, Some(4.5));
        assert_eq!(
            ext.download_url.as_deref(),
            Some("http://127.0.0.1:9000/api/acme/hello/1.2.3/file/acme.hello-1.2.3.vsix")
        );
    }

    #[test]
    fn parses_relative_files_and_skips_malformed_extensions() {
        let value = json!({
            "extensions": [
                {
                    "namespace": "",
                    "name": " thing ",
                    "version": "2.0.0",
                    "files": { "download": "/files/thing.vsix", "icon": " /icon.png " }
                },
                { "namespace": "acme", "name": "   " },
                { "name": "absolute", "version": "1.0.0", "files": { "download": "HTTPS://cdn.example/a.vsix" } },
                { "name": "no-version", "namespace": "acme" }
            ]
        });
        let items = parse_search_response(&value, "http://127.0.0.1:9000/");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id(), "thing");
        assert_eq!(items[0].display_name, "thing");
        assert_eq!(
            items[0].download_url.as_deref(),
            Some("http://127.0.0.1:9000/files/thing.vsix")
        );
        assert_eq!(items[0].icon_url.as_deref(), Some("/icon.png"));
        assert_eq!(items[1].id(), "absolute");
        assert_eq!(
            items[1].download_url.as_deref(),
            Some("HTTPS://cdn.example/a.vsix")
        );
        assert_eq!(items[2].id(), "acme.no-version");
        assert_eq!(items[2].download_url, None);
        assert!(parse_search_response(&json!({}), "http://example.test").is_empty());
    }

    #[test]
    fn caps_search_results_and_encodes_fallback_url_segments() {
        let mut extensions: Vec<Value> = (0..150)
            .map(|i| {
                json!({
                    "namespace": "acme",
                    "name": format!("ext{i}"),
                    "version": "1.0.0"
                })
            })
            .collect();
        extensions[0] = json!({
            "namespace": "acme corp",
            "name": "tool+x",
            "version": "1.0/2"
        });
        let mut value = json!({ "extensions": [] });
        value["extensions"] = Value::Array(extensions);
        let items = parse_search_response(&value, "http://example.test/");
        assert_eq!(items.len(), MAX_SEARCH_RESULTS);
        assert_eq!(
            items[0].download_url.as_deref(),
            Some("http://example.test/api/acme%20corp/tool%2Bx/1.0%2F2/file/acme%20corp.tool%2Bx-1.0%2F2.vsix")
        );
    }

    #[test]
    fn private_download_dir_is_fresh_and_private() {
        let base = std::env::temp_dir().join(format!(
            "bucode-marketplace-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dest = base.join("out.vsix");
        let first = create_private_download_dir(&dest).unwrap();
        let second = create_private_download_dir(&dest).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.parent().unwrap(), base);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&first)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(&first).unwrap();
        std::fs::remove_dir(&second).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_non_http_marketplace_urls_without_running_curl() {
        assert!(validate_http_url("https://open-vsx.org/api").is_ok());
        assert!(validate_http_url("HTTP://127.0.0.1:9000").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("ftp://example.test/x").is_err());
        assert!(validate_http_url("/relative").is_err());
        assert!(validate_http_url("http://").is_err());
        assert!(validate_http_url("http:///path").is_err());
        assert!(validate_http_url("http://host/a b").is_err());
        assert!(validate_http_url("http://host/\n").is_err());
        assert!(validate_http_url("éhttp://host").is_err());
        assert!(search("file:///tmp", "query").is_err());
        let dest = std::env::temp_dir().join(format!(
            "bucode-marketplace-invalid-{}.vsix",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dest);
        assert!(download_vsix("file:///etc/passwd", &dest).is_err());
        assert!(!dest.exists());
    }
}
