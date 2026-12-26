use ham_core::{SyncEventType, frame_payload_hash};
use ham_ingest::{
    ActiveListener, DecoderMode, IngestPacket, ListenerConfig, ReceivedEvent, parse_n1mm_xml,
};
use ham_storage::Storage;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::{net::UdpSocket, sync::mpsc, time::timeout};

const ID: &str = "f9ffac4fcd3e479ca86e137df1338531";
const ADD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<contactinfo><app>N1MM</app><contestname>CWOPS</contestname><contestnr>73</contestnr>
<timestamp>2020-01-17 16:43:38</timestamp><mycall>W2XYZ</mycall><band>3.5</band>
<rxfreq>352519</rxfreq><txfreq>352519</txfreq><operator></operator><mode>CW</mode><call>W1AW</call>
<snt>599</snt><sntnr>5</sntnr><rcv>599</rcv><rcvnr>0</rcvnr><gridsquare></gridsquare><comment></comment><power></power>
<IsOriginal>False</IsOriginal><StationName>CONTEST-PC</StationName><ID>f9ffac4fcd3e479ca86e137df1338531</ID>
<IsClaimedQso>1</IsClaimedQso><oldtimestamp>2020-01-17 16:43:38</oldtimestamp><oldcall>W1AW</oldcall>
<SentExchange>XYZ NY</SentExchange></contactinfo>"#;

fn remove(call: &str, time: &str, id: &str) -> String {
    format!(
        "<contactdelete><app>N1MM</app><timestamp>2020-01-17 {time}</timestamp><mycall>W2XYZ</mycall><band>3.5</band><call>{call}</call><contestnr>73</contestnr><StationName>CONTEST-PC</StationName><ID>{id}</ID></contactdelete>"
    )
}

async fn receive(
    socket: &UdpSocket,
    addr: SocketAddr,
    rx: &mut mpsc::Receiver<ReceivedEvent>,
    body: &str,
) -> ReceivedEvent {
    assert_eq!(
        socket.send_to(body.as_bytes(), addr).await.unwrap(),
        body.len()
    );
    let event = timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.raw_bytes, body.as_bytes());
    event
}

fn store(storage: &mut Storage, event: ReceivedEvent, time: i64) -> Option<(i64, usize)> {
    let IngestPacket::Qso { record, event_type } = event.packet else {
        panic!("expected QSO")
    };
    let hash = frame_payload_hash(&event.listener_id, &event.raw_bytes);
    storage
        .ingest_qso_with_frame_dedup(&hash, &event.listener_id, &record, event_type, time, 10_000)
        .unwrap()
}

#[tokio::test]
async fn loopback_add_repeat_delete_replace_and_final_delete() {
    let reserve = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = reserve.local_addr().unwrap();
    drop(reserve);
    let (tx, mut rx) = mpsc::channel(8);
    let (_listener, status) = ActiveListener::start(
        ListenerConfig {
            id: "n1mm-doc".into(),
            bind_ip: "127.0.0.1".into(),
            port: addr.port(),
            reuse_addr: false,
            decoder_mode: DecoderMode::N1mmXml,
        },
        tx,
    )
    .await
    .unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("mock-site", "1", true, true, 0)
        .unwrap();
    let event = receive(&socket, addr, &mut rx, ADD).await;
    let IngestPacket::Qso { record, event_type } = &event.packet else {
        panic!("expected add")
    };
    assert_eq!(*event_type, SyncEventType::Upsert);
    assert_eq!(
        (
            &*record.callsign,
            &*record.qso_date_utc,
            &*record.time_on_utc
        ),
        ("W1AW", "20200117", "164338")
    );
    assert_eq!(record.source_uid.as_deref(), Some(ID));
    assert_eq!(record.freq_mhz, Some(3.52519));
    assert!(record.comment.is_none());
    let (id, queued) = store(&mut storage, event, 10).unwrap();
    assert_eq!(queued, 1);
    assert!(store(&mut storage, receive(&socket, addr, &mut rx, ADD).await, 20).is_none());
    let uploaded = storage
        .claim_due_outbox("mock-site", 25, 1)
        .unwrap()
        .remove(0);
    storage
        .mark_outbox_synced(uploaded.id, uploaded.target_revision, Some("r1"), 26)
        .unwrap();
    let del = remove("W1AW", "16:43:38", ID);
    assert_eq!(
        store(
            &mut storage,
            receive(&socket, addr, &mut rx, &del).await,
            30
        ),
        Some((id, 1))
    );
    assert_eq!(storage.count_active_qsos().unwrap(), 0);
    let replace = ADD
        .replace("contactinfo", "contactreplace")
        .replace(
            "<timestamp>2020-01-17 16:43:38",
            "<timestamp>2020-01-17 16:44:01",
        )
        .replace("<call>W1AW", "<call>W1ABC");
    assert_eq!(
        store(
            &mut storage,
            receive(&socket, addr, &mut rx, &replace).await,
            40
        ),
        Some((id, 1))
    );
    let rows = storage.query_qsos_page("", 0, 10).unwrap().items;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].id,
            rows[0].callsign.as_str(),
            rows[0].time_on_utc.as_str()
        ),
        (id, "W1ABC", "164401")
    );
    let updated = storage
        .claim_due_outbox("mock-site", 50, 1)
        .unwrap()
        .remove(0);
    assert_eq!(updated.event_type, SyncEventType::Upsert);
    assert_eq!(updated.remote_ref_id.as_deref(), Some("r1"));
    storage
        .mark_outbox_synced(updated.id, updated.target_revision, Some("r1"), 55)
        .unwrap();
    let final_del = remove("W1ABC", "16:44:01", ID);
    assert_eq!(
        store(
            &mut storage,
            receive(&socket, addr, &mut rx, &final_del).await,
            60
        ),
        Some((id, 1))
    );
    assert_eq!(storage.count_active_qsos().unwrap(), 0);
    let task = storage
        .claim_due_outbox("mock-site", 70, 1)
        .unwrap()
        .remove(0);
    assert_eq!((task.event_type, task.qso_id), (SyncEventType::Delete, id));
    let radio = "<RadioInfo><StationName>CONTEST-PC</StationName><Freq>352519</Freq></RadioInfo>";
    assert!(matches!(
        receive(&socket, addr, &mut rx, radio).await.packet,
        IngestPacket::Telemetry { .. }
    ));
    let counters = status.borrow().clone();
    assert_eq!(
        (
            counters.total_packets,
            counters.qso_packets,
            counters.telemetry_packets,
            counters.decode_errors
        ),
        (6, 5, 1, 0)
    );
}

#[test]
fn n1mm_documented_band_values_map_to_adif() {
    for band in ["3.5", "3,5"] {
        let body = ADD.replace("<band>3.5", &format!("<band>{band}"));
        let IngestPacket::Qso { record, .. } = parse_n1mm_xml(&body).unwrap() else {
            panic!("expected QSO")
        };
        assert_eq!(record.band, "80M", "N1MM band {band}");
    }
}

#[test]
fn documented_non_log_messages_are_telemetry() {
    for tag in ["lookupinfo", "AppInfo", "dynamicresults", "RadioInfo"] {
        let packet = parse_n1mm_xml(&format!("<{tag}><app>N1MM</app></{tag}>"));
        assert!(
            matches!(packet, Ok(IngestPacket::Telemetry { .. })),
            "{tag}: {packet:?}"
        );
    }
}

#[test]
fn documented_delete_spaced_time_matches_normalized_seconds() {
    let packet = parse_n1mm_xml(&remove("W1AW", "16 :43:38", ID)).unwrap();
    let IngestPacket::Qso { record, .. } = packet else {
        panic!("expected deletion")
    };
    assert_eq!(record.time_on_utc, "164338");
}
