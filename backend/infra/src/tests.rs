use std::sync::Arc;

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeEncrypt as _, KeyIvInit as _};
use hg_backend_contracts::catalog::CdnAuthHeaders;
use hg_backend_contracts::viewing::PlaybackHaltPort as _;
use hg_contracts::ids::{EpisodeKey, EpisodeNumber, SeriesId};
use tempfile::tempdir;

use crate::clock::{Clock as _, FixedClock};
use crate::db::LocalDatabase;
use crate::edge_crypto::{
    DEFAULT_IMAGE_ORIGIN, EdgeChannelScope, build_aad, build_webp_candidate_url,
    canonicalize_public_path, decrypt_cover_bytes, decrypt_envelope_payload, derive_session_keys,
    encrypt_envelope_payload, is_direct_public_get_eligible, parse_renewable_cover_auth_expiry,
    resolve_cover_url, should_prefer_webp_candidate, sniff_plain_image_mime,
};
use crate::loopback_proxy::LoopbackProxyHandle;
use crate::storage::StorageLayout;
use crate::v1_manifest::{V1_KNOWN_PREFIX, decode_v1_manifest};

type Aes128CbcEncryptor = cbc::Encryptor<Aes128>;

#[tokio::test]
async fn sqlite_migration_creates_all_tables_and_seed_rows() {
    let db = LocalDatabase::open_in_memory()
        .await
        .expect("in-memory sqlite should open and migrate");

    let policy_row: (String, i64, i64) = sqlx::query_as(
        "SELECT preferred_profile, wifi_only, max_concurrent_tasks FROM offline_download_policy WHERE id = 1",
    )
    .fetch_one(db.pool())
    .await
    .expect("download policy seed row should exist");
    assert_eq!(policy_row, ("hevc".to_owned(), 1, 2));

    let pref_row: (String, i64, i64) = sqlx::query_as(
        "SELECT preferred_profile, playback_cache_limit_mb, default_rate_hundredths FROM viewing_playback_preference WHERE id = 1",
    )
    .fetch_one(db.pool())
    .await
    .expect("playback preference seed row should exist");
    assert_eq!(pref_row, ("hevc".to_owned(), 512, 100));

    let redundant_idx: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_offline_episodes_series'",
    )
    .fetch_optional(db.pool())
    .await
    .expect("query redundant index");
    assert!(redundant_idx.is_none());

    let new_table: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'viewing_episode_progress'",
    )
    .fetch_optional(db.pool())
    .await
    .expect("query viewing_episode_progress");
    assert!(new_table.is_some());

    let offline_series_idx: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_offline_series_updated'",
    )
    .fetch_optional(db.pool())
    .await
    .expect("query offline series index");
    assert!(offline_series_idx.is_some());

    db.close().await;
}

#[tokio::test]
async fn storage_layout_physically_isolates_cache_from_offline_library() {
    let root = tempdir().expect("tempdir should create");
    let data_root = root.path().join("data");
    let cache_root = root.path().join("cache");

    assert!(StorageLayout::new(&cache_root, &cache_root).is_err());

    let layout =
        StorageLayout::new(&data_root, &cache_root).expect("isolated roots should succeed");
    layout.ensure_dirs().await.expect("dirs should create");

    let key = EpisodeKey::new(
        SeriesId::try_from(7).expect("valid series id"),
        EpisodeNumber::try_from(2).expect("valid ep num"),
    );
    let staging_dir = layout.staging_episode_dir(key);
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .expect("staging dir should create");
    tokio::fs::write(staging_dir.join("index.m3u8"), b"#EXTM3U\n")
        .await
        .expect("staging playlist should write");

    let committed = layout
        .commit_staging_episode(key)
        .await
        .expect("commit should rename atomically");
    assert!(committed.join("index.m3u8").exists());

    tokio::fs::write(layout.catalog_cache_dir().join("feed.json"), b"{}")
        .await
        .expect("catalog cache file should write");
    tokio::fs::write(layout.playback_cache_dir().join("seg0.ts"), b"12345")
        .await
        .expect("playback cache file should write");

    let freed_catalog = layout
        .clear_catalog_cache()
        .await
        .expect("clear catalog cache");
    let freed_playback = layout
        .clear_playback_cache()
        .await
        .expect("clear playback cache");
    assert_eq!(freed_catalog, 2);
    assert_eq!(freed_playback, 5);
    assert!(committed.join("index.m3u8").exists());

    assert!(layout.resolve_offline_library_path("../escape").is_err());
    layout
        .remove_offline_rel_dir_with_retry("s7/e2")
        .await
        .expect("remove offline dir should succeed");
    assert!(!committed.exists());
}

#[test]
fn cover_decryption_sniffs_safe_headers_and_decrypts_no_padding_with_riff_trim() {
    let png = b"\x89PNG\r\n\x1a\n1234";
    assert_eq!(sniff_plain_image_mime(png), Some("image/png"));
    assert_eq!(
        decrypt_cover_bytes(png).expect("plain png should pass through"),
        png
    );

    let gif = b"GIF89a123456";
    assert_eq!(sniff_plain_image_mime(gif), Some("image/gif"));

    let jpeg_like = [0xFF_u8, 0xD8, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(sniff_plain_image_mime(&jpeg_like), None);

    let key: [u8; 16] = *b"f5d965df75336270";
    let iv: [u8; 16] = *b"97b60394abc2fbe1";
    let mut webp_padded = Vec::new();
    webp_padded.extend_from_slice(b"RIFF");
    webp_padded.extend_from_slice(&12_u32.to_le_bytes());
    webp_padded.extend_from_slice(b"WEBP");
    webp_padded.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let true_len = webp_padded.len();
    webp_padded.resize(32, 0);

    let mut enc_buf = webp_padded.clone();
    let encrypted = Aes128CbcEncryptor::new(&key.into(), &iv.into())
        .encrypt_padded::<NoPadding>(&mut enc_buf, 32)
        .expect("encrypt no padding")
        .to_vec();

    let decrypted = decrypt_cover_bytes(&encrypted).expect("encrypted cover should decrypt");
    assert_eq!(decrypted.len(), true_len);
    assert_eq!(
        decrypted,
        webp_padded.get(..true_len).expect("valid prefix")
    );
}

#[test]
fn cover_url_resolution_webp_routing_and_renewal_eligibility() {
    assert_eq!(DEFAULT_IMAGE_ORIGIN, "https://pic.hfdqcn.cn");
    assert_eq!(
        resolve_cover_url("/upload_01/a.jpg"),
        "https://pic.hfdqcn.cn/upload_01/a.jpg"
    );
    assert_eq!(
        resolve_cover_url("https://pic.qnlycc.cn/upload_01/a.jpg?auth_key=1"),
        "https://pic.hfdqcn.cn/upload_01/a.jpg?auth_key=1"
    );

    assert_eq!(
        build_webp_candidate_url("https://pic.hfdqcn.cn/upload_01/a.png?auth_key=123").as_deref(),
        Some("https://new2.hfdqcn.cn/upload_01/a.png.webp")
    );
    assert_eq!(
        build_webp_candidate_url("https://huangguoai.com/upload/a.jpg"),
        None
    );
    assert_eq!(
        build_webp_candidate_url("https://pic.hfdqcn.cn/static/a.png"),
        None
    );
    assert_eq!(
        build_webp_candidate_url("https://other.example.com/a.png"),
        None
    );
    assert!(should_prefer_webp_candidate(
        "https://pic.hfdqcn.cn/a.png?auth_key=1"
    ));
    assert!(should_prefer_webp_candidate("https://pic.hfdqcn.cn/a.BMP"));
    assert!(!should_prefer_webp_candidate("https://pic.hfdqcn.cn/a.jpg"));
    assert!(!should_prefer_webp_candidate(
        "https://pic.hfdqcn.cn/a.jpeg"
    ));

    assert_eq!(
        parse_renewable_cover_auth_expiry(
            "https://pic.hfdqcn.cn/upload_01/a.jpg?auth_key=1797356731-0-0-b570e8dd569b6d969c1d6060bb9321fb"
        ),
        Some(1_797_356_731)
    );
    assert_eq!(
        parse_renewable_cover_auth_expiry("https://new2.hfdqcn.cn/a.png.webp"),
        None
    );
}

#[test]
fn direct_public_get_whitelist_and_v1_manifest_decoder() {
    assert!(is_direct_public_get_eligible(
        "GET",
        "/api/videos?page=1&size=20&sort=hot_window&is_original=1"
    ));
    assert!(is_direct_public_get_eligible(
        "GET",
        "/api/videos/category/ai-duanju?page=1&size=20&sort=new"
    ));
    assert!(is_direct_public_get_eligible(
        "GET",
        "/api/search/suggest?type=video&q=%E9%83%BD%E5%B8%82"
    ));
    assert!(!is_direct_public_get_eligible(
        "GET",
        "/api/videos?page=1&sort=random"
    ));
    assert!(!is_direct_public_get_eligible(
        "GET",
        "/api/videos?page=01&size=20"
    ));
    assert!(!is_direct_public_get_eligible(
        "GET",
        "/api/videos?page=1;size=20"
    ));
    assert!(!is_direct_public_get_eligible("GET", "/api/home"));

    let sample_m3u8 = format!(
        "{V1_KNOWN_PREFIX}2.hfdqcn.cn/v/crypt.key\"\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(decode_v1_manifest(&sample_m3u8), sample_m3u8);

    let b1 = BASE64_STANDARD.encode(sample_m3u8.as_bytes());
    let b2 = format!("{}!junk!", BASE64_STANDARD.encode(b1.as_bytes()));
    assert_eq!(decode_v1_manifest(&b2), sample_m3u8);

    let xor_key = b"secretKey17Bytes!";
    let mut xored: Vec<u8> = sample_m3u8
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ xor_key.get(i % xor_key.len()).copied().unwrap_or(0))
        .collect();
    xored.extend_from_slice(b"trailing-junk");
    let encoded_xor = format!("{}\n", BASE64_STANDARD.encode(&xored));
    assert_eq!(decode_v1_manifest(&encoded_xor), sample_m3u8);
}

#[test]
fn edge_crypto_roundtrips_and_rejects_tampered_aad() {
    let shared_secret = [0x42_u8; 32];
    let salt = [0x11_u8; 32];
    let (req_key, res_key, info) = derive_session_keys(
        &shared_secret,
        &salt,
        EdgeChannelScope::Playback,
        "site-a",
        "kid-1",
        "sid-9",
    )
    .expect("hkdf derivation should succeed");
    assert_ne!(req_key, res_key);

    let aad = build_aad(&info, "req", 1, 1_700_000_000_000);
    let ciphertext = encrypt_envelope_payload(&req_key, 1, &aad, b"hello-drama")
        .expect("encrypt should succeed");
    let plaintext =
        decrypt_envelope_payload(&req_key, 1, &aad, &ciphertext).expect("decrypt should succeed");
    assert_eq!(plaintext, b"hello-drama");

    let tampered_aad = build_aad(&info, "req", 2, 1_700_000_000_000);
    assert!(decrypt_envelope_payload(&req_key, 1, &tampered_aad, &ciphertext).is_err());

    assert_eq!(
        canonicalize_public_path("/api/home?b=2&a=1"),
        "/api/home?a=1&b=2"
    );
}

#[tokio::test]
async fn loopback_proxy_serves_offline_asset_and_halts_with_gone() {
    let root = tempdir().expect("tempdir should create");
    let layout = Arc::new(
        StorageLayout::new(&root.path().join("data"), &root.path().join("cache"))
            .expect("storage layout"),
    );
    layout.ensure_dirs().await.expect("ensure dirs");

    let key = EpisodeKey::new(
        SeriesId::try_from(42).expect("valid series id"),
        EpisodeNumber::try_from(3).expect("valid ep num"),
    );
    let ep_dir = layout.library_episode_dir(key);
    tokio::fs::create_dir_all(&ep_dir)
        .await
        .expect("episode dir");
    tokio::fs::write(ep_dir.join("index.m3u8"), b"#EXTM3U\n#EXT-X-ENDLIST\n")
        .await
        .expect("playlist write");

    let proxy = LoopbackProxyHandle::start(Arc::clone(&layout))
        .await
        .expect("loopback proxy should start");
    let url = proxy
        .register_offline_episode(key, "s42/e3/index.m3u8")
        .expect("register offline episode");

    let client = reqwest::Client::new();
    let ok_resp = client.get(&url).send().await.expect("GET playlist");
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    let body = ok_resp.text().await.expect("playlist body");
    assert!(body.contains("#EXTM3U"));

    proxy
        .halt_episode(key)
        .await
        .expect("halt episode should succeed");
    let gone_resp = client.get(&url).send().await.expect("GET after halt");
    assert_eq!(gone_resp.status(), reqwest::StatusCode::GONE);

    proxy.shutdown();
}

async fn spawn_fake_cdn_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake cdn");
    let cdn_addr = listener.local_addr().expect("cdn local addr");

    let handle = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let has_auth = req
                        .headers()
                        .get("x-cdn-auth")
                        .and_then(|v| v.to_str().ok())
                        == Some("token-123");
                    let has_app =
                        req.headers().get("x-cdn-app").and_then(|v| v.to_str().ok()) == Some("150");
                    if !has_auth || !has_app {
                        return Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Full::new(Bytes::new()))
                                .expect("403"),
                        );
                    }
                    let resp = match req.uri().path() {
                        "/v/index.m3u8" => Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/vnd.apple.mpegurl")
                            .body(Full::new(Bytes::from(
                                "#EXTM3U\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n",
                            )))
                            .expect("manifest"),
                        "/v/seg0.ts" => Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "video/mp2t")
                            .body(Full::new(Bytes::from_static(b"TS-DATA")))
                            .expect("seg0"),
                        _ => Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::new()))
                            .expect("404"),
                    };
                    Ok(resp)
                });
                drop(http1::Builder::new().serve_connection(io, svc).await);
            });
        }
    });
    (cdn_addr, handle)
}

#[tokio::test]
async fn loopback_proxy_forwards_online_hls_with_cdn_headers_and_rewrites_uris() {
    let (cdn_addr, cdn_task) = spawn_fake_cdn_server().await;
    let root = tempdir().expect("tempdir should create");
    let layout = Arc::new(
        StorageLayout::new(&root.path().join("data"), &root.path().join("cache"))
            .expect("storage layout"),
    );
    layout.ensure_dirs().await.expect("ensure dirs");
    let proxy = LoopbackProxyHandle::start(layout)
        .await
        .expect("loopback proxy");
    let key = EpisodeKey::new(
        SeriesId::try_from(7).expect("series 7"),
        EpisodeNumber::try_from(1).expect("ep 1"),
    );
    let proxied = proxy
        .register_online_stream(
            key,
            &format!("http://{cdn_addr}/v/index.m3u8"),
            &[
                ("x-cdn-auth".to_owned(), "token-123".to_owned()),
                ("x-cdn-app".to_owned(), "150".to_owned()),
            ],
        )
        .expect("register online stream");

    let client = reqwest::Client::new();
    let manifest_body = client
        .get(&proxied)
        .send()
        .await
        .expect("get manifest")
        .text()
        .await
        .expect("manifest text");
    let seg_path = manifest_body
        .lines()
        .find(|line| line.starts_with("/online/"))
        .expect("rewritten segment line");
    let seg_url = format!("{}{seg_path}", proxy.base_url());
    let seg_bytes = client
        .get(&seg_url)
        .send()
        .await
        .expect("get seg0")
        .bytes()
        .await
        .expect("seg0 bytes");
    assert_eq!(seg_bytes.as_ref(), b"TS-DATA");

    proxy.halt_episode(key).await.expect("halt online");
    let after_halt = client.get(&proxied).send().await.expect("after halt");
    assert_eq!(after_halt.status(), reqwest::StatusCode::GONE);

    proxy.shutdown();
    drop(cdn_task);
}

#[tokio::test]
async fn loopback_proxy_decrypts_and_disk_caches_cover_images() {
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let dir = tempdir().expect("temp dir");
    let storage = Arc::new(
        StorageLayout::new(&dir.path().join("data"), &dir.path().join("cache")).expect("layout"),
    );
    storage.ensure_dirs().await.expect("ensure dirs");

    let plain_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4, 5, 6, 7, 8,
    ];
    let mut enc_buf = plain_png.to_vec();
    let encrypted = Aes128CbcEncryptor::new(
        &(*b"f5d965df75336270").into(),
        &(*b"97b60394abc2fbe1").into(),
    )
    .encrypt_padded::<NoPadding>(&mut enc_buf, plain_png.len())
    .expect("encrypt no padding")
    .to_vec();
    let encrypted_bytes = Bytes::from(encrypted);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let cdn_addr = listener.local_addr().expect("addr");
    let cdn_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let body = encrypted_bytes.clone();
            let svc = service_fn(move |_req: Request<Incoming>| {
                let body = body.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(body))
                            .expect("resp"),
                    )
                }
            });
            drop(http1::Builder::new().serve_connection(io, svc).await);
        }
    });

    let proxy = LoopbackProxyHandle::start(Arc::clone(&storage))
        .await
        .expect("start proxy");
    let remote_cover = format!("http://{cdn_addr}/cover/101.png");
    let proxied = proxy.cover_proxy_url(&remote_cover);
    assert!(proxied.starts_with(&format!("{}/cover/", proxy.base_url())));

    let client = reqwest::Client::new();
    let first = client.get(&proxied).send().await.expect("first fetch");
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    assert_eq!(
        first
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(first.bytes().await.expect("bytes").as_ref(), plain_png);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let size = StorageLayout::dir_size_bytes(storage.catalog_cache_dir())
            .await
            .unwrap_or(0);
        if size >= plain_png.len() as u64 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background cover cache write, dir size={size}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    drop(cdn_task);

    let second = client
        .get(&proxied)
        .send()
        .await
        .expect("cached offline fetch");
    assert_eq!(second.status(), reqwest::StatusCode::OK);
    assert_eq!(
        second.bytes().await.expect("cached bytes").as_ref(),
        plain_png
    );

    proxy.shutdown();
}

#[test]
fn fixed_clock_advances_deterministically() {
    let clock = FixedClock::new(1_700_000_000);
    assert_eq!(clock.now_epoch_secs(), 1_700_000_000);
    clock.advance_secs(60);
    assert_eq!(clock.now_epoch_secs(), 1_700_000_060);
    assert_eq!(clock.now_epoch_millis(), 1_700_000_060_000);
}

#[test]
fn optimize_cover_bytes_downscales_oversized_images_and_shrinks_payload() {
    let mut img = image::RgbImage::new(1200, 1800);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([
            u8::try_from((x * 3) % 255).unwrap_or(0),
            u8::try_from((y * 5) % 255).unwrap_or(0),
            u8::try_from((x + y) % 255).unwrap_or(0),
        ]);
    }
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");

    let optimized = crate::cover_cache::optimize_cover_bytes(&png_bytes);
    let decoded = image::load_from_memory(&optimized).expect("optimized image must decode");
    assert!(decoded.width() <= 600 && decoded.height() <= 600);
    assert!(optimized.len() < png_bytes.len());
}

#[tokio::test]
async fn cover_cache_store_evicts_least_recently_used_entries_over_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        StorageLayout::new(&temp.path().join("data"), &temp.path().join("cache")).expect("storage"),
    );
    storage.ensure_dirs().await.expect("ensure dirs");
    let db = LocalDatabase::open_in_memory().await.expect("sqlite");
    let clock = Arc::new(FixedClock::new(1_700_000_000));
    let store = crate::cover_cache::CoverCacheStore::new(
        db.clone(),
        Arc::clone(&storage),
        Arc::clone(&clock) as _,
    );
    store.set_limit_override(Some(20));

    store
        .store_decrypted("https://img.example/1.jpg", b"\xFF\xD8\xFFcover-one-1234")
        .await
        .expect("store 1");
    clock.advance_secs(10);
    store
        .store_decrypted("https://img.example/2.jpg", b"\xFF\xD8\xFFcover-two-1234")
        .await
        .expect("store 2");
    clock.advance_secs(10);
    let _hit = store
        .read("https://img.example/1.jpg")
        .await
        .expect("touch 1");
    clock.advance_secs(10);
    store
        .store_decrypted("https://img.example/3.jpg", b"\xFF\xD8\xFFcover-three-12")
        .await
        .expect("store 3");

    assert!(
        store
            .read("https://img.example/2.jpg")
            .await
            .expect("read 2")
            .is_none(),
        "least recently used cover 2 must be evicted"
    );
    assert!(
        store
            .read("https://img.example/3.jpg")
            .await
            .expect("read 3")
            .is_some()
    );
}

#[tokio::test]
async fn cover_cache_read_serves_existing_disk_file_even_without_sqlite_row() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        StorageLayout::new(&temp.path().join("data"), &temp.path().join("cache")).expect("storage"),
    );
    storage.ensure_dirs().await.expect("ensure dirs");
    let db = LocalDatabase::open_in_memory().await.expect("sqlite");
    let clock = Arc::new(FixedClock::new(1_700_000_000));
    let store = crate::cover_cache::CoverCacheStore::new(db, Arc::clone(&storage), clock);

    let url = "https://img.example/disk-only.jpg";
    let rel = crate::cover_cache::build_cover_rel_path(url);
    let target = storage.catalog_cache_dir().join(rel);
    tokio::fs::create_dir_all(target.parent().expect("parent"))
        .await
        .expect("mkdir");
    tokio::fs::write(&target, b"\xFF\xD8\xFFdisk-fast-path")
        .await
        .expect("write");

    let hit = store.read(url).await.expect("read");
    assert_eq!(
        hit.as_deref(),
        Some(b"\xFF\xD8\xFFdisk-fast-path".as_slice())
    );
}

#[tokio::test]
async fn cover_cache_hits_when_auth_key_rotates_and_preserves_other_queries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        StorageLayout::new(&temp.path().join("data"), &temp.path().join("cache")).expect("storage"),
    );
    storage.ensure_dirs().await.expect("ensure dirs");
    let db = LocalDatabase::open_in_memory().await.expect("sqlite");
    let clock = Arc::new(FixedClock::new(1_700_000_000));
    let store = crate::cover_cache::CoverCacheStore::new(db, Arc::clone(&storage), clock);

    let url_t0 = "https://pic.hfdqcn.cn/upload_01/2026.jpg?auth_key=1795627353-0-0-aaa#frag";
    let url_t1 = "https://pic.hfdqcn.cn/upload_01/2026.jpg?auth_key=1795627999-0-0-bbb";
    assert_eq!(
        crate::cover_cache::build_cover_rel_path(url_t0),
        crate::cover_cache::build_cover_rel_path(url_t1)
    );
    assert_ne!(
        crate::cover_cache::build_cover_rel_path(
            "https://pic.hfdqcn.cn/upload_01/2026.jpg?w=300&auth_key=1"
        ),
        crate::cover_cache::build_cover_rel_path(
            "https://pic.hfdqcn.cn/upload_01/2026.jpg?w=600&auth_key=1"
        )
    );

    store
        .store_decrypted(url_t0, b"\xFF\xD8\xFFcached-cover-jpeg")
        .await
        .expect("store cover");
    let hit = store
        .read(url_t1)
        .await
        .expect("read with rotated auth_key");
    assert_eq!(
        hit.as_deref(),
        Some(b"\xFF\xD8\xFFcached-cover-jpeg".as_slice()),
        "rotating auth_key query param must still hit cached cover on disk"
    );
}

async fn spawn_scoped_cdn_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let cdn_addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let has_auth = req.headers().contains_key("x-cdn-auth");
                    let resp = match req.uri().path() {
                        "/v/index.m3u8" if !has_auth => Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Full::new(Bytes::new()))
                            .expect("403"),
                        "/v/index.m3u8" => Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/vnd.apple.mpegurl")
                            .body(Full::new(Bytes::from(
                                "#EXTM3U\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n",
                            )))
                            .expect("m3u8"),
                        "/v/seg0.ts" if has_auth => Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .body(Full::new(Bytes::new()))
                            .expect("unexpected auth on ts"),
                        "/v/seg0.ts" => Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "video/mp2t")
                            .body(Full::new(Bytes::from_static(b"OK-TS")))
                            .expect("ts"),
                        _ => Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::new()))
                            .expect("404"),
                    };
                    Ok::<_, std::convert::Infallible>(resp)
                });
                drop(http1::Builder::new().serve_connection(io, svc).await);
            });
        }
    });
    (cdn_addr, task)
}

#[tokio::test]
async fn loopback_proxy_respects_m3u8_and_other_cdn_header_flags() {
    let (cdn_addr, task) = spawn_scoped_cdn_server().await;

    let root = tempdir().expect("tempdir");
    let layout = Arc::new(
        StorageLayout::new(&root.path().join("data"), &root.path().join("cache")).expect("layout"),
    );
    layout.ensure_dirs().await.expect("dirs");
    let proxy = LoopbackProxyHandle::start(layout).await.expect("proxy");
    let key = EpisodeKey::new(
        SeriesId::try_from(9).expect("series 9"),
        EpisodeNumber::try_from(1).expect("ep 1"),
    );
    let cdn = CdnAuthHeaders {
        referer: String::new(),
        user_agent: String::new(),
        auth_header_name: Some("x-cdn-auth".to_owned()),
        auth_header_value: Some("tok".to_owned()),
        cdn_app: Some("150".to_owned()),
        m3u8_enabled: true,
        other_enabled: false,
    };
    let proxied = proxy
        .register_online_stream_cdn(key, &format!("http://{cdn_addr}/v/index.m3u8"), &cdn)
        .expect("register");

    let client = reqwest::Client::new();
    let manifest_body = client
        .get(&proxied)
        .send()
        .await
        .expect("get m3u8")
        .text()
        .await
        .expect("m3u8 text");
    let seg_path = manifest_body
        .lines()
        .find(|line| line.starts_with("/online/"))
        .expect("seg line");
    let seg_bytes = client
        .get(format!("{}{seg_path}", proxy.base_url()))
        .send()
        .await
        .expect("get ts")
        .bytes()
        .await
        .expect("ts bytes");
    assert_eq!(seg_bytes.as_ref(), b"OK-TS");
    proxy.shutdown();
    drop(task);
}
