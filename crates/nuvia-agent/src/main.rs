//! Headless bridge between Vértice and the Nuuvia mesh.
//!
//! The Vértice desktop process starts this binary and talks JSON lines over
//! stdio. No GUI, no tray, no config UI: the Vértice renderer is the only
//! interface. The agent still uses the same nuvia-core mesh and the same
//! privileged TAP helper as the Nuuvia GUI.
//!
//! Commands (one JSON object per line):
//!   {"id":1,"cmd":"hello"}
//!   {"id":2,"cmd":"connect","room":"PATIO","networkId":"vertice-PATIO","secret":"..."}
//!   {"id":3,"cmd":"disconnect","room":"PATIO"}
//!   {"id":4,"cmd":"status"}
//!   {"id":5,"cmd":"stop"}
//!
//! Events:
//!   {"type":"hello","protocol":1,"agent":"..."}
//!   {"type":"response","id":2,"ok":true}
//!   {"type":"status","room":"PATIO","phase":"connected","relay":false}
//!   {"type":"peers","room":"PATIO","ownIp":"10.240.x.y","peers":[...]}
//!   {"type":"error","room":"PATIO","message":"..."}

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use nuvia_core::firewall::FirewallProfile;
use nuvia_core::mesh::GroupSession;
use nuvia_core::room::mesh_ip;
use nuvia_core::tunnel::{run_mesh, MeshConfig, TapHub, TunnelStatus};
use nuvia_core::{default_server_udp, Identity, RendezvousClient, RendezvousConfig, RoomKey};
use nuvia_protocol::{peer_tag, PeerInfo};
use serde_json::{json, Value};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

const PROTOCOL: u16 = 1;
const DEFAULT_SERVER: &str = "https://167.234.237.6.sslip.io";
const MTU: u16 = 1360;
const TAP_NAME: &str = "vertice0";

#[derive(Clone)]
struct RoomConfig {
    /// Vértice room code: what the renderer and the server use.
    room: String,
    /// Nuuvia room name. Vértice uses `vertice-<code>`.
    network_id: String,
    /// Room password (private room) or the server-generated internal key.
    secret: String,
    server: String,
    /// Optional `host:port` for the relay's UDP side (defaults to port 8443
    /// on the HTTP host). Lets an operator run the relay on 443/UDP.
    server_udp: Option<String>,
    /// Relay room capacity, 2..32. The Nuuvia server defaults to 8 when the
    /// client does not request one; the Vértice local VPN asks for 32.
    capacity: u16,
    /// Host creates the room; a joiner requires an existing one (`false`), so a
    /// wrong name/password fails instead of creating a ghost room.
    create: bool,
    identity_path: PathBuf,
    firewall: FirewallProfile,
    /// Live firewall changes from the `firewall` command.
    firewall_updates: watch::Receiver<FirewallProfile>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let server = arg_value("--server").unwrap_or_else(|| {
        std::env::var("NUVIA_SERVER_URL").unwrap_or_else(|_| DEFAULT_SERVER.to_string())
    });
    let server_udp = arg_value("--server-udp").or_else(|| std::env::var("NUVIA_SERVER_UDP").ok());
    // The /16 base of the TAP network. nuvia-core reads it from the
    // environment, so set it before the TAP hub is started. Only the first two
    // octets matter (the mesh is always a /16).
    if let Some(subnet) = arg_value("--subnet").or_else(|| std::env::var("NUVIA_MESH_BASE").ok()) {
        let base = subnet.split('/').next().unwrap_or(&subnet);
        match base.parse::<std::net::Ipv4Addr>() {
            Ok(addr) if subnet.split('/').nth(1).map_or(true, |len| len == "16") => {
                let octets = addr.octets();
                std::env::set_var(
                    "NUVIA_MESH_BASE",
                    format!("{}.{}.0.0", octets[0], octets[1]),
                );
            }
            _ => {
                eprintln!(
                    "[vpn] ignoring invalid --subnet={subnet} (expected a /16, e.g. 10.240.0.0/16)"
                );
            }
        }
    }
    let identity_path = arg_value("--identity")
        .map(PathBuf::from)
        .or_else(|| std::env::var("NUVIA_IDENTITY").ok().map(PathBuf::from))
        .unwrap_or_else(default_identity_path);

    // One line at startup makes field diagnostics possible without exposing
    // the room secret: which relay/UDP endpoint and which /16 the mesh uses.
    eprintln!(
        "[vpn] mesh {}/16 relay {server} udp {}",
        std::env::var("NUVIA_MESH_BASE").unwrap_or_else(|_| "10.240.0.0".into()),
        server_udp.as_deref().unwrap_or("auto"),
    );

    // The Vértice helper is a separate service from the Nuuvia client's one,
    // with its own state file, port and Windows service name. Setting these
    // before the TAP hub starts makes nuvia-core's helper client look for the
    // Vértice instance only.
    prepare_helper_client();

    // Stable identity fingerprint (first 8 bytes of the X25519 public key).
    // The local Vértice VPN puts it in the room name and the joiner matches it
    // against the relay peer list to find the host's virtual IP.
    let fingerprint = Identity::load_or_create(&identity_path, hostname())
        .ok()
        .map(|identity| hex::encode(peer_tag(identity.public_key())));

    let hub = TapHub::spawn(TAP_NAME, MTU);
    let (events_tx, mut events_rx) = mpsc::channel::<Value>(256);
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(16);

    // stdout belongs to the protocol; all diagnostics go to stderr.
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if stdin_tx.blocking_send(line).is_err() {
                break;
            }
        }
    });

    emit(&json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "agent": env!("CARGO_PKG_VERSION"),
        "fingerprint": fingerprint,
    }));

    let mut sessions: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut snapshots: HashMap<String, Value> = HashMap::new();
    // One global profile for every room, like the Nuuvia GUI's global policy.
    // The client persists it and sends it on connect; changes while connected
    // travel through the watch channel without restarting the mesh.
    let mut firewall_atual = FirewallProfile::all();
    let (firewall_tx, _) = watch::channel(firewall_atual.clone());

    loop {
        tokio::select! {
            Some(line) = stdin_rx.recv() => {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    emit(&json!({"type":"error","message":"invalid JSON"}));
                    continue;
                };
                let cmd = value.get("cmd").and_then(Value::as_str).unwrap_or("");
                let id = value.get("id").cloned();
                let room = value.get("room").and_then(Value::as_str).unwrap_or("").trim().to_string();

                match cmd {
                    "hello" => emit(&json!({
                        "type": "hello",
                        "id": id,
                        "protocol": PROTOCOL,
                        "agent": env!("CARGO_PKG_VERSION"),
                        "fingerprint": fingerprint,
                    })),
                    "connect" => {
                        if room.is_empty() {
                            emit(&response(id, false, Some("room is required".into())));
                            continue;
                        }
                        let network_id = value
                            .get("networkId")
                            .and_then(Value::as_str)
                            .unwrap_or(&room)
                            .trim()
                            .to_string();
                        let secret = value
                            .get("secret")
                            .and_then(Value::as_str)
                            .or_else(|| value.get("password").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        let capacity = value
                            .get("capacity")
                            .and_then(Value::as_u64)
                            .unwrap_or(8)
                            .clamp(2, 32) as u16;
                        let create = value
                            .get("create")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        if network_id.is_empty() {
                            emit(&response(id, false, Some("networkId is required".into())));
                            continue;
                        }
                        // The renderer's saved profile wins over the last one;
                        // a missing field keeps the current global policy.
                        let firewall = match value.get("firewall").and_then(Value::as_str) {
                            Some(text) => match text.parse::<FirewallProfile>() {
                                Ok(profile) => profile,
                                Err(error) => {
                                    emit(&response(
                                        id,
                                        false,
                                        Some(format!("invalid firewall profile: {error}")),
                                    ));
                                    continue;
                                }
                            },
                            None => firewall_atual.clone(),
                        };
                        firewall_atual = firewall.clone();
                        let _ = firewall_tx.send_replace(firewall.clone());
                        if let Some(old) = sessions.remove(&room) {
                            old.abort();
                        }
                        let config = RoomConfig {
                            room: room.clone(),
                            network_id,
                            secret,
                            server: server.clone(),
                            server_udp: server_udp.clone(),
                            capacity,
                            create,
                            identity_path: identity_path.clone(),
                            firewall,
                            firewall_updates: firewall_tx.subscribe(),
                        };
                        let events = events_tx.clone();
                        let hub = hub.clone();
                        let task_room = room.clone();
                        let handle = tokio::spawn(async move {
                            if let Err(error) = run_room(config, events.clone(), hub).await {
                                let _ = events
                                    .send(json!({
                                        "type": "error",
                                        "room": task_room,
                                        "message": format!("{error:#}"),
                                    }))
                                    .await;
                            }
                            let _ = events
                                .send(json!({
                                    "type": "status",
                                    "room": task_room,
                                    "phase": "stopped",
                                }))
                                .await;
                        });
                        sessions.insert(room.clone(), handle);
                        snapshots.insert(
                            room.clone(),
                            json!({"room": room, "phase": "starting"}),
                        );
                        emit(&response(id, true, None));
                    }
                    "disconnect" => {
                        if let Some(handle) = sessions.remove(&room) {
                            handle.abort();
                            snapshots.remove(&room);
                            // If this was the last room, close the shared TAP
                            // now: the helper drops the device and the adapter
                            // disappears even though the app stays open.
                            if let Err(error) = hub.unregister(room.clone()).await {
                                tracing::warn!(%error, room = %room, "could not release the shared TAP");
                            }
                            emit(&json!({
                                "type": "status",
                                "room": room,
                                "phase": "stopped",
                            }));
                            emit(&response(id, true, None));
                        } else {
                            emit(&response(id, false, Some("room is not connected".into())));
                        }
                    }
                    "firewall" => {
                        let Some(text) = value.get("profile").and_then(Value::as_str) else {
                            emit(&response(id, false, Some("profile is required".into())));
                            continue;
                        };
                        match text.parse::<FirewallProfile>() {
                            Ok(profile) => {
                                firewall_atual = profile.clone();
                                let _ = firewall_tx.send_replace(profile.clone());
                                tracing::info!(firewall = %profile, "global firewall updated");
                                emit(&response(id, true, None));
                            }
                            Err(error) => emit(&response(
                                id,
                                false,
                                Some(format!("invalid firewall profile: {error}")),
                            )),
                        }
                    }
                    "apps" => {
                        // Listening processes on this machine. The renderer uses
                        // them to import ports into the custom firewall rules.
                        let apps = nuvia_core::apps::scan();
                        let lista: Vec<Value> = apps
                            .iter()
                            .map(|app| {
                                let ports: Vec<Value> = app
                                    .ports
                                    .iter()
                                    .map(|port| {
                                        json!({
                                            "port": port.port,
                                            "tcp": port.tcp,
                                            "udp": port.udp,
                                        })
                                    })
                                    .collect();
                                json!({
                                    "pid": app.pid,
                                    "process": app.process,
                                    "label": app.ports_label(),
                                    "ports": ports,
                                })
                            })
                            .collect();
                        emit(&json!({
                            "type": "response",
                            "id": id,
                            "ok": true,
                            "apps": lista,
                        }));
                    }
                    "status" => {
                        let rooms: Vec<Value> = snapshots.values().cloned().collect();
                        emit(&json!({
                            "type": "response",
                            "id": id,
                            "ok": true,
                            "rooms": rooms,
                        }));
                    }
                    "stop" => {
                        for (_, handle) in sessions.drain() {
                            handle.abort();
                        }
                        snapshots.clear();
                        emit(&response(id, true, None));
                        break;
                    }
                    _ => emit(&response(id, false, Some(format!("unknown command: {cmd}")))),
                }
            }
            Some(event) = events_rx.recv() => {
                // Keep a compact snapshot for a later `status`.
                match event.get("type").and_then(Value::as_str) {
                    Some("status") | Some("peers") | Some("error") => {
                        if let Some(room) = event.get("room").and_then(Value::as_str) {
                            let entry = snapshots
                                .entry(room.to_string())
                                .or_insert_with(|| json!({"room": room}));
                            if let Some(object) = entry.as_object_mut() {
                                for (key, value) in
                                    event.as_object().into_iter().flatten()
                                {
                                    if key != "type" {
                                        object.insert(key.clone(), value.clone());
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                emit(&event);
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    for (_, handle) in sessions.drain() {
        handle.abort();
    }
    Ok(())
}

fn response(id: Option<Value>, ok: bool, error: Option<String>) -> Value {
    let mut value = json!({"type": "response", "ok": ok});
    if let Some(id) = id {
        value["id"] = id;
    }
    if let Some(error) = error {
        value["error"] = Value::String(error);
    }
    value
}

fn emit(value: &Value) {
    if let Ok(text) = serde_json::to_string(value) {
        println!("{text}");
        let _ = std::io::stdout().flush();
    }
}

async fn run_room(config: RoomConfig, events: mpsc::Sender<Value>, hub: TapHub) -> Result<()> {
    let identity = Identity::load_or_create(&config.identity_path, hostname())
        .with_context(|| format!("loading identity from {}", config.identity_path.display()))?;
    let room =
        RoomKey::derive(&config.network_id, &config.secret).context("deriving the room key")?;
    let server_udp = match config.server_udp.as_deref() {
        Some(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => default_server_udp(&config.server)?,
    };
    let token = room.relay_token();

    send_phase(&events, &config.room, "starting").await;
    let socket = UdpSocket::bind(("0.0.0.0", 0))
        .await
        .context("binding the room UDP socket")?;

    let mut rendezvous = RendezvousConfig::new(
        config.server.clone(),
        server_udp.clone(),
        *room.id(),
        token,
        *identity.public_key(),
    );
    // Hosts create; joiners require the room to exist (so a wrong address or
    // password fails instead of creating a ghost room). The Nuuvia server
    // accepts up to 32 peers per room; the default of 8 is too small for the
    // local Vértice VPN, so always request the explicit capacity.
    rendezvous.create = config.create;
    rendezvous.max_peers = Some(config.capacity);
    rendezvous.room_name = Some(config.network_id.clone());
    rendezvous.public = false;
    rendezvous.has_password = !config.secret.is_empty();
    rendezvous.name = hostname();
    if let Ok(bind) = socket.local_addr() {
        rendezvous.set_local_endpoints(bind);
    }
    let client = RendezvousClient::new(rendezvous).context("creating the relay client")?;

    send_phase(&events, &config.room, "searching").await;
    let response = client.announce(&socket).await.context("joining the room")?;

    let own_ip = mesh_ip(identity.public_key());
    let _ = events
        .send(json!({
            "type": "peers",
            "room": config.room,
            "ownIp": own_ip.to_string(),
            "peers": peer_list(&response.peers),
        }))
        .await;
    send_phase(&events, &config.room, "connecting").await;

    let server_addr = nuvia_core::rendezvous::resolve_udp(&server_udp)
        .await
        .context("resolving the relay")?;
    let tap = hub
        .register(config.network_id.clone(), own_ip)
        .await
        .context("preparing the TAP")?;

    let (status_tx, mut status_rx) = mpsc::channel::<TunnelStatus>(64);
    let status_events = events.clone();
    let status_room = config.room.clone();
    tokio::spawn(async move {
        while let Some(status) = status_rx.recv().await {
            let event = match status {
                TunnelStatus::Established => json!({
                    "type": "status",
                    "room": status_room,
                    "phase": "connected",
                    "relay": false,
                }),
                TunnelStatus::RelayEstablished => json!({
                    "type": "status",
                    "room": status_room,
                    "phase": "connected",
                    "relay": true,
                }),
                TunnelStatus::Peer { tag, direct } => json!({
                    "type": "peer",
                    "room": status_room,
                    "tag": hex::encode(tag),
                    "direct": direct,
                }),
                TunnelStatus::Ping { tag, ms } => json!({
                    "type": "ping",
                    "room": status_room,
                    "tag": hex::encode(tag),
                    "ms": ms,
                }),
            };
            let _ = status_events.send(event).await;
        }
    });

    let (peers_tx, mut peers_rx) = mpsc::channel::<Vec<PeerInfo>>(4);
    let peers_events = events.clone();
    let peers_room = config.room.clone();
    let peers_own_ip = own_ip.to_string();
    tokio::spawn(async move {
        while let Some(peers) = peers_rx.recv().await {
            let _ = peers_events
                .send(json!({
                    "type": "peers",
                    "room": peers_room,
                    "ownIp": peers_own_ip,
                    "peers": peer_list(&peers),
                }))
                .await;
        }
    });

    let group = GroupSession::new(&room.group_key(), peer_tag(identity.public_key()));
    let mesh = MeshConfig {
        bind_addr: socket.local_addr()?,
        server_addr,
        direct_peers: nuvia_core::rendezvous::peer_endpoints(&response.peers),
        room_id: *room.id(),
        token,
        status: Some(status_tx),
        peers: Some(peers_tx),
        firewall: config.firewall,
        firewall_updates: Some(config.firewall_updates),
    };

    run_mesh(mesh, socket, client, group, tap)
        .await
        .map_err(|error| anyhow!("{error}"))
}

async fn send_phase(events: &mpsc::Sender<Value>, room: &str, phase: &str) {
    let _ = events
        .send(json!({"type": "status", "room": room, "phase": phase}))
        .await;
}

fn peer_list(peers: &[PeerInfo]) -> Vec<Value> {
    peers
        .iter()
        .filter_map(|peer| {
            let bytes = hex::decode(peer.peer_id.trim()).ok()?;
            if bytes.len() != 32 {
                return None;
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            Some(json!({
                "name": peer.name.clone().unwrap_or_else(|| "peer".into()),
                "ip": mesh_ip(&key).to_string(),
                "tag": hex::encode(peer_tag(&key)),
            }))
        })
        .collect()
}

fn prepare_helper_client() {
    if std::env::var_os("NUVIA_HELPER_STATE").is_none() {
        #[cfg(target_os = "linux")]
        std::env::set_var("NUVIA_HELPER_STATE", "/etc/vertice/helper.json");

        #[cfg(windows)]
        {
            let base = std::env::var("ProgramData")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
            std::env::set_var(
                "NUVIA_HELPER_STATE",
                base.join("Vertice").join("helper.json"),
            );
        }

        #[cfg(not(any(target_os = "linux", windows)))]
        std::env::set_var(
            "NUVIA_HELPER_STATE",
            std::env::temp_dir().join("vertice-helper.json"),
        );
    }

    #[cfg(windows)]
    if std::env::var_os("NUVIA_HELPER_SERVICE").is_none() {
        std::env::set_var("NUVIA_HELPER_SERVICE", "vertice-helper");
    }
}

fn arg_value(name: &str) -> Option<String> {
    std::env::args().find_map(|arg| {
        arg.strip_prefix(name)
            .and_then(|value| value.strip_prefix('='))
            .map(str::to_string)
    })
}

fn default_identity_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/vertice/vpn/identity.toml")
}

fn hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// Keep the duration import used on platforms where the compiler sees the
// status loop optimized differently.
#[allow(dead_code)]
fn _keep_duration(_value: Duration) {}
