use ham_plugin_api::QsoDto;
use std::collections::BTreeMap;
use std::fmt::Write;

/// 将单条 QsoDto 序列化为标准 ADIF 3.1.4 单条通联字符串（供 QRZ / ClubLog / Wavelog 插件复用）
pub fn qso_dto_to_adif(dto: &QsoDto) -> String {
    let mut out = String::with_capacity(256);
    push_field(&mut out, "CALL", dto.callsign.trim());
    push_field(&mut out, "QSO_DATE", dto.qso_date_utc.trim());
    push_field(&mut out, "TIME_ON", dto.time_on_utc.trim());
    push_field(&mut out, "BAND", &dto.band.trim().to_ascii_lowercase());
    push_field(&mut out, "MODE", &dto.mode.trim().to_ascii_uppercase());

    if let Some(sub) = dto.submode.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "SUBMODE", sub.trim());
    }
    if let Some(freq) = dto.freq_mhz {
        push_field(&mut out, "FREQ", &format!("{freq:.6}"));
    }
    if let Some(v) = dto
        .station_callsign
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        push_field(&mut out, "STATION_CALLSIGN", v.trim());
    }
    if let Some(v) = dto.operator.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "OPERATOR", v.trim());
    }
    if let Some(v) = dto
        .my_gridsquare
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        push_field(&mut out, "MY_GRIDSQUARE", v.trim());
    }
    if let Some(v) = dto.rst_sent.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "RST_SENT", v.trim());
    }
    if let Some(v) = dto.rst_rcvd.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "RST_RCVD", v.trim());
    }
    if let Some(v) = dto.gridsquare.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "GRIDSQUARE", v.trim());
    }
    if let Some(v) = dto.contest_name.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "CONTEST_ID", v.trim());
    }
    if let Some(v) = dto.comment.as_deref().filter(|s| !s.trim().is_empty()) {
        push_field(&mut out, "COMMENT", v.trim());
    }
    if let Some(extra_json) = dto.extra_adif_json.as_deref()
        && let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(extra_json)
    {
        for (k, v) in map {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim();
            if !key.is_empty()
                && !val.is_empty()
                && !matches!(key.as_str(), "STATION_CALLSIGN" | "OPERATOR")
            {
                push_field(&mut out, &key, val);
            }
        }
    }
    out.push_str("<EOR>");
    out
}

fn push_field(out: &mut String, tag: &str, value: &str) {
    let _ = write!(out, "<{tag}:{}>{value}", value.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_qso_dto_to_valid_adif_record() {
        let dto = QsoDto {
            task_id: None,
            dedup_key: "BG7ZA|JA1ABC|20M|FT8|202612230015".into(),
            qcs_identity: None,
            station_callsign: Some("BG7ZA".into()),
            operator: Some("BG7ZAG".into()),
            my_gridsquare: Some("OL50".into()),
            callsign: "JA1ABC".into(),
            qso_date_utc: "20261223".into(),
            time_on_utc: "001500".into(),
            band: "20M".into(),
            freq_mhz: Some(14.074),
            mode: "FT8".into(),
            submode: None,
            rst_sent: Some("-10".into()),
            rst_rcvd: Some("-08".into()),
            gridsquare: Some("PM95".into()),
            contest_name: None,
            comment: None,
            extra_adif_json: Some(
                r#"{"SAT_NAME":"AO-7","station_callsign":"WRONG","OPERATOR":"WRONG"}"#.into(),
            ),
            remote_ref_id: None,
        };
        let adif = qso_dto_to_adif(&dto);
        assert!(adif.contains("<CALL:6>JA1ABC"));
        assert!(adif.contains("<BAND:3>20m"));
        assert!(adif.contains("<FREQ:9>14.074000"));
        assert!(adif.contains("<SAT_NAME:4>AO-7"));
        assert!(adif.ends_with("<EOR>"));
        assert!(adif.contains("<STATION_CALLSIGN:5>BG7ZA"));
        assert!(adif.contains("<OPERATOR:6>BG7ZAG"));
        assert!(!adif.contains("WRONG"));

        let mut missing = dto.clone();
        missing.station_callsign = None;
        let mut rejected = Vec::new();
        let valid = crate::station_records(vec![dto, missing], Some(" bg7zag/m "), &mut rejected);
        assert_eq!(rejected.len(), 1);
        assert_eq!(valid.len(), 1);
        let filled = qso_dto_to_adif(&valid[0]);
        assert!(filled.contains("<STATION_CALLSIGN:8>BG7ZAG/M"));
        assert!(filled.contains("<OPERATOR:6>BG7ZAG"));
    }
}
