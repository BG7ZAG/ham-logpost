use ham_core::frame_payload_hash;
use ham_ingest::{ActiveListener, DecoderMode, IngestPacket, ListenerConfig};
use ham_plugin_host::{PluginRegistry, WebhookPlugin};
use ham_storage::Storage;
use ham_sync_engine::dispatch_plugin_once;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    time::timeout,
};

fn text(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(&(value.len() as u32).to_be_bytes());
    buf.extend_from_slice(value.as_bytes());
}
fn packet(id: &str, schema: u32, kind: u32) -> Vec<u8> {
    let mut buf = vec![];
    for n in [0xadbccbda, schema, kind] {
        buf.extend_from_slice(&n.to_be_bytes());
    }
    text(&mut buf, id);
    buf
}
fn datetime(buf: &mut Vec<u8>, ms: u32) {
    buf.extend_from_slice(&2_440_588i64.to_be_bytes());
    buf.extend_from_slice(&ms.to_be_bytes());
    buf.push(1);
}
fn type5(id: &str, schema: u32, mode: &str) -> Vec<u8> {
    let mut buf = packet(id, schema, 5);
    datetime(&mut buf, 3_660_000);
    text(&mut buf, "JA1ABC");
    text(&mut buf, "PM95");
    buf.extend_from_slice(&14_074_000u64.to_be_bytes());
    for field in [mode, "-10", "-08", "25", "test", ""] {
        text(&mut buf, field);
    }
    datetime(&mut buf, 3_600_000);
    for field in ["BG7XXX", "BG7XXX", "OL50"] {
        text(&mut buf, field);
    }
    buf
}
fn type12(id: &str, schema: u32, adif: &str) -> Vec<u8> {
    let mut buf = packet(id, schema, 12);
    text(&mut buf, adif);
    buf
}
const BASE: &str = "<CALL:6>JA1ABC<QSO_DATE:8>19700101<TIME_ON:6>010000<BAND:3>20M<FREQ:6>14.074<STATION_CALLSIGN:6>BG7XXX";

async fn ingest(mode: DecoderMode, frames: Vec<Vec<u8>>) -> Storage {
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let (tx, mut rx) = mpsc::channel(8);
    let (_listener, _) = ActiveListener::start(
        ListenerConfig {
            id: "doc-test".into(),
            bind_ip: "127.0.0.1".into(),
            port: addr.port(),
            reuse_addr: false,
            decoder_mode: mode,
        },
        tx,
    )
    .await
    .unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut db = Storage::open_in_memory().unwrap();
    db.upsert_plugin_config("webhook-builtin", "test", true, true, 1)
        .unwrap();
    for (index, frame) in frames.into_iter().enumerate() {
        sender.send_to(&frame, addr).await.unwrap();
        let event = timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.raw_bytes, frame);
        if let IngestPacket::Qso { event_type, record } = event.packet {
            let hash = frame_payload_hash(&event.listener_id, &event.raw_bytes);
            db.ingest_qso_with_frame_dedup(
                &hash,
                &event.listener_id,
                &record,
                event_type,
                10 + index as i64,
                10_000,
            )
            .unwrap();
        }
    }
    db
}

async fn webhook_sink(test_retry: bool) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let creds = json!({"url":format!("http://{}/logs",server.local_addr().unwrap())}).to_string();
    let sink = tokio::spawn(async move {
        let codes: &[&str] = if test_retry {
            &["503 Service Unavailable", "200 OK"]
        } else {
            &["200 OK"]
        };
        let mut payloads = Vec::new();
        for code in codes {
            let (mut tcp, _) = timeout(Duration::from_secs(5), server.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(&mut tcp);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("POST /logs "));
            let mut length = None;
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut data = vec![0; length.unwrap()];
            reader.read_exact(&mut data).await.unwrap();
            payloads.push(serde_json::from_slice::<Value>(&data).unwrap());
            tcp.write_all(
                format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        }
        payloads
    });
    (creds, sink)
}

async fn check_http(mut db: Storage, expected_call: &str, test_retry: bool) -> Value {
    let (creds, sink) = webhook_sink(test_retry).await;
    let registry = PluginRegistry::new();
    registry.register(Arc::new(WebhookPlugin::new()));
    let first = dispatch_plugin_once(&mut db, &registry, "webhook-builtin", &creds, 100)
        .await
        .unwrap();
    if test_retry {
        assert_eq!((first.synced, first.retried), (0, 1));
        assert_eq!(db.list_failed_outbox(1).unwrap().len(), 1);
        assert_eq!(
            dispatch_plugin_once(&mut db, &registry, "webhook-builtin", &creds, 101)
                .await
                .unwrap()
                .synced,
            0
        );
        assert_eq!(
            dispatch_plugin_once(&mut db, &registry, "webhook-builtin", &creds, 100_000)
                .await
                .unwrap()
                .synced,
            1
        );
    } else {
        assert_eq!((first.synced, first.retried), (1, 0));
    }
    assert_eq!(db.count_active_qsos().unwrap(), 1);
    assert_eq!(
        db.query_qsos_page("", 0, 1).unwrap().items[0].synced_sites,
        1
    );
    let payloads = sink.await.unwrap();
    assert!(payloads.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(payloads[0].as_array().unwrap().len(), 1);
    let qso = payloads[0][0].clone();
    assert_eq!(qso["callsign"], expected_call);
    qso
}

#[tokio::test]
async fn jtdx_type5_and_type12_dedup_then_retry_http() {
    let adif = format!("{BASE}<MODE:3>FT8<PROP_MODE:2>TR<EOR>");
    let adif_packet = type12("JTDX", 2, &adif);
    let db = ingest(
        DecoderMode::WsjtxUdp,
        vec![
            packet("JTDX", 2, 0),
            type5("JTDX", 2, "FT8"),
            adif_packet.clone(),
            adif_packet,
        ],
    )
    .await;
    let qso = check_http(db, "JA1ABC", true).await;
    assert_eq!(qso["mode"], "FT8");
    assert_eq!(qso["freq_mhz"], 14.074);
    assert!(
        qso["extra_adif_json"]
            .as_str()
            .unwrap()
            .contains("PROP_MODE")
    );
}

#[tokio::test]
async fn wsjtx_schema3_logged_adif_pushes_once() {
    let msg = type12("WSJT-X", 3, &format!("{BASE}<MODE:3>FT8<EOR>"));
    let db = ingest(DecoderMode::WsjtxUdp, vec![msg.clone(), msg]).await;
    let qso = check_http(db, "JA1ABC", false).await;
    assert_eq!(qso["qso_date_utc"], "19700101");
    assert_eq!(qso["time_on_utc"], "010000");
}

#[tokio::test]
async fn raw_adif_udp_replay_pushes_one_record() {
    let msg =
        b"<CALL:6>JA1XYZ<QSO_DATE:8>20261218<TIME_ON:6>090000<BAND:3>40M<MODE:2>CW<STATION_CALLSIGN:6>BG7XXX<EOR>".to_vec();
    let db = ingest(DecoderMode::AdifUdp, vec![msg.clone(), msg]).await;
    assert_eq!(check_http(db, "JA1XYZ", false).await["band"], "40M");
}

#[tokio::test]
async fn ft4_native_and_adif_representations_should_create_one_record() {
    for alias in ["FT4", "FST4", "Q65"] {
        for reverse in [false, true] {
            let adif = format!(
                "<adif_ver:5>3.1.0<programid:6>WSJT-X<EOH>{BASE}<MODE:4>MFSK<SUBMODE:{}>{alias}<EOR>",
                alias.len()
            );
            let mut frames = vec![type5("WSJT-X", 3, alias), type12("WSJT-X", 3, &adif)];
            if reverse {
                frames.reverse();
            }
            let db = ingest(DecoderMode::WsjtxUdp, frames).await;
            let qso = check_http(db, "JA1ABC", false).await;
            assert_eq!(qso["mode"], "MFSK");
            assert_eq!(qso["submode"], alias);
        }
    }
}

#[tokio::test]
async fn webhook_skips_operator_only_record_without_blocking_station_record() {
    let missing = b"<CALL:6>JA1XYZ<QSO_DATE:8>20261218<TIME_ON:6>090000<BAND:3>40M<MODE:2>CW<OPERATOR:6>BG7ZAG<EOR>";
    let valid = b"<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>091000<BAND:3>40M<MODE:2>CW<OPERATOR:6>BG7ZAG<STATION_CALLSIGN:8>BG7ZAG/M<EOR>";
    let mut db = ingest(DecoderMode::AdifUdp, vec![missing.to_vec(), valid.to_vec()]).await;
    let (creds, sink) = webhook_sink(false).await;
    let registry = PluginRegistry::new();
    registry.register(Arc::new(WebhookPlugin::new()));
    let report = dispatch_plugin_once(&mut db, &registry, "webhook-builtin", &creds, 100)
        .await
        .unwrap();
    assert_eq!((report.synced, report.dead_lettered), (1, 1));
    assert_eq!(db.count_active_qsos().unwrap(), 2);
    let body = &sink.await.unwrap()[0];
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["station_callsign"], "BG7ZAG/M");
    assert_eq!(body[0]["operator"], "BG7ZAG");
}
