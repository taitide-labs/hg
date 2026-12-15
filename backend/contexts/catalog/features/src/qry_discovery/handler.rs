use hg_contracts::catalog::{
    Category, HomeFeed, HomeSnapshot, HotKeyword, HotTag, ListRankingRequest, ListSeriesRequest,
    PagedResult, RankingEntry, RankingKind, SearchSeriesRequest, SearchSuggestion, SeriesSummary,
    TagGroup,
};
use hg_contracts::error::ContractError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::CatalogDeps;

use super::codec::{
    extract_data, parse_categories, parse_home_feed, parse_home_latest, parse_hot_keywords,
    parse_hot_tags, parse_paged_series, parse_ranking, parse_search_suggestions, parse_tag_groups,
};
use super::query::{
    UpstreamRoute, categories_route, home_feed_route, home_latest_route, hot_keywords_route,
    hot_tags_route, list_ranking_route, list_series_route, search_series_route,
    search_suggestions_route, tag_groups_route,
};

async fn execute_route<T, F>(
    deps: &CatalogDeps,
    route: &UpstreamRoute,
    context: &str,
    parser: F,
) -> Result<T, ContractError>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(Value) -> Result<T, ContractError>,
{
    let cache_ttl = route.ttl_secs;

    if cache_ttl.is_some() {
        let now = deps.clock.now_epoch_secs();
        if let Some(cached) = deps.cache.read_json::<T>(&route.path, now).await {
            return Ok(cached);
        }
    }

    let envelope = deps
        .upstream
        .request_json(route.scope, "GET", &route.path, None)
        .await
        .map_err(ContractError::from)?;
    let data = extract_data(envelope, context)?;
    let parsed = parser(data)?;

    if let Some(ttl_secs) = cache_ttl {
        let now = deps.clock.now_epoch_secs();
        deps.cache
            .write_json(&route.path, &parsed, now, ttl_secs)
            .await
            .map_err(|err| ContractError::Internal {
                detail: format!("序列化目录缓存失败: {err}"),
            })?;
    }

    Ok(parsed)
}

const SNAPSHOT_KEY_HOME_FEED: &str = "home_feed";
const SNAPSHOT_KEY_CATEGORIES: &str = "categories";
const SNAPSHOT_KEY_RANKING_HOT: &str = "ranking_hot";

async fn save_snapshot_json<T: Serialize>(deps: &CatalogDeps, cache_key: &str, value: &T) {
    let Ok(payload_json) = serde_json::to_string(value) else {
        return;
    };
    let updated_at = i64::try_from(deps.clock.now_epoch_secs()).unwrap_or(i64::MAX);
    drop(
        sqlx::query(
            "INSERT INTO catalog_snapshot_cache (cache_key, payload_json, updated_at_epoch_secs)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET
                 payload_json = excluded.payload_json,
                 updated_at_epoch_secs = excluded.updated_at_epoch_secs",
        )
        .bind(cache_key)
        .bind(payload_json)
        .bind(updated_at)
        .execute(deps.pool())
        .await,
    );
}

async fn read_snapshot_json<T: DeserializeOwned>(deps: &CatalogDeps, cache_key: &str) -> Option<T> {
    let payload_json = sqlx::query_scalar::<_, String>(
        "SELECT payload_json FROM catalog_snapshot_cache WHERE cache_key = ?1",
    )
    .bind(cache_key)
    .fetch_optional(deps.pool())
    .await
    .ok()??;
    serde_json::from_str::<T>(&payload_json).ok()
}

pub async fn cached_home_snapshot(deps: &CatalogDeps) -> Option<HomeSnapshot> {
    let (feed_opt, categories_opt, rankings_opt) = tokio::join!(
        read_snapshot_json::<HomeFeed>(deps, SNAPSHOT_KEY_HOME_FEED),
        read_snapshot_json::<Vec<Category>>(deps, SNAPSHOT_KEY_CATEGORIES),
        read_snapshot_json::<Vec<RankingEntry>>(deps, SNAPSHOT_KEY_RANKING_HOT),
    );
    Some(HomeSnapshot {
        feed: feed_opt?,
        categories: categories_opt?,
        rankings: rankings_opt.unwrap_or_default(),
    })
}

pub async fn home_feed(deps: &CatalogDeps) -> Result<HomeFeed, ContractError> {
    let route = home_feed_route();
    let latest_route = home_latest_route();
    let now_secs = deps.clock.now_epoch_secs();
    let (feed_res, latest_res) = tokio::join!(
        execute_route(deps, &route, "首页聚合", move |data| {
            parse_home_feed(data, now_secs)
        }),
        execute_route(deps, &latest_route, "首页最近更新", move |data| {
            parse_home_latest(data, now_secs)
        }),
    );
    let mut feed = feed_res?;
    if let Ok(latest) = latest_res
        && !latest.is_empty()
    {
        feed.latest = latest;
    }
    save_snapshot_json(deps, SNAPSHOT_KEY_HOME_FEED, &feed).await;
    Ok(feed)
}

pub async fn categories(deps: &CatalogDeps) -> Result<Vec<Category>, ContractError> {
    let route = categories_route();
    let cats = execute_route(deps, &route, "频道分类", parse_categories).await?;
    save_snapshot_json(deps, SNAPSHOT_KEY_CATEGORIES, &cats).await;
    Ok(cats)
}

pub async fn tag_groups(deps: &CatalogDeps) -> Result<Vec<TagGroup>, ContractError> {
    let route = tag_groups_route();
    execute_route(deps, &route, "标签分组", parse_tag_groups).await
}

pub async fn list_series(
    deps: &CatalogDeps,
    request: ListSeriesRequest,
) -> Result<PagedResult<SeriesSummary>, ContractError> {
    let page_req = request.page;
    let route = list_series_route(&request)?;
    let now_secs = deps.clock.now_epoch_secs();
    execute_route(deps, &route, "剧目列表", move |data| {
        parse_paged_series(data, page_req, "剧目列表", now_secs)
    })
    .await
}

pub async fn list_ranking(
    deps: &CatalogDeps,
    request: ListRankingRequest,
) -> Result<PagedResult<RankingEntry>, ContractError> {
    let kind = request.kind;
    let page_req = request.page;
    let route = list_ranking_route(request);
    let now_secs = deps.clock.now_epoch_secs();
    let paged = execute_route(deps, &route, "排行榜", move |data| {
        parse_ranking(data, kind, page_req, now_secs)
    })
    .await?;
    if kind == RankingKind::Hot && page_req.page.get() == 1 {
        save_snapshot_json(deps, SNAPSHOT_KEY_RANKING_HOT, &paged.items).await;
    }
    Ok(paged)
}

pub async fn search_series(
    deps: &CatalogDeps,
    request: SearchSeriesRequest,
) -> Result<PagedResult<SeriesSummary>, ContractError> {
    let page_req = request.page;
    let route = search_series_route(&request)?;
    let now_secs = deps.clock.now_epoch_secs();
    execute_route(deps, &route, "全文检索", move |data| {
        parse_paged_series(data, page_req, "全文检索", now_secs)
    })
    .await
}

pub async fn search_suggestions(
    deps: &CatalogDeps,
    keyword: String,
) -> Result<SearchSuggestion, ContractError> {
    let Some(route) = search_suggestions_route(&keyword) else {
        return Ok(SearchSuggestion {
            series: Vec::new(),
            phrases: Vec::new(),
            tags: Vec::new(),
        });
    };
    let now_secs = deps.clock.now_epoch_secs();
    execute_route(deps, &route, "搜索建议", move |data| {
        parse_search_suggestions(data, now_secs)
    })
    .await
}

pub async fn hot_keywords(deps: &CatalogDeps) -> Result<Vec<HotKeyword>, ContractError> {
    let route = hot_keywords_route();
    execute_route(deps, &route, "热搜词", parse_hot_keywords).await
}

pub async fn hot_tags(deps: &CatalogDeps) -> Result<Vec<HotTag>, ContractError> {
    let route = hot_tags_route();
    execute_route(deps, &route, "热门标签", parse_hot_tags).await
}
