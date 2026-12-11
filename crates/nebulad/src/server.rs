//! Control socket server: JSON-lines over a unix socket, one request per
//! connection (the `shell` op upgrades the connection to a raw byte bridge).

use nebula_core::ipc::{self, IpcStream};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use nebula_core::proto::*;

use crate::paths::Paths;
use crate::vessel::Vessel;

pub fn serve(paths: &Paths, vessel: Vessel, plan: crate::ports::PortPlan) -> anyhow::Result<()> {
    let sock_path = paths.control_sock();
    // A live sibling answers on the socket; a stale file from a crash does
    // not. Never steal a live daemon's socket — that orphans it (and its VM)
    // while it still holds the DNS/k8s/API ports.
    if ipc::connect(&sock_path).is_ok() {
        anyhow::bail!(
            "another nebulad is already serving {} — refusing to start",
            sock_path.display()
        );
    }
    let listener = ipc::listen(&sock_path)?;
    tracing::info!(sock = %sock_path.display(), "control socket ready");
    crate::shutdown::mark_serving();

    let vessel = Arc::new(vessel);
    crate::shutdown::attach_vessel(vessel.clone());
    let shutdown = Arc::new(AtomicBool::new(false));

    // Engine socket proxies: host unix socket <-> guest vsock <-> guest daemon.
    spawn_unix_proxy(vessel.clone(), paths.docker_sock(), VSOCK_PORT_DOCKER);
    spawn_unix_proxy(
        vessel.clone(),
        paths.containerd_sock(),
        VSOCK_PORT_CONTAINERD,
    );

    // DNS resolver + dynamic port forwarding (Phase 3). Ports come from the
    // preflighted plan rather than a fresh config read: `port_conflict =
    // "auto"` may have moved them, and the guest was already told which DNS
    // port to relay to.
    let cfg0 = crate::config::Config::load(&paths.config_toml()).unwrap_or_default();
    let net_cfg = crate::net::NetConfig {
        dns_zone: plan.dns_zone.clone(),
        dns_port: plan.dns_port,
        k8s_port: plan.k8s_port,
        allow_public_publish: std::env::var("NEBULA_ALLOW_PUBLIC_PUBLISH")
            .ok()
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
            .or(cfg0.allow_public_publish)
            .unwrap_or(false),
    };
    let instance_net = InstanceNet {
        k8s_port: plan.k8s_port,
        dns_zone: plan.dns_zone.clone(),
        api_host: plan.api_host.clone(),
        api_port: plan.api_port,
        dns_port: plan.dns_port,
    };
    let net = crate::net::start(vessel.clone(), paths.docker_sock(), net_cfg);
    crate::shutdown::attach_net(net);

    // Elastic memory (Phase 4).
    let balloon = crate::balloon::start(vessel.clone());

    // Guest clock health into this log, for "it lags" reports.
    crate::clock::start(vessel.clone());

    // REST API for SDKs/UI/embedders (Phase 10; hyper since the HTTP-embedding work).
    let kubeconfig = paths
        .config_toml()
        .parent()
        .map(|home| home.join("kubeconfig"))
        .unwrap_or_default();
    crate::api::start(
        vessel.clone(),
        balloon.clone(),
        paths.docker_sock(),
        kubeconfig,
        plan.api_host.clone(),
        plan.api_port,
    );

    // Watchdog: if the Vessel dies unexpectedly, exit the daemon so the next
    // `nebula up` (or launchd KeepAlive) gets a clean restart instead of a
    // zombie control socket.
    {
        let vessel = vessel.clone();
        let shutdown = shutdown.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            // A stop from a signal sets no flag here, only FINISHING; without
            // this the VM it stops looks like a death, and the second finish
            // exits the process twenty seconds into the first.
            if shutdown.load(Ordering::SeqCst) || crate::shutdown::is_finishing() {
                return;
            }
            let st = vessel.state();
            if matches!(
                st,
                nebula_core::backend::VmState::Failed | nebula_core::backend::VmState::Stopped
            ) {
                tracing::error!(?st, "vessel died unexpectedly; exiting for clean restart");
                crate::shutdown::finish(crate::shutdown::Reason::VesselDied(format!("{st:?}")));
            }
        });
    }

    // Keeps accepting through a `down`. The daemon exits from the shutdown path
    // once the vessel has stopped, and until then every request is answered
    // "shutting down" (see `handle`), so a caller can tell a departing daemon
    // from a live one. Breaking out here instead did two things wrong: the
    // first connection after a `down` found a socket that looked live, and the
    // return went straight into main's `listener-closed` exit -- a second
    // shutdown that gave the first one twenty seconds and then called
    // process::exit underneath it.
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let vessel = vessel.clone();
        let balloon = balloon.clone();
        let inet = instance_net.clone();
        let shutdown_for_conn = shutdown.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(conn, &vessel, &balloon, &inet, &shutdown_for_conn) {
                tracing::debug!("connection error: {e:#}");
            }
        });
    }

    // Reached only when the listener ends without a `down`; main turns this
    // into a logged `listener-closed` exit.
    Ok(())
}

fn handle(
    conn: IpcStream,
    vessel: &Vessel,
    balloon: &crate::balloon::BalloonState,
    instance_net: &InstanceNet,
    shutdown: &AtomicBool,
) -> anyhow::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut writer = conn;
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let req: DaemonRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            respond(
                &mut writer,
                &DaemonResponse::Error {
                    message: format!("bad request: {e}"),
                },
            )?;
            return Ok(());
        }
    };

    // Once a stop has begun this daemon is leaving, whatever its VM says, and a
    // normal answer is a lie a caller acts on: `nebula up` saw a status, said
    // "already running", and returned -- and the engine then exited under it.
    if shutdown.load(Ordering::SeqCst) || crate::shutdown::is_finishing() {
        return respond(
            &mut writer,
            &DaemonResponse::Error {
                message: DAEMON_SHUTTING_DOWN.into(),
            },
        );
    }

    match req {
        DaemonRequest::Status => {
            // Bounded, unlike exec: these are instant on a live guest, and a
            // halted one would otherwise hang `nebula status` indefinitely.
            let timeout = std::time::Duration::from_secs(5);
            let agent = match vessel.agent_request_long(&AgentRequest::Health, timeout) {
                Ok(AgentResponse::Health(h)) => Some(h),
                _ => None,
            };
            let mem = match vessel.agent_request_long(&AgentRequest::MemStats, timeout) {
                Ok(AgentResponse::MemStats(m)) => Some(m),
                _ => None,
            };
            let status = DaemonStatus {
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                daemon_pid: std::process::id(),
                vm_state: format!("{:?}", vessel.state()),
                backend: if cfg!(target_os = "macos") {
                    "vz"
                } else {
                    "krun"
                }
                .into(),
                cpus: vessel.spec.cpus,
                mem_mib: vessel.spec.mem_mib,
                agent,
                mem,
                uptime_secs: vessel.started_at.elapsed().as_secs(),
                net: instance_net.clone(),
                ports: crate::ports::binds(),
            };
            respond(&mut writer, &DaemonResponse::Status(Box::new(status)))
        }
        DaemonRequest::Down { force } => {
            shutdown.store(true, Ordering::SeqCst);
            let resp = match vessel.stop(force) {
                Ok(()) => DaemonResponse::Ok,
                Err(e) => DaemonResponse::Error {
                    message: format!("{e:#}"),
                },
            };
            respond(&mut writer, &resp)?;
            // Exit once the reply is on the wire — through the shutdown path,
            // so the log says a `down` did this and not something else.
            crate::shutdown::finish(crate::shutdown::Reason::Down { force });
        }
        DaemonRequest::Agent { request } => {
            let resp = match vessel.agent_request(&request) {
                Ok(r) => DaemonResponse::Agent { response: r },
                Err(e) => DaemonResponse::Error {
                    message: format!("{e:#}"),
                },
            };
            respond(&mut writer, &resp)
        }
        DaemonRequest::Stats => {
            let guest = match vessel.agent_request(&AgentRequest::MemStats) {
                Ok(AgentResponse::MemStats(m)) => Some(m),
                _ => None,
            };
            let view = StatsView {
                guest,
                balloon_target_mib: balloon
                    .target_mib
                    .load(std::sync::atomic::Ordering::Relaxed),
                max_mib: balloon.max_mib,
                host_footprint_mib: crate::balloon::host_footprint_mib(),
            };
            respond(&mut writer, &DaemonResponse::Stats(view))
        }
        DaemonRequest::Balloon { target_mib } => {
            let resp = match vessel.balloon_set(target_mib) {
                Ok(()) => DaemonResponse::Ok,
                Err(e) => DaemonResponse::Error {
                    message: format!("{e:#}"),
                },
            };
            respond(&mut writer, &resp)
        }
        DaemonRequest::ExecStream {
            cmd,
            args,
            env,
            timeout_ms,
        } => {
            let agent_req = AgentRequest::ExecStream {
                cmd,
                args,
                env,
                timeout_ms,
            };
            match vessel.open_exec_stream(&agent_req) {
                Ok(vsock) => {
                    respond(&mut writer, &DaemonResponse::ExecStarted)?;
                    bridge(reader, writer, vsock)
                }
                Err(e) => respond(
                    &mut writer,
                    &DaemonResponse::Error {
                        message: format!("{e:#}"),
                    },
                ),
            }
        }
        DaemonRequest::Shell { open } => match vessel.open_shell(&open) {
            Ok(vsock) => {
                respond(&mut writer, &DaemonResponse::ShellStarted)?;
                bridge(reader, writer, vsock)
            }
            Err(e) => respond(
                &mut writer,
                &DaemonResponse::Error {
                    message: format!("{e:#}"),
                },
            ),
        },
    }
}

/// Listen on a host unix socket and forward each connection to a guest vsock
/// port (which the agent forwards to the matching guest unix socket).
fn spawn_unix_proxy(vessel: Arc<Vessel>, sock_path: std::path::PathBuf, vsock_port: u32) {
    std::thread::spawn(move || {
        let listener = match ipc::listen(&sock_path) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("proxy bind {} failed: {e}", sock_path.display());
                return;
            }
        };
        tracing::info!(sock = %sock_path.display(), port = vsock_port, "socket proxy ready");
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let vessel = vessel.clone();
            std::thread::spawn(move || match vessel.vsock_connect(vsock_port) {
                Ok(vsock) => {
                    let _ = bridge(BufReader::new(conn.try_clone().unwrap()), conn, vsock);
                }
                Err(e) => {
                    tracing::debug!("proxy vsock:{vsock_port} connect failed: {e:#}");
                }
            });
        }
    });
}

fn respond(writer: &mut IpcStream, resp: &DaemonResponse) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(resp)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    Ok(())
}

/// Bidirectional byte pump between the CLI connection and the vsock stream.
fn bridge(
    mut client_r: BufReader<IpcStream>,
    mut client_w: IpcStream,
    vsock: nebula_core::backend::VsockStream,
) -> anyhow::Result<()> {
    let mut vsock_w = vsock.try_clone()?;
    let mut vsock_r = vsock;

    let up = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match client_r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if vsock_w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = vsock_w.shutdown(std::net::Shutdown::Write);
    });

    let mut buf = [0u8; 8192];
    loop {
        match vsock_r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if client_w.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = client_w.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
    Ok(())
}
