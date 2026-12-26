use crate::{
    DecoderMode, IngestError, IngestPacket, ListenerState, ReceiveActivityState, decode_packet,
};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListenerConfig {
    pub id: String,
    pub bind_ip: String,
    pub port: u16,
    pub reuse_addr: bool,
    pub decoder_mode: DecoderMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerStatusSnapshot {
    pub listener_id: String,
    pub state: ListenerState,
    pub activity: ReceiveActivityState,
    pub total_packets: u64,
    pub qso_packets: u64,
    pub telemetry_packets: u64,
    pub decode_errors: u64,
}

#[derive(Debug, Clone)]
pub struct ReceivedEvent {
    pub listener_id: String,
    pub raw_bytes: Vec<u8>,
    pub packet: IngestPacket,
    pub received_at_ms: i64,
}

pub struct ActiveListener {
    config: ListenerConfig,
    status_tx: watch::Sender<ListenerStatusSnapshot>,
    task: Option<JoinHandle<()>>,
    stop_tx: Option<watch::Sender<bool>>,
}

impl ActiveListener {
    /// 启动监听器；绑定成功返回活跃句柄
    pub async fn start(
        config: ListenerConfig,
        event_tx: mpsc::Sender<ReceivedEvent>,
    ) -> Result<(Self, watch::Receiver<ListenerStatusSnapshot>), IngestError> {
        if config.port == 0 {
            return Err(IngestError::InvalidPort(0));
        }
        let addr = format!("{}:{}", config.bind_ip, config.port);
        let socket = UdpSocket::bind(&addr)
            .await
            .map_err(|source| IngestError::BindFailed {
                addr: addr.clone(),
                source,
            })?;

        let initial = ListenerStatusSnapshot {
            listener_id: config.id.clone(),
            state: ListenerState::Listening { addr },
            activity: ReceiveActivityState::WaitingForData,
            total_packets: 0,
            qso_packets: 0,
            telemetry_packets: 0,
            decode_errors: 0,
        };
        let (status_tx, status_rx) = watch::channel(initial);
        let (stop_tx, stop_rx) = watch::channel(false);

        let task = spawn_recv_loop(
            config.id.clone(),
            config.decoder_mode,
            socket,
            event_tx,
            status_tx.clone(),
            stop_rx,
        );

        Ok((
            Self {
                config,
                status_tx,
                task: Some(task),
                stop_tx: Some(stop_tx),
            },
            status_rx,
        ))
    }

    /// 安全热重载：先绑定新端口，失败则保留旧 Socket 继续工作
    pub async fn reload(
        &mut self,
        new_config: ListenerConfig,
        event_tx: mpsc::Sender<ReceivedEvent>,
    ) -> Result<(), IngestError> {
        if new_config.port == 0 {
            return Err(IngestError::InvalidPort(0));
        }
        let addr = format!("{}:{}", new_config.bind_ip, new_config.port);
        let socket = match UdpSocket::bind(&addr).await {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                self.status_tx.send_modify(|s| {
                    s.state = ListenerState::PortInUse {
                        addr: addr.clone(),
                        reuse_addr: new_config.reuse_addr,
                    };
                });
                return Err(IngestError::BindFailed { addr, source: err });
            }
            Err(err) => {
                self.status_tx.send_modify(|s| {
                    s.state = ListenerState::BindFailed {
                        addr: addr.clone(),
                        reason: err.to_string(),
                    };
                });
                return Err(IngestError::BindFailed { addr, source: err });
            }
        };

        // 新端口绑定成功，再优雅停止旧任务
        self.stop_old_task().await;

        let (stop_tx, stop_rx) = watch::channel(false);
        self.status_tx.send_modify(|s| {
            s.state = ListenerState::Listening { addr };
            s.activity = ReceiveActivityState::WaitingForData;
        });

        let task = spawn_recv_loop(
            new_config.id.clone(),
            new_config.decoder_mode,
            socket,
            event_tx,
            self.status_tx.clone(),
            stop_rx,
        );

        self.config = new_config;
        self.stop_tx = Some(stop_tx);
        self.task = Some(task);
        Ok(())
    }

    pub async fn stop(&mut self) {
        self.stop_old_task().await;
        self.status_tx.send_modify(|s| {
            s.state = ListenerState::Stopped;
        });
    }

    async fn stop_old_task(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.task.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn spawn_recv_loop(
    listener_id: String,
    decoder_mode: DecoderMode,
    socket: UdpSocket,
    event_tx: mpsc::Sender<ReceivedEvent>,
    status_tx: watch::Sender<ListenerStatusSnapshot>,
    mut stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_535];
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                res = socket.recv_from(&mut buf) => {
                    match res {
                        Ok((n, _peer)) => {
                            let now_ms = current_time_ms();
                            let raw = buf[..n].to_vec();
                            match decode_packet(&raw, decoder_mode) {
                                Ok(packet) => {
                                    let is_qso = matches!(packet, IngestPacket::Qso { .. });
                                    status_tx.send_modify(|s| {
                                        s.total_packets += 1;
                                        if is_qso {
                                            s.qso_packets += 1;
                                        } else {
                                            s.telemetry_packets += 1;
                                        }
                                        s.activity = ReceiveActivityState::Receiving {
                                            last_packet_at_ms: now_ms,
                                        };
                                    });
                                    let event = ReceivedEvent {
                                        listener_id: listener_id.clone(),
                                        raw_bytes: raw,
                                        packet,
                                        received_at_ms: now_ms,
                                    };
                                    if event_tx.send(event).await.is_err() {
                                        debug!("ingest event channel closed for {listener_id}");
                                        break;
                                    }
                                }
                                Err(err) => {
                                    warn!("decode error on {listener_id}: {err}");
                                    status_tx.send_modify(|s| {
                                        s.total_packets += 1;
                                        s.decode_errors += 1;
                                        s.activity = ReceiveActivityState::DecodeWarning {
                                            last_packet_at_ms: now_ms,
                                            reason: err.to_string(),
                                        };
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            warn!("udp recv error on {listener_id}: {err}");
                        }
                    }
                }
            }
        }
    })
}

fn current_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
