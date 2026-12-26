//! Open VSX marketplace search and VSIX download helpers.
//!
//! The HTTP transport shells out to `curl` so bucode does not pull in a full
//! TLS/HTTP stack. `BUCODE_OPENVSX_URL` overrides the registry base (useful for
//! tests or self-hosted Open VSX instances).

use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub const DEFAULT_OPENVSX_URL: &str = "https://open-vsx.org";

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
        if self.namespace.trim().is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.namespace.trim(), self.name.trim())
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

fn url_encode_query(query: &str) -> String {
    let mut out = String::new();
    for byte in query.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else if *byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

pub fn search_url(base_url: &str, query: &str) -> String {
    format!(
        "{}/api/-/search?query={}&size=20&sortBy=downloadCount&sortOrder=desc",
        base_url.trim_end_matches('/'),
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
    let items = value
        .get("extensions")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in items {
        let namespace = text_field(&item, "namespace");
        let name = text_field(&item, "name");
        if name.is_empty() {
            continue;
        }
        let display_name = {
            let display = text_field(&item, "displayName");
            if display.is_empty() {
                name.clone()
            } else {
                display
            }
        };
        let description = text_field(&item, "description");
        let version = text_field(&item, "version");
        let download_count = item
            .get("downloadCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let average_rating = item.get("averageRating").and_then(Value::as_f64);
        let files = item.get("files");
        let download_url = files
            .and_then(|f| f.get("download"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with("http://") || s.starts_with("https://") {
                    s.to_string()
                } else {
                    format!("{}/{}", base_url.trim_end_matches('/'), s.trim_start_matches('/'))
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
                        base_url.trim_end_matches('/'),
                        namespace,
                        name,
                        version,
                        id,
                        version
                    ))
                }
            });
        let icon_url = files
            .and_then(|f| f.get("icon"))
            .and_then(Value::as_str)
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

fn run_curl(args: &[String]) -> Result<Vec<u8>, String> {
    let output = Command::new("curl")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("curl failed with status {}", output.status)
        } else {
            msg.to_string()
        });
    }
    Ok(output.stdout)
}

/// Search Open VSX for extensions matching `query`.
pub fn search(base_url: &str, query: &str) -> Result<Vec<MarketplaceExtension>, String> {
    let url = search_url(base_url, query);
    let stdout = run_curl(&[
        "-fsSL".to_string(),
        "--max-time".to_string(),
        "15".to_string(),
        url,
    ])?;
    let value: Value = serde_json::from_slice(&stdout)
        .map_err(|e| format!("invalid marketplace response: {e}"))?;
    Ok(parse_search_response(&value, base_url))
}

/// Download a VSIX from `url` to `dest`.
pub fn download_vsix(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    run_curl(&[
        "-fsSL".to_string(),
        "--max-time".to_string(),
        "180".to_string(),
        "-o".to_string(),
        dest.to_string_lossy().into_owned(),
        url.to_string(),
    ])?;
    let meta = std::fs::metadata(dest)
        .map_err(|e| format!("download did not produce a file: {e}"))?;
    if meta.len() == 0 {
        return Err("downloaded VSIX is empty".into());
    }
    Ok(())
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
}
