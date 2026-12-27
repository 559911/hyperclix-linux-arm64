//! LAN (and Wi-Fi Direct) KCP link.
use super::link::{BoxFuture, Link, LinkId, LinkKind, MEDIUM_LAN};
use crate::Result;
use crate::transport::kcp::Kcp;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::net::UdpSocket;

/// Socket handles for one UDP/KCP peer.
pub struct PhysicalIo {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
}

struct KcpState {
    kcp: Kcp,
    started: Instant,
}

pub struct LanLink {
    id: LinkId,
    kind: LinkKind,
    medium: u64,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    recv_buf: Vec<u8>,
    closed: AtomicBool,
    last_received: Mutex<Instant>,
    pending: Mutex<VecDeque<Vec<u8>>>,
    /// Datagrams already consumed by the inbound listener before this link existed.
    pending_in: Vec<Vec<u8>>,
    /// Channel-fed datagrams for shared inbound listener sockets.
    inbound_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
    state: tokio::sync::Mutex<KcpState>,
}

impl LanLink {
    pub fn new(io: PhysicalIo) -> Result<Self> {
        Self::with_medium(io, LinkKind::Lan, MEDIUM_LAN)
    }

    /// Explicit medium tag for upgraded links (e.g. LAN 0x80/0x100, P2P 0x20).
    pub fn with_medium(io: PhysicalIo, kind: LinkKind, medium: u64) -> Result<Self> {
        Ok(Self {
            id: LinkId::new(kind, io.peer.to_string()),
            kind,
            medium,
            socket: io.socket,
            peer: io.peer,
            recv_buf: vec![0; 65535],
            closed: AtomicBool::new(false),
            last_received: Mutex::new(Instant::now()),
            pending: Mutex::new(VecDeque::new()),
            pending_in: Vec::new(),
            inbound_rx: None,
            state: tokio::sync::Mutex::new(KcpState {
                kcp: Kcp::new()?,
                started: Instant::now(),
            }),
        })
    }

    /// Inbound LAN link fed by a per-peer datagram channel owned by a shared
    /// listener dispatcher (supports multiple concurrent inbound sessions).
    pub fn inbound_channel(
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    ) -> Result<Self> {
        let mut link = Self::with_medium(
            PhysicalIo {
                socket,
                peer,
            },
            LinkKind::Lan,
            MEDIUM_LAN,
        )?;
        link.inbound_rx = Some(rx);
        Ok(link)
    }
}

impl Link for LanLink {
    fn id(&self) -> LinkId {
        self.id.clone()
    }
    fn kind(&self) -> LinkKind {
        self.kind
    }
    fn medium(&self) -> u64 {
        self.medium
    }
    fn is_active(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    fn last_received(&self) -> Option<Instant> {
        Some(*self.last_received.lock().unwrap())
    }
    fn queue(&self, message: &[u8]) -> Result<()> {
        anyhow::ensure!(
            !self.closed.load(Ordering::Acquire),
            "physical link has been retired"
        );
        self.pending.lock().unwrap().push_back(message.to_vec());
        Ok(())
    }
    fn flush(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            let output = {
                let mut state = self.state.lock().await;
                for message in self.pending.lock().unwrap().drain(..) {
                    state.kcp.send(&message)?;
                }
                let elapsed = state.started.elapsed().as_millis() as u32;
                state.kcp.update(elapsed);
                state.kcp.output()
            };
            for packet in output {
                self.socket.send_to(&packet, self.peer).await?;
            }
            Ok(())
        })
    }
    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move {
            loop {
                if let Some(message) = self.state.lock().await.kcp.receive()? {
                    *self.last_received.lock().unwrap() = Instant::now();
                    return Ok(message);
                }
                if !self.pending_in.is_empty() {
                    let packets = std::mem::take(&mut self.pending_in);
                    let mut state = self.state.lock().await;
                    for packet in packets {
                        if let Err(err) = state.kcp.input(&packet) {
                            tracing::warn!(target: "transport", "ignoring invalid KCP datagram: {err:#}");
                        }
                    }
                    continue;
                }
                if let Some(rx) = self.inbound_rx.as_mut() {
                    let packet = rx
                        .recv()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("inbound LAN channel closed"))?;
                    if let Err(err) = self.state.lock().await.kcp.input(&packet) {
                        tracing::warn!(target: "transport", "ignoring invalid KCP datagram: {err:#}");
                    }
                    continue;
                }
                let (count, source) = self.socket.recv_from(&mut self.recv_buf).await?;
                if source != self.peer {
                    continue;
                }
                if let Err(err) = self.state.lock().await.kcp.input(&self.recv_buf[..count]) {
                    tracing::warn!(target: "transport", "ignoring invalid KCP datagram: {err:#}");
                }
            }
        })
    }
    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Release);
            Ok(())
        })
    }
}

impl Drop for LanLink {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}
