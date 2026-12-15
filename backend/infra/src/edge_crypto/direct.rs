use std::collections::HashSet;

use url::Url;

const DEFAULT_BASE_URL: &str = "https://huangguoai.com";

#[must_use]
pub fn canonicalize_public_path(path_with_query: &str) -> String {
    let Some((path, query)) = path_with_query.split_once('?') else {
        return path_with_query.to_owned();
    };

    let mut pairs: Vec<(&str, &str)> = query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| part.split_once('=').unwrap_or((part, "")))
        .collect();
    pairs.sort_unstable();

    if pairs.is_empty() {
        return path.to_owned();
    }

    let sorted = pairs
        .into_iter()
        .map(|(k, v)| {
            if v.is_empty() {
                k.to_owned()
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{sorted}")
}

#[must_use]
pub fn is_direct_public_get_eligible(method: &str, path_with_query: &str) -> bool {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return false;
    }

    let Ok(base) = Url::parse(DEFAULT_BASE_URL) else {
        return false;
    };
    let Ok(url) = base.join(path_with_query) else {
        return false;
    };
    if url.query().is_some_and(|q| q.contains(';')) {
        return false;
    }

    let Some(allowed) = allowed_query_keys(url.path()) else {
        return false;
    };

    let mut seen = HashSet::new();
    for (key, value) in url.query_pairs() {
        if !allowed.contains(&key.as_ref())
            || !is_valid_param_value(key.as_ref(), value.as_ref())
            || !seen.insert(key.into_owned())
        {
            return false;
        }
    }

    true
}

fn allowed_query_keys(path: &str) -> Option<&'static [&'static str]> {
    match path {
        "/api/search/hot" | "/api/search/tags/hot" => Some(&["type"]),
        "/api/search/suggest" => Some(&["type", "q"]),
        "/api/videos" => Some(&["page", "size", "sort", "is_original", "cate_id", "user_id"]),
        _ => path
            .strip_prefix("/api/videos/category/")
            .filter(|route| is_valid_category_route(route))
            .map(|_| &["page", "size", "sort", "is_original"][..]),
    }
}

fn is_valid_category_route(route: &str) -> bool {
    !route.is_empty()
        && route
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_param_value(key: &str, value: &str) -> bool {
    match key {
        "type" => matches!(value, "" | "video" | "long_video" | "post"),
        "sort" => matches!(
            value,
            "" | "hot" | "new" | "latest" | "collect" | "hot_window"
        ),
        "page" | "size" | "cate_id" | "user_id" => is_positive_int_str(value),
        "is_original" => matches!(value, "0" | "1"),
        "q" => value.encode_utf16().count() <= 200 && !has_control_char(value),
        _ => false,
    }
}

fn is_positive_int_str(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (1..=10).contains(&value.len())
        && (b'1'..=b'9').contains(&first)
        && bytes.all(|b| b.is_ascii_digit())
}

fn has_control_char(value: &str) -> bool {
    value
        .chars()
        .any(|c| matches!(c as u32, 0x00..=0x1F | 0x7F))
}
