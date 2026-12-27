//! Inbound Lyra LAN listener + mDNS advertisement.
//!
//! The upstream client only dials out; remote PC Manager peers (Windows) need
//! mDNS discovery and an inbound KCP endpoint to send files/clipboard to us.
//! A single UDP port is advertised and a dispatcher demultiplexes datagrams
//! by source address into concurrent passive sessions.

use crate::state::HyperClixDaemon;
use hyperclix_core::{
    ConnectOptions, Session, SessionEvent, discovery,
    discovery::{DeviceEndpoint, LAN_INBOUND_PORT, MdnsAdvertiser},
};
use hyperclix_ipc::SessionSummary;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, broadcast, mpsc, watch},
};

const KCP_CONV_LE: [u8; 4] = [0x78, 0x56, 0x34, 0x12];
type PeerSenders = Arc<Mutex<HashMap<SocketAddr, (u64, mpsc::UnboundedSender<Vec<u8>>)>>>;
/// Upper bound on concurrent passive LAN peers: prevents spoofed-source UDP
/// floods from spawning unbounded accept tasks / senders.
const MAX_PASSIVE_PEERS: usize = 32;

pub(crate) fn spawn(daemon: HyperClixDaemon) {
    tokio::spawn(async move {
        loop {
            let (account, settings) = {
                let st = daemon.state.lock().await;
                (st.account.clone(), st.settings.clone())
            };
            let Some(account) = account else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let preferred_ip = settings
                .preferred_lan_ip
                .trim()
                .parse::<Ipv4Addr>()
                .ok();
            let interfaces = discovery::interfaces().unwrap_or_default();
            let chosen = preferred_ip
                .and_then(|ip| interfaces.iter().find(|i| i.address == ip))
                .or_else(|| interfaces.iter().find(|i| !i.name.starts_with("hcp2p")))
                .or_else(|| interfaces.first())
                .cloned();
            let Some(iface) = chosen else {
                tracing::warn!("[inbound] no usable LAN interface for mDNS advertisement/listener");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            let local_ip = iface.address;
            let mac = std::fs::read_to_string(format!("/sys/class/net/{}/address", iface.name))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "02:00:00:00:00:00".to_string());

            let advertiser = match MdnsAdvertiser::start(
                local_ip,
                &account.short_id(),
                &settings.device_name,
                LAN_INBOUND_PORT,
                &mac,
            ) {
                Ok(adv) => Some(adv),
                Err(err) => {
                    tracing::warn!("[inbound] mDNS advertisement failed: {err:#}");
                    None
                }
            };

            let result = tokio::select! {
                res = run_listener(daemon.clone(), local_ip) => res,
                _ = async {
                    if let Some(adv) = advertiser.as_ref() {
                        let mut tick = tokio::time::interval(Duration::from_secs(5));
                        tick.tick().await;
                        let mut last_announce = std::time::Instant::now();
                        loop {
                            tick.tick().await;
                            // Account switching (other_pc <-> pc) changes short_id
                            // and advertised device_type; keep mDNS in sync.
                            let current = {
                                let st = daemon.state.lock().await;
                                st.account.as_ref().map(|a| (a.short_id(), st.settings.device_name.clone()))
                            };
                            if let Some((short_id, name)) = current {
                                let changed = adv.identity_differs(&short_id, &name);
                                adv.update_identity(&short_id, &name);
                                // 12s re-announce (TTL 120s) keeps nearby-device lists
                                // fresh on Windows/phone without meaningful multicast load.
                                if changed || last_announce.elapsed() >= Duration::from_secs(12) {
                                    adv.reannounce();
                                    last_announce = std::time::Instant::now();
                                }
                            }
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => unreachable!("reannounce loop never returns"),
            };
            if let Some(adv) = advertiser {
                adv.shutdown();
            }
            if let Err(err) = result {
                tracing::warn!("[inbound] LAN listener stopped ({err:#}); restarting");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}

async fn run_listener(daemon: HyperClixDaemon, default_local_ip: Ipv4Addr) -> anyhow::Result<()> {
    let socket = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, LAN_INBOUND_PORT)).await?);
    tracing::info!(
        "[inbound] listening on UDP 0.0.0.0:{LAN_INBOUND_PORT} (local_ip={default_local_ip})"
    );
    let peers: PeerSenders = Arc::new(Mutex::new(HashMap::new()));
    let mut next_peer_token: u64 = 1;
    let mut buf = vec![0u8; 65535];
    loop {
        let (n, src) = socket.recv_from(&mut buf).await?;
        let IpAddr::V4(peer_ip) = src.ip() else {
            continue;
        };
        if peer_ip.is_loopback() || peer_ip.is_unspecified() || n < 24 {
            continue;
        }
        let packet = &buf[..n];
        {
            let mut map = peers.lock().await;
            if let Some((_, tx)) = map.get(&src) {
                if tx.send(packet.to_vec()).is_ok() {
                    continue;
                }
                // The peer task exited and its receiver is gone; drop the dead
                // entry so this src can establish a fresh passive session.
                map.remove(&src);
            }
        }
        if packet[..4] != KCP_CONV_LE {
            tracing::debug!(
                "[inbound] ignoring non-KCP datagram from {src} (len={n}, head={:02x?})",
                &packet[..packet.len().min(8)]
            );
            continue;
        }
        let token = next_peer_token;
        next_peer_token = next_peer_token.wrapping_add(1);
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let _ = tx.send(packet.to_vec());
        {
            let mut map = peers.lock().await;
            if map.len() >= MAX_PASSIVE_PEERS {
                tracing::debug!("[inbound] passive peer limit reached; ignoring {src}");
                continue;
            }
            map.insert(src, (token, tx));
        }
        tracing::info!("[inbound] new KCP peer {src} on port {LAN_INBOUND_PORT}; accepting passive Lyra session");
        let daemon = daemon.clone();
        let socket = socket.clone();
        let peers = peers.clone();
        tokio::spawn(async move {
            accept_peer(daemon, socket, peers, src, default_local_ip, token, rx).await;
        });
    }
}

async fn accept_peer(
    daemon: HyperClixDaemon,
    socket: Arc<UdpSocket>,
    peers: PeerSenders,
    src: SocketAddr,
    default_local_ip: Ipv4Addr,
    token: u64,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let IpAddr::V4(peer_ip) = src.ip() else {
        return;
    };
    let result = async {
        let (account, settings) = {
            let st = daemon.state.lock().await;
            (st.account.clone(), st.settings.clone())
        };
        let Some(account) = account else {
            anyhow::bail!("no active account");
        };
        let local_ip = discovery::find_local_ip_in_subnet(peer_ip, Some(default_local_ip))
            .ok()
            .flatten()
            .unwrap_or(default_local_ip);
        let endpoint = DeviceEndpoint {
            local_ip,
            ip: peer_ip,
            port: src.port(),
            name: String::new(),
            device_type: 0,
            instance: String::new(),
        };
        let mut options = ConnectOptions {
            device_name: settings.device_name.clone(),
            ..Default::default()
        };
        options.timeout = Duration::from_secs(20);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let session = Session::accept_lan(&account, endpoint, options, socket.clone(), rx, cancel_rx).await?;
        let device_id = session.peer_device_id();
        let mut events = session.events();
        if let Err(err) = daemon.finalize_inbound_session(session.clone()).await {
            let _ = session.close().await;
            return Err(err.context("attach inbound session"));
        }
        tracing::info!("[inbound] session {device_id} from {src} active");
        loop {
            match events.recv().await {
                Ok(SessionEvent::Disconnected(_)) | Err(broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
        tracing::info!("[inbound] session {device_id} from {src} closed");
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(err) = result {
        tracing::warn!("[inbound] passive session from {src} ended: {err:#}");
    }
    // Only remove our own entry: a replacement session for the same src may
    // already have inserted a new sender before this task exits.
    let mut map = peers.lock().await;
    if map.get(&src).is_some_and(|(t, _)| *t == token) {
        map.remove(&src);
    }
}

impl HyperClixDaemon {
    pub(crate) async fn finalize_inbound_session(&self, session: Session) -> anyhow::Result<SessionSummary> {
        let (local_name, auto_relay, auto_clipboard, auto_calling) = {
            let st = self.state.lock().await;
            (
                st.settings.device_name.clone(),
                st.settings.auto_enable_relay,
                st.settings.auto_enable_clipboard,
                st.settings.auto_enable_calling,
            )
        };
        let supports_calling = session.peer_supports_calling();
        let session_is_pc = session.peer_is_pc();
        let summary = self
            .attach_session(session, local_name, None, None, None, None)
            .await?;
        let device_id = summary.device_id.clone();
        if auto_relay
            && !session_is_pc
            && let Err(err) = self.apply_relay_enabled(&device_id, true).await
        {
            tracing::warn!("[inbound] auto-enable relay ({device_id}) failed: {err:#}");
        }
        if auto_clipboard
            && let Err(err) = self.apply_clipboard_enabled(&device_id, true).await
        {
            tracing::warn!("[inbound] auto-enable clipboard ({device_id}) failed: {err:#}");
        }
        if auto_calling
            && supports_calling
            && let Err(err) = self.apply_calling_enabled(&device_id, true).await
        {
            tracing::warn!("[inbound] auto-enable calling ({device_id}) failed: {err:#}");
        }
        let latest = self
            .state
            .lock()
            .await
            .sessions
            .get(&device_id)
            .and_then(|a| a.summary())
            .unwrap_or(summary);
        Ok(latest)
    }
}
