use base64::{engine::general_purpose, Engine as _};

pub(crate) fn encode_varint(mut value: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    while value >= 0x80 {
        buf.push((value & 0x7F | 0x80) as u8);
        value >>= 7;
    }
    buf.push(value as u8);
    buf
}

pub(crate) fn encode_len_delim_field(field_num: u32, data: &[u8]) -> Vec<u8> {
    let tag = (field_num << 3) | 2;
    let mut f = encode_varint(tag as u64);
    f.extend(encode_varint(data.len() as u64));
    f.extend_from_slice(data);
    f
}

pub(crate) fn encode_string_field(field_num: u32, value: &str) -> Vec<u8> {
    encode_len_delim_field(field_num, value.as_bytes())
}

pub(crate) fn encode_varint_field(field_num: u32, value: u64) -> Vec<u8> {
    let tag = field_num << 3;
    let mut field = encode_varint(tag as u64);
    field.extend(encode_varint(value));
    field
}

pub(crate) fn read_varint(data: &[u8], offset: usize) -> Result<(u64, usize), &'static str> {
    let mut result = 0u64;
    let mut shift = 0;
    let mut pos = offset;

    loop {
        if pos >= data.len() {
            return Err("数据不完整");
        }
        let byte = data[pos];
        if shift == 63 && byte > 1 {
            return Err("Varint 超出 u64 范围");
        }
        result |= ((byte & 0x7F) as u64) << shift;
        pos += 1;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }

    Ok((result, pos))
}

pub(crate) fn read_len_delim(data: &[u8], offset: usize) -> Result<(&[u8], usize), &'static str> {
    let (length, content_offset) = read_varint(data, offset)?;
    let len = usize::try_from(length).map_err(|_| "Protobuf 字段长度超出范围")?;
    let end = content_offset
        .checked_add(len)
        .ok_or("Protobuf 字段偏移溢出")?;
    let slice = data
        .get(content_offset..end)
        .ok_or("Protobuf 字段长度超出范围或数据截断")?;
    Ok((slice, end))
}

pub(crate) fn skip_field(
    data: &[u8],
    offset: usize,
    wire_type: u8,
) -> Result<usize, &'static str> {
    match wire_type {
        0 => {
            let (_, new_offset) = read_varint(data, offset)?;
            Ok(new_offset)
        }
        1 => offset
            .checked_add(8)
            .filter(|&end| end <= data.len())
            .ok_or("Protobuf 64-bit 字段数据不完整"),
        2 => {
            let (_, end) = read_len_delim(data, offset)?;
            Ok(end)
        }
        5 => offset
            .checked_add(4)
            .filter(|&end| end <= data.len())
            .ok_or("Protobuf 32-bit 字段数据不完整"),
        _ => Err("未知 Protobuf wire_type"),
    }
}

/// 编码 OAuthTokenInfo：1=access_token, 2=token_type("Bearer"), 3=refresh_token,
/// 4=expiry(Timestamp{1:seconds, 2:nanos=0}), 5=id_token(可选), 6=is_gcp_tos(true 时写 1)
pub(crate) fn create_oauth_info_with_metadata(
    access_token: &str,
    refresh_token: &str,
    expiry: i64,
    is_gcp_tos: Option<bool>,
    id_token: Option<&str>,
) -> Vec<u8> {
    let is_gcp_tos = is_gcp_tos.unwrap_or(false);

    let mut timestamp_msg = encode_varint_field(1, expiry as u64);
    timestamp_msg.extend(encode_varint_field(2, 0));

    let mut oauth_info = Vec::new();
    oauth_info.extend(encode_string_field(1, access_token));
    oauth_info.extend(encode_string_field(2, "Bearer"));
    oauth_info.extend(encode_string_field(3, refresh_token));
    oauth_info.extend(encode_len_delim_field(4, &timestamp_msg));
    if let Some(id_token) = id_token.map(str::trim).filter(|value| !value.is_empty()) {
        oauth_info.extend(encode_string_field(5, id_token));
    }
    if is_gcp_tos {
        oauth_info.extend(encode_varint_field(6, 1));
    }
    oauth_info
}

/// 编码 Topic.data 单条 map entry：1={1:sentinel_key, 2:{1:base64(payload)}}
pub(crate) fn create_unified_topic_entry(sentinel_key: &str, payload: &[u8]) -> Vec<u8> {
    let row = encode_string_field(1, &general_purpose::STANDARD.encode(payload));
    let entry = [
        encode_string_field(1, sentinel_key),
        encode_len_delim_field(2, &row),
    ]
    .concat();
    encode_len_delim_field(1, &entry)
}

/// unified-state stringValue：Field 3 为字符串值
pub(crate) fn create_string_value_payload(value: &str) -> Vec<u8> {
    encode_string_field(3, value)
}

/// 最小 UserStatus：Field 3 与 Field 7 均写入 email
pub(crate) fn create_minimal_user_status_payload(email: &str) -> Vec<u8> {
    [encode_string_field(3, email), encode_string_field(7, email)].concat()
}

/// 仅移除指定 sentinel_key 的 map entry，保留同 Topic 下其他 sentinel row
pub(crate) fn remove_unified_topic_entry(data: &[u8], target_key: &str) -> Result<Vec<u8>, String> {
    let mut result = Vec::new();
    let mut offset = 0;

    while offset < data.len() {
        let start_offset = offset;
        let (tag, new_offset) = read_varint(data, offset).map_err(str::to_string)?;
        let wire_type = (tag & 7) as u8;
        let field_num = (tag >> 3) as u32;

        let (next_offset, should_remove) = if field_num == 1 && wire_type == 2 {
            let (entry, end) = read_len_delim(data, new_offset).map_err(str::to_string)?;
            (end, unified_topic_entry_key(entry) == Some(target_key))
        } else {
            let end = skip_field(data, new_offset, wire_type).map_err(str::to_string)?;
            (end, false)
        };

        if !should_remove {
            let slice = data
                .get(start_offset..next_offset)
                .ok_or_else(|| "Topic.data 字段范围越界".to_string())?;
            result.extend_from_slice(slice);
        }
        offset = next_offset;
    }

    Ok(result)
}

fn unified_topic_entry_key(data: &[u8]) -> Option<&str> {
    let mut offset = 0;
    while offset < data.len() {
        let (tag, new_offset) = read_varint(data, offset).ok()?;
        let wire_type = (tag & 7) as u8;
        let field_num = (tag >> 3) as u32;

        if field_num == 1 && wire_type == 2 {
            let (slice, _) = read_len_delim(data, new_offset).ok()?;
            return std::str::from_utf8(slice).ok();
        }

        offset = skip_field(data, new_offset, wire_type).ok()?;
    }

    None
}

/// 解析路径：Topic.data["userStatusSentinelKey"].Row.value(Field 1) -> base64(UserStatus) -> Field 3(email)
pub(crate) fn extract_email_from_unified_user_status(data: &[u8]) -> Option<String> {
    let mut offset = 0;
    while offset < data.len() {
        let (tag, new_offset) = read_varint(data, offset).ok()?;
        let wire_type = (tag & 7) as u8;
        let field_num = (tag >> 3) as u32;

        if field_num == 1 && wire_type == 2 {
            let (entry, end) = read_len_delim(data, new_offset).ok()?;
            if let Some(email) = extract_email_from_unified_entry(entry) {
                return Some(email);
            }
            offset = end;
        } else {
            offset = skip_field(data, new_offset, wire_type).ok()?;
        }
    }

    None
}

fn extract_email_from_unified_entry(data: &[u8]) -> Option<String> {
    let mut offset = 0;
    let mut sentinel_matched = false;
    let mut row_data = None;

    while offset < data.len() {
        let (tag, new_offset) = read_varint(data, offset).ok()?;
        let wire_type = (tag & 7) as u8;
        let field_num = (tag >> 3) as u32;

        if wire_type == 2 {
            let (value, end) = read_len_delim(data, new_offset).ok()?;
            if field_num == 1 {
                sentinel_matched = std::str::from_utf8(value).ok()? == "userStatusSentinelKey";
            } else if field_num == 2 {
                row_data = Some(value);
            }
            offset = end;
        } else {
            offset = skip_field(data, new_offset, wire_type).ok()?;
        }
    }

    if !sentinel_matched {
        return None;
    }

    let row_data = row_data?;
    let payload_b64 = extract_string_field(row_data, 1)?;
    let payload = general_purpose::STANDARD.decode(payload_b64).ok()?;
    extract_string_field(&payload, 3)
}

fn extract_string_field(data: &[u8], target_field: u32) -> Option<String> {
    let mut offset = 0;
    while offset < data.len() {
        let (tag, new_offset) = read_varint(data, offset).ok()?;
        let wire_type = (tag & 7) as u8;
        let field_num = (tag >> 3) as u32;

        if field_num == target_field && wire_type == 2 {
            let (value, _) = read_len_delim(data, new_offset).ok()?;
            return String::from_utf8(value.to_vec()).ok();
        }

        offset = skip_field(data, new_offset, wire_type).ok()?;
    }

    None
}

/// 单遍容错解码 Google Timestamp（field 1 = seconds, field 2 = nanos），截断时保留已解析部分
pub(crate) fn parse_timestamp_sec(buf: &[u8]) -> f64 {
    let (sec, ns) = parse_sec_nanos_pair(buf);
    match sec {
        Some(s) if s > 0 => s as f64 + (ns.unwrap_or(0) as f64) / 1e9,
        _ => 0.0,
    }
}

/// 单遍容错解码 Google Duration（field 1 = seconds, field 2 = nanos）
pub(crate) fn parse_duration_sec(buf: &[u8]) -> Option<f64> {
    let (sec, ns) = parse_sec_nanos_pair(buf);
    if sec.is_none() && ns.is_none() {
        return None;
    }
    Some(sec.unwrap_or(0) as f64 + (ns.unwrap_or(0) as f64) / 1e9)
}

fn parse_sec_nanos_pair(buf: &[u8]) -> (Option<u64>, Option<u64>) {
    let mut sec = None;
    let mut ns = None;
    let mut offset = 0usize;
    while offset < buf.len() {
        let Ok((tag, after_tag)) = read_varint(buf, offset) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        if field_num == 0 {
            break;
        }
        match (field_num, wire_type) {
            (1, 0) => {
                let Ok((v, next)) = read_varint(buf, after_tag) else {
                    break;
                };
                if sec.is_none() {
                    sec = Some(v);
                }
                offset = next;
            }
            (2, 0) => {
                let Ok((v, next)) = read_varint(buf, after_tag) else {
                    break;
                };
                if ns.is_none() {
                    ns = Some(v);
                }
                offset = next;
            }
            _ => {
                let Ok(next) = skip_field(buf, after_tag, wire_type) else {
                    break;
                };
                offset = next;
            }
        }
    }
    (sec, ns)
}

/// `steps.metadata`（`step_type = 15`）单遍容错解码结果（零 HashMap 分配，截断时保留已解析字段）
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct PlannerStepMeta {
    pub created_sec: f64,
    pub finished_sec: f64,
    pub has_usage: bool,
    pub model_id: u64,
    pub uncached_in: u64,
    pub cached_in: u64,
    pub total_gen: u64,
    pub think_raw: u64,
    pub out_raw: u64,
}

impl PlannerStepMeta {
    pub(crate) fn think_and_out(&self) -> (u64, u64) {
        if self.think_raw.saturating_add(self.out_raw) > 0 {
            (self.think_raw, self.out_raw)
        } else {
            (0, self.total_gen)
        }
    }

    pub(crate) fn effective_gen_tokens(&self) -> u64 {
        let (think, out) = self.think_and_out();
        think.saturating_add(out)
    }
}

pub(crate) fn parse_planner_step_meta(meta_bytes: &[u8]) -> PlannerStepMeta {
    let mut out = PlannerStepMeta::default();
    let mut created_seen = false;
    let mut finished_seen = false;
    let mut usage_model_id: Option<u64> = None;
    let mut fallback_model_id: Option<u64> = None;

    let mut offset = 0usize;
    while offset < meta_bytes.len() {
        let Ok((tag, after_tag)) = read_varint(meta_bytes, offset) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        if field_num == 0 {
            break;
        }
        match (field_num, wire_type) {
            (1, 2) => {
                let Ok((slice, next)) = read_len_delim(meta_bytes, after_tag) else {
                    break;
                };
                if !created_seen {
                    created_seen = true;
                    out.created_sec = parse_timestamp_sec(slice);
                }
                offset = next;
            }
            (7, 2) => {
                let Ok((slice, next)) = read_len_delim(meta_bytes, after_tag) else {
                    break;
                };
                if !finished_seen {
                    finished_seen = true;
                    out.finished_sec = parse_timestamp_sec(slice);
                }
                offset = next;
            }
            (9, 2) => {
                let Ok((usage_bytes, next)) = read_len_delim(meta_bytes, after_tag) else {
                    break;
                };
                if !out.has_usage {
                    out.has_usage = true;
                    usage_model_id = parse_step_usage_submsg(usage_bytes, &mut out);
                }
                offset = next;
            }
            (11, 0) => {
                let Ok((val, next)) = read_varint(meta_bytes, after_tag) else {
                    break;
                };
                if fallback_model_id.is_none() {
                    fallback_model_id = Some(val);
                }
                offset = next;
            }
            _ => {
                let Ok(next) = skip_field(meta_bytes, after_tag, wire_type) else {
                    break;
                };
                offset = next;
            }
        }
    }

    out.model_id = usage_model_id
        .filter(|&id| id > 0)
        .or_else(|| fallback_model_id.filter(|&id| id > 0))
        .unwrap_or(0);
    out
}

fn parse_step_usage_submsg(usage_bytes: &[u8], out: &mut PlannerStepMeta) -> Option<u64> {
    let mut model_id: Option<u64> = None;
    let mut uncached_seen = false;
    let mut total_gen_seen = false;
    let mut cached_seen = false;
    let mut think_seen = false;
    let mut out_seen = false;

    let mut offset = 0usize;
    while offset < usage_bytes.len() {
        let Ok((tag, after_tag)) = read_varint(usage_bytes, offset) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        if field_num == 0 {
            break;
        }
        if wire_type == 0 {
            let Ok((val, next)) = read_varint(usage_bytes, after_tag) else {
                break;
            };
            match field_num {
                1 if model_id.is_none() => model_id = Some(val),
                2 if !uncached_seen => {
                    uncached_seen = true;
                    out.uncached_in = val;
                }
                3 if !total_gen_seen => {
                    total_gen_seen = true;
                    out.total_gen = val;
                }
                5 if !cached_seen => {
                    cached_seen = true;
                    out.cached_in = val;
                }
                9 if !think_seen => {
                    think_seen = true;
                    out.think_raw = val;
                }
                10 if !out_seen => {
                    out_seen = true;
                    out.out_raw = val;
                }
                _ => {}
            }
            offset = next;
        } else {
            let Ok(next) = skip_field(usage_bytes, after_tag, wire_type) else {
                break;
            };
            offset = next;
        }
    }
    model_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_oauth_info_with_metadata_gmail_gcp_tos() {
        let payload = create_oauth_info_with_metadata(
            "fake_access_token",
            "fake_refresh_token",
            1700000000,
            Some(true),
            Some("fake_id_token"),
        );

        let has_field_6 = payload.windows(2).any(|w| w == [0x30, 0x01]);
        assert!(
            has_field_6,
            "Protobuf must encode field 6 when is_gcp_tos is Some(true)"
        );
    }

    #[test]
    fn test_create_oauth_info_with_metadata_gmail_personal() {
        let payload = create_oauth_info_with_metadata(
            "fake_access_token",
            "fake_refresh_token",
            1700000000,
            None,
            Some("fake_id_token"),
        );

        let has_field_6 = payload.windows(2).any(|w| w == [0x30, 0x01]);
        assert!(
            !has_field_6,
            "Protobuf must NOT encode field 6 when is_gcp_tos is None"
        );
    }

    #[test]
    fn test_truncated_protobuf_never_panics() {
        assert!(remove_unified_topic_entry(&[0x09, 0x01, 0x02], "k").is_err());
        assert!(remove_unified_topic_entry(&[0x0d, 0x01], "k").is_err());
        assert!(remove_unified_topic_entry(&[0x0a, 0x7f, 0x01], "k").is_err());
        assert!(extract_email_from_unified_user_status(&[0x0a, 0x7f, 0x01]).is_none());
    }

    #[test]
    fn test_parse_planner_step_meta_complete_and_truncated_tolerance() {
        let t1 = [encode_varint_field(1, 1_700_000_000), encode_varint_field(2, 500_000_000)].concat();
        let t7 = [encode_varint_field(1, 1_700_000_004), encode_varint_field(2, 500_000_000)].concat();
        let usage = [
            encode_varint_field(1, 42),
            encode_varint_field(2, 120),
            encode_varint_field(5, 880),
            encode_varint_field(9, 50),
            encode_varint_field(10, 150),
        ]
        .concat();
        let mut meta = [
            encode_len_delim_field(1, &t1),
            encode_len_delim_field(7, &t7),
            encode_len_delim_field(9, &usage),
        ]
        .concat();

        let parsed = parse_planner_step_meta(&meta);
        assert!(parsed.has_usage);
        assert_eq!(parsed.model_id, 42);
        assert_eq!(parsed.uncached_in, 120);
        assert_eq!(parsed.cached_in, 880);
        assert_eq!(parsed.think_and_out(), (50, 150));
        assert_eq!(parsed.effective_gen_tokens(), 200);
        assert!((parsed.finished_sec - parsed.created_sec - 4.0).abs() < 1e-6);

        // 末尾追加截断长度前缀字段时仍应保留前序已解析字段
        meta.extend_from_slice(&[0x7a, 0x7f, 0x01]);
        let truncated = parse_planner_step_meta(&meta);
        assert_eq!(truncated, parsed);
    }
}
