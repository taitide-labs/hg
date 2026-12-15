use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

pub const V1_KNOWN_PREFIX: &str =
    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://tp";

#[must_use]
pub fn decode_v1_manifest(text: &str) -> String {
    if text.trim_start().starts_with("#EXTM3U") {
        return text.to_owned();
    }

    let mut current = text.as_bytes().to_vec();
    for _ in 0..4 {
        let Some(decoded) = decode_base64_prefix(&current) else {
            break;
        };
        if starts_with_extm3u(&decoded) {
            return bytes_to_utf8_or_latin1(&decoded);
        }
        current = decoded;
    }

    if let Some(single_layer) = decode_base64_prefix(text.as_bytes())
        && let Some(xor_key) = derive_xor_key(&single_layer)
    {
        let mut plain = xor_decode(&single_layer, &xor_key);
        if starts_with_extm3u(&plain) {
            truncate_at_endlist(&mut plain);
            return bytes_to_utf8_or_latin1(&plain);
        }
    }

    text.to_owned()
}

#[must_use]
pub fn derive_xor_key(bytes: &[u8]) -> Option<Vec<u8>> {
    let prefix = V1_KNOWN_PREFIX.as_bytes();
    if bytes.len() < prefix.len() {
        return None;
    }

    let keystream: Vec<u8> = bytes
        .iter()
        .zip(prefix.iter())
        .map(|(b, p)| b ^ p)
        .collect();
    let max_period = prefix.len() / 2;

    for period in 1..=max_period {
        let mut matches = true;
        for (idx, &val) in keystream.iter().enumerate().skip(period) {
            if keystream.get(idx % period).copied() != Some(val) {
                matches = false;
                break;
            }
        }
        if matches {
            return keystream.get(..period).map(<[u8]>::to_vec);
        }
    }

    None
}

#[must_use]
pub fn xor_decode(bytes: &[u8], key: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return bytes.to_vec();
    }
    bytes
        .iter()
        .enumerate()
        .map(|(idx, &byte)| byte ^ key.get(idx % key.len()).copied().unwrap_or(0))
        .collect()
}

fn decode_base64_prefix(input: &[u8]) -> Option<Vec<u8>> {
    let mut b64 = String::with_capacity(input.len());
    let mut eq_count = 0_u8;

    for &byte in input {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if eq_count == 0 && is_base64_body_byte(byte) {
            b64.push(char::from(byte));
        } else if byte == b'=' && !b64.is_empty() && eq_count < 2 {
            b64.push('=');
            eq_count = eq_count.saturating_add(1);
        } else {
            break;
        }
    }

    if b64.len() < 8 {
        return None;
    }

    match b64.len() % 4 {
        1 => {
            b64.pop();
        }
        2 => b64.push_str("=="),
        3 => b64.push('='),
        _ => {}
    }

    BASE64_STANDARD.decode(b64.as_bytes()).ok()
}

const fn is_base64_body_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

fn starts_with_extm3u(bytes: &[u8]) -> bool {
    let trimmed = trim_ascii_start_bytes(bytes);
    trimmed.starts_with(b"#EXTM3U")
}

fn trim_ascii_start_bytes(bytes: &[u8]) -> &[u8] {
    let offset = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    bytes.get(offset..).unwrap_or_default()
}

fn truncate_at_endlist(plain: &mut Vec<u8>) {
    const END_MARKER: &[u8] = b"#EXT-X-ENDLIST";
    if let Some(pos) = plain
        .windows(END_MARKER.len())
        .position(|win| win == END_MARKER)
    {
        plain.truncate(pos.saturating_add(END_MARKER.len()));
        plain.push(b'\n');
    }
}

fn bytes_to_utf8_or_latin1(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}
