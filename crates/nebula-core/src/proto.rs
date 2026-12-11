//! Host <-> guest agent protocol (v0): JSON-lines over vsock.
//!
//! Port map (guest listeners):
//! - 1024: control (one JSON request line -> one JSON response line per connection)
//! - 1025: shell (on connect: one JSON ShellOpen line, then a raw pty byte stream)
//!
//! v0 is deliberately simple; the public, versioned gRPC surface arrives with
//! the embedding API (Phase 10). Bump `PROTO_VERSION` on any wire change.

use serde::{Deserialize, Serialize};

pub const PROTO_VERSION: u32 = 1;
pub const VSOCK_PORT_CONTROL: u32 = 1024;
pub const VSOCK_PORT_SHELL: u32 = 1025;
/// Generic host->guest TCP proxy: 2-byte BE dst port header, then a raw
/// splice to 127.0.0.1:<port> inside the guest (published-ports path on
/// backends where the guest IP is not host-routable).
pub const VSOCK_PORT_TCPPROXY: u32 = 1026;
/// Stream proxy to the guest's /var/run/docker.sock.
pub const VSOCK_PORT_DOCKER: u32 = 2375;
/// Stream proxy to the guest's /run/containerd/containerd.sock.
pub const VSOCK_PORT_CONTAINERD: u32 = 2376;
/// UDP port on the host (NAT gateway address) where nebulad answers DNS
/// relayed by the guest agent's 127.0.0.1:53 proxy.
pub const HOST_DNS_UDP_PORT: u16 = 42053;
/// The `DaemonResponse::Error` message nebulad answers every request with once
/// it has begun to stop. Matched exactly by the CLI: a daemon that says this
/// still holds its socket, ports and VM, and is about to exit.
pub const DAEMON_SHUTTING_DOWN: &str = "nebulad is shutting down";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentRequest {
    Health,
    MemStats,
    Exec {
        cmd: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        /// Timeout in milliseconds. `0` means no timeout.
        #[serde(default = "default_exec_timeout_ms")]
        timeout_ms: u64,
    },
    /// Run a command and stream `ExecEvent` JSON lines until `Exit` or `Error`.
    /// Consumes the control connection. `timeout_ms == 0` means no timeout.
    ExecStream {
        cmd: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        timeout_ms: u64,
    },
    /// Power off the guest cleanly.
    Shutdown,
    /// Manage an agent-supervised guest service (currently: "k3s").
    ServiceCtl {
        name: String,
        action: ServiceAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceAction {
    /// Start now and on every boot (persisted).
    Start,
    /// Stop now and stay off (persisted).
    Stop,
    Status,
}

fn default_exec_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AgentResponse {
    Health(Health),
    MemStats(MemStats),
    Exec(ExecResult),
    Service { running: bool, enabled: bool },
    Ok,
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub proto_version: u32,
    pub agent_version: String,
    pub kernel: String,
    pub uptime_secs: u64,
    /// Guest eth0 IPv4 address (used by the host port forwarder).
    #[serde(default)]
    pub ip: Option<String>,
}

/// Guest memory signals consumed by the balloon controller (Phase 4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemStats {
    pub total_kib: u64,
    pub free_kib: u64,
    pub available_kib: u64,
    pub cached_kib: u64,
    /// PSI memory pressure (avg10, "some"), 0.0-100.0. None if PSI unavailable.
    pub psi_some_avg10: Option<f64>,
    /// PSI memory pressure (avg10, "full").
    pub psi_full_avg10: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    /// First 64 KiB of stdout (UTF-8 lossy).
    pub stdout: String,
    /// First 64 KiB of stderr (UTF-8 lossy).
    pub stderr: String,
    pub timed_out: bool,
}

/// One JSON-line frame streamed by the guest agent in response to
/// `AgentRequest::ExecStream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ExecEvent {
    /// Base64-encoded stdout chunk.
    Stdout { data: String },
    /// Base64-encoded stderr chunk.
    Stderr { data: String },
    /// Terminal event: command finished or timed out.
    Exit { exit_code: i32, timed_out: bool },
    /// Terminal event: command failed to spawn or run.
    Error { message: String },
}

/// Standard base64 encoder (RFC 4648) — avoids adding a crate dep to the
/// guest musl binary while keeping `ExecEvent` chunks binary-safe.
pub fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Standard base64 decoder (RFC 4648).
pub fn b64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    fn val(b: u8) -> Result<u32, &'static str> {
        match b {
            b'A'..=b'Z' => Ok((b - b'A') as u32),
            b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 byte"),
        }
    }
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

/// CLI <-> nebulad protocol (JSON-lines over the daemon's unix socket).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Status,
    /// Stop the Vessel (graceful via agent unless force) and exit the daemon.
    Down {
        force: bool,
    },
    /// Proxy a control request to the guest agent.
    Agent {
        request: AgentRequest,
    },
    /// Upgrade this connection to a streaming `ExecEvent` JSON-lines bridge.
    ExecStream {
        cmd: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        timeout_ms: u64,
    },
    /// Upgrade this connection to a raw shell byte stream (bridged to vsock).
    Shell {
        open: ShellOpen,
    },
    /// Set the balloon target (guest-visible memory, MiB).
    Balloon {
        target_mib: u64,
    },
    /// Live memory stats (guest + balloon + host-visible footprint).
    Stats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum DaemonResponse {
    /// Boxed: status is by far the largest variant, and every other response
    /// would otherwise be padded to its size. Serialises identically.
    Status(Box<DaemonStatus>),
    Agent {
        response: AgentResponse,
    },
    /// Shell accepted: the stream is now raw bytes both ways.
    ShellStarted,
    /// ExecStream accepted: the stream now emits `ExecEvent` JSON lines.
    ExecStarted,
    Stats(StatsView),
    Ok,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub daemon_version: String,
    pub daemon_pid: u32,
    pub vm_state: String,
    pub backend: String,
    pub cpus: u32,
    pub mem_mib: u64,
    pub agent: Option<Health>,
    pub mem: Option<MemStats>,
    pub uptime_secs: u64,
    /// Effective per-instance network config (clients self-configure from
    /// this rather than assuming default ports/zone).
    #[serde(default)]
    pub net: InstanceNet,
    /// Every host listener the daemon owns, and whether it actually bound.
    /// A failed bind used to live only in a log line, which is how an
    /// instance could report itself healthy while serving nothing.
    #[serde(default)]
    pub ports: Vec<PortBinding>,
}

/// One host listener: a fixed service (`api`, `dns`, `k8s`) or a published
/// container port (`port 8080`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortBinding {
    pub service: String,
    pub addr: String,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceNet {
    #[serde(default = "default_k8s_port")]
    pub k8s_port: u16,
    #[serde(default = "default_dns_zone")]
    pub dns_zone: String,
    /// Where the REST API actually listens (0 = disabled). Reported because
    /// `port_conflict = "auto"` can move it off the configured value.
    #[serde(default = "default_api_host")]
    pub api_host: String,
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    #[serde(default = "default_dns_port")]
    pub dns_port: u16,
}

fn default_k8s_port() -> u16 {
    6443
}
fn default_dns_zone() -> String {
    "nebula.local".into()
}
fn default_api_host() -> String {
    "127.0.0.1".into()
}
fn default_api_port() -> u16 {
    7440
}
fn default_dns_port() -> u16 {
    HOST_DNS_UDP_PORT
}

impl Default for InstanceNet {
    fn default() -> Self {
        Self {
            k8s_port: default_k8s_port(),
            dns_zone: default_dns_zone(),
            api_host: default_api_host(),
            api_port: default_api_port(),
            dns_port: default_dns_port(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsView {
    pub guest: Option<MemStats>,
    /// Memory the guest is currently allowed to keep (balloon target), MiB.
    pub balloon_target_mib: u64,
    /// Configured ceiling, MiB.
    pub max_mib: u64,
    /// What macOS actually charges the VM process for (phys_footprint), MiB.
    pub host_footprint_mib: u64,
}

/// First line sent by the client on the shell stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellOpen {
    #[serde(default = "default_shell")]
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

fn default_shell() -> String {
    "/bin/sh".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_requests() {
        let req = AgentRequest::Exec {
            cmd: "uname".into(),
            args: vec!["-a".into()],
            env: vec![],
            timeout_ms: 1000,
        };
        let s = serde_json::to_string(&req).unwrap();
        let back: AgentRequest = serde_json::from_str(&s).unwrap();
        match back {
            AgentRequest::Exec { cmd, args, .. } => {
                assert_eq!(cmd, "uname");
                assert_eq!(args, vec!["-a"]);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn error_response_shape_is_stable() {
        let resp = AgentResponse::Error {
            message: "nope".into(),
        };
        assert_eq!(
            serde_json::to_string(&resp).unwrap(),
            r#"{"result":"error","message":"nope"}"#
        );
    }

    #[test]
    fn b64_round_trips_all_lengths() {
        for sample in [
            &b""[..],
            b"a",
            b"ab",
            b"abc",
            b"hello world\n",
            &[0u8, 1, 2, 127, 128, 254, 255],
        ] {
            let enc = b64_encode(sample);
            assert_eq!(b64_decode(&enc).unwrap(), sample);
        }
    }

    #[test]
    fn exec_event_round_trips() {
        let ev = ExecEvent::Stdout {
            data: b64_encode(b"compiling...\n"),
        };
        let line = serde_json::to_string(&ev).unwrap();
        let back: ExecEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(back, ev);
    }
}
