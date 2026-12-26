use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid field `{field}`: {reason}")]
    InvalidField { field: &'static str, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncEventType {
    Upsert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QsoRecord {
    pub source_uid: Option<String>,
    pub station_callsign: Option<String>,
    pub operator: Option<String>,
    pub my_gridsquare: Option<String>,
    pub callsign: String,
    /// YYYYMMDD (UTC)
    pub qso_date_utc: String,
    /// HHMMSS (UTC)
    pub time_on_utc: String,
    pub qso_date_off_utc: Option<String>,
    pub time_off_utc: Option<String>,
    /// 归一化波段，如 20M, 40M, 2M
    pub band: String,
    pub freq_mhz: Option<f64>,
    /// 归一化模式，如 SSB, CW, FT8, MFSK
    pub mode: String,
    pub submode: Option<String>,
    pub rst_sent: Option<String>,
    pub rst_rcvd: Option<String>,
    pub tx_pwr: Option<f64>,
    pub gridsquare: Option<String>,
    pub contest_name: Option<String>,
    pub stx: Option<String>,
    pub srx: Option<String>,
    pub comment: Option<String>,
    pub extra_adif: BTreeMap<String, String>,
    pub source_app: String,
    pub raw_payload: Option<String>,
}

impl QsoRecord {
    pub fn valid_source_uid(&self) -> Option<&str> {
        self.source_uid
            .as_deref()
            .filter(|id| !id.trim().is_empty())
    }
    /// 生成规范化业务指纹: station|call|band|mode|utc_bucket(分钟级)
    pub fn dedup_key(&self) -> String {
        self.dedup_key_with_mode(&contact_mode_key(&self.mode, self.submode.as_deref()))
    }

    /// Key used by older databases for ADIF parent-mode records.
    pub fn legacy_digital_dedup_key(&self) -> Option<String> {
        digital_submode(&self.mode, self.submode.as_deref())
            .map(|_| self.dedup_key_with_mode("MFSK"))
    }

    fn dedup_key_with_mode(&self, mode: &str) -> String {
        let station = self
            .station_callsign
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        let call = self.callsign.trim().to_ascii_uppercase();
        let band = normalize_band(&self.band);
        let hhmm = self.time_on_utc.get(..4).unwrap_or(&self.time_on_utc);
        format!("{station}|{call}|{band}|{mode}|{}{hhmm}", self.qso_date_utc)
    }
}

pub fn normalize_band(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_uppercase();
    if trimmed.ends_with('M') || trimmed.ends_with("CM") || trimmed.ends_with("MM") {
        trimmed
    } else if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        format!("{trimmed}M")
    } else {
        trimmed
    }
}

pub fn normalize_mode(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    match upper.as_str() {
        "USB" | "LSB" => "SSB".to_string(),
        _ => upper,
    }
}

/// Digital modes that WSJT-X may send as a bare mode or as an ADIF MFSK submode.
pub fn digital_submode(mode: &str, submode: Option<&str>) -> Option<&'static str> {
    let name = if mode.trim().eq_ignore_ascii_case("MFSK") {
        submode?.trim()
    } else {
        mode.trim()
    };
    ["FT4", "FST4", "Q65"]
        .into_iter()
        .find(|alias| name.eq_ignore_ascii_case(alias))
}

pub fn contact_mode_key(mode: &str, submode: Option<&str>) -> String {
    digital_submode(mode, submode)
        .map(str::to_owned)
        .unwrap_or_else(|| normalize_mode(mode))
}

/// 计算报文级短窗口去重哈希: sha256(listener_id + raw_bytes)
pub fn frame_payload_hash(listener_id: &str, raw_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(listener_id.as_bytes());
    hasher.update(b":");
    hasher.update(raw_bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_key_normalizes_fields() {
        let qso = QsoRecord {
            source_uid: None,
            station_callsign: Some("bg7za".into()),
            operator: None,
            my_gridsquare: None,
            callsign: "ja1abc ".into(),
            qso_date_utc: "20261218".into(),
            time_on_utc: "081530".into(),
            qso_date_off_utc: None,
            time_off_utc: None,
            band: "20".into(),
            freq_mhz: Some(14.074),
            mode: "usb".into(),
            submode: None,
            rst_sent: Some("59".into()),
            rst_rcvd: Some("59".into()),
            tx_pwr: None,
            gridsquare: None,
            contest_name: None,
            stx: None,
            srx: None,
            comment: None,
            extra_adif: BTreeMap::new(),
            source_app: "n1mm".into(),
            raw_payload: None,
        };
        assert_eq!(qso.dedup_key(), "BG7ZA|JA1ABC|20M|SSB|202612180815");
    }
}
