use crate::{IngestError, IngestPacket};
use ham_core::{QsoRecord, SyncEventType, normalize_band, normalize_mode};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::collections::BTreeMap;

/// 解析 N1MM Logger+ UDP XML 报文
/// 支持:
/// - `<contactinfo>` -> Qso(Upsert)
/// - `<contactreplace>` -> Qso(Upsert)
/// - `<contactdelete>` -> Qso(Delete)
/// - `<RadioInfo>` / `<Spot>` / `<Lookup>` 等 -> Telemetry
pub fn parse_n1mm_xml(input: &str) -> Result<IngestPacket, IngestError> {
    let mut reader = Reader::from_str(input);
    reader.config_mut().trim_text(true);

    let mut root_tag: Option<String> = None;
    let mut current_tag: Option<String> = None;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut depth = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                if depth == 0 {
                    if root_tag.replace(name).is_some() {
                        return Err(IngestError::DecodeFailed("multiple N1MM XML roots".into()));
                    }
                } else if depth == 1 {
                    current_tag = Some(name.to_ascii_lowercase());
                }
                depth += 1;
            }
            Ok(Event::Empty(e)) if depth == 0 => {
                let name = e.name().as_ref().to_string();
                if root_tag.replace(name).is_some() {
                    return Err(IngestError::DecodeFailed("multiple N1MM XML roots".into()));
                }
            }
            Ok(Event::Text(e)) if depth == 2 => {
                if let Some(tag) = &current_tag {
                    let val = e.as_ref().trim().to_string();
                    if !val.is_empty() {
                        fields.insert(tag.clone(), val);
                    }
                }
            }
            Ok(Event::End(_)) => {
                if depth == 2 {
                    current_tag = None;
                }
                depth = depth.checked_sub(1).ok_or_else(|| {
                    IngestError::DecodeFailed("unmatched N1MM XML closing tag".into())
                })?;
            }
            Ok(Event::Eof) if depth == 0 => break,
            Ok(Event::Eof) => {
                return Err(IngestError::DecodeFailed(
                    "truncated N1MM XML document".into(),
                ));
            }
            Err(err) => return Err(IngestError::DecodeFailed(format!("xml error: {err}"))),
            _ => {}
        }
    }

    let root = root_tag.ok_or_else(|| IngestError::DecodeFailed("empty XML document".into()))?;
    let root_lower = root.to_ascii_lowercase();

    match root_lower.as_str() {
        "contactinfo" | "contactreplace" => {
            let record = build_qso_from_n1mm(&mut fields, input)?;
            Ok(IngestPacket::Qso {
                event_type: SyncEventType::Upsert,
                record: Box::new(record),
            })
        }
        "contactdelete" => {
            let record = build_qso_from_n1mm(&mut fields, input)?;
            Ok(IngestPacket::Qso {
                event_type: SyncEventType::Delete,
                record: Box::new(record),
            })
        }
        "radioinfo" | "spot" | "lookup" | "lookupinfo" | "appinfo" | "dynamicresults" => {
            Ok(IngestPacket::Telemetry {
                source_app: "n1mm".into(),
                kind: root,
            })
        }
        _ => Err(IngestError::DecodeFailed(format!(
            "unsupported N1MM XML root `<{root}>`"
        ))),
    }
}

fn build_qso_from_n1mm(
    fields: &mut BTreeMap<String, String>,
    raw_xml: &str,
) -> Result<QsoRecord, IngestError> {
    let callsign = fields
        .remove("call")
        .ok_or_else(|| IngestError::DecodeFailed("missing <call> in N1MM XML".into()))?;

    let timestamp = fields
        .remove("timestamp")
        .ok_or_else(|| IngestError::DecodeFailed("missing <timestamp> in N1MM XML".into()))?;
    let (qso_date_utc, time_on_utc) = parse_n1mm_timestamp(&timestamp)?;

    // N1MM <txfreq> / <rxfreq> 单位为 10Hz，如 1407400 => 14.07400 MHz
    let freq_mhz = fields
        .remove("txfreq")
        .or_else(|| fields.remove("rxfreq"))
        .and_then(|v| v.parse::<f64>().ok())
        .map(|hz10| hz10 / 100_000.0);

    let band = fields
        .remove("band")
        .map(|value| n1mm_band(&value))
        .unwrap_or_else(|| {
            freq_mhz
                .map(crate::wsjtx::freq_mhz_to_band)
                .unwrap_or_else(|| "UNKNOWN".into())
        });

    let mode = fields
        .remove("mode")
        .map(|m| normalize_mode(&m))
        .unwrap_or_else(|| "UNKNOWN".to_string());

    let tx_pwr = fields.remove("power").and_then(|v| v.parse::<f64>().ok());

    Ok(QsoRecord {
        source_uid: fields.remove("id"),
        station_callsign: fields
            .remove("mycall")
            .or_else(|| fields.remove("stationprefix")),
        operator: fields.remove("operator"),
        my_gridsquare: None,
        callsign: callsign.to_ascii_uppercase(),
        qso_date_utc,
        time_on_utc,
        qso_date_off_utc: None,
        time_off_utc: None,
        band,
        freq_mhz,
        mode,
        submode: None,
        rst_sent: fields.remove("snt"),
        rst_rcvd: fields.remove("rcv"),
        tx_pwr,
        gridsquare: fields.remove("gridsquare"),
        contest_name: fields.remove("contestname"),
        stx: fields.remove("sntnr"),
        srx: fields.remove("rcvnr"),
        comment: fields.remove("comment"),
        extra_adif: BTreeMap::new(),
        source_app: "n1mm".into(),
        raw_payload: Some(raw_xml.to_string()),
    })
}

fn n1mm_band(value: &str) -> String {
    // N1MM sends the band's MHz label, with either locale decimal separator.
    let label = value.trim().replace(',', ".");
    let band = match label.parse::<f64>().ok() {
        Some(1.8) => "160M",
        Some(3.5) => "80M",
        Some(5.0) => "60M",
        Some(7.0) => "40M",
        Some(10.1) => "30M",
        Some(14.0) => "20M",
        Some(18.0 | 18.068) => "17M",
        Some(21.0) => "15M",
        Some(24.0 | 24.89) => "12M",
        Some(28.0) => "10M",
        Some(50.0) => "6M",
        Some(70.0) => "4M",
        Some(144.0) => "2M",
        Some(222.0) => "1.25M",
        Some(420.0 | 430.0 | 432.0) => "70CM",
        _ => return normalize_band(value),
    };
    band.into()
}

/// 解析 "YYYY-MM-DD HH:MM:SS" -> ("YYYYMMDD", "HHMMSS")
fn parse_n1mm_timestamp(ts: &str) -> Result<(String, String), IngestError> {
    let invalid = || IngestError::DecodeFailed(format!("unexpected timestamp format `{ts}`"));
    let (day, clock) = ts
        .trim()
        .split_once(char::is_whitespace)
        .ok_or_else(invalid)?;
    let date = day.replace('-', "");
    let mut parts = clock.trim().split(':').map(str::trim);
    let hour = parts.next().ok_or_else(invalid)?;
    let minute = parts.next().ok_or_else(invalid)?;
    let second = parts.next().ok_or_else(invalid)?;
    let valid_part = |text: &str, max: u8| {
        text.len() == 2
            && text.bytes().all(|b| b.is_ascii_digit())
            && text.parse::<u8>().is_ok_and(|number| number <= max)
    };
    if date.len() != 8
        || !date.bytes().all(|b| b.is_ascii_digit())
        || parts.next().is_some()
        || !valid_part(hour, 23)
        || !valid_part(minute, 59)
        || !valid_part(second, 59)
    {
        return Err(invalid());
    }
    Ok((date, format!("{hour}{minute}{second}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_n1mm_contactinfo() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <contactinfo>
            <mycall>BG7ZA</mycall>
            <band>20</band>
            <txfreq>1402500</txfreq>
            <operator>BG7ZA</operator>
            <mode>CW</mode>
            <call>JA1ABC</call>
            <timestamp>2026-12-18 08:30:15</timestamp>
            <snt>599</snt>
            <rcv>599</rcv>
            <contestname>CQWWCW</contestname>
            <ID>a1b2c3d4e5f6</ID>
        </contactinfo>"#;

        let pkt = parse_n1mm_xml(xml).expect("should parse N1MM contactinfo");
        match pkt {
            IngestPacket::Qso { event_type, record } => {
                assert_eq!(event_type, SyncEventType::Upsert);
                assert_eq!(record.callsign, "JA1ABC");
                assert_eq!(record.band, "20M");
                assert_eq!(record.mode, "CW");
                assert_eq!(record.qso_date_utc, "20261218");
                assert_eq!(record.time_on_utc, "083015");
                assert_eq!(record.freq_mhz, Some(14.025));
                assert_eq!(record.source_uid.as_deref(), Some("a1b2c3d4e5f6"));
            }
            _ => panic!("expected Qso packet"),
        }
    }

    #[test]
    fn rejects_truncated_or_concatenated_n1mm_contacts() {
        let contact = "<contactinfo><call>JA1ABC</call><timestamp>2026-12-18 08:30:15</timestamp>";
        assert!(parse_n1mm_xml(contact).is_err());
        assert!(parse_n1mm_xml(&format!("{contact}</contactinfo><RadioInfo/>")).is_err());
    }

    #[test]
    fn separates_n1mm_radioinfo_as_telemetry() {
        let xml = r#"<RadioInfo><StationName>MAIN</StationName><Freq>1407400</Freq></RadioInfo>"#;
        let pkt = parse_n1mm_xml(xml).expect("should parse RadioInfo");
        assert!(matches!(pkt, IngestPacket::Telemetry { .. }));
    }
}
