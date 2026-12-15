use aes::Aes128;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeDecrypt as _, KeyIvInit as _};
use reqwest::StatusCode;
use url::Url;

use super::{DEFAULT_USER_AGENT, EdgeHttpClient};
use crate::error::InfraError;

pub const DEFAULT_IMAGE_ORIGIN: &str = "https://pic.hfdqcn.cn";
pub const DEFAULT_WEBP_BASE: &str = "https://new2.hfdqcn.cn";
const LEGACY_IMAGE_HOSTS: [&str; 1] = ["pic.qnlycc.cn"];
const WEBP_ALLOWED_HOSTS: [&str; 5] = [
    "pic.hfdqcn.cn",
    "new.hfdqcn.cn",
    "image.hfdqcn.cn",
    "pic.aluxvl.cn",
    "huangguoai.com",
];
const SITE_ORIGIN: &str = "https://huangguoai.com";
const COVER_RENEW_LEAD_SECS: u64 = 300;
const COVER_AES_KEY: [u8; 16] = *b"f5d965df75336270";
const COVER_AES_IV: [u8; 16] = *b"97b60394abc2fbe1";

type Aes128CbcDecryptor = cbc::Decryptor<Aes128>;

#[must_use]
pub fn sniff_plain_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.get(0..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if bytes.get(0..8) == Some(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if matches!(bytes.get(0..6), Some(b"GIF87a" | b"GIF89a")) {
        return Some("image/gif");
    }
    None
}

#[must_use]
pub fn trim_webp_riff_padding(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() >= 12
        && bytes.get(0..4) == Some(b"RIFF")
        && bytes.get(8..12) == Some(b"WEBP")
        && let Some(size_slice) = bytes.get(4..8)
        && let Ok(size_bytes) = <[u8; 4]>::try_from(size_slice)
    {
        let payload_size = u32::from_le_bytes(size_bytes) as usize;
        let riff_end = 8_usize.saturating_add(payload_size);
        if riff_end >= 12 && riff_end < bytes.len() && bytes.len() - riff_end < 16 {
            bytes.truncate(riff_end);
        }
    }
    bytes
}

pub fn decrypt_cover_bytes_raw(raw: &[u8]) -> Result<Vec<u8>, InfraError> {
    if raw.is_empty() {
        return Err(InfraError::Crypto {
            detail: "封面字节载荷为空".to_owned(),
        });
    }
    if sniff_plain_image_mime(raw).is_some() {
        return Ok(raw.to_vec());
    }
    Aes128CbcDecryptor::new(&COVER_AES_KEY.into(), &COVER_AES_IV.into())
        .decrypt_padded_vec::<NoPadding>(raw)
        .map_err(|_| InfraError::Crypto {
            detail: "封面 AES-128-CBC 无填充解密失败".to_owned(),
        })
}

pub fn decrypt_cover_bytes(raw: &[u8]) -> Result<Vec<u8>, InfraError> {
    decrypt_cover_bytes_raw(raw).map(trim_webp_riff_padding)
}

#[must_use]
pub fn resolve_cover_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(migrated) = replace_legacy_image_origin(trimmed) {
        return migrated;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_owned();
    }
    if trimmed.starts_with("//") {
        return format!("https:{trimmed}");
    }
    let suffix = trimmed.trim_start_matches('/');
    format!("{DEFAULT_IMAGE_ORIGIN}/{suffix}")
}

fn replace_legacy_image_origin(raw_url: &str) -> Option<String> {
    let after_scheme = raw_url
        .strip_prefix("https://")
        .or_else(|| raw_url.strip_prefix("http://"))?;
    let (host, rest) = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => after_scheme.split_at(idx),
        None => (after_scheme, ""),
    };
    if LEGACY_IMAGE_HOSTS
        .iter()
        .any(|legacy| host.eq_ignore_ascii_case(legacy))
    {
        return Some(format!("{DEFAULT_IMAGE_ORIGIN}{rest}"));
    }
    None
}

#[must_use]
pub fn build_webp_candidate_url(src: &str) -> Option<String> {
    let base = Url::parse(SITE_ORIGIN).ok()?;
    let parsed = base.join(src.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    if !WEBP_ALLOWED_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return None;
    }
    let path = parsed.path();
    if !has_webp_convertible_ext(path) || path.starts_with("/static/") {
        return None;
    }
    if parsed
        .origin()
        .ascii_serialization()
        .eq_ignore_ascii_case(SITE_ORIGIN)
        && path.starts_with("/upload/")
    {
        return None;
    }
    Some(format!("{DEFAULT_WEBP_BASE}{path}.webp"))
}

#[must_use]
pub fn should_prefer_webp_candidate(src: &str) -> bool {
    let clean = src
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    clean.ends_with(".png") || clean.ends_with(".bmp")
}

#[must_use]
pub fn parse_renewable_cover_auth_expiry(url_str: &str) -> Option<u64> {
    let parsed = Url::parse(url_str).ok()?;
    let expected = Url::parse(DEFAULT_IMAGE_ORIGIN).ok()?;
    if parsed.origin() != expected.origin() {
        return None;
    }
    let auth_key = parsed
        .query_pairs()
        .find_map(|(k, v)| (k == "auth_key").then(|| v.into_owned()))?;
    parse_cover_auth_key_expiry(&auth_key)
}

fn parse_cover_auth_key_expiry(auth_key: &str) -> Option<u64> {
    let (ts_str, rest) = auth_key.split_once("-0-0-")?;
    if ts_str.is_empty() || !ts_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if rest.len() != 32
        || !rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    ts_str.parse::<u64>().ok()
}

fn has_webp_convertible_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".bmp")
}

pub async fn fetch_cover_raw_bytes(
    http: &reqwest::Client,
    raw_cover_url: &str,
    now_secs: u64,
    edge_renewer: Option<&EdgeHttpClient>,
) -> Result<Vec<u8>, InfraError> {
    let resolved = resolve_cover_url(raw_cover_url);
    if resolved.is_empty() {
        return Err(InfraError::InvalidPath {
            detail: "封面地址不能为空".to_owned(),
        });
    }

    if should_prefer_webp_candidate(&resolved)
        && let Some(webp_url) = build_webp_candidate_url(&resolved)
        && let Ok((status, bytes)) = fetch_bytes_with_retry(http, &webp_url).await
        && status.is_success()
        && !bytes.is_empty()
        && decrypt_cover_bytes(&bytes).is_ok()
    {
        return Ok(bytes);
    }

    fetch_original_cover_bytes(http, &resolved, now_secs, edge_renewer).await
}

pub async fn fetch_and_decrypt_cover_bytes(
    http: &reqwest::Client,
    raw_cover_url: &str,
    now_secs: u64,
    edge_renewer: Option<&EdgeHttpClient>,
) -> Result<Vec<u8>, InfraError> {
    let raw = fetch_cover_raw_bytes(http, raw_cover_url, now_secs, edge_renewer).await?;
    decrypt_cover_bytes(&raw)
}

async fn fetch_original_cover_bytes(
    http: &reqwest::Client,
    resolved: &str,
    now_secs: u64,
    edge_renewer: Option<&EdgeHttpClient>,
) -> Result<Vec<u8>, InfraError> {
    let renewable_expiry = parse_renewable_cover_auth_expiry(resolved);
    let mut target = resolved.to_owned();
    let mut renewed = false;

    if let (Some(edge), Some(exp)) = (edge_renewer, renewable_expiry)
        && now_secs.saturating_add(COVER_RENEW_LEAD_SECS) >= exp
        && let Ok(fresh) = edge.renew_cover_url(resolved).await
    {
        target = fresh;
        renewed = true;
    }

    let (status, bytes) = fetch_bytes_with_retry(http, &target).await?;
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        && !renewed
        && renewable_expiry.is_some()
        && let Some(edge) = edge_renewer
        && let Ok(fresh) = edge.renew_cover_url(resolved).await
    {
        let (retry_status, retry_bytes) = fetch_bytes_with_retry(http, &fresh).await?;
        if retry_status.is_success() && !retry_bytes.is_empty() {
            return Ok(retry_bytes);
        }
        return Err(InfraError::Protocol {
            detail: format!("续签封面拉取失败，状态码 {retry_status}"),
        });
    }

    if !status.is_success() || bytes.is_empty() {
        return Err(InfraError::Protocol {
            detail: format!("拉取封面资源返回状态码 {status}"),
        });
    }
    Ok(bytes)
}

async fn fetch_bytes_with_retry(
    http: &reqwest::Client,
    url: &str,
) -> Result<(StatusCode, Vec<u8>), InfraError> {
    for attempt in 0..2_u8 {
        match http
            .get(url)
            .header(reqwest::header::USER_AGENT, DEFAULT_USER_AGENT)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                match resp.bytes().await {
                    Ok(bytes) => return Ok((status, bytes.to_vec())),
                    Err(_) if attempt == 0 => continue,
                    Err(err) => return Err(InfraError::Http(err)),
                }
            }
            Err(_) if attempt == 0 => continue,
            Err(err) => return Err(InfraError::Http(err)),
        }
    }
    Err(InfraError::Protocol {
        detail: "拉取封面资源重试后仍失败".to_owned(),
    })
}
