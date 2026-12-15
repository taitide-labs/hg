use hg_backend_contracts::catalog::PlaybackTicket;
use hg_backend_contracts::error::PortError;
use hg_contracts::error::ContractError;
use hg_contracts::ids::EpisodeKey;
use hg_infra::edge_crypto::EdgeChannelScope;

use crate::CatalogDeps;

use super::workflow::{
    is_static_play_payload_fresh, m3m_dispatch_path, m3m_static_play_path, parse_dispatch_method,
    parse_playback_ticket, playback_request_path,
};

const M3M_DISPATCH_CACHE_TTL_SECS: u64 = 60;

pub async fn clear_catalog_cache(deps: &CatalogDeps) -> Result<(), ContractError> {
    deps.cache.invalidate_all().await;

    let mut tx = deps
        .pool()
        .begin()
        .await
        .map_err(|err| ContractError::Internal {
            detail: format!("开启清理目录缓存事务失败: {err}"),
        })?;

    sqlx::query("DELETE FROM catalog_cover_cache")
        .execute(&mut *tx)
        .await
        .map_err(|err| ContractError::Internal {
            detail: format!("清理封面缓存表失败: {err}"),
        })?;

    sqlx::query("DELETE FROM catalog_snapshot_cache")
        .execute(&mut *tx)
        .await
        .map_err(|err| ContractError::Internal {
            detail: format!("清理目录快照缓存表失败: {err}"),
        })?;

    tx.commit().await.map_err(|err| ContractError::Internal {
        detail: format!("提交清理目录缓存事务失败: {err}"),
    })?;

    deps.storage
        .clear_catalog_cache()
        .await
        .map_err(|err| ContractError::Internal {
            detail: format!("清理目录缓存目录失败: {err}"),
        })?;

    Ok(())
}

pub(crate) async fn fetch_playback_ticket(
    deps: &CatalogDeps,
    key: EpisodeKey,
) -> Result<PlaybackTicket, PortError> {
    let now_ms = deps.clock.now_epoch_millis();
    let now_secs = deps.clock.now_epoch_secs();

    if let Some(ticket) = try_static_bucket_ticket(deps, key, now_ms, now_secs).await {
        return Ok(ticket);
    }

    let path = playback_request_path(key);
    let empty_body = serde_json::json!({});
    let payload = deps
        .upstream
        .request_json(EdgeChannelScope::Playback, "POST", &path, Some(&empty_body))
        .await?;

    parse_playback_ticket(key, &payload, now_secs).map_err(|err| PortError::UpstreamRejected {
        detail: err.to_string(),
    })
}

async fn try_static_bucket_ticket(
    deps: &CatalogDeps,
    key: EpisodeKey,
    now_ms: u64,
    now_secs: u64,
) -> Option<PlaybackTicket> {
    let dispatch_path = m3m_dispatch_path(now_ms);
    let method = if let Some(cached) = deps
        .cache
        .read_json::<String>(&dispatch_path, now_secs)
        .await
    {
        cached
    } else {
        let dispatch_payload = deps.upstream.fetch_static_json(&dispatch_path).await.ok()?;
        let parsed_method = parse_dispatch_method(&dispatch_payload)?.to_owned();
        drop(
            deps.cache
                .write_json(
                    &dispatch_path,
                    &parsed_method,
                    now_secs,
                    M3M_DISPATCH_CACHE_TTL_SECS,
                )
                .await,
        );
        parsed_method
    };

    if !method.eq_ignore_ascii_case("GET") {
        return None;
    }

    let static_path = m3m_static_play_path(key, now_ms);
    let payload = deps.upstream.fetch_static_json(&static_path).await.ok()?;
    if !is_static_play_payload_fresh(&payload, now_ms) {
        return None;
    }

    parse_playback_ticket(key, &payload, now_secs).ok()
}
