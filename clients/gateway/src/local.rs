use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use hg_contracts::catalog::{
    Category, CommentReply, EpisodeComment, HomeFeed, HomeSnapshot, HotKeyword, HotTag,
    ListCommentRepliesRequest, ListEpisodeCommentsRequest, ListRankingRequest, ListSeriesRequest,
    PagedResult, RankingEntry, SearchSeriesRequest, SearchSuggestion, SeriesDetail, SeriesSummary,
    TagGroup,
};
use hg_contracts::error::ContractError;
use hg_contracts::ids::{EpisodeKey, SeriesId};
use hg_contracts::offline::{
    ControlAllDownloadsAction, ControlDownloadRequest, DownloadPolicy, DownloadTaskView,
    EnqueueEpisodeDownloadsRequest, EnqueueEpisodeDownloadsResult, OfflineSeriesView,
};
use hg_contracts::viewing::{
    DislikedSeriesEntry, PlaybackPreference, PlaybackSource, ReportWatchProgressRequest,
    ReportWatchProgressResult, SearchHistoryEntry, SeriesBookmark, StorageOverview,
    WatchHistoryEntry, WatchProgress,
};
use hg_runtime::catalog::upstream::{CatalogUpstream, EdgeCatalogUpstream};
use hg_runtime::catalog::{cmd_playback_and_cache, qry_discovery, qry_series_detail};
use hg_runtime::infra::clock::{Clock, SystemClock};
use hg_runtime::infra::edge_crypto::EdgeHttpClient;
use hg_runtime::infra::loopback_proxy::LoopbackProxyHandle;
use hg_runtime::offline::fetcher::{HttpSegmentFetcher, OfflineSegmentFetcher};
use hg_runtime::offline::{
    cmd_download_queue, cmd_offline_library, qry_download_queue, qry_offline_library,
};
use hg_runtime::viewing::{
    cmd_playback_session, cmd_record_watch_progress, cmd_watchlist_and_settings, qry_watch_history,
    qry_watchlist_and_settings,
};
use hg_runtime::{AssembledContexts, BackendRuntime, BackendRuntimeConfig};
use tokio::runtime::{Handle, Runtime};

use crate::contract::{AppGateway, GatewayFuture};

pub const DEFAULT_UPSTREAM_BASE_URL: &str = "https://huangguoai.com";

#[derive(Debug, Clone)]
pub struct LocalGatewayConfig {
    pub db_path: PathBuf,
    pub data_root: PathBuf,
    pub cache_root: PathBuf,
    pub upstream_base_url: String,
}

impl LocalGatewayConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let data_root = env_path("HG_DATA_DIR").unwrap_or_else(default_data_dir);
        let cache_root = env_path("HG_CACHE_DIR").unwrap_or_else(default_cache_dir);
        Self {
            db_path: data_root.join("hg.sqlite"),
            data_root,
            cache_root,
            upstream_base_url: resolve_upstream_base_url(),
        }
    }

    #[must_use]
    pub fn from_temp_fallback() -> Self {
        let base = std::env::temp_dir().join("com.taitidelabs.hg");
        let data_root = base.join("data");
        let cache_root = base.join("cache");
        Self {
            db_path: data_root.join("hg.sqlite"),
            data_root,
            cache_root,
            upstream_base_url: resolve_upstream_base_url(),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "客户端启动配置根读取可选上游地址覆盖变量"
)]
fn resolve_upstream_base_url() -> String {
    std::env::var("HG_UPSTREAM_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_UPSTREAM_BASE_URL.to_owned())
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = env_path("HOME") {
        return home
            .join("Library")
            .join("Application Support")
            .join("com.taitidelabs.hg");
    }

    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = env_path("LOCALAPPDATA") {
        return local_app_data.join("com.taitidelabs.hg").join("data");
    }

    if let Some(xdg) = env_path("XDG_DATA_HOME") {
        return xdg.join("com.taitidelabs.hg");
    }
    if let Some(home) = env_path("HOME") {
        return home.join(".local").join("share").join("com.taitidelabs.hg");
    }
    std::env::temp_dir().join("com.taitidelabs.hg").join("data")
}

fn default_cache_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = env_path("HOME") {
        return home
            .join("Library")
            .join("Caches")
            .join("com.taitidelabs.hg");
    }

    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = env_path("LOCALAPPDATA") {
        return local_app_data.join("com.taitidelabs.hg").join("cache");
    }

    if let Some(xdg) = env_path("XDG_CACHE_HOME") {
        return xdg.join("com.taitidelabs.hg");
    }
    if let Some(home) = env_path("HOME") {
        return home.join(".cache").join("com.taitidelabs.hg");
    }
    std::env::temp_dir()
        .join("com.taitidelabs.hg")
        .join("cache")
}

pub struct LocalGateway {
    runtime: BackendRuntime,
    contexts: AssembledContexts,
    tokio_handle: Handle,
    _owned_tokio: Option<Arc<Runtime>>,
}

impl std::fmt::Debug for LocalGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalGateway")
            .field("loopback_base_url", &self.runtime.loopback().base_url())
            .finish()
    }
}

impl LocalGateway {
    pub fn open_default() -> Result<Self, ContractError> {
        let config = LocalGatewayConfig::from_env();
        Self::open_with_config(&config)
            .or_else(|_| Self::open_with_config(&LocalGatewayConfig::from_temp_fallback()))
    }

    pub fn open_with_config(config: &LocalGatewayConfig) -> Result<Self, ContractError> {
        let runtime_config = BackendRuntimeConfig {
            db_path: config.db_path.clone(),
            data_root: config.data_root.clone(),
            cache_root: config.cache_root.clone(),
        };
        Self::open(&runtime_config, &config.upstream_base_url)
    }

    pub fn open(
        config: &BackendRuntimeConfig,
        upstream_base_url: &str,
    ) -> Result<Self, ContractError> {
        let tokio_rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("hg-local-backend")
                .build()
                .map_err(|err| ContractError::Internal {
                    detail: format!("创建本地后台运行时失败: {err}"),
                })?,
        );
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let edge_client = Arc::new(
            EdgeHttpClient::new(upstream_base_url, Arc::clone(&clock)).map_err(|err| {
                ContractError::Internal {
                    detail: format!("初始化边缘加密客户端失败: {err}"),
                }
            })?,
        );
        let upstream: Arc<dyn CatalogUpstream> =
            Arc::new(EdgeCatalogUpstream::new(Arc::clone(&edge_client)));
        let segment_fetcher: Arc<dyn OfflineSegmentFetcher> =
            Arc::new(HttpSegmentFetcher::new().map_err(ContractError::from)?);

        let (runtime, contexts) = tokio_rt.block_on(async {
            let runtime = BackendRuntime::open(config, clock).await.map_err(|err| {
                ContractError::Internal {
                    detail: format!("启动本地后端运行时失败: {err}"),
                }
            })?;
            runtime.loopback().set_edge_client(edge_client);
            let contexts = runtime.assemble_contexts(upstream, segment_fetcher);
            let _dispatched =
                cmd_offline_library::dispatch_pending_outbox(&contexts.offline).await?;
            Ok::<_, ContractError>((runtime, contexts))
        })?;

        let tokio_handle = tokio_rt.handle().clone();
        Ok(Self {
            runtime,
            contexts,
            tokio_handle,
            _owned_tokio: Some(tokio_rt),
        })
    }

    #[must_use]
    pub const fn from_assembled(
        runtime: BackendRuntime,
        contexts: AssembledContexts,
        tokio_handle: Handle,
    ) -> Self {
        Self {
            runtime,
            contexts,
            tokio_handle,
            _owned_tokio: None,
        }
    }

    #[must_use]
    pub const fn runtime(&self) -> &BackendRuntime {
        &self.runtime
    }

    #[must_use]
    pub const fn contexts(&self) -> &AssembledContexts {
        &self.contexts
    }

    pub fn process_next_download(&self) -> GatewayFuture<Option<EpisodeKey>> {
        let offline = self.contexts.offline.clone();
        self.dispatch(async move { cmd_download_queue::execute_next_queued_task(&offline).await })
    }

    pub fn spawn_background_download_pump(&self) {
        let offline = self.contexts.offline.clone();
        self.tokio_handle.spawn(async move {
            let mut active = tokio::task::JoinSet::new();
            loop {
                while active.try_join_next().is_some() {}
                let max_concurrent = qry_download_queue::download_policy(&offline)
                    .await
                    .map_or(1, |policy| usize::from(policy.max_concurrent_tasks.max(1)));
                if active.len() < max_concurrent
                    && let Ok(Some(_)) =
                        cmd_download_queue::execute_next_queued_task(&offline).await
                {
                    let target_extra = max_concurrent.saturating_sub(1);
                    for _ in 0..target_extra {
                        if active.len() >= max_concurrent {
                            break;
                        }
                        let extra_offline = offline.clone();
                        active.spawn(async move {
                            drop(
                                cmd_download_queue::execute_next_queued_task(&extra_offline).await,
                            );
                        });
                    }
                    continue;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    }

    fn dispatch<T, F>(&self, future: F) -> GatewayFuture<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ContractError>> + Send + 'static,
    {
        let join = self.tokio_handle.spawn(future);
        Box::pin(async move {
            match join.await {
                Ok(result) => result,
                Err(err) => Err(ContractError::Internal {
                    detail: format!("本地运行时任务执行中断: {err}"),
                }),
            }
        })
    }
}

impl Drop for LocalGateway {
    fn drop(&mut self) {
        if self._owned_tokio.is_some() {
            self.runtime.loopback().shutdown();
        }
    }
}

impl AppGateway for LocalGateway {
    fn cached_home_snapshot(&self) -> GatewayFuture<Option<HomeSnapshot>> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let Some(mut snapshot) = qry_discovery::cached_home_snapshot(&catalog).await else {
                return Ok(None);
            };
            rewrite_home_feed_covers(&loopback, &mut snapshot.feed);
            for entry in &mut snapshot.rankings {
                entry.series.cover_url = loopback.cover_proxy_url(&entry.series.cover_url);
            }
            Ok(Some(snapshot))
        })
    }

    fn home_feed(&self) -> GatewayFuture<HomeFeed> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut feed = qry_discovery::home_feed(&catalog).await?;
            rewrite_home_feed_covers(&loopback, &mut feed);
            Ok(feed)
        })
    }

    fn categories(&self) -> GatewayFuture<Vec<Category>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(async move { qry_discovery::categories(&catalog).await })
    }

    fn tag_groups(&self) -> GatewayFuture<Vec<TagGroup>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(async move { qry_discovery::tag_groups(&catalog).await })
    }

    fn list_series(&self, request: ListSeriesRequest) -> GatewayFuture<PagedResult<SeriesSummary>> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut page = qry_discovery::list_series(&catalog, request).await?;
            rewrite_series_summaries(&loopback, &mut page.items);
            Ok(page)
        })
    }

    fn list_ranking(
        &self,
        request: ListRankingRequest,
    ) -> GatewayFuture<PagedResult<RankingEntry>> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut page = qry_discovery::list_ranking(&catalog, request).await?;
            for entry in &mut page.items {
                entry.series.cover_url = loopback.cover_proxy_url(&entry.series.cover_url);
            }
            Ok(page)
        })
    }

    fn search_series(
        &self,
        request: SearchSeriesRequest,
    ) -> GatewayFuture<PagedResult<SeriesSummary>> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut page = qry_discovery::search_series(&catalog, request).await?;
            rewrite_series_summaries(&loopback, &mut page.items);
            Ok(page)
        })
    }

    fn search_suggestions(&self, keyword: String) -> GatewayFuture<SearchSuggestion> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut suggestion = qry_discovery::search_suggestions(&catalog, keyword).await?;
            rewrite_series_summaries(&loopback, &mut suggestion.series);
            Ok(suggestion)
        })
    }

    fn hot_keywords(&self) -> GatewayFuture<Vec<HotKeyword>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(async move { qry_discovery::hot_keywords(&catalog).await })
    }

    fn hot_tags(&self) -> GatewayFuture<Vec<HotTag>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(async move { qry_discovery::hot_tags(&catalog).await })
    }

    fn series_detail(&self, series_id: SeriesId) -> GatewayFuture<SeriesDetail> {
        let catalog = self.contexts.catalog.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut detail = qry_series_detail::series_detail(&catalog, series_id).await?;
            detail.summary.cover_url = loopback.cover_proxy_url(&detail.summary.cover_url);
            Ok(detail)
        })
    }

    fn list_episode_comments(
        &self,
        request: ListEpisodeCommentsRequest,
    ) -> GatewayFuture<PagedResult<EpisodeComment>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(
            async move { qry_series_detail::list_episode_comments(&catalog, request).await },
        )
    }

    fn list_comment_replies(
        &self,
        request: ListCommentRepliesRequest,
    ) -> GatewayFuture<PagedResult<CommentReply>> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(
            async move { qry_series_detail::list_comment_replies(&catalog, request).await },
        )
    }

    fn clear_catalog_cache(&self) -> GatewayFuture<()> {
        let catalog = self.contexts.catalog.clone();
        self.dispatch(async move { cmd_playback_and_cache::clear_catalog_cache(&catalog).await })
    }

    fn prepare_episode_playback(&self, key: EpisodeKey) -> GatewayFuture<PlaybackSource> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_playback_session::prepare_episode_playback(&viewing, key).await },
        )
    }

    fn refresh_online_playback(&self, key: EpisodeKey) -> GatewayFuture<PlaybackSource> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_playback_session::refresh_online_playback(&viewing, key).await },
        )
    }

    fn report_watch_progress(
        &self,
        request: ReportWatchProgressRequest,
    ) -> GatewayFuture<ReportWatchProgressResult> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move { cmd_record_watch_progress::execute(&viewing, request).await })
    }

    fn watch_history(&self) -> GatewayFuture<Vec<WatchHistoryEntry>> {
        let viewing = self.contexts.viewing.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut entries = qry_watch_history::execute(&viewing).await?;
            for entry in &mut entries {
                entry.cover_url = loopback.cover_proxy_url(&entry.cover_url);
            }
            Ok(entries)
        })
    }

    fn episode_progress(&self, series_id: SeriesId) -> GatewayFuture<Vec<WatchProgress>> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move { qry_watch_history::episode_progress(&viewing, series_id).await })
    }

    fn remove_watch_history(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::remove_watch_history(&viewing, series_id).await
        })
    }

    fn clear_watch_history(&self) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_watchlist_and_settings::clear_watch_history(&viewing).await },
        )
    }

    fn bookmarks(&self) -> GatewayFuture<Vec<SeriesBookmark>> {
        let viewing = self.contexts.viewing.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut entries = qry_watchlist_and_settings::bookmarks(&viewing).await?;
            for entry in &mut entries {
                entry.cover_url = loopback.cover_proxy_url(&entry.cover_url);
            }
            Ok(entries)
        })
    }

    fn is_bookmarked(&self, series_id: SeriesId) -> GatewayFuture<bool> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            qry_watchlist_and_settings::is_bookmarked(&viewing, series_id).await
        })
    }

    fn bookmark_series(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::bookmark_series(&viewing, series_id).await
        })
    }

    fn unbookmark_series(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::unbookmark_series(&viewing, series_id).await
        })
    }

    fn disliked_series(&self) -> GatewayFuture<Vec<DislikedSeriesEntry>> {
        let viewing = self.contexts.viewing.clone();
        let loopback = self.contexts.viewing.loopback.clone();
        self.dispatch(async move {
            let mut entries = qry_watchlist_and_settings::disliked_series(&viewing).await?;
            for entry in &mut entries {
                entry.cover_url = loopback.cover_proxy_url(&entry.cover_url);
            }
            Ok(entries)
        })
    }

    fn is_disliked(&self, series_id: SeriesId) -> GatewayFuture<bool> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { qry_watchlist_and_settings::is_disliked(&viewing, series_id).await },
        )
    }

    fn dislike_series(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::dislike_series(&viewing, series_id).await
        })
    }

    fn undislike_series(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::undislike_series(&viewing, series_id).await
        })
    }

    fn clear_disliked_series(&self) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_watchlist_and_settings::clear_disliked_series(&viewing).await },
        )
    }

    fn playback_preference(&self) -> GatewayFuture<PlaybackPreference> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { qry_watchlist_and_settings::playback_preference(&viewing).await },
        )
    }

    fn update_playback_preference(&self, preference: PlaybackPreference) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::update_playback_preference(&viewing, preference).await
        })
    }

    fn search_history(&self) -> GatewayFuture<Vec<SearchHistoryEntry>> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move { qry_watchlist_and_settings::search_history(&viewing).await })
    }

    fn record_search_history(&self, keyword: String) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::record_search_history(&viewing, keyword).await
        })
    }

    fn remove_search_history(&self, keyword: String) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move {
            cmd_watchlist_and_settings::remove_search_history(&viewing, keyword).await
        })
    }

    fn clear_search_history(&self) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_watchlist_and_settings::clear_search_history(&viewing).await },
        )
    }

    fn clear_playback_cache(&self) -> GatewayFuture<()> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(
            async move { cmd_watchlist_and_settings::clear_playback_cache(&viewing).await },
        )
    }

    fn storage_overview(&self) -> GatewayFuture<StorageOverview> {
        let viewing = self.contexts.viewing.clone();
        self.dispatch(async move { qry_watchlist_and_settings::storage_overview(&viewing).await })
    }

    fn offline_library(&self) -> GatewayFuture<Vec<OfflineSeriesView>> {
        let offline = self.contexts.offline.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut items = qry_offline_library::offline_library(&offline).await?;
            for item in &mut items {
                item.cover_local_uri = loopback.cover_proxy_url(&item.cover_local_uri);
            }
            Ok(items)
        })
    }

    fn download_tasks(&self) -> GatewayFuture<Vec<DownloadTaskView>> {
        let offline = self.contexts.offline.clone();
        let loopback = self.runtime.loopback().clone();
        self.dispatch(async move {
            let mut tasks = qry_download_queue::download_tasks(&offline).await?;
            for task in &mut tasks {
                task.cover_url = loopback.cover_proxy_url(&task.cover_url);
            }
            Ok(tasks)
        })
    }

    fn enqueue_episode_downloads(
        &self,
        request: EnqueueEpisodeDownloadsRequest,
    ) -> GatewayFuture<EnqueueEpisodeDownloadsResult> {
        let offline = self.contexts.offline.clone();
        self.dispatch(async move {
            cmd_download_queue::enqueue_episode_downloads(&offline, request).await
        })
    }

    fn control_download(&self, request: ControlDownloadRequest) -> GatewayFuture<()> {
        let offline = self.contexts.offline.clone();
        self.dispatch(async move { cmd_download_queue::control_download(&offline, request).await })
    }

    fn control_all_downloads(&self, action: ControlAllDownloadsAction) -> GatewayFuture<()> {
        let offline = self.contexts.offline.clone();
        self.dispatch(
            async move { cmd_download_queue::control_all_downloads(&offline, action).await },
        )
    }

    fn delete_offline_episode(&self, key: EpisodeKey) -> GatewayFuture<()> {
        let offline = self.contexts.offline.clone();
        self.dispatch(
            async move { cmd_offline_library::delete_offline_episode(&offline, key).await },
        )
    }

    fn delete_offline_series(&self, series_id: SeriesId) -> GatewayFuture<()> {
        let offline = self.contexts.offline.clone();
        self.dispatch(async move {
            cmd_offline_library::delete_offline_series(&offline, series_id).await
        })
    }

    fn download_policy(&self) -> GatewayFuture<DownloadPolicy> {
        let offline = self.contexts.offline.clone();
        self.dispatch(async move { qry_download_queue::download_policy(&offline).await })
    }

    fn update_download_policy(&self, policy: DownloadPolicy) -> GatewayFuture<()> {
        let offline = self.contexts.offline.clone();
        self.dispatch(
            async move { cmd_download_queue::update_download_policy(&offline, policy).await },
        )
    }
}

fn rewrite_series_summaries(loopback: &LoopbackProxyHandle, items: &mut [SeriesSummary]) {
    for item in items {
        item.cover_url = loopback.cover_proxy_url(&item.cover_url);
    }
}

fn rewrite_home_feed_covers(loopback: &LoopbackProxyHandle, feed: &mut HomeFeed) {
    for banner in &mut feed.banners {
        banner.image_url = loopback.cover_proxy_url(&banner.image_url);
    }
    rewrite_series_summaries(loopback, &mut feed.latest);
    rewrite_series_summaries(loopback, &mut feed.featured);
    for section in &mut feed.category_recommendations {
        rewrite_series_summaries(loopback, &mut section.items);
    }
}
