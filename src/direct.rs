use serde::{Deserialize, Serialize};

use crate::kernel::CandidateAddr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectInvite {
    pub peer_id: String,
    pub display_name: String,
    pub candidates: Vec<CandidateAddr>,
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | input[i + 2] as u32;
        out.push(B64[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(B64[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(B64[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

fn b64_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'-' | b'+' => Some(62),
        b'_' | b'/' => Some(63),
        _ => None,
    }
}

fn b64url_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let a = b64_val(bytes[i]).ok_or_else(|| "链接编码无效".to_string())?;
        let b = b64_val(*bytes.get(i + 1).ok_or_else(|| "链接已截断".to_string())?)
            .ok_or_else(|| "链接编码无效".to_string())?;
        out.push(((a << 2) | (b >> 4)) as u8);

        if let Some(&c_byte) = bytes.get(i + 2) {
            let c = b64_val(c_byte).ok_or_else(|| "链接编码无效".to_string())?;
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if let Some(&d_byte) = bytes.get(i + 3) {
                let d = b64_val(d_byte).ok_or_else(|| "链接编码无效".to_string())?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
        i += 4;
    }
    Ok(out)
}

pub fn encode_link(invite: &DirectInvite) -> String {
    let json = serde_json::to_vec(invite).unwrap_or_default();
    format!("onetable://join?d={}", b64url_encode(&json))
}

pub fn decode_link(raw: &str) -> Result<DirectInvite, String> {
    let trimmed = raw.trim();
    let payload = trimmed
        .strip_prefix("onetable://join?d=")
        .ok_or_else(|| "链接格式不正确，应以 onetable://join?d= 开头".to_string())?;
    let bytes = b64url_decode(payload)?;
    serde_json::from_slice::<DirectInvite>(&bytes)
        .map_err(|e| format!("无法解析直连链接：{e}"))
}
