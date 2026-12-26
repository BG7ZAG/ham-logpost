use crate::{IngestError, IngestPacket, parse_adif_record};
use ham_core::{QsoRecord, SyncEventType, digital_submode, normalize_mode};
use std::collections::BTreeMap;

pub const WSJTX_MAGIC: u32 = 0xadbccbda;

/// 解析 WSJT-X / JTDX 二进制 UDP 报文（Qt QDataStream 大端序）
pub fn parse_wsjtx_udp(bytes: &[u8]) -> Result<IngestPacket, IngestError> {
    let mut cur = Cursor::new(bytes);
    let magic = cur.read_u32()?;
    if magic != WSJTX_MAGIC {
        return Err(IngestError::DecodeFailed(format!(
            "invalid WSJT-X magic: 0x{magic:08x}"
        )));
    }
    let _schema = cur.read_u32()?;
    let msg_type = cur.read_u32()?;
    let _client_id = cur.read_utf8()?;

    match msg_type {
        0 => Ok(IngestPacket::Telemetry {
            source_app: "jtdx".into(),
            kind: "Heartbeat".into(),
        }),
        1 => Ok(IngestPacket::Telemetry {
            source_app: "jtdx".into(),
            kind: "Status".into(),
        }),
        2 => Ok(IngestPacket::Telemetry {
            source_app: "jtdx".into(),
            kind: "Decode".into(),
        }),
        3 | 6 | 10 => Ok(IngestPacket::Telemetry {
            source_app: "jtdx".into(),
            kind: format!("Type{msg_type}"),
        }),
        5 => {
            // QSO Logged (type 5)
            let (date_off, time_off) = cur.read_qdatetime()?;
            let dx_call = cur.read_utf8()?.ok_or_else(|| {
                IngestError::DecodeFailed("missing callsign in WSJT-X type 5".into())
            })?;
            let dx_grid = cur.read_utf8()?;
            let tx_freq_hz = cur.read_u64()?;
            let mode = cur.read_utf8()?.unwrap_or_else(|| "FT8".into());
            let rst_sent = cur.read_utf8()?;
            let rst_rcvd = cur.read_utf8()?;
            let tx_power = cur
                .read_utf8()?
                .and_then(|s| s.trim_end_matches('W').trim().parse::<f64>().ok());
            let comments = cur.read_utf8()?;
            let _name = cur.read_utf8()?;
            let (date_on, time_on) = cur.read_qdatetime()?;
            let operator = cur.read_utf8()?;
            let my_call = cur.read_utf8()?;
            let my_grid = cur.read_utf8()?;

            let freq_mhz = (tx_freq_hz as f64) / 1_000_000.0;
            let band = freq_mhz_to_band(freq_mhz);

            let submode = digital_submode(&mode, None);
            let mode = if submode.is_some() {
                "MFSK".into()
            } else {
                normalize_mode(&mode)
            };
            let record = QsoRecord {
                source_uid: None,
                station_callsign: my_call,
                operator,
                my_gridsquare: my_grid,
                callsign: dx_call.to_ascii_uppercase(),
                qso_date_utc: date_on,
                time_on_utc: time_on,
                qso_date_off_utc: Some(date_off),
                time_off_utc: Some(time_off),
                band,
                freq_mhz: Some(freq_mhz),
                mode,
                submode: submode.map(str::to_owned),
                rst_sent,
                rst_rcvd,
                tx_pwr: tx_power,
                gridsquare: dx_grid,
                contest_name: None,
                stx: None,
                srx: None,
                comment: comments,
                extra_adif: BTreeMap::new(),
                source_app: "jtdx".into(),
                raw_payload: None,
            };
            Ok(IngestPacket::Qso {
                event_type: SyncEventType::Upsert,
                record: Box::new(record),
            })
        }
        12 => {
            // Logged ADIF (type 12)
            let adif = cur
                .read_utf8()?
                .ok_or_else(|| IngestError::DecodeFailed("empty ADIF in WSJT-X type 12".into()))?;
            let record = parse_adif_record(&adif, "jtdx")?;
            Ok(IngestPacket::Qso {
                event_type: SyncEventType::Upsert,
                record: Box::new(record),
            })
        }
        _ => Ok(IngestPacket::Telemetry {
            source_app: "jtdx".into(),
            kind: format!("UnknownType{msg_type}"),
        }),
    }
}

pub(crate) fn freq_mhz_to_band(freq: f64) -> String {
    match freq {
        f if (1.8..=2.0).contains(&f) => "160M",
        f if (3.5..=4.0).contains(&f) => "80M",
        f if (5.0..=5.5).contains(&f) => "60M",
        f if (7.0..=7.3).contains(&f) => "40M",
        f if (10.1..=10.15).contains(&f) => "30M",
        f if (14.0..=14.35).contains(&f) => "20M",
        f if (18.068..=18.168).contains(&f) => "17M",
        f if (21.0..=21.45).contains(&f) => "15M",
        f if (24.89..=24.99).contains(&f) => "12M",
        f if (28.0..=29.7).contains(&f) => "10M",
        f if (50.0..=54.0).contains(&f) => "6M",
        f if (144.0..=148.0).contains(&f) => "2M",
        f if (420.0..=450.0).contains(&f) => "70CM",
        _ => "UNKNOWN",
    }
    .to_string()
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], IngestError> {
        if n > self.buf.len() - self.pos {
            return Err(IngestError::DecodeFailed(
                "unexpected EOF in WSJT-X packet".into(),
            ));
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, IngestError> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, IngestError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, IngestError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64(&mut self) -> Result<i64, IngestError> {
        let b = self.take(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_utf8(&mut self) -> Result<Option<String>, IngestError> {
        let len = self.read_u32()?;
        if len == u32::MAX {
            return Ok(None);
        }
        let raw = self.take(len as usize)?;
        let s = String::from_utf8_lossy(raw).trim().to_string();
        if s.is_empty() { Ok(None) } else { Ok(Some(s)) }
    }

    /// Qt QDateTime: Julian day, milliseconds since midnight, then the time spec.
    fn read_qdatetime(&mut self) -> Result<(String, String), IngestError> {
        const SECONDS_PER_DAY: i64 = 86_400;
        // ADIF dates use a four-digit year. Qt can encode dates outside that range.
        const ADIF_JULIAN_DAYS: std::ops::RangeInclusive<i64> = 1_721_426..=5_373_484;

        let julian_day = self.read_i64()?;
        let ms = i64::from(self.read_u32()?);
        let spec = self.read_u8()?;
        let offset_secs = match spec {
            1 => 0,
            2 => i64::from(self.read_u32()? as i32),
            _ => {
                return Err(IngestError::DecodeFailed(format!(
                    "WSJT-X QDateTime time spec {spec} has no supported UTC offset"
                )));
            }
        };
        if !ADIF_JULIAN_DAYS.contains(&julian_day)
            || ms >= SECONDS_PER_DAY * 1000
            || offset_secs.abs() >= SECONDS_PER_DAY
        {
            return Err(IngestError::DecodeFailed("invalid WSJT-X QDateTime".into()));
        }

        let utc_secs = ms / 1000 - offset_secs;
        let utc_day = julian_day + utc_secs.div_euclid(SECONDS_PER_DAY);
        if !ADIF_JULIAN_DAYS.contains(&utc_day) {
            return Err(IngestError::DecodeFailed("invalid WSJT-X UTC date".into()));
        }
        let (y, m, d) = julian_day_to_gregorian(utc_day);
        let total_secs = utc_secs.rem_euclid(SECONDS_PER_DAY);
        let hh = total_secs / 3600;
        let mm = (total_secs % 3600) / 60;
        let ss = total_secs % 60;
        Ok((
            format!("{y:04}{m:02}{d:02}"),
            format!("{hh:02}{mm:02}{ss:02}"),
        ))
    }
}

/// Fliegel-Van Flandern 儒略日转公历
fn julian_day_to_gregorian(jd: i64) -> (i64, i64, i64) {
    let l = jd + 68569;
    let n = (4 * l) / 146097;
    let l = l - (146097 * n + 3) / 4;
    let i = (4000 * (l + 1)) / 1461001;
    let l = l - (1461 * i) / 4 + 31;
    let j = (80 * l) / 2447;
    let d = l - (2447 * j) / 80;
    let l = j / 11;
    let m = j + 2 - 12 * l;
    let y = 100 * (n - 49) + i + l;
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn converts_wsjtx_datetime_offset_across_midnight() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2_440_588i64.to_be_bytes()); // 1970-01-01
        buf.extend_from_slice(&1_800_000u32.to_be_bytes()); // 00:30
        buf.push(2);
        buf.extend_from_slice(&3_600i32.to_be_bytes());

        assert_eq!(
            Cursor::new(&buf).read_qdatetime().unwrap(),
            ("19691231".into(), "233000".into())
        );
    }

    #[test]
    fn rejects_invalid_wsjtx_datetimes() {
        for (day, ms) in [(i64::MAX, 0u32), (2_440_588, 86_400_000)] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&day.to_be_bytes());
            buf.extend_from_slice(&ms.to_be_bytes());
            buf.push(1);

            assert!(Cursor::new(&buf).read_qdatetime().is_err());
        }
    }

    #[test]
    fn parses_wsjtx_heartbeat_as_telemetry() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&WSJTX_MAGIC.to_be_bytes());
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes()); // Heartbeat
        push_str(&mut buf, "JTDX");

        let pkt = parse_wsjtx_udp(&buf).expect("should parse Heartbeat");
        assert!(matches!(pkt, IngestPacket::Telemetry { kind, .. } if kind == "Heartbeat"));
    }

    #[test]
    fn parses_wsjtx_logged_adif_type_12() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&WSJTX_MAGIC.to_be_bytes());
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&12u32.to_be_bytes()); // Logged ADIF
        push_str(&mut buf, "JTDX");
        push_str(
            &mut buf,
            "<CALL:6>BH1XYZ<QSO_DATE:8>20261218<TIME_ON:6>090000<BAND:3>40M<MODE:3>FT8<EOR>",
        );

        let pkt = parse_wsjtx_udp(&buf).expect("should parse type 12");
        match pkt {
            IngestPacket::Qso { record, .. } => {
                assert_eq!(record.callsign, "BH1XYZ");
                assert_eq!(record.band, "40M");
            }
            _ => panic!("expected Qso"),
        }
    }
}
