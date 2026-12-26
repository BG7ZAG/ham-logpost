pub mod listener;
pub mod n1mm;
pub mod wsjtx;

use ham_core::{QsoRecord, SyncEventType, digital_submode, normalize_band, normalize_mode};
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
        record: Box<QsoRecord>,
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
                record: Box::new(record),
            })
        }
        DecoderMode::Auto => {
            if raw.len() >= 4 && u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) == WSJTX_MAGIC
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
                || trimmed.starts_with("<lookupinfo")
                || trimmed.starts_with("<AppInfo")
                || trimmed.starts_with("<appinfo")
                || trimmed.starts_with("<dynamicresults")
            {
                parse_n1mm_xml(text)
            } else {
                let record = parse_adif_record(text, "adif_udp")?;
                Ok(IngestPacket::Qso {
                    event_type: SyncEventType::Upsert,
                    record: Box::new(record),
                })
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AdifFileParseResult {
    pub records: Vec<QsoRecord>,
    pub skipped: usize,
    pub first_error: Option<String>,
}

/// 解析包含多条记录的标准 ADIF (.adi / .adif) 历史日志文件
/// - 自动跳过 `<EOH>` 之前的文件头
/// - 按 `<EOR>` 切分多条通联，单条格式错误不会中断整份文件导入
pub fn parse_adif_file(input: &str, source_app: &str) -> AdifFileParseResult {
    let mut result = AdifFileParseResult::default();
    let mut fields = BTreeMap::new();
    let mut remaining = input;
    let mut record_start = input;

    loop {
        let record = match next_adif_item(&mut remaining) {
            Ok(Some(AdifItem::Field(name, value))) => {
                fields.insert(name, value.to_owned());
                continue;
            }
            Ok(Some(AdifItem::EndHeader)) => {
                fields.clear();
                record_start = remaining;
                continue;
            }
            Ok(Some(AdifItem::EndRecord)) if fields.is_empty() => {
                record_start = remaining;
                continue;
            }
            Ok(Some(AdifItem::EndRecord)) => {
                let raw_record = &record_start[..record_start.len() - remaining.len()];
                build_adif_record(std::mem::take(&mut fields), raw_record.trim(), source_app)
            }
            Ok(None) if fields.is_empty() => break,
            Ok(None) => {
                remaining = "";
                Err(IngestError::DecodeFailed("missing <EOR> in ADIF".into()))
            }
            Err(err) => {
                // A malformed length prevents scanning the rest of this record.
                remaining = remaining
                    .as_bytes()
                    .windows(5)
                    .position(|marker| marker.eq_ignore_ascii_case(b"<EOR>"))
                    .map_or("", |end| &remaining[end + 5..]);
                Err(err)
            }
        };
        fields.clear();
        record_start = remaining;
        match record {
            Ok(record) => result.records.push(record),
            Err(err) => {
                result.skipped += 1;
                result.first_error.get_or_insert_with(|| err.to_string());
            }
        }
    }

    result
}

enum AdifItem<'a> {
    Field(String, &'a str),
    EndHeader,
    EndRecord,
}

fn next_adif_item<'a>(input: &mut &'a str) -> Result<Option<AdifItem<'a>>, IngestError> {
    while let Some((_, tag_start)) = input.split_once('<') {
        let Some((tag, value_start)) = tag_start.split_once('>') else {
            *input = tag_start;
            return Err(IngestError::DecodeFailed("unterminated ADIF tag".into()));
        };
        *input = value_start;
        let tag = tag.trim();
        if tag.eq_ignore_ascii_case("EOH") {
            return Ok(Some(AdifItem::EndHeader));
        }
        if tag.eq_ignore_ascii_case("EOR") {
            return Ok(Some(AdifItem::EndRecord));
        }
        let mut parts = tag.split(':');
        let name = parts.next().unwrap_or_default().to_ascii_uppercase();
        let Some(length) = parts.next() else {
            continue;
        };
        let mut length = length.parse::<usize>().map_err(|_| {
            IngestError::DecodeFailed(format!("invalid ADIF field length for `{name}`"))
        })?;
        if length > value_start.len() {
            return Err(IngestError::DecodeFailed(format!(
                "truncated ADIF field `{name}`"
            )));
        }
        // Keep accepting legacy UTF-8 fields whose length ends inside a character.
        while !value_start.is_char_boundary(length) {
            length += 1;
        }
        let (value, rest) = value_start.split_at(length);
        *input = rest;
        return Ok(Some(AdifItem::Field(name, value.trim())));
    }
    Ok(None)
}

/// 最小 ADIF 记录解析器（支持 <TAG:LEN[:TYPE]>VALUE ... <EOR>）
pub fn parse_adif_record(input: &str, source_app: &str) -> Result<QsoRecord, IngestError> {
    let mut fields = BTreeMap::new();
    let mut remaining = input;
    while let Some(item) = next_adif_item(&mut remaining)? {
        match item {
            AdifItem::Field(name, value) => {
                fields.insert(name, value.to_owned());
            }
            AdifItem::EndHeader => fields.clear(),
            AdifItem::EndRecord => break,
        }
    }
    build_adif_record(fields, input, source_app)
}

fn build_adif_record(
    mut fields: BTreeMap<String, String>,
    input: &str,
    source_app: &str,
) -> Result<QsoRecord, IngestError> {
    let callsign = fields
        .remove("CALL")
        .map(|s| s.to_ascii_uppercase())
        .ok_or_else(|| IngestError::DecodeFailed("missing CALL in ADIF".into()))?;
    let qso_date_utc = fields
        .remove("QSO_DATE")
        .ok_or_else(|| IngestError::DecodeFailed("missing QSO_DATE in ADIF".into()))?;
    let raw_time = fields
        .remove("TIME_ON")
        .ok_or_else(|| IngestError::DecodeFailed("missing TIME_ON in ADIF".into()))?;
    let time_on_utc = if raw_time.len() == 4 {
        format!("{raw_time}00")
    } else {
        raw_time
    };

    let freq_mhz = fields.remove("FREQ").and_then(|v| v.parse::<f64>().ok());
    let band = match fields.remove("BAND") {
        Some(b) if !b.trim().is_empty() => normalize_band(&b),
        _ => freq_mhz
            .map(wsjtx::freq_mhz_to_band)
            .ok_or_else(|| IngestError::DecodeFailed("missing BAND and FREQ in ADIF".into()))?,
    };
    let mode = fields
        .remove("MODE")
        .map(|m| normalize_mode(&m))
        .ok_or_else(|| IngestError::DecodeFailed("missing MODE in ADIF".into()))?;
    let submode = fields.remove("SUBMODE");
    let (mode, submode) = match digital_submode(&mode, submode.as_deref()) {
        Some(alias) => ("MFSK".into(), Some(alias.into())),
        None => (mode, submode),
    };

    let tx_pwr = fields.remove("TX_PWR").and_then(|v| v.parse::<f64>().ok());

    Ok(QsoRecord {
        source_uid: fields.remove("APP_N1MM_ID").filter(|id| !id.is_empty()),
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
        submode,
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

    #[test]
    fn parses_multi_record_adif_file_with_header_and_freq_fallback() {
        let file = r#"ADIF Export from WSJT-X
<ADIF_VER:5>3.1.4<EOH>
<call:6>ja1abc<qso_date:8>20261218<time_on:4>0815<freq:6>14.074<mode:3>FT8<eor>
<call:6>BH1XYZ<qso_date:8>20261219<time_on:6>123045<band:3>40m<mode:3>usb<sat_name:4>AO-7<eor>
<qso_date:8>20261219<eor>
"#;
        let parsed = parse_adif_file(file, "adif_import");
        assert_eq!(parsed.records.len(), 2);
        assert_eq!(parsed.skipped, 1);
        assert_eq!(parsed.records[0].callsign, "JA1ABC");
        assert_eq!(parsed.records[0].time_on_utc, "081500");
        assert_eq!(parsed.records[0].band, "20M");
        assert_eq!(parsed.records[1].mode, "SSB");
        assert_eq!(
            parsed.records[1]
                .extra_adif
                .get("SAT_NAME")
                .map(String::as_str),
            Some("AO-7")
        );
    }

    #[test]
    fn parses_adif_markers_inside_field_values() {
        let file = concat!(
            "<ADIF_VER:5>3.1.4<EOH>",
            "<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>081530<BAND:3>20M<MODE:3>FT8",
            "<COMMENT:13>A<EOR><EOH> B<EOR>",
            "<CALL:6>BH1XYZ<QSO_DATE:8>20261219<TIME_ON:6>123045<BAND:3>40M<MODE:3>FT8<EOR>",
        );
        let result = parse_adif_file(file, "adif_import");
        assert_eq!(result.skipped, 0);
        assert_eq!(result.records.len(), 2);
        assert_eq!(result.records[0].comment.as_deref(), Some("A<EOR><EOH> B"));
        assert_eq!(result.records[1].callsign, "BH1XYZ");
    }

    #[test]
    fn rejects_oversized_adif_field_and_continues_file_import() {
        let malformed = format!("<COMMENT:{}>bad<EOR>", usize::MAX);
        assert!(parse_adif_record(&malformed, "adif_udp").is_err());

        let input = format!(
            "{malformed}<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>081530<BAND:3>20M<MODE:3>FT8<EOR>"
        );
        let result = parse_adif_file(&input, "adif_import");
        assert_eq!(result.skipped, 1);
        assert_eq!(result.records.len(), 1);
        assert_eq!(result.records[0].callsign, "JA1ABC");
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

        assert_eq!(
            status_rx.borrow().activity,
            ReceiveActivityState::WaitingForData
        );

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let xml = b"<RadioInfo><StationName>MAIN</StationName></RadioInfo>";
        sender
            .send_to(xml, format!("127.0.0.1:{port}"))
            .await
            .unwrap();

        let evt = rx.recv().await.expect("should receive telemetry event");
        assert!(matches!(evt.packet, IngestPacket::Telemetry { .. }));

        status_rx.changed().await.ok();
        let snap = status_rx.borrow().clone();
        assert!(matches!(
            snap.activity,
            ReceiveActivityState::Receiving { .. }
        ));
        assert_eq!(snap.telemetry_packets, 1);

        listener.stop().await;
    }
}
