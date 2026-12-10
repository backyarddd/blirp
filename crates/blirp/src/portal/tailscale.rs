//! Tailscale CLI probe for guided remote portal setup.

use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::process::Stdio;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailscaleStatus {
    pub installed: bool,
    pub running: bool,
    pub dns_name: Option<String>,
    pub serve_command: String,
    pub https_url: Option<String>,
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "Self")]
    self_node: Option<RawSelf>,
}

#[derive(Deserialize)]
struct RawSelf {
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
}

enum ProbeOutcome {
    NotInstalled,
    Failed,
    Output(std::process::Output),
}

/// Build the `tailscale serve` command for the given local portal HTTPS port.
pub fn serve_command(lan_port: u16) -> String {
    format!("tailscale serve --bg https+insecure://127.0.0.1:{lan_port}")
}

fn candidate_binaries() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &[
            "tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ]
    }
    #[cfg(windows)]
    {
        &["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"]
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        &["tailscale"]
    }
}

async fn run_status() -> ProbeOutcome {
    for bin in candidate_binaries() {
        let mut cmd = tokio::process::Command::from(blirp_core::process::command(bin));
        cmd.args(["status", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::debug!(bin, error = %e, "tailscale probe spawn failed");
                return ProbeOutcome::Failed;
            }
        };
        return match tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(out)) => ProbeOutcome::Output(out),
            Ok(Err(e)) => {
                tracing::debug!(bin, error = %e, "tailscale probe wait failed");
                ProbeOutcome::Failed
            }
            Err(_) => {
                tracing::debug!(bin, "tailscale probe timed out");
                ProbeOutcome::Failed
            }
        };
    }
    ProbeOutcome::NotInstalled
}

/// Parse `tailscale status --json` stdout into a [`TailscaleStatus`].
pub fn parse_status(stdout: &[u8], lan_port: u16) -> TailscaleStatus {
    let cmd = serve_command(lan_port);
    let Ok(raw) = serde_json::from_slice::<RawStatus>(stdout) else {
        return TailscaleStatus {
            installed: true,
            running: false,
            dns_name: None,
            serve_command: cmd,
            https_url: None,
        };
    };
    let running = raw.backend_state.as_deref() == Some("Running");
    let dns_name = raw
        .self_node
        .and_then(|s| s.dns_name)
        .map(|d| d.trim().trim_end_matches('.').to_string())
        .filter(|d| !d.is_empty());
    let https_url = if running {
        dns_name.as_ref().map(|d| format!("https://{d}"))
    } else {
        None
    };
    TailscaleStatus {
        installed: true,
        running,
        dns_name,
        serve_command: cmd,
        https_url,
    }
}

/// Probe local Tailscale CLI status with a 3s timeout. Never fails.
pub async fn probe(lan_port: u16) -> TailscaleStatus {
    let cmd = serve_command(lan_port);
    match run_status().await {
        ProbeOutcome::NotInstalled => TailscaleStatus {
            installed: false,
            running: false,
            dns_name: None,
            serve_command: cmd,
            https_url: None,
        },
        ProbeOutcome::Failed => TailscaleStatus {
            installed: true,
            running: false,
            dns_name: None,
            serve_command: cmd,
            https_url: None,
        },
        ProbeOutcome::Output(out) if !out.status.success() => TailscaleStatus {
            installed: true,
            running: false,
            dns_name: None,
            serve_command: cmd,
            https_url: None,
        },
        ProbeOutcome::Output(out) => parse_status(&out.stdout, lan_port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_with_dns_name() {
        let json = br#"{"BackendState":"Running","Self":{"DNSName":"devbox.tail1234.ts.net."}}"#;
        let status = parse_status(json, 47771);
        assert_eq!(
            status,
            TailscaleStatus {
                installed: true,
                running: true,
                dns_name: Some("devbox.tail1234.ts.net".to_string()),
                serve_command: "tailscale serve --bg https+insecure://127.0.0.1:47771".to_string(),
                https_url: Some("https://devbox.tail1234.ts.net".to_string()),
            }
        );
    }

    #[test]
    fn stopped_backend_clears_https_url() {
        let json = br#"{"BackendState":"Stopped","Self":{"DNSName":"devbox.tail1234.ts.net."}}"#;
        let status = parse_status(json, 47771);
        assert!(status.installed);
        assert!(!status.running);
        assert_eq!(status.dns_name.as_deref(), Some("devbox.tail1234.ts.net"));
        assert_eq!(status.https_url, None);
    }

    #[test]
    fn running_without_dns_name() {
        let json = br#"{"BackendState":"Running","Self":{"DNSName":""}}"#;
        let status = parse_status(json, 8443);
        assert!(status.installed);
        assert!(status.running);
        assert_eq!(status.dns_name, None);
        assert_eq!(status.https_url, None);
        assert_eq!(
            status.serve_command,
            "tailscale serve --bg https+insecure://127.0.0.1:8443"
        );
    }

    #[test]
    fn malformed_json_returns_not_running() {
        let status = parse_status(b"not valid json", 47771);
        assert!(status.installed);
        assert!(!status.running);
        assert_eq!(status.dns_name, None);
        assert_eq!(status.https_url, None);
    }

    #[test]
    fn serve_command_formats_port() {
        assert_eq!(
            serve_command(47771),
            "tailscale serve --bg https+insecure://127.0.0.1:47771"
        );
        assert_eq!(
            serve_command(9443),
            "tailscale serve --bg https+insecure://127.0.0.1:9443"
        );
    }
}
