use std::num::{NonZeroU16, NonZeroU32};

use hg_contracts::catalog::{ListSeriesRequest, SearchSeriesRequest, SeriesFilter, SeriesSort};
use hg_contracts::ids::{EpisodeKey, EpisodeNumber, PageRequest};
use hg_gateway::contract::AppGateway as _;
use hg_gateway::local::{LocalGateway, LocalGatewayConfig};

fn has_valid_image_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12
            && bytes.get(0..4) == Some(b"RIFF")
            && bytes.get(8..12) == Some(b"WEBP"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "实网冒烟测试按环境变量可选覆盖上游基地址"
)]
fn resolve_live_base_url() -> String {
    std::env::var("HG_UPSTREAM_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| hg_gateway::local::DEFAULT_UPSTREAM_BASE_URL.to_owned())
}

fn page_req(page: u32, size: u16) -> PageRequest {
    PageRequest::new(
        NonZeroU32::new(page).unwrap_or(NonZeroU32::MIN),
        NonZeroU16::new(size).unwrap_or(NonZeroU16::MIN),
    )
}

#[test]
#[ignore = "live upstream smoke test"]
fn live_upstream_catalog_detail_and_playback_smoke() {
    let base_url = resolve_live_base_url();
    let temp = tempfile::tempdir().expect("create live smoke tempdir");
    let data_root = temp.path().join("data");
    let config = LocalGatewayConfig {
        db_path: data_root.join("hg.sqlite"),
        data_root,
        cache_root: temp.path().join("cache"),
        upstream_base_url: base_url.clone(),
    };
    let gateway = LocalGateway::open_with_config(&config)
        .unwrap_or_else(|err| panic!("初始化实网 LocalGateway 失败（base_url={base_url}）: {err}"));
    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");

    let feed = rt
        .block_on(gateway.home_feed())
        .unwrap_or_else(|err| panic!("实网 home_feed 失败（base_url={base_url}）: {err}"));
    assert!(
        !feed.featured.is_empty(),
        "实网精选推荐不应为空（base_url={base_url}）"
    );

    for summary in &feed.featured {
        let detail = rt
            .block_on(gateway.series_detail(summary.id))
            .unwrap_or_else(|err| panic!("实网剧目详情 {} 失败: {err}", summary.id));
        assert!(
            !detail.episodes.is_empty(),
            "实网剧目 {} 分集列表不应为空",
            summary.id
        );
        assert!(
            detail.total_episodes as usize >= detail.episodes.len(),
            "实网剧目 {} total_episodes={} 小于 episodes.len()={}",
            summary.id,
            detail.total_episodes,
            detail.episodes.len()
        );
    }

    for sort in [SeriesSort::Hot, SeriesSort::New] {
        let page1 = rt
            .block_on(gateway.list_series(ListSeriesRequest {
                filter: SeriesFilter::All { category_id: None },
                sort,
                page: page_req(1, 24),
            }))
            .unwrap_or_else(|err| panic!("实网列表 {sort:?} 第1页失败: {err}"));
        let page2 = rt
            .block_on(gateway.list_series(ListSeriesRequest {
                filter: SeriesFilter::All { category_id: None },
                sort,
                page: page_req(2, 24),
            }))
            .unwrap_or_else(|err| panic!("实网列表 {sort:?} 第2页失败: {err}"));
        assert!(!page1.items.is_empty(), "实网列表 {sort:?} 第1页为空");
        assert!(!page2.items.is_empty(), "实网列表 {sort:?} 第2页为空");
        assert_ne!(
            page1.items.first().map(|item| item.id),
            page2.items.first().map(|item| item.id),
            "实网列表 {sort:?} 第1页与第2页首项重复"
        );
    }

    let first_id = feed.featured.first().expect("featured non-empty").id;
    let first_home_cover = &feed.featured.first().expect("featured non-empty").cover_url;
    let http_client = reqwest::Client::new();
    verify_live_covers_and_discovery(&rt, &gateway, &http_client, first_id, first_home_cover);
    verify_live_playback_proxy(&rt, &gateway, &http_client, first_id);
}

fn verify_live_covers_and_discovery(
    rt: &tokio::runtime::Runtime,
    gateway: &LocalGateway,
    http_client: &reqwest::Client,
    first_id: hg_contracts::ids::SeriesId,
    first_home_cover: &str,
) {
    assert!(
        first_home_cover.starts_with("http://127.0.0.1:") && first_home_cover.contains("/cover/"),
        "home cover_url should route through loopback proxy: {first_home_cover}"
    );
    let home_cover_resp = rt
        .block_on(http_client.get(first_home_cover).send())
        .expect("fetch home cover via loopback");
    assert_eq!(home_cover_resp.status().as_u16(), 200);
    let home_cover_bytes = rt
        .block_on(home_cover_resp.bytes())
        .expect("read home cover bytes");
    assert!(
        has_valid_image_magic(&home_cover_bytes),
        "decrypted home cover must have valid image magic (len={})",
        home_cover_bytes.len()
    );

    let first_detail = rt
        .block_on(gateway.series_detail(first_id))
        .expect("detail for cover check");
    let detail_cover_resp = rt
        .block_on(http_client.get(&first_detail.summary.cover_url).send())
        .expect("fetch detail cover via loopback");
    assert_eq!(detail_cover_resp.status().as_u16(), 200);
    let detail_cover_bytes = rt
        .block_on(detail_cover_resp.bytes())
        .expect("read detail cover bytes");
    assert!(
        has_valid_image_magic(&detail_cover_bytes),
        "decrypted detail cover must have valid image magic (len={})",
        detail_cover_bytes.len()
    );

    let duanju_hot_window = rt
        .block_on(gateway.list_series(ListSeriesRequest {
            filter: SeriesFilter::CategoryRoute {
                route: "ai-duanju".to_owned(),
            },
            sort: SeriesSort::HotWindow,
            page: page_req(1, 5),
        }))
        .expect("directPublicGET category ai-duanju hot_window");
    assert!(!duanju_hot_window.items.is_empty());

    let by_tag = rt
        .block_on(gateway.list_series(ListSeriesRequest {
            filter: SeriesFilter::TagSlug {
                slug: "都市".to_owned(),
            },
            sort: SeriesSort::Hot,
            page: page_req(1, 5),
        }))
        .expect("tag filter 都市");
    assert!(!by_tag.items.is_empty());

    let searched = rt
        .block_on(gateway.search_series(SearchSeriesRequest {
            keyword: "神瞳".to_owned(),
            page: page_req(1, 5),
        }))
        .expect("search 神瞳");
    assert!(!searched.items.is_empty());
}

fn verify_live_playback_proxy(
    rt: &tokio::runtime::Runtime,
    gateway: &LocalGateway,
    http_client: &reqwest::Client,
    first_id: hg_contracts::ids::SeriesId,
) {
    let playback = rt
        .block_on(gateway.prepare_episode_playback(EpisodeKey::new(
            first_id,
            EpisodeNumber::new(NonZeroU32::MIN),
        )))
        .unwrap_or_else(|err| panic!("实网起播 {first_id} 第1集失败: {err}"));
    assert!(
        playback.playable_uri.starts_with("http://127.0.0.1:"),
        "实网起播应走回环代理: {}",
        playback.playable_uri
    );

    let m3u8_resp = rt
        .block_on(http_client.get(&playback.playable_uri).send())
        .expect("fetch proxied m3u8");
    assert_eq!(m3u8_resp.status().as_u16(), 200);
    let m3u8_text = rt.block_on(m3u8_resp.text()).expect("read m3u8 text");
    assert!(
        m3u8_text.trim_start().starts_with("#EXTM3U"),
        "decoded proxied manifest must start with #EXTM3U"
    );
    let first_asset = m3u8_text
        .lines()
        .find(|line| line.starts_with("/online/"))
        .expect("rewritten /online/ asset line");
    let base_url_end = playback
        .playable_uri
        .find("/online/")
        .expect("online prefix");
    let asset_url = format!(
        "{}{first_asset}",
        playback
            .playable_uri
            .get(..base_url_end)
            .expect("loopback origin")
    );
    let asset_resp = rt
        .block_on(http_client.get(&asset_url).send())
        .expect("fetch first proxied hls asset");
    assert_eq!(asset_resp.status().as_u16(), 200);
    let asset_bytes = rt
        .block_on(asset_resp.bytes())
        .expect("read first asset bytes");
    assert!(!asset_bytes.is_empty(), "first HLS asset must be non-empty");
}
