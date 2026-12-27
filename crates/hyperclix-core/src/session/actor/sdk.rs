//! KCP SDK media channels and CAST readiness reporting.
use super::super::{Channel, ChannelEvent, ChannelInner, MediaCommand, MediaEvent};
use super::{LogicalConnection, PhysicalActor, UpgradeState};
use crate::{
    Result,
    common::aes_decrypt,
    protocol::messages::media::{self, MAGIC, MediaPacket},
    transport::kcp::Kcp,
};
use anyhow::ensure;
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{broadcast, mpsc},
};

impl PhysicalActor {
    pub(super) fn media_event(&mut self, event: MediaEvent) {
        match event {
            MediaEvent::Ready { full, channel } => {
                if self
                    .upgrade
                    .as_ref()
                    .is_some_and(|upgrade| upgrade.full == full)
                {
                    let upgrade = self.upgrade.take().unwrap();
                    if let Some(c) = self.connections.get_mut(&full) {
                        c.upgrade = UpgradeState::None;
                    }
                    self.phase(&format!("P2P CAST SDK ready full={full}"));
                    let _ = upgrade.reply.send(Ok(()));
                }
                if channel.service() == crate::protocol::service::CLIPBOARD_LOCAL
                    && !self.clipboard_active
                {
                    tokio::spawn(async move {
                        let _ = channel.close().await;
                    });
                    return;
                }
                if let Some(c) = self.connections.get_mut(&full) {
                    if c.closing || channel.is_closed() {
                        return;
                    }
                    c.sdk_ready = true;
                    c.pending_peer_port = None;
                    c.next_peer_port_retry = None;
                    c.channel = Some(channel.clone());
                    if let Some(reply) = c.reply.take() {
                        if let Err(Ok(channel)) = reply.send(Ok(channel)) {
                            // The caller timed out or cancelled while the SDK
                            // was opening. Release its late result normally.
                            tokio::spawn(async move {
                                let _ = channel.close().await;
                            });
                        }
                    } else {
                        let service = c.service.clone();
                        let mut unclaimed = Some(channel);
                        if let Some(waiters) = self.waiters.get_mut(&service) {
                            while let Some(waiter) = waiters.pop_front() {
                                let channel = unclaimed.take().unwrap();
                                match waiter.send(Ok(channel)) {
                                    Ok(()) => break,
                                    Err(Ok(channel)) => unclaimed = Some(channel),
                                    Err(Err(_)) => unreachable!(),
                                }
                            }
                        }
                        if let Some(channel) = unclaimed {
                            self.accepted.entry(service).or_default().push_back(channel);
                        }
                    }
                }
            }
            MediaEvent::Failed { full, reason } => {
                if self
                    .connections
                    .get(&full)
                    .is_some_and(|c| c.upgrade.is_client())
                {
                    self.fail_upgrade(full, reason.clone());
                }
                if let Some(c) = self.connections.get_mut(&full) {
                    c.next_peer_port_retry = None;
                    if let Some(reply) = c.reply.take() {
                        let _ = reply.send(Err(anyhow::anyhow!(reason.clone())));
                    }
                    if let Some(channel) = &c.channel {
                        channel.notify_closed(reason.clone());
                    }
                }
                self.phase(&format!("SDK channel ended: full={full} {reason}"));
            }
        }
    }
    pub(super) fn spawn_media(
        &self,
        c: &LogicalConnection,
        socket: UdpSocket,
        peer: Option<SocketAddr>,
        sdk_id: u32,
        server: bool,
    ) -> Result<Channel> {
        let (local_ip, peer_ip) = self.route_for(c.physical);
        let link_kind = self.link_kind_for(c.physical);
        let bind_iface = self.bind_iface_for(c.physical);
        let (commands, receiver) = mpsc::channel(64);
        let (events, initial) = broadcast::channel(256);
        let channel = Channel {
            inner: Arc::new(ChannelInner {
                id: c.sdk_id,
                service: c.service.clone(),
                link_kind,
                local_ip,
                peer_ip,
                bind_iface,
                commands,
                control: self.session.inner.commands.clone(),
                events,
                initial: Mutex::new(Some(initial)),
                closed: AtomicBool::new(false),
            }),
            lease: None,
        };
        let actor = MediaActor {
            socket,
            kcp: Kcp::new()?,
            key: c.trans_key.clone(),
            peer,
            peer_ip,
            sdk_id,
            server,
            channel: channel.clone(),
            commands: receiver,
            report: self.media_sender.clone(),
            full: c.full,
            associated: false,
            pending_ready: None,
            fragments: BTreeMap::new(),
            fragments_at: Instant::now(),
            started: Instant::now(),
        };
        tokio::spawn(async move {
            let full = actor.full;
            let report = actor.report.clone();
            let channel = actor.channel.clone();
            if let Err(error) = actor.run().await {
                let reason = error.to_string();
                channel.notify_closed(reason.clone());
                let _ = report.send(MediaEvent::Failed { full, reason }).await;
            }
        });
        Ok(channel)
    }
}

/// Wait for the phone to ACK `server_info` (sn=0) plus a short settle window
/// before sending encrypted sn=1, avoiding a startup race that can drop the
/// first application handshake frame.
struct ServerReadyGate {
    ack_deadline: Instant,
    settle_until: Option<Instant>,
}

struct MediaActor {
    socket: UdpSocket,
    kcp: Kcp,
    key: Vec<u8>,
    peer: Option<SocketAddr>,
    peer_ip: Ipv4Addr,
    sdk_id: u32,
    server: bool,
    channel: Channel,
    commands: mpsc::Receiver<MediaCommand>,
    report: mpsc::Sender<MediaEvent>,
    full: u32,
    associated: bool,
    pending_ready: Option<ServerReadyGate>,
    fragments: BTreeMap<u16, Vec<u8>>,
    fragments_at: Instant,
    started: Instant,
}

/// Bounds on SDK fragment reassembly: a malformed/h malicious packet declares
/// `count` and `index` in plaintext, so both the entry count and buffered bytes
/// must be capped to prevent unbounded memory growth on a single media channel.
const MAX_SDK_FRAGMENTS: usize = 4096;
const MAX_SDK_REASSEMBLY_BYTES: usize = 64 * 1024 * 1024;
const MAX_SDK_FRAGMENT_AGE: Duration = Duration::from_secs(5);
impl MediaActor {
    fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        media::encrypt(&self.key, plain)
    }
    async fn flush(&mut self) -> Result<()> {
        self.kcp.update(self.started.elapsed().as_millis() as u32);
        for packet in self.kcp.output() {
            if let Some(peer) = self.peer {
                self.socket.send_to(&packet, peer).await?;
            }
        }
        Ok(())
    }
    async fn flush_now(&mut self) -> Result<()> {
        self.kcp.update(self.started.elapsed().as_millis() as u32);
        self.kcp.flush();
        for packet in self.kcp.output() {
            if let Some(peer) = self.peer {
                self.socket.send_to(&packet, peer).await?;
            }
        }
        Ok(())
    }
    async fn mark_ready(&mut self) -> Result<()> {
        self.pending_ready = None;
        if !self.associated {
            self.associated = true;
            self.report
                .send(MediaEvent::Ready {
                    full: self.full,
                    channel: self.channel.clone(),
                })
                .await?;
        }
        Ok(())
    }
    async fn run(mut self) -> Result<()> {
        if !self.server {
            self.kcp.send(&media::association(self.sdk_id)?)?;
        }
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        heartbeat.tick().await;
        let mut buffer = vec![0; 65535];
        loop {
            tokio::select! {
                _=tick.tick()=>{},
                _=heartbeat.tick()=>{if self.associated&&self.channel.service()=="com.xiaomi.mirror:cast"{self.kcp.send(&self.encrypt(&media::application_data(&[0,0,0,0,0]))?)?;}},
                packet=self.socket.recv_from(&mut buffer)=>{let(n,source)=packet?;if source.ip()!=std::net::IpAddr::V4(self.peer_ip)||self.peer.is_some_and(|p|p!=source){tracing::debug!(target:"session","[session] ignored SDK packet full={} from {source} (expected peer={}, bound={:?}, len={})",self.full,self.peer_ip,self.peer,n);continue;}self.peer=Some(source);if let Err(err)=self.kcp.input(&buffer[..n]){tracing::warn!(target:"session","[session] ignoring invalid SDK KCP datagram full={}: {err:#}",self.full);}},
                command=self.commands.recv()=>{match command{
                    Some(MediaCommand::Send(data,reply))=>{
                        let result=self.encrypt(&data).and_then(|packet|self.kcp.send(&packet));
                        let ok=result.is_ok();
                        let _=reply.send(result);
                        // Low-latency path for touch/mouse/key input: flush the KCP
                        // segment immediately instead of waiting up to one 10ms tick.
                        if ok && let Err(err)=self.flush_now().await {return Err(err);}
                    },
                    Some(MediaCommand::Stop)|None=>{self.flush_now().await?;self.channel.notify_closed("service closed".into());return Ok(());}
                }}
            }
            while let Some(packet) = self.kcp.receive()? {
                let clear = if packet.starts_with(&MAGIC) {
                    packet
                } else {
                    let fragment = match media::fragment(&packet) {
                        Ok(Some(f)) => f,
                        Ok(None) => unreachable!("non-MAGIC packet always yields a fragment"),
                        Err(err) => {
                            tracing::warn!(target: "session", "[session] invalid SDK fragment header: {err:#}");
                            continue;
                        }
                    };
                    if fragment.count == 0
                        || fragment.index >= fragment.count
                        || fragment.count as usize > MAX_SDK_FRAGMENTS
                    {
                        tracing::warn!(
                            target: "session",
                            "[session] dropping out-of-range SDK fragment index={} count={}",
                            fragment.index,
                            fragment.count
                        );
                        continue;
                    }
                    let piece = match aes_decrypt(&self.key, fragment.ciphertext) {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(target: "session", "[session] SDK fragment decrypt failed: {err:#}");
                            continue;
                        }
                    };
                    // Discard stale partial reassemblies (e.g. a dropped fragment
                    // from an older frame) so abandoned sequences cannot linger.
                    if fragment.index == 0
                        || self.fragments_at.elapsed() > MAX_SDK_FRAGMENT_AGE
                    {
                        self.fragments.clear();
                    }
                    self.fragments_at = Instant::now();
                    let buffered_bytes: usize = self.fragments.values().map(Vec::len).sum();
                    if buffered_bytes + piece.len() > MAX_SDK_REASSEMBLY_BYTES {
                        tracing::warn!(target: "session", "[session] dropping SDK fragment: reassembly byte limit exceeded");
                        self.fragments.clear();
                        continue;
                    }
                    self.fragments.insert(fragment.index, piece);
                    if self.fragments.len() != fragment.count as usize {
                        continue;
                    }
                    let mut out = Vec::new();
                    let mut complete = true;
                    for index in 0..fragment.count {
                        match self.fragments.remove(&index) {
                            Some(piece) => out.extend(piece),
                            None => {
                                tracing::warn!(target: "session", "[session] missing SDK fragment {index}/{}", fragment.count);
                                complete = false;
                                break;
                            }
                        }
                    }
                    if !complete {
                        self.fragments.clear();
                        continue;
                    }
                    out
                };
                let packet = MediaPacket::decode(&clear)?;
                if packet.kind == 0 || packet.kind == 4 {
                    ensure!(
                        packet.id() == self.sdk_id,
                        "SDK associated channel ID mismatch"
                    );
                    if self.server {
                        self.kcp.send(&media::server_info(self.sdk_id))?;
                        self.flush_now().await?;
                        if !self.associated && self.pending_ready.is_none() {
                            self.pending_ready = Some(ServerReadyGate {
                                ack_deadline: Instant::now() + Duration::from_millis(300),
                                settle_until: None,
                            });
                        }
                    } else {
                        self.mark_ready().await?;
                    }
                } else if packet.kind == 1 {
                    if self.pending_ready.is_some() {
                        self.mark_ready().await?;
                    }
                    if let Some(data) = packet.value(0) {
                        let _ = self
                            .channel
                            .inner
                            .events
                            .send(ChannelEvent::Data(data.to_vec()));
                    }
                } else if packet.kind == 2 || packet.kind == 3 {
                    if self.pending_ready.is_some() {
                        self.mark_ready().await?;
                    }
                    let _ = self.channel.inner.events.send(ChannelEvent::Data(clear));
                }
            }
            self.flush().await?;
            if let Some(gate) = &mut self.pending_ready {
                let now = Instant::now();
                if gate.settle_until.is_none()
                    && (self.kcp.wait_snd() == 0 || now >= gate.ack_deadline)
                {
                    gate.settle_until = Some(now + Duration::from_millis(100));
                }
                if gate.settle_until.is_some_and(|until| now >= until) {
                    self.mark_ready().await?;
                }
            }
        }
    }
}
