pub mod listener;
pub mod n1mm;
pub mod wsjtx;

use ham_core::{QsoRecord, SyncEventType};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

pub use listener::{ActiveListener, ListenerConfig, ListenerStatusSnapshot, ReceivedEvent};
pub use n1mm::parse_n1mm_xml;
pub use wsjtx::{WSJTX_MAGIC, parse_wsjtx_udp};

#[derive(Debug, Error)]
pub enum IngestError {
    #[error("invalid port {0}, must be in 1..=65535")]
    InvalidPort(u16),
    #[error("udp bind failed on {addr}: {source}")]
    BindFailed {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("decode failed: {0}")]
    DecodeFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecoderMode {
    Auto,
    N1mmXml,
    WsjtxUdp,
    AdifUdp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerPreset {
    pub preset_id: &'static str,
    pub display_name: &'static str,
    pub default_bind: &'static str,
    pub default_port: u16,
    pub decoder: DecoderMode,
}

pub const BUILTIN_PRESETS: &[ListenerPreset] = &[
    ListenerPreset {
        preset_id: "n1mm",
        display_name: "N1MM Logger+",
        default_bind: "127.0.0.1",
        default_port: 12060,
        decoder: DecoderMode::N1mmXml,
    },
    ListenerPreset {
        preset_id: "jtdx",
        display_name: "JTDX / WSJT-X",
        default_bind: "127.0.0.1",
        default_port: 2237,
        decoder: DecoderMode::WsjtxUdp,
    },
    ListenerPreset {
        preset_id: "adif_udp",
        display_name: "ADIF UDP Broadcast",
        default_bind: "127.0.0.1",
        default_port: 2238,
        decoder: DecoderMode::AdifUdp,
    },
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListenerState {
    Stopped,
    Listening { addr: String },
    PortInUse { addr: String, reuse_addr: bool },
    BindFailed { addr: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiveActivityState {
    /// 已绑定端口，但尚未收到任何 UDP 报文（展示“等待数据”）
    WaitingForData,
    /// 已收到合法报文（含心跳/遥测或 QSO 包，展示绿点“接收正常”）
    Receiving { last_packet_at_ms: i64 },
    /// 收到数据但持续无法按当前解码器解析（展示黄点“格式不匹配”）
    DecodeWarning {
        last_packet_at_ms: i64,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IngestPacket {
    Telemetry {
        source_app: String,
        kind: String,
    },
    Qso {
        event_type: SyncEventType,
        record: QsoRecord,
    },
}

/// 统一协议嗅探与解码入口
pub fn decode_packet(raw: &[u8], mode: DecoderMode) -> Result<IngestPacket, IngestError> {
    match mode {
        DecoderMode::WsjtxUdp => parse_wsjtx_udp(raw),
        DecoderMode::N1mmXml => {
            let text = std::str::from_utf8(raw)
                .map_err(|_| IngestError::DecodeFailed("N1MM XML is not valid UTF-8".into()))?;
            parse_n1mm_xml(text)
        }
        DecoderMode::AdifUdp => {
            let text = std::str::from_utf8(raw)
                .map_err(|_| IngestError::DecodeFailed("ADIF UDP is not valid UTF-8".into()))?;
            let record = parse_adif_record(text, "adif_udp")?;
            Ok(IngestPacket::Qso {
                event_type: SyncEventType::Upsert,
                record,
            })
        }
        DecoderMode::Auto => {
            if raw.len() >= 4
                && u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) == WSJTX_MAGIC
            {
                return parse_wsjtx_udp(raw);
            }
            let text = std::str::from_utf8(raw)
                .map_err(|_| IngestError::DecodeFailed("unknown binary UDP payload".into()))?;
            let trimmed = text.trim_start();
            if trimmed.starts_with("<?xml")
                || trimmed.starts_with("<contact")
                || trimmed.starts_with("<RadioInfo")
                || trimmed.starts_with("<Spot")
                || trimmed.starts_with("<Lookup")
            {
                parse_n1mm_xml(text)
            } else {
                let record = parse_adif_record(text, "adif_udp")?;
                Ok(IngestPacket::Qso {
                    event_type: SyncEventType::Upsert,
                    record,
                })
            }
        }
    }
}

/// 最小 ADIF UDP 记录解析器（支持 <TAG:LEN>VALUE ... <EOR>）
pub fn parse_adif_record(input: &str, source_app: &str) -> Result<QsoRecord, IngestError> {
    let mut fields = BTreeMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(end_tag) = input[i..].find('>') else {
            break;
        };
        let tag_content = &input[i + 1..i + end_tag];
        i += end_tag + 1;

        let tag_upper = tag_content.trim().to_ascii_uppercase();
        if tag_upper == "EOR" {
            break;
        }
        if tag_upper == "EOH" {
            fields.clear();
            continue;
        }

        let mut parts = tag_upper.split(':');
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(len_str) = parts.next() else {
            continue;
        };
        let Ok(len) = len_str.parse::<usize>() else {
            continue;
        };
        if i + len > input.len() {
            return Err(IngestError::DecodeFailed(format!(
                "truncated ADIF field `{name}`"
            )));
        }
        let value = input[i..i + len].trim().to_string();
        i += len;
        fields.insert(name.to_string(), value);
    }

    let callsign = fields
        .remove("CALL")
        .ok_or_else(|| IngestError::DecodeFailed("missing CALL in ADIF".into()))?;
    let qso_date_utc = fields
        .remove("QSO_DATE")
        .ok_or_else(|| IngestError::DecodeFailed("missing QSO_DATE in ADIF".into()))?;
    let time_on_utc = fields
        .remove("TIME_ON")
        .ok_or_else(|| IngestError::DecodeFailed("missing TIME_ON in ADIF".into()))?;
    let band = fields
        .remove("BAND")
        .ok_or_else(|| IngestError::DecodeFailed("missing BAND in ADIF".into()))?;
    let mode = fields
        .remove("MODE")
        .ok_or_else(|| IngestError::DecodeFailed("missing MODE in ADIF".into()))?;

    let freq_mhz = fields.remove("FREQ").and_then(|v| v.parse::<f64>().ok());
    let tx_pwr = fields.remove("TX_PWR").and_then(|v| v.parse::<f64>().ok());

    Ok(QsoRecord {
        source_uid: fields.remove("APP_N1MM_ID"),
        station_callsign: fields.remove("STATION_CALLSIGN"),
        operator: fields.remove("OPERATOR"),
        my_gridsquare: fields.remove("MY_GRIDSQUARE"),
        callsign,
        qso_date_utc,
        time_on_utc,
        qso_date_off_utc: fields.remove("QSO_DATE_OFF"),
        time_off_utc: fields.remove("TIME_OFF"),
        band,
        freq_mhz,
        mode,
        submode: fields.remove("SUBMODE"),
        rst_sent: fields.remove("RST_SENT"),
        rst_rcvd: fields.remove("RST_RCVD"),
        tx_pwr,
        gridsquare: fields.remove("GRIDSQUARE"),
        contest_name: fields.remove("CONTEST_ID"),
        stx: fields.remove("STX"),
        srx: fields.remove("SRX"),
        comment: fields.remove("COMMENT"),
        extra_adif: fields,
        source_app: source_app.to_string(),
        raw_payload: Some(input.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;

    #[test]
    fn parses_basic_adif_udp_record() {
        let raw = "<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>081530<BAND:3>20M<MODE:3>FT8<RST_SENT:3>-10<RST_RCVD:3>-08<STATION_CALLSIGN:5>BG7ZA<EOR>";
        let qso = parse_adif_record(raw, "adif_udp").expect("should parse ADIF");
        assert_eq!(qso.callsign, "JA1ABC");
        assert_eq!(qso.band, "20M");
        assert_eq!(qso.mode, "FT8");
        assert_eq!(qso.station_callsign.as_deref(), Some("BG7ZA"));
    }

    #[tokio::test]
    async fn active_listener_receives_udp_and_updates_green_status() {
        // 先找一个本机空闲端口
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (tx, mut rx) = mpsc::channel(8);
        let (mut listener, mut status_rx) = ActiveListener::start(
            ListenerConfig {
                id: "n1mm-test".into(),
                bind_ip: "127.0.0.1".into(),
                port,
                reuse_addr: false,
                decoder_mode: DecoderMode::Auto,
            },
            tx,
        )
        .await
        .expect("listener should bind");

        assert_eq!(status_rx.borrow().activity, ReceiveActivityState::WaitingForData);

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let xml = b"<RadioInfo><StationName>MAIN</StationName></RadioInfo>";
        sender.send_to(xml, format!("127.0.0.1:{port}")).await.unwrap();

        let evt = rx.recv().await.expect("should receive telemetry event");
        assert!(matches!(evt.packet, IngestPacket::Telemetry { .. }));

        status_rx.changed().await.ok();
        let snap = status_rx.borrow().clone();
        assert!(matches!(snap.activity, ReceiveActivityState::Receiving { .. }));
        assert_eq!(snap.telemetry_packets, 1);

        listener.stop().await;
    }
}
