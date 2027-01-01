use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use anyhow::Context;
use futures_util::StreamExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, sea_query::OnConflict,
};
use serde_json::{Value as JsonValue, json};
use tokio::sync::{Mutex, OnceCell};

use crate::{
    db::row_ext::QueryResultExt,
    entities::{
        image_assets::{self, Entity as ImageAssets},
        media_genres::{self, Entity as MediaGenres},
        media_items::{self, Entity as MediaItems},
        media_people::{self, Entity as MediaPeople},
        media_studios::{self, Entity as MediaStudios},
        media_tags::{self, Entity as MediaTags},
        people::{self, Entity as People},
        provider_ids::{self, Entity as ProviderIds},
    },
    jellyfin::providers,
    tmdb,
    util::{normalize_yyyy_mm_dd, now_unix, year_from_yyyy_mm_dd},
};

static EPISODE_TMDB_BATCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TMDB_LLM_AUDIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TMDB_LLM_EPISODE_BACKFILL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
type EpisodeGroupCacheCell = Arc<OnceCell<Option<Arc<TmdbEpisodeGroupCollection>>>>;
static EPISODE_GROUP_CACHE: OnceLock<Mutex<HashMap<String, EpisodeGroupCacheCell>>> =
    OnceLock::new();
const MAX_EPISODE_GROUP_CACHE_ENTRIES: usize = 512;
const TMDB_API_KEY_QUERY: &str = "api_key=";
pub(crate) const TMDB_ENABLED_KEY: &str = "tmdb_enabled";
const TMDB_TITLE_BACKFILL_KEY: &str = "tmdb_title_backfill_v1_completed";
pub(crate) const TMDB_LLM_AUDIT_KEY: &str = "tmdb_llm_audit_v1_completed";
pub(crate) const TMDB_LLM_ENABLED_KEY: &str = "tmdb_llm_enabled";
pub(crate) const TMDB_LLM_API_KEY_KEY: &str = "tmdb_llm_api_key";
pub(crate) const TMDB_LLM_BASE_URL_KEY: &str = "tmdb_llm_base_url";
pub(crate) const TMDB_LLM_MODEL_KEY: &str = "tmdb_llm_model";
pub(crate) const TMDB_LLM_PROXY_KEY: &str = "tmdb_llm_proxy";
pub(crate) const TMDB_LLM_AUDIT_STATUS_KEY: &str = "tmdb_llm_audit_status";
const TMDB_LLM_DEFAULT_MODEL: &str = "agnes-2.5-flash";
pub(crate) const OVERVIEW_TRANSLATION_BATCH_SIZE: usize = 8;
const OVERVIEW_TRANSLATION_BATCH_MAX_CHARS: usize = 6_000;
const LLM_PROXY_ENV: &str = "JELLYFIN_RS_LLM_PROXY";
static LLM_PROXY_CLIENT: OnceLock<StdMutex<Option<(String, reqwest::Client)>>> = OnceLock::new();

tokio::task_local! {
    static PRETRANSLATED_OVERVIEWS: HashMap<String, Option<String>>;
}
const MAX_METADATA_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const TMDB_DEFAULT_MAX_CAST_MEMBERS: usize = 15;
const TMDB_DEFAULT_MAX_CREW_MEMBERS: usize = 15;
pub(crate) const TMDB_METADATA_VERSION: i64 = 4;

#[derive(Clone, Debug)]
pub(crate) struct TmdbLlmConfig {
    pub enabled: bool,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub proxy: Option<String>,
}

impl TmdbLlmConfig {
    pub(crate) fn configured(&self) -> bool {
        self.enabled && !self.api_key.trim().is_empty() && !self.base_url.trim().is_empty()
    }
}

pub(crate) async fn load_tmdb_llm_config(db: &DatabaseConnection) -> TmdbLlmConfig {
    let env_api_key = std::env::var("JELLYFIN_RS_LLM_API_KEY").unwrap_or_default();
    let env_base_url = std::env::var("JELLYFIN_RS_LLM_BASE_URL").unwrap_or_default();
    let env_model = std::env::var("JELLYFIN_RS_LLM_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| TMDB_LLM_DEFAULT_MODEL.to_string());
    let enabled_default = env_flag("JELLYFIN_RS_LLM_ENABLED")
        || (!env_api_key.trim().is_empty() && !env_base_url.trim().is_empty());

    TmdbLlmConfig {
        enabled: crate::db::settings::get_bool(db, TMDB_LLM_ENABLED_KEY, enabled_default).await,
        api_key: crate::db::settings::get_non_empty_or_default(
            db,
            TMDB_LLM_API_KEY_KEY,
            &env_api_key,
        )
        .await,
        base_url: crate::db::settings::get_non_empty_or_default(
            db,
            TMDB_LLM_BASE_URL_KEY,
            &env_base_url,
        )
        .await,
        model: crate::db::settings::get_non_empty_or_default(db, TMDB_LLM_MODEL_KEY, &env_model)
            .await,
        proxy: load_tmdb_llm_proxy(db).await,
    }
}

async fn load_tmdb_llm_proxy(db: &DatabaseConnection) -> Option<String> {
    let stored = crate::db::settings::get(db, TMDB_LLM_PROXY_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let candidate = if stored.trim().is_empty() {
        std::env::var(LLM_PROXY_ENV).unwrap_or_default()
    } else {
        stored
    };
    match normalize_tmdb_llm_proxy_url(&candidate) {
        Ok(proxy) => proxy,
        Err(error) => {
            tracing::warn!("Ignoring invalid LLM proxy URL: {error:#}");
            None
        }
    }
}

pub(crate) fn normalize_tmdb_llm_proxy_url(proxy_url: &str) -> anyhow::Result<Option<String>> {
    let proxy_url = proxy_url.trim();
    if proxy_url.is_empty() {
        return Ok(None);
    }
    if proxy_url.len() > 2048 || proxy_url.contains('\0') || proxy_url.chars().any(char::is_control)
    {
        anyhow::bail!("LLM proxy URL is invalid");
    }
    let parsed = reqwest::Url::parse(proxy_url).context("LLM proxy URL is invalid")?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        _ => anyhow::bail!("LLM proxy URL must be an http(s) or socks5(h) URL"),
    }
    if parsed.host_str().is_none() {
        anyhow::bail!("LLM proxy URL must include a host");
    }
    Ok(Some(proxy_url.to_string()))
}

fn llm_http_client(fallback: &reqwest::Client, config: &TmdbLlmConfig) -> reqwest::Client {
    let Some(proxy_url) = config
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return fallback.clone();
    };
    match cached_llm_proxy_client(proxy_url) {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("failed to build LLM proxy client: {error:#}");
            fallback.clone()
        }
    }
}

fn cached_llm_proxy_client(proxy_url: &str) -> anyhow::Result<reqwest::Client> {
    let cache = LLM_PROXY_CLIENT.get_or_init(|| StdMutex::new(None));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_url, client)) = guard.as_ref()
        && cached_url == proxy_url
    {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .no_proxy()
        .proxy(reqwest::Proxy::all(proxy_url)?)
        .build()?;
    *guard = Some((proxy_url.to_string(), client.clone()));
    Ok(client)
}

pub(crate) async fn tmdb_provider_enabled(db: &DatabaseConnection) -> bool {
    crate::db::settings::get_bool(db, TMDB_ENABLED_KEY, true).await
}

pub(crate) async fn tmdb_llm_configuration_value(db: &DatabaseConnection) -> JsonValue {
    let config = load_tmdb_llm_config(db).await;
    let audit_status =
        crate::db::settings::get_non_empty_or_default(db, TMDB_LLM_AUDIT_STATUS_KEY, "idle").await;
    let audit_completed = crate::db::settings::is_true(db, TMDB_LLM_AUDIT_KEY)
        .await
        .unwrap_or(false);
    json!({
        "Enabled": config.enabled,
        "Configured": config.configured(),
        "HasApiKey": !config.api_key.trim().is_empty(),
        "ApiKeyHint": mask_tmdb_llm_secret(&config.api_key),
        "BaseUrl": config.base_url,
        "Model": config.model,
        "HasProxy": config.proxy.as_deref().is_some_and(|value| !value.is_empty()),
        "Proxy": config.proxy.clone().unwrap_or_default(),
        "AuditCompleted": audit_completed,
        "AuditStatus": audit_status,
    })
}

fn mask_tmdb_llm_secret(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let chars = value.chars().collect::<Vec<_>>();
    if chars.len() <= 8 {
        return Some("已配置".to_string());
    }
    Some(format!(
        "{}***{}",
        chars[..4].iter().collect::<String>(),
        chars[chars.len() - 4..].iter().collect::<String>()
    ))
}

pub(crate) async fn mark_tmdb_llm_audit_pending(db: &DatabaseConnection) -> anyhow::Result<()> {
    crate::db::settings::set(db, TMDB_LLM_AUDIT_KEY, "false").await?;
    crate::db::settings::set(db, TMDB_LLM_AUDIT_STATUS_KEY, "idle").await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetadataRefreshPolicy {
    pub refresh_metadata: bool,
    pub replace_metadata: bool,
    pub refresh_images: bool,
    pub replace_images: bool,
    pub force_refresh: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TmdbLibraryProviderOptions {
    type_options: HashMap<String, TmdbTypeProviderOptions>,
}

#[derive(Clone, Copy, Debug)]
struct TmdbTypeProviderOptions {
    metadata: bool,
    images: bool,
}

impl TmdbLibraryProviderOptions {
    pub fn from_json(value: &serde_json::Value) -> Self {
        let mut options = Self::default();
        let Some(type_options) = value
            .get("TypeOptions")
            .or_else(|| value.get("typeOptions"))
            .and_then(serde_json::Value::as_array)
        else {
            return options;
        };

        for type_option in type_options {
            let Some(item_type) = type_option
                .get("Type")
                .or_else(|| type_option.get("type"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|item_type| !item_type.is_empty())
            else {
                continue;
            };
            let metadata = provider_list_contains(
                type_option
                    .get("MetadataFetchers")
                    .or_else(|| type_option.get("metadataFetchers")),
                "TheMovieDb",
            );
            let images = provider_list_contains(
                type_option
                    .get("ImageFetchers")
                    .or_else(|| type_option.get("imageFetchers")),
                "TheMovieDb",
            );
            options.type_options.insert(
                item_type.to_ascii_lowercase(),
                TmdbTypeProviderOptions { metadata, images },
            );
        }
        options
    }

    pub fn automatic_policy(
        &self,
        item_type: &str,
        preserve_existing_metadata: bool,
    ) -> Option<MetadataRefreshPolicy> {
        let configured = self.options_for_type(item_type);
        (configured.metadata || configured.images).then_some(MetadataRefreshPolicy {
            refresh_metadata: configured.metadata,
            replace_metadata: configured.metadata && !preserve_existing_metadata,
            refresh_images: configured.images,
            replace_images: false,
            force_refresh: false,
        })
    }

    pub fn metadata_enabled(&self, item_type: &str) -> bool {
        self.options_for_type(item_type).metadata
    }

    fn options_for_type(&self, item_type: &str) -> TmdbTypeProviderOptions {
        self.type_options
            .get(&item_type.to_ascii_lowercase())
            .copied()
            .unwrap_or(TmdbTypeProviderOptions {
                metadata: true,
                images: true,
            })
    }
}

fn provider_list_contains(value: Option<&serde_json::Value>, provider: &str) -> bool {
    value
        .and_then(serde_json::Value::as_array)
        .is_some_and(|providers| {
            providers.iter().any(|candidate| {
                candidate
                    .as_str()
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(provider))
            })
        })
}

pub async fn load_tmdb_library_provider_options(
    db: &DatabaseConnection,
) -> anyhow::Result<HashMap<String, TmdbLibraryProviderOptions>> {
    Ok(crate::db::settings::find_by_prefix(db, "LibraryOptions.")
        .await?
        .into_iter()
        .filter_map(|setting| {
            let library_id = setting.key.strip_prefix("LibraryOptions.")?.to_string();
            let value = serde_json::from_str::<serde_json::Value>(&setting.value).ok()?;
            Some((library_id, TmdbLibraryProviderOptions::from_json(&value)))
        })
        .collect())
}

impl MetadataRefreshPolicy {
    pub const fn automatic(preserve_existing_metadata: bool) -> Self {
        Self {
            refresh_metadata: true,
            replace_metadata: !preserve_existing_metadata,
            refresh_images: true,
            replace_images: false,
            force_refresh: false,
        }
    }

    pub const fn preserves_metadata(self) -> bool {
        !self.replace_metadata
    }
}

/// Extract TMDb ID from `{tmdb-XXXXX}`, `{tmdbid-XXXXX}`, or `[tmdbid=XXXXX]` in the path
pub fn extract_tmdb_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    for (open, close) in [
        ('{', '}'),
        ('[', ']'),
        ('(', ')'),
        ('（', '）'),
        ('【', '】'),
    ] {
        let Some((_, after_open)) = name.rsplit_once(open) else {
            continue;
        };
        let Some((tag, _)) = after_open.split_once(close) else {
            continue;
        };
        if let Some(id) = tmdb_id_from_tag(tag) {
            return Some(id);
        }
    }
    None
}

pub(crate) fn redact_tmdb_error(error: &anyhow::Error) -> String {
    redact_tmdb_api_key(&format!("{error:#}"))
}

fn redact_tmdb_api_key(message: &str) -> String {
    let mut redacted = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(index) = rest.find(TMDB_API_KEY_QUERY) {
        let value_start = index + TMDB_API_KEY_QUERY.len();
        redacted.push_str(&rest[..value_start]);
        redacted.push_str("<redacted>");
        let value = &rest[value_start..];
        let value_end = value
            .find(|ch: char| matches!(ch, '&' | ')' | ' ' | '\n' | '\r'))
            .unwrap_or(value.len());
        rest = &value[value_end..];
    }
    redacted.push_str(rest);
    redacted
}

fn tmdb_id_from_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let lower = tag.to_ascii_lowercase();
    for prefix in ["tmdb-", "tmdb=", "tmdbid-", "tmdbid="] {
        if lower.starts_with(prefix) {
            let id = tag[prefix.len()..].trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Clean title by removing `{tmdb-XXXXX}`, `{tmdbid-XXXXX}`, `[tmdbid=XXXXX]`, and `(YYYY)` tags
pub fn clean_provider_tags(title: &str) -> String {
    let mut result = title.to_string();
    for (open, close) in [
        ('{', '}'),
        ('[', ']'),
        ('(', ')'),
        ('（', '）'),
        ('【', '】'),
    ] {
        if let (Some(start), Some(end)) = (result.rfind(open), result.rfind(close)) {
            if start < end {
                let tag = &result[start + open.len_utf8()..end].to_ascii_lowercase();
                if is_provider_id_tag(tag) {
                    result.replace_range(start..end + close.len_utf8(), "");
                } else if tag.len() == 4 && tag.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(y) = tag.parse::<i64>() {
                        if (1880..=2100).contains(&y) {
                            result.replace_range(start..end + close.len_utf8(), "");
                        }
                    }
                }
            }
        }
    }
    result = result.split_whitespace().collect::<Vec<_>>().join(" ");
    result.trim().to_string()
}

fn is_provider_id_tag(tag: &str) -> bool {
    let tag = tag.trim().to_ascii_lowercase();
    [
        "tmdb",
        "tmdbid",
        "douban",
        "doubanid",
        "imdb",
        "imdbid",
        "tvdb",
        "tvdbid",
        "tvmaze",
        "tvmazeid",
        "tvrage",
        "tvrageid",
        "anidb",
        "anidbid",
        "anilist",
        "anilistid",
        "anisearch",
        "anisearchid",
    ]
    .into_iter()
    .any(|prefix| {
        tag.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('='))
    })
}

/// Clean title AND extract year separately, returning (title, year).
/// e.g. "X战警 (2000) {tmdb-36657}" → ("X战警", Some(2000))
pub fn clean_title_with_year(title: &str) -> (String, Option<i64>) {
    let mut result = title.to_string();
    let mut year: Option<i64> = None;

    // First remove provider tags like {tmdb-XXXXX}
    for (open, close) in [('{', '}'), ('[', ']')] {
        if let (Some(start), Some(end)) = (result.rfind(open), result.rfind(close)) {
            if start < end {
                result.replace_range(start..=end, "");
            }
        }
    }

    // Then extract a year from ASCII or common CJK brackets at the end.
    for (open, close) in [('(', ')'), ('（', '）'), ('【', '】')] {
        if let (Some(start), Some(end)) = (result.rfind(open), result.rfind(close)) {
            if start < end {
                let tag = result[start + open.len_utf8()..end].trim();
                if let Ok(y) = tag.parse::<i64>() {
                    if (1880..=2100).contains(&y) {
                        year = Some(y);
                        result.replace_range(start..end + close.len_utf8(), "");
                        break;
                    }
                }
            }
        }
    }

    let cleaned = result
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    (cleaned, year)
}

/// Download metadata and poster images for all seasons that belong to a TMDb series.
async fn download_season_images(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    library_options: &HashMap<String, TmdbLibraryProviderOptions>,
) {
    let default_metadata_language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT s.id as season_id,
                      s.library_id,
                      s.title,
                      s.season_number,
                      COALESCE(
                          NULLIF(s.preferred_metadata_language, ''),
                          NULLIF(series.preferred_metadata_language, '')
                      ) AS preferred_metadata_language,
                      p.provider_item_id as series_tmdb_id,
                      CASE WHEN EXISTS (
                          SELECT 1 FROM image_assets ia
                          WHERE ia.item_id = s.id AND ia.image_type = 'Primary'
                      ) THEN 1 ELSE 0 END AS has_primary
           FROM media_items s
           JOIN media_items series ON series.id = s.parent_id
           JOIN provider_ids p ON p.item_id = series.id AND p.provider = 'Tmdb'
           LEFT JOIN provider_ids sp ON sp.item_id = s.id AND sp.provider = 'Tmdb'
           WHERE s.item_type = 'Season'
             AND s.lock_data = 0
             AND (
                 sp.provider_item_id IS NULL
                 OR s.tmdb_metadata_version < ?
                 OR s.season_number IS NULL
                 OR s.production_year IS NULL
                 OR s.premiere_date IS NULL
                 OR NOT EXISTS (
                     SELECT 1 FROM image_assets ia
                     WHERE ia.item_id = s.id AND ia.image_type = 'Primary'
                 )
             )"#,
            vec![TMDB_METADATA_VERSION.into()],
        ))
        .await;
    let Ok(rows) = rows else { return };
    if rows.is_empty() {
        return;
    };

    let total = rows.len();
    tracing::info!("Refreshing missing TMDb metadata for {total} season(s)...");

    let mut downloaded = 0usize;

    for chunk in rows.chunks(10) {
        let futures: Vec<_> = chunk
            .iter()
            .map(|row| {
                let client = client;
                let default_metadata_language = default_metadata_language.clone();
                async move {
                    let library_id = row.get_str("library_id").ok()?;
                    let provider_options = library_options
                        .get(&library_id)
                        .cloned()
                        .unwrap_or_default();
                    let policy = provider_options.automatic_policy("Season", false)?;
                    let Ok(season_id) = row.get_str("season_id") else {
                        return None;
                    };
                    let title: String = row.get_str("title").ok()?;
                    let stored_season_number = row.get_opt_i64("season_number").ok().flatten();
                    let Ok(series_tmdb) = row.get_str("series_tmdb_id") else {
                        return None;
                    };
                    let has_primary = row.get_i64("has_primary").unwrap_or(0) != 0;
                    let metadata_language = usable_stored_metadata_language(
                        row.get_opt_str("preferred_metadata_language")
                            .ok()
                            .flatten(),
                    )
                    .unwrap_or(default_metadata_language);
                    let sn = stored_season_number
                        .or_else(|| parse_season_number(&title))
                        .unwrap_or(0);
                    let url = crate::tmdb::api_url(
                        tmdb_base_url,
                        &format!("tv/{series_tmdb}/season/{sn}"),
                    );
                    let resp = client
                        .get(&url)
                        .query(&[
                            ("api_key", api_key),
                            ("language", metadata_language.as_str()),
                            ("append_to_response", "credits,external_ids"),
                        ])
                        .send()
                        .await
                        .ok()?;
                    let resp = resp.error_for_status().ok()?;
                    let season: SeasonTmdbResponse = resp.json().await.ok()?;
                    Some((season_id, sn, has_primary, season, policy))
                }
            })
            .collect();

        let results = futures_util::future::join_all(futures).await;
        let collected = results.into_iter().flatten().collect::<Vec<_>>();
        let language = default_metadata_language.clone();
        let mut pending_overviews = Vec::new();
        for (season_id, _, _, season, policy) in &collected {
            let Some(overview) = season.overview.as_deref() else {
                continue;
            };
            if item_needs_overview_translation(db, season_id, overview, *policy).await {
                pending_overviews.push(overview.to_string());
            }
        }
        let cache = prefetch_overview_translations(db, client, &language, pending_overviews).await;
        with_pretranslated_overviews(cache, async {
            for (season_id, season_number, has_primary, season, policy) in collected {
                if apply_season_tmdb_response(
                    db,
                    client,
                    tmdb_base_url,
                    &season_id,
                    season_number,
                    has_primary,
                    &season,
                    policy,
                )
                .await
                .unwrap_or(false)
                {
                    downloaded += 1;
                }
            }
        })
        .await;
    }
    tracing::info!("Season images downloaded: {downloaded}/{total}");
}

pub(crate) fn parse_season_number(title: &str) -> Option<i64> {
    let title_lower = title.to_ascii_lowercase();
    let compact_title = title_lower
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
        .to_string();
    let clean_title = clean_season_name(&compact_title);
    if matches!(clean_title.as_str(), "specials" | "extras") {
        return Some(0);
    }
    if let Some(number) = season_prefix_regex()
        .captures(&compact_title)
        .and_then(|captures| captures.name("number"))
        .and_then(|number| number.as_str().parse::<i64>().ok())
    {
        return Some(number);
    }
    if let Ok(number) = clean_title.parse::<i64>() {
        return Some(number);
    }
    if let Some(number) = parse_keyword_season_number(&clean_title) {
        return Some(number);
    }
    if let Some(rest) = title.split_once('第').map(|(_, rest)| rest) {
        if let Some((number, _)) = rest.split_once('季') {
            if let Some(number) = crate::util::parse_chinese_number(number) {
                return Some(number);
            }
        }
    }
    None
}

fn clean_season_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, ' ' | '.' | '_' | '-' | '[' | ']'))
        .collect::<String>()
        .to_ascii_lowercase()
}

fn season_prefix_regex() -> &'static regex::Regex {
    static REGEX: OnceLock<regex::Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex::Regex::new(r#"(?i)(^|[^a-z0-9])s(?P<number>\d{1,4})($|[^0-9].*)"#)
            .expect("season prefix regex must compile")
    })
}

fn parse_keyword_season_number(clean_name: &str) -> Option<i64> {
    if let Some((number, rest)) = take_ascii_number(clean_name) {
        let rest = rest
            .strip_prefix("st")
            .or_else(|| rest.strip_prefix("nd"))
            .or_else(|| rest.strip_prefix("rd"))
            .or_else(|| rest.strip_prefix("th"))
            .unwrap_or(rest);
        if season_keywords()
            .iter()
            .any(|keyword| rest.starts_with(keyword))
        {
            return Some(number);
        }
    }

    for keyword in season_keywords() {
        let Some(rest) = clean_name.strip_prefix(keyword) else {
            continue;
        };
        let Some((number_text, after_number)) = split_ascii_number_for_postfix_season(rest) else {
            continue;
        };
        if after_number
            .strip_prefix('e')
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            return None;
        }
        return number_text.parse::<i64>().ok();
    }

    None
}

fn take_ascii_number(value: &str) -> Option<(i64, &str)> {
    let digit_len = value
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .map(char::len_utf8)
        .sum::<usize>();
    if digit_len == 0 {
        return None;
    }
    Some((value[..digit_len].parse::<i64>().ok()?, &value[digit_len..]))
}

fn split_ascii_number_for_postfix_season(value: &str) -> Option<(&str, &str)> {
    let digit_len = value
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .map(char::len_utf8)
        .sum::<usize>();
    if digit_len == 0 {
        return None;
    }
    let mut number = &value[..digit_len];
    let mut rest = &value[digit_len..];
    for quality in ["2160p", "1080p", "720p", "480p"] {
        let quality_digits = &quality[..quality.len() - 1];
        if number.len() > quality_digits.len() && number.ends_with(quality_digits) {
            let split = number.len() - quality_digits.len();
            rest = &value[split..];
            number = &number[..split];
            break;
        }
    }
    Some((number, rest))
}

fn season_keywords() -> &'static [&'static str] {
    &[
        "시즌",
        "シーズン",
        "сезон",
        "season",
        "sæson",
        "saison",
        "staffel",
        "series",
        "stagione",
        "säsong",
        "seizoen",
        "seasong",
        "sezon",
        "sezona",
        "sezóna",
        "sezonul",
        "série",
        "séria",
        "serie",
        "seria",
        "temporada",
        "kausi",
    ]
}

#[derive(Clone, Debug)]
struct EpisodeTmdbTarget {
    episode_id: String,
    current_title: String,
    path: String,
    series_title: String,
    series_year: Option<i64>,
    episode_number: i64,
    episode_number_end: Option<i64>,
    refresh_policy: MetadataRefreshPolicy,
}

#[derive(Clone, Debug)]
struct EpisodeTmdbTask {
    tmdb_id: String,
    season_number: i64,
    display_order: Option<String>,
    language: String,
    targets_by_episode: HashMap<i64, Vec<EpisodeTmdbTarget>>,
}

type TmdbPersonData = (String, String, String, Option<String>, Option<String>);

#[derive(Clone, Debug, serde::Deserialize)]
struct EpisodeTmdbResponse {
    id: Option<i64>,
    #[allow(dead_code)]
    episode_number: Option<i64>,
    name: Option<String>,
    overview: Option<String>,
    still_path: Option<String>,
    air_date: Option<String>,
    vote_average: Option<f64>,
    #[serde(default)]
    guest_stars: Vec<EpisodeTmdbCastMember>,
    #[serde(default)]
    crew: Vec<EpisodeTmdbCrewMember>,
    credits: Option<EpisodeTmdbCredits>,
    external_ids: Option<EpisodeTmdbExternalIds>,
    videos: Option<EpisodeTmdbVideos>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct EpisodeTmdbVideos {
    #[serde(default)]
    results: Vec<EpisodeTmdbVideo>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct EpisodeTmdbVideo {
    key: String,
    name: String,
    site: String,
    #[serde(rename = "type")]
    video_type: String,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct EpisodeTmdbCredits {
    #[serde(default)]
    cast: Vec<EpisodeTmdbCastMember>,
    #[serde(default)]
    guest_stars: Vec<EpisodeTmdbCastMember>,
    #[serde(default)]
    crew: Vec<EpisodeTmdbCrewMember>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct EpisodeTmdbCastMember {
    id: i64,
    name: String,
    character: Option<String>,
    profile_path: Option<String>,
    #[serde(default)]
    order: i64,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct EpisodeTmdbCrewMember {
    id: i64,
    name: String,
    department: Option<String>,
    job: Option<String>,
    profile_path: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct EpisodeTmdbExternalIds {
    imdb_id: Option<String>,
    tvdb_id: Option<i64>,
    tvrage_id: Option<i64>,
}

fn tmdb_credit_people(
    credits: Option<&EpisodeTmdbCredits>,
    guest_stars: &[EpisodeTmdbCastMember],
    crew: &[EpisodeTmdbCrewMember],
    tmdb_base_url: Option<&str>,
) -> Vec<TmdbPersonData> {
    let mut people = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut cast = credits
        .into_iter()
        .flat_map(|credits| credits.cast.iter())
        .collect::<Vec<_>>();
    cast.sort_by_key(|person| person.order);
    let mut guests = credits
        .into_iter()
        .flat_map(|credits| credits.guest_stars.iter())
        .chain(guest_stars.iter())
        .collect::<Vec<_>>();
    guests.sort_by_key(|person| person.order);

    for (person_type, person) in cast
        .into_iter()
        .take(TMDB_DEFAULT_MAX_CAST_MEMBERS)
        .map(|person| ("Actor", person))
        .chain(
            guests
                .into_iter()
                .take(TMDB_DEFAULT_MAX_CAST_MEMBERS)
                .map(|person| ("GuestStar", person)),
        )
    {
        if !seen.insert((person.id, person_type)) {
            continue;
        }
        people.push((
            person.name.clone(),
            person.character.clone().unwrap_or_default(),
            person_type.to_string(),
            person
                .profile_path
                .as_deref()
                .map(|path| tmdb::image_url(tmdb_base_url, "w185", path)),
            Some(person.id.to_string()),
        ));
    }

    for person in credits
        .into_iter()
        .flat_map(|credits| credits.crew.iter())
        .chain(crew.iter())
        .filter(|person| {
            crate::jellyfin::providers::tmdb_crew_person_type(
                person.department.as_deref().unwrap_or_default(),
                person.job.as_deref().unwrap_or_default(),
            )
            .is_some()
        })
        .take(TMDB_DEFAULT_MAX_CREW_MEMBERS)
    {
        let Some(person_type) = crate::jellyfin::providers::tmdb_crew_person_type(
            person.department.as_deref().unwrap_or_default(),
            person.job.as_deref().unwrap_or_default(),
        ) else {
            continue;
        };
        if !seen.insert((person.id, person_type)) {
            continue;
        }
        people.push((
            person.name.clone(),
            person.job.clone().unwrap_or_default(),
            person_type.to_string(),
            person
                .profile_path
                .as_deref()
                .map(|path| tmdb::image_url(tmdb_base_url, "w185", path)),
            Some(person.id.to_string()),
        ));
    }
    people
}

#[derive(serde::Deserialize)]
struct SeasonTmdbResponse {
    id: Option<i64>,
    poster_path: Option<String>,
    overview: Option<String>,
    air_date: Option<String>,
    credits: Option<EpisodeTmdbCredits>,
    external_ids: Option<EpisodeTmdbExternalIds>,
}

#[derive(serde::Deserialize)]
struct TmdbSeriesEpisodeGroupsResponse {
    episode_groups: Option<TmdbEpisodeGroups>,
}

#[derive(serde::Deserialize)]
struct TmdbEpisodeGroups {
    #[serde(default)]
    results: Vec<TmdbEpisodeGroupSummary>,
}

#[derive(serde::Deserialize)]
struct TmdbEpisodeGroupSummary {
    id: String,
    name: Option<String>,
    #[serde(rename = "type")]
    group_type: Option<i64>,
}

#[derive(serde::Deserialize)]
struct TmdbEpisodeGroupCollection {
    #[serde(default)]
    groups: Vec<TmdbEpisodeGroup>,
}

#[derive(serde::Deserialize)]
struct TmdbEpisodeGroup {
    order: i64,
    #[serde(default)]
    episodes: Vec<TmdbEpisodeGroupEpisode>,
}

#[derive(serde::Deserialize)]
struct TmdbEpisodeGroupEpisode {
    order: i64,
    episode_number: i64,
    season_number: i64,
}

async fn normalize_episode_years_from_premiere_dates(db: &sea_orm::DatabaseConnection) {
    match MediaItems::find()
        .filter(media_items::Column::ItemType.eq("Episode"))
        .filter(media_items::Column::PremiereDate.is_not_null())
        .all(db)
        .await
    {
        Ok(items) => {
            let mut updated = 0u64;
            for item in items {
                let Some(year) = item.premiere_date.as_deref().and_then(year_from_yyyy_mm_dd)
                else {
                    continue;
                };
                if item.production_year == Some(year) {
                    continue;
                }
                let mut active: media_items::ActiveModel = item.into();
                active.production_year = Set(Some(year));
                active.updated_at = Set(now_unix());
                if active.update(db).await.is_ok() {
                    updated += 1;
                }
            }
            if updated > 0 {
                tracing::info!(
                    count = updated,
                    "normalized episode production years from premiere dates"
                );
            }
        }
        Err(error) => {
            tracing::warn!("failed to normalize episode production years: {error:#}");
        }
    }
}

pub async fn fetch_and_apply_season_tmdb_metadata(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    policy: MetadataRefreshPolicy,
) -> anyhow::Result<bool> {
    if !policy.refresh_metadata && !policy.refresh_images {
        return Ok(true);
    }
    let Some(row) = db
        .query_one_raw(crate::db::helpers::pg_statement(
            r#"SELECT s.id AS season_id,
                      s.title,
                      s.path,
                      s.season_number,
                      s.production_year,
                      s.premiere_date,
                      s.tmdb_metadata_version,
                      COALESCE(
                          NULLIF(s.preferred_metadata_language, ''),
                          NULLIF(series.preferred_metadata_language, '')
                      ) AS preferred_metadata_language,
                      p.provider_item_id AS series_tmdb_id,
                      sp.provider_item_id AS season_tmdb_id,
                      CASE WHEN EXISTS (
                          SELECT 1 FROM image_assets ia
                          WHERE ia.item_id = s.id AND ia.image_type = 'Primary'
                      ) THEN 1 ELSE 0 END AS has_primary
               FROM media_items s
               LEFT JOIN media_items series ON series.id = s.parent_id
               LEFT JOIN provider_ids p ON p.item_id = series.id AND p.provider = 'Tmdb'
               LEFT JOIN provider_ids sp ON sp.item_id = s.id AND sp.provider = 'Tmdb'
               WHERE s.id = ? AND s.item_type = 'Season'"#,
            vec![item_id.into()],
        ))
        .await?
    else {
        return Ok(true);
    };

    let Some(series_tmdb_id) = row.get_opt_str("series_tmdb_id").ok().flatten() else {
        return Ok(false);
    };

    let title = row.get_str("title").unwrap_or_default();
    let path = row.get_str("path").unwrap_or_default();
    let stored_season_number = row.get_opt_i64("season_number").ok().flatten();
    let Some(season_number) = stored_season_number
        .or_else(|| parse_season_number(&title))
        .or_else(|| extract_season_number(Path::new(&path)))
    else {
        tracing::debug!("TMDb season fetch skipped because season number is unknown for {item_id}");
        return Ok(true);
    };

    let has_primary = row.get_i64("has_primary").unwrap_or(0) != 0;
    if let Err(error) = repair_stream_derived_metadata_language(db, item_id).await {
        tracing::warn!("failed to repair metadata language for {item_id}: {error:#}");
    }
    let metadata_language = match usable_stored_metadata_language(
        row.get_opt_str("preferred_metadata_language")
            .ok()
            .flatten(),
    ) {
        Some(language) => language,
        None => preferred_metadata_language_for_item(db, item_id).await,
    };
    let season_metadata_is_current = row.get_opt_str("season_tmdb_id").ok().flatten().is_some()
        && row.get_i64("tmdb_metadata_version").unwrap_or_default() == TMDB_METADATA_VERSION
        && stored_season_number.is_some();
    if (!policy.refresh_metadata || season_metadata_is_current)
        && (!policy.refresh_images || has_primary)
        && !policy.force_refresh
    {
        return Ok(true);
    }

    let Some(season) = fetch_tmdb_season_endpoint(
        client,
        api_key,
        tmdb_base_url,
        &series_tmdb_id,
        season_number,
        &metadata_language,
    )
    .await?
    else {
        tracing::debug!(
            "TMDb season metadata not found for series tmdb-{series_tmdb_id} season {season_number}"
        );
        return Ok(true);
    };

    apply_season_tmdb_response(
        db,
        client,
        tmdb_base_url,
        item_id,
        season_number,
        has_primary,
        &season,
        policy,
    )
    .await?;
    Ok(true)
}

async fn fetch_tmdb_season_endpoint(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    language: &str,
) -> anyhow::Result<Option<SeasonTmdbResponse>> {
    let url = tmdb::api_url(
        tmdb_base_url,
        &format!("tv/{series_tmdb_id}/season/{season_number}"),
    );
    let response = client
        .get(&url)
        .query(&[
            ("api_key", api_key),
            ("language", language),
            ("append_to_response", "credits,external_ids"),
        ])
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(response.error_for_status()?.json().await?))
}

async fn apply_season_tmdb_response(
    db: &sea_orm::DatabaseConnection,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    season_id: &str,
    season_number: i64,
    _has_primary: bool,
    season: &SeasonTmdbResponse,
    policy: MetadataRefreshPolicy,
) -> anyhow::Result<bool> {
    let preserve_existing_metadata = policy.preserves_metadata();
    let premiere_date = season.air_date.as_deref().and_then(normalize_yyyy_mm_dd);
    let production_year = premiere_date.as_deref().and_then(year_from_yyyy_mm_dd);
    let mut primary_downloaded = false;
    let mut cast_locked = false;
    if policy.refresh_metadata
        && let Some(tmdb_season_id) = season.id
    {
        crate::db::provider_ids::upsert(db, season_id, "Tmdb", &tmdb_season_id.to_string()).await?;
    }
    if policy.refresh_metadata
        && let Some(item) = MediaItems::find_by_id(season_id.to_string())
            .one(db)
            .await?
    {
        cast_locked = metadata_field_locked(&item, "Cast");
        let mut active: media_items::ActiveModel = item.clone().into();
        // Jellyfin's TMDb plugin defaults ImportSeasonName to false, so the
        // resolver's localized season name remains authoritative.
        active.season_number = Set(Some(season_number));
        if item.production_year.is_none() {
            active.production_year = Set(production_year);
        }
        if item.premiere_date.is_none() {
            active.premiere_date = Set(premiere_date.clone());
        }
        if !metadata_field_locked(&item, "Overview")
            && let Some(overview) = season
                .overview
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let overview_language = overview_language_for_item(db, season_id).await;
            if should_keep_existing_chinese_overview(
                item.overview.as_deref(),
                &overview_language,
                policy,
            ) {
                // Keep the stored Simplified Chinese overview and skip translation.
            } else if !preserve_existing_metadata
                || item.overview.is_none()
                || overview_needs_chinese_backfill(item.overview.as_deref(), &overview_language)
            {
                if let Some(localized) =
                    localized_overview_for_storage(db, client, overview, &overview_language).await
                {
                    active.overview = Set(Some(localized));
                }
            }
        }
        active.updated_at = Set(now_unix());
        active.update(db).await?;
    }
    if policy.refresh_metadata
        && let Some(external_ids) = season.external_ids.as_ref()
    {
        upsert_remote_provider_id(
            db,
            season_id,
            "Tvdb",
            external_ids.tvdb_id.map(|id| id.to_string()),
            preserve_existing_metadata,
        )
        .await?;
    }
    if policy.refresh_metadata && !cast_locked {
        if !preserve_existing_metadata {
            MediaPeople::delete_many()
                .filter(media_people::Column::ItemId.eq(season_id))
                .exec(db)
                .await?;
        }
        let people = tmdb_credit_people(season.credits.as_ref(), &[], &[], tmdb_base_url);
        upsert_tmdb_people(db, client, season_id, &people).await?;
    }
    if policy.refresh_images
        && remote_image_should_download(db, season_id, "Primary", policy.replace_images).await
    {
        if let Some(poster_path) = season.poster_path.as_deref() {
            let img_url = tmdb::image_url(tmdb_base_url, "w500", poster_path);
            if let Err(error) =
                download_and_save_tmdb_image(db, client, season_id, &img_url, "Primary").await
            {
                tracing::warn!("failed to download season image for {season_id}: {error:#}");
            } else {
                primary_downloaded = true;
            }
        }
    }
    if policy.refresh_metadata {
        mark_tmdb_metadata_current(db, season_id).await?;
    }
    Ok(primary_downloaded)
}

pub async fn fetch_and_apply_episode_tmdb_metadata(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    policy: MetadataRefreshPolicy,
) -> anyhow::Result<bool> {
    if !policy.refresh_metadata && !policy.refresh_images {
        return Ok(true);
    }
    let Some(row) = db
        .query_one_raw(crate::db::helpers::pg_statement(
            r#"SELECT e.id AS episode_id,
                      e.title AS episode_title,
                      e.path AS episode_path,
                      COALESCE(
                          e.season_number,
                          CASE WHEN parent.item_type = 'Season' THEN parent.season_number ELSE NULL END
                      ) AS season_number,
                      e.episode_number,
                      e.episode_number_end,
                      e.production_year,
                      e.premiere_date,
                      e.tmdb_metadata_version,
                      COALESCE(
                          NULLIF(e.preferred_metadata_language, ''),
                          NULLIF(parent.preferred_metadata_language, ''),
                          NULLIF(series.preferred_metadata_language, '')
                      ) AS preferred_metadata_language,
                      series.title AS series_title,
                      series.production_year AS series_year,
                      series.display_order AS series_display_order,
                      p.provider_item_id AS tmdb_id,
                      ep.provider_item_id AS episode_tmdb_id,
                      CASE WHEN EXISTS (
                          SELECT 1 FROM image_assets ia
                          WHERE ia.item_id = e.id AND ia.image_type = 'Primary'
                      ) THEN 1 ELSE 0 END AS has_primary
               FROM media_items e
               LEFT JOIN media_items parent ON parent.id = e.parent_id
               LEFT JOIN media_items series ON (
                   (parent.item_type = 'Season' AND series.id = parent.parent_id)
                   OR (parent.item_type = 'Series' AND series.id = parent.id)
               )
               LEFT JOIN provider_ids p ON p.item_id = series.id AND p.provider = 'Tmdb'
               LEFT JOIN provider_ids ep ON ep.item_id = e.id AND ep.provider = 'Tmdb'
               WHERE e.id = ? AND e.item_type = 'Episode'"#,
            vec![item_id.into()],
        ))
        .await?
    else {
        return Ok(true);
    };

    let Some(tmdb_id) = row.get_opt_str("tmdb_id").ok().flatten() else {
        return Ok(false);
    };
    let Some(season_number) = row.get_opt_i64("season_number").ok().flatten() else {
        tracing::debug!(
            "TMDb episode fetch skipped because season number is unknown for {item_id}"
        );
        return Ok(true);
    };
    let Some(episode_number) = row.get_opt_i64("episode_number").ok().flatten() else {
        tracing::debug!(
            "TMDb episode fetch skipped because episode number is unknown for {item_id}"
        );
        return Ok(true);
    };
    let episode_number_end = row
        .get_opt_i64("episode_number_end")
        .ok()
        .flatten()
        .filter(|end| *end > episode_number);

    let current_title = row.get_str("episode_title").unwrap_or_default();
    let episode_path = row.get_str("episode_path").unwrap_or_default();
    let series_title = row.get_str("series_title").unwrap_or_default();
    let series_year = row.get_opt_i64("series_year").ok().flatten();
    let series_display_order = row.get_opt_str("series_display_order").ok().flatten();
    if let Err(error) = repair_stream_derived_metadata_language(db, item_id).await {
        tracing::warn!("failed to repair metadata language for {item_id}: {error:#}");
    }
    let metadata_language = match usable_stored_metadata_language(
        row.get_opt_str("preferred_metadata_language")
            .ok()
            .flatten(),
    ) {
        Some(language) => language,
        None => preferred_metadata_language_for_item(db, item_id).await,
    };
    let episode_metadata_is_current = row.get_opt_str("episode_tmdb_id").ok().flatten().is_some()
        && row.get_i64("tmdb_metadata_version").unwrap_or_default() == TMDB_METADATA_VERSION
        && !is_replaceable_episode_title(&current_title, &series_title, series_year, &episode_path);
    let has_primary = row.get_i64("has_primary").unwrap_or_default() != 0;
    if (!policy.refresh_metadata || episode_metadata_is_current)
        && (!policy.refresh_images || has_primary)
        && !policy.force_refresh
    {
        return Ok(true);
    }

    let Some(episode) = fetch_tmdb_episode_range_with_jellyfin_order(
        client,
        api_key,
        tmdb_base_url,
        &tmdb_id,
        season_number,
        episode_number,
        episode_number_end,
        series_display_order.as_deref(),
        &metadata_language,
    )
    .await?
    else {
        tracing::debug!(
            "TMDb episode metadata not found for series tmdb-{tmdb_id} S{season_number}E{episode_number}"
        );
        return Ok(true);
    };
    let target = EpisodeTmdbTarget {
        episode_id: row.get_str("episode_id")?,
        current_title,
        path: row.get_str("episode_path").unwrap_or_default(),
        series_title,
        series_year,
        episode_number,
        episode_number_end,
        refresh_policy: policy,
    };
    apply_episode_tmdb_response(db, client, tmdb_base_url, &episode, &target, policy).await?;
    Ok(true)
}

async fn fetch_tmdb_episode_range_with_jellyfin_order(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    episode_number: i64,
    episode_number_end: Option<i64>,
    display_order: Option<&str>,
    language: &str,
) -> anyhow::Result<Option<EpisodeTmdbResponse>> {
    let Some(episode_number_end) = episode_number_end.filter(|end| *end > episode_number) else {
        return fetch_tmdb_episode_with_jellyfin_order(
            client,
            api_key,
            tmdb_base_url,
            series_tmdb_id,
            season_number,
            episode_number,
            display_order,
            language,
        )
        .await;
    };

    let mut episodes = Vec::new();
    for number in episode_number..=episode_number_end {
        if let Some(episode) = fetch_tmdb_episode_with_jellyfin_order(
            client,
            api_key,
            tmdb_base_url,
            series_tmdb_id,
            season_number,
            number,
            display_order,
            language,
        )
        .await?
        {
            episodes.push(episode);
        }
    }
    Ok(merge_tmdb_episode_responses(episodes))
}

async fn fetch_tmdb_episode_with_jellyfin_order(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    episode_number: i64,
    display_order: Option<&str>,
    language: &str,
) -> anyhow::Result<Option<EpisodeTmdbResponse>> {
    let mut candidates = Vec::new();
    if let Some(mapped) = resolve_tmdb_group_episode(
        client,
        api_key,
        tmdb_base_url,
        series_tmdb_id,
        season_number,
        episode_number,
        display_order,
    )
    .await?
    {
        if !candidates.contains(&mapped) {
            candidates.push(mapped);
        }
    }
    candidates.push((season_number, episode_number));

    for (mapped_season, mapped_episode) in candidates {
        if let Some(episode) = fetch_tmdb_episode_endpoint(
            client,
            api_key,
            tmdb_base_url,
            series_tmdb_id,
            mapped_season,
            mapped_episode,
            language,
        )
        .await?
        {
            if mapped_season != season_number || mapped_episode != episode_number {
                tracing::debug!(
                    "TMDb episode group mapped tmdb-{series_tmdb_id} S{season_number}E{episode_number} ({}) to S{mapped_season}E{mapped_episode}",
                    display_order.unwrap_or_default()
                );
            }
            return Ok(Some(episode));
        }
    }

    if tmdb_episode_group_type(display_order) != Some(6)
        && let Some((mapped_season, mapped_episode)) = resolve_tmdb_group_episode_type(
            client,
            api_key,
            tmdb_base_url,
            series_tmdb_id,
            season_number,
            episode_number,
            6,
            Some("Seasons"),
        )
        .await?
        && (mapped_season != season_number || mapped_episode != episode_number)
    {
        if let Some(episode) = fetch_tmdb_episode_endpoint(
            client,
            api_key,
            tmdb_base_url,
            series_tmdb_id,
            mapped_season,
            mapped_episode,
            language,
        )
        .await?
        {
            tracing::debug!(
                "TMDb Seasons group mapped tmdb-{series_tmdb_id} S{season_number}E{episode_number} to S{mapped_season}E{mapped_episode}"
            );
            return Ok(Some(episode));
        }
    }

    Ok(None)
}

async fn fetch_tmdb_episode_endpoint(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    episode_number: i64,
    language: &str,
) -> anyhow::Result<Option<EpisodeTmdbResponse>> {
    let url = tmdb::api_url(
        tmdb_base_url,
        &format!("tv/{series_tmdb_id}/season/{season_number}/episode/{episode_number}"),
    );
    let response = client
        .get(&url)
        .query(&[
            ("api_key", api_key),
            ("language", language),
            ("append_to_response", "credits,external_ids,videos"),
        ])
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(response.error_for_status()?.json().await?))
}

async fn resolve_tmdb_group_episode(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    episode_number: i64,
    display_order: Option<&str>,
) -> anyhow::Result<Option<(i64, i64)>> {
    let Some(group_type) = tmdb_episode_group_type(display_order) else {
        return Ok(None);
    };
    resolve_tmdb_group_episode_type(
        client,
        api_key,
        tmdb_base_url,
        series_tmdb_id,
        season_number,
        episode_number,
        group_type,
        None,
    )
    .await
}

async fn resolve_tmdb_group_episode_type(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    season_number: i64,
    episode_number: i64,
    group_type: i64,
    group_name: Option<&str>,
) -> anyhow::Result<Option<(i64, i64)>> {
    let Some(group) = fetch_tmdb_episode_group_cached(
        client,
        api_key,
        tmdb_base_url,
        series_tmdb_id,
        group_type,
        group_name,
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(resolve_tmdb_episode_group_mapping(
        &group,
        season_number,
        episode_number,
    ))
}

async fn fetch_tmdb_episode_group_cached(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    group_type: i64,
    group_name: Option<&str>,
) -> anyhow::Result<Option<Arc<TmdbEpisodeGroupCollection>>> {
    let cache_key = format!(
        "{}:{group_type}:{}",
        tmdb::api_url(tmdb_base_url, &format!("tv/{series_tmdb_id}")),
        group_name.unwrap_or_default(),
    );
    let cell = {
        let cache = EPISODE_GROUP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache.lock().await;
        if cache.len() >= MAX_EPISODE_GROUP_CACHE_ENTRIES && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache
            .entry(cache_key)
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone()
    };

    let group = cell
        .get_or_try_init(|| async {
            fetch_tmdb_episode_group(
                client,
                api_key,
                tmdb_base_url,
                series_tmdb_id,
                group_type,
                group_name,
            )
            .await
            .map(|group| group.map(Arc::new))
        })
        .await?;
    Ok(group.clone())
}

async fn fetch_tmdb_episode_group(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    group_type: i64,
    group_name: Option<&str>,
) -> anyhow::Result<Option<TmdbEpisodeGroupCollection>> {
    let Some(group_id) = fetch_tmdb_episode_group_id(
        client,
        api_key,
        tmdb_base_url,
        series_tmdb_id,
        group_type,
        group_name,
    )
    .await?
    else {
        return Ok(None);
    };
    let url = tmdb::api_url(tmdb_base_url, &format!("tv/episode_group/{group_id}"));
    let response = client
        .get(&url)
        .query(&[("api_key", api_key), ("language", "zh-CN")])
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(response.error_for_status()?.json().await?))
}

fn tmdb_episode_group_type(display_order: Option<&str>) -> Option<i64> {
    match display_order?.trim() {
        "originalAirDate" | "OriginalAirDate" => Some(1),
        "absolute" | "Absolute" => Some(2),
        "dvd" | "DVD" => Some(3),
        "digital" | "Digital" => Some(4),
        "storyArc" | "StoryArc" => Some(5),
        "production" | "Production" => Some(6),
        "tv" | "TV" => Some(7),
        _ => None,
    }
}

fn tmdb_episode_group_name_matches(name: Option<&str>, expected: &str) -> bool {
    name.is_some_and(|name| {
        name.trim().eq_ignore_ascii_case(expected) || (expected == "Seasons" && name.contains('季'))
    })
}

fn resolve_tmdb_episode_group_mapping(
    group: &TmdbEpisodeGroupCollection,
    season_number: i64,
    episode_number: i64,
) -> Option<(i64, i64)> {
    group
        .groups
        .iter()
        .find(|group| group.order == season_number)
        .and_then(|group| {
            group
                .episodes
                .iter()
                .find(|episode| episode.order == episode_number - 1)
        })
        .map(|episode| (episode.season_number, episode.episode_number))
}

async fn fetch_tmdb_episode_group_id(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    series_tmdb_id: &str,
    group_type: i64,
    group_name: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let url = tmdb::api_url(tmdb_base_url, &format!("tv/{series_tmdb_id}"));
    let response = client
        .get(&url)
        .query(&[
            ("api_key", api_key),
            ("language", "zh-CN"),
            ("append_to_response", "episode_groups"),
        ])
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let series: TmdbSeriesEpisodeGroupsResponse = response.error_for_status()?.json().await?;
    Ok(series.episode_groups.and_then(|episode_groups| {
        episode_groups
            .results
            .into_iter()
            .find(|group| {
                group.group_type == Some(group_type)
                    && group_name.is_none_or(|expected| {
                        tmdb_episode_group_name_matches(group.name.as_deref(), expected)
                    })
            })
            .map(|group| group.id)
    }))
}

async fn apply_episode_tmdb_response(
    db: &sea_orm::DatabaseConnection,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    episode: &EpisodeTmdbResponse,
    target: &EpisodeTmdbTarget,
    policy: MetadataRefreshPolicy,
) -> anyhow::Result<()> {
    let preserve_existing_metadata = policy.preserves_metadata();
    if policy.refresh_metadata
        && let Some(tmdb_episode_id) = episode.id
    {
        upsert_remote_provider_id(
            db,
            &target.episode_id,
            "Tmdb",
            Some(tmdb_episode_id.to_string()),
            preserve_existing_metadata,
        )
        .await?;
    }

    let mut cast_locked = false;
    if policy.refresh_metadata
        && let Some(item) = MediaItems::find_by_id(target.episode_id.clone())
            .one(db)
            .await?
    {
        cast_locked = metadata_field_locked(&item, "Cast");
        let mut active: media_items::ActiveModel = item.clone().into();
        if !metadata_field_locked(&item, "Name")
            && (!preserve_existing_metadata
                || is_replaceable_episode_title(
                    &target.current_title,
                    &target.series_title,
                    target.series_year,
                    &target.path,
                ))
            && let Some(title) = episode_title_candidate(
                episode.name.as_deref(),
                &target.current_title,
                &target.series_title,
                target.series_year,
                target.episode_number,
                &target.path,
            )
        {
            active.title = Set(title);
        }

        if !metadata_field_locked(&item, "Overview")
            && let Some(overview) = episode
                .overview
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let overview_language = overview_language_for_item(db, &target.episode_id).await;
            if should_keep_existing_chinese_overview(
                item.overview.as_deref(),
                &overview_language,
                policy,
            ) {
                // Keep the stored Simplified Chinese overview and skip translation.
            } else if !preserve_existing_metadata
                || item.overview.is_none()
                || overview_needs_chinese_backfill(item.overview.as_deref(), &overview_language)
            {
                if let Some(localized) =
                    localized_overview_for_storage(db, client, overview, &overview_language).await
                {
                    active.overview = Set(Some(localized));
                }
            }
        }

        let premiere_date = episode.air_date.as_deref().and_then(normalize_yyyy_mm_dd);
        let production_year = premiere_date.as_deref().and_then(year_from_yyyy_mm_dd);
        let community_rating = episode.vote_average.filter(|rating| *rating > 0.0);
        if item.production_year.is_none() {
            active.production_year = Set(production_year);
        }
        if item.premiere_date.is_none() {
            active.premiere_date = Set(premiere_date);
        }
        if item.community_rating.is_none() {
            active.community_rating = Set(community_rating);
        }
        active.remote_trailers = Set(merge_remote_trailers(
            item.remote_trailers.as_deref(),
            &episode_remote_trailers(episode),
            !preserve_existing_metadata,
        ));
        active.updated_at = Set(now_unix());
        active.update(db).await?;
    }

    if policy.refresh_metadata
        && let Some(external_ids) = episode.external_ids.as_ref()
    {
        for (provider, provider_item_id) in [
            ("Imdb", external_ids.imdb_id.clone()),
            ("Tvdb", external_ids.tvdb_id.map(|id| id.to_string())),
            ("TvRage", external_ids.tvrage_id.map(|id| id.to_string())),
        ] {
            upsert_remote_provider_id(
                db,
                &target.episode_id,
                provider,
                provider_item_id,
                preserve_existing_metadata,
            )
            .await?;
        }
    }
    if policy.refresh_metadata && !cast_locked {
        if !preserve_existing_metadata {
            MediaPeople::delete_many()
                .filter(media_people::Column::ItemId.eq(&target.episode_id))
                .exec(db)
                .await?;
        }
        let people = tmdb_credit_people(
            episode.credits.as_ref(),
            &episode.guest_stars,
            &episode.crew,
            tmdb_base_url,
        );
        upsert_tmdb_people(db, client, &target.episode_id, &people).await?;
    }

    if policy.refresh_images
        && let Some(still) = episode.still_path.as_deref()
        && remote_image_should_download(db, &target.episode_id, "Primary", policy.replace_images)
            .await
    {
        let img = tmdb::image_url(tmdb_base_url, "w500", still);
        if let Err(error) =
            download_and_save_tmdb_image(db, client, &target.episode_id, &img, "Primary").await
        {
            tracing::warn!(
                "failed to download episode image for {}: {error:#}",
                target.episode_id
            );
        }
    }
    if policy.refresh_metadata {
        mark_tmdb_metadata_current(db, &target.episode_id).await?;
    }
    Ok(())
}

fn episode_remote_trailers(episode: &EpisodeTmdbResponse) -> Vec<serde_json::Value> {
    episode
        .videos
        .as_ref()
        .into_iter()
        .flat_map(|videos| videos.results.iter())
        .filter(|video| {
            video.site.eq_ignore_ascii_case("youtube")
                && (video.video_type.eq_ignore_ascii_case("trailer")
                    || video.video_type.eq_ignore_ascii_case("teaser"))
        })
        .map(|video| {
            serde_json::json!({
                "Name": video.name,
                "Url": format!("https://www.youtube.com/watch?v={}", video.key),
            })
        })
        .collect()
}

/// Batch fetch missing TMDb episode metadata for existing rows.
pub async fn batch_fetch_episode_tmdb(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("episode TMDb batch skipped: no TMDb API key configured");
        return Ok(0);
    }

    let lock = EPISODE_TMDB_BATCH_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_guard) = lock.try_lock() else {
        tracing::info!("Episode TMDb batch already running; skipping overlapping request");
        return Ok(0);
    };

    batch_fetch_episode_tmdb_unlocked(db, api_key, client, tmdb_base_url).await
}

async fn batch_fetch_episode_tmdb_unlocked(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    tracing::info!("Starting episode TMDb batch fetch...");

    if let Err(error) = repair_stream_derived_metadata_languages(db).await {
        tracing::warn!("failed to repair stream-derived metadata languages: {error:#}");
    }

    let library_options = load_tmdb_library_provider_options(db).await?;

    normalize_episode_years_from_premiere_dates(db).await;

    // First: download season images for all seasons
    download_season_images(db, api_key, client, tmdb_base_url, &library_options).await;
    let default_metadata_language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;

    let rows = db.query_all_raw(crate::db::helpers::pg_statement(
        r#"SELECT e.id as episode_id,
                  e.library_id,
                  e.title as episode_title,
                  e.path as episode_path,
                  COALESCE(
                      e.season_number,
                      CASE WHEN parent.item_type = 'Season' THEN parent.season_number ELSE NULL END
                  ) AS season_number,
                  e.episode_number,
                  e.episode_number_end,
                  series.title as series_title,
                  series.production_year as series_year,
                  series.display_order as series_display_order,
                  COALESCE(
                      NULLIF(e.preferred_metadata_language, ''),
                      NULLIF(parent.preferred_metadata_language, ''),
                      NULLIF(series.preferred_metadata_language, '')
                  ) AS preferred_metadata_language,
                  p.provider_item_id as tmdb_id,
                  CASE WHEN EXISTS (
                      SELECT 1 FROM image_assets ia
                      WHERE ia.item_id = e.id AND ia.image_type = 'Primary'
                  ) THEN 1 ELSE 0 END AS has_primary
           FROM media_items e
           JOIN media_items parent ON parent.id = e.parent_id
           JOIN media_items series ON (
               (parent.item_type = 'Season' AND series.id = parent.parent_id)
               OR (parent.item_type = 'Series' AND series.id = parent.id)
           )
           JOIN provider_ids p ON p.item_id = series.id AND p.provider = 'Tmdb'
           LEFT JOIN provider_ids ep ON ep.item_id = e.id AND ep.provider = 'Tmdb'
           WHERE e.item_type = 'Episode'
             AND e.lock_data = 0
             AND COALESCE(
                 e.season_number,
                 CASE WHEN parent.item_type = 'Season' THEN parent.season_number ELSE NULL END
             ) IS NOT NULL
             AND e.episode_number IS NOT NULL
             AND (
                 ep.provider_item_id IS NULL
                 OR e.tmdb_metadata_version < ?
                 OR e.production_year IS NULL
                 OR e.premiere_date IS NULL
                 OR (
                     e.production_year <> CAST(SUBSTRING(e.premiere_date FROM 1 FOR 4) AS BIGINT)
                 )
	                 OR e.title = series.title
	                 OR (series.production_year IS NOT NULL AND e.title = CONCAT(series.title, ' ', series.production_year))
	                 OR (e.production_year IS NOT NULL AND e.title = CONCAT(series.title, ' ', e.production_year))
	                 OR NOT EXISTS (
	                     SELECT 1 FROM image_assets ia
	                     WHERE ia.item_id = e.id AND ia.image_type = 'Primary'
	                 )
                     OR e.overview IS NULL
                     OR btrim(e.overview) = ''
                     OR e.overview !~ '[一-龥]'
	             )"#,
        vec![TMDB_METADATA_VERSION.into()],
    )).await?;

    // Group local versions by season so complete episode requests can run with
    // bounded concurrency and each response can update every matching version.
    let mut tasks_by_key: HashMap<String, EpisodeTmdbTask> = HashMap::new();

    for row in &rows {
        let Ok(library_id) = row.get_str("library_id") else {
            continue;
        };
        let provider_options = library_options
            .get(&library_id)
            .cloned()
            .unwrap_or_default();
        let Some(refresh_policy) = provider_options.automatic_policy("Episode", false) else {
            continue;
        };
        if !refresh_policy.refresh_metadata && row.get_i64("has_primary").unwrap_or_default() != 0 {
            continue;
        }
        let Ok(episode_id) = row.get_str("episode_id") else {
            continue;
        };
        let episode_title: String = row.get_str("episode_title").unwrap_or_default();
        let episode_path: String = row.get_str("episode_path").unwrap_or_default();
        let Ok(sn) = row.get_i64("season_number") else {
            continue;
        };
        let Ok(en) = row.get_i64("episode_number") else {
            continue;
        };
        let episode_number_end = row
            .get_opt_i64("episode_number_end")
            .ok()
            .flatten()
            .filter(|end| *end > en);
        let series_title: String = row.get_str("series_title").unwrap_or_default();
        let series_year = row.get_opt_i64("series_year").ok().flatten();
        let series_display_order = row.get_opt_str("series_display_order").ok().flatten();
        let metadata_language = usable_stored_metadata_language(
            row.get_opt_str("preferred_metadata_language")
                .ok()
                .flatten(),
        )
        .unwrap_or_else(|| default_metadata_language.clone());
        let Ok(tmdb_id) = row.get_str("tmdb_id") else {
            continue;
        };

        let key = format!(
            "{}:{}:{}:{}",
            tmdb_id,
            sn,
            series_display_order.as_deref().unwrap_or_default(),
            metadata_language
        );
        let target = EpisodeTmdbTarget {
            episode_id,
            current_title: episode_title,
            path: episode_path,
            series_title,
            series_year,
            episode_number: en,
            episode_number_end,
            refresh_policy,
        };
        tasks_by_key
            .entry(key)
            .and_modify(|task| {
                task.targets_by_episode
                    .entry(en)
                    .or_default()
                    .push(target.clone());
            })
            .or_insert_with(|| EpisodeTmdbTask {
                tmdb_id,
                season_number: sn,
                display_order: series_display_order,
                language: metadata_language,
                targets_by_episode: HashMap::from([(en, vec![target])]),
            });
    }

    let tasks = tasks_by_key.into_values().collect::<Vec<_>>();
    let total = tasks.len();
    tracing::info!("Episode TMDb batch: {total} missing season group(s) to fetch");

    let api_key = api_key.to_string();

    // Process in concurrent batches (10 seasons at a time)
    let mut count = 0usize;
    let mut request_failures = 0usize;
    let mut processed_seasons = 0usize;
    for chunk in tasks.chunks(10) {
        let futures: Vec<_> = chunk
            .iter()
            .map(|task| {
                let api_key = api_key.clone();
                let task = task.clone();
                let client = (*client).clone();
                async move {
                    let mut episodes_by_number = HashMap::new();
                    let needed_episode_numbers = task
                        .targets_by_episode
                        .values()
                        .flat_map(|targets| targets.iter().flat_map(episode_numbers_for_target))
                        .collect::<std::collections::BTreeSet<_>>();
                    let mut fetch_failures = 0usize;
                    for episode_number in needed_episode_numbers {
                        let result = fetch_tmdb_episode_with_jellyfin_order(
                            &client,
                            &api_key,
                            tmdb_base_url,
                            &task.tmdb_id,
                            task.season_number,
                            episode_number,
                            task.display_order.as_deref(),
                            &task.language,
                        )
                        .await;
                        if let Err(error) = record_tmdb_episode_fetch(
                            result,
                            episode_number,
                            &mut episodes_by_number,
                        ) {
                            fetch_failures += 1;
                            tracing::warn!(
                                "TMDb episode lookup failed for series tmdb-{} S{}E{}: {}",
                                task.tmdb_id,
                                task.season_number,
                                episode_number,
                                redact_tmdb_error(&error)
                            );
                        }
                    }

                    Some((episodes_by_number, task, fetch_failures))
                }
            })
            .collect();

        let results: Vec<_> = futures_util::future::join_all(futures).await;
        let collected = results.into_iter().flatten().collect::<Vec<_>>();
        let mut overview_needed = HashMap::<String, bool>::new();
        for (episodes_by_number, task, _) in &collected {
            for targets in task.targets_by_episode.values() {
                for target in targets {
                    let Some(ep) = tmdb_episode_response_for_target(episodes_by_number, target)
                    else {
                        continue;
                    };
                    let Some(overview) = ep
                        .overview
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        continue;
                    };
                    let needed = item_needs_overview_translation(
                        db,
                        &target.episode_id,
                        overview,
                        target.refresh_policy,
                    )
                    .await;
                    overview_needed
                        .entry(overview.to_string())
                        .and_modify(|flag| *flag |= needed)
                        .or_insert(needed);
                }
            }
        }
        let pending_overviews = overview_needed
            .into_iter()
            .filter_map(|(overview, needed)| needed.then_some(overview))
            .collect::<Vec<_>>();
        let cache = prefetch_overview_translations(
            db,
            client,
            &default_metadata_language,
            pending_overviews,
        )
        .await;
        with_pretranslated_overviews(cache, async {
        for result in collected {
            let (episodes_by_number, task, fetch_failures) = result;
            request_failures += fetch_failures;
            processed_seasons += 1;
            for targets in task.targets_by_episode.values() {
                for target in targets {
                    let Some(ep) = tmdb_episode_response_for_target(&episodes_by_number, target)
                    else {
                        continue;
                    };
                    match apply_episode_tmdb_response(
                        db,
                        client,
                        tmdb_base_url,
                        &ep,
                        target,
                        target.refresh_policy,
                    )
                    .await
                    {
                        Ok(()) => count += 1,
                        Err(error) => {
                            tracing::warn!(
                                "failed to apply episode TMDb metadata for {}: {error:#}",
                                target.episode_id
                            );
                        }
                    }
                }
            }
        }
        if processed_seasons % 10 == 0 || processed_seasons == total {
            tracing::info!(
                "Episode TMDb progress: {processed_seasons}/{total} season group(s), applied {count} episode group(s)"
            );
        }
        })
        .await;
    }

    tracing::info!("TMDb episode metadata fetched for {count} episodes");
    if request_failures > 0 {
        anyhow::bail!(
            "TMDb episode batch had {request_failures} lookup failure(s); startup backfill must remain pending"
        );
    }
    Ok(count)
}

/// Use the configured LLM to confirm the TMDb series for incomplete episode
/// rows, then let TMDb provide the authoritative episode title, overview and
/// still image. Complete rows are excluded from the query so this is safe to
/// run periodically.
pub async fn refresh_existing_episode_tmdb_with_llm(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("LLM episode metadata refresh skipped: no TMDb API key configured");
        return Ok(0);
    }
    let llm_config = load_tmdb_llm_config(db).await;
    if !llm_config.configured() {
        tracing::info!(
            "TMDb episode metadata refresh continuing without LLM; Chinese translation will be skipped"
        );
    }

    let lock = TMDB_LLM_EPISODE_BACKFILL_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_guard) = lock.try_lock() else {
        tracing::info!("LLM episode metadata refresh already running; skipping overlap");
        return Ok(0);
    };

    if let Err(error) = repair_stream_derived_metadata_languages(db).await {
        tracing::warn!("failed to repair stream-derived metadata languages: {error:#}");
    }

    let library_options = load_tmdb_library_provider_options(db).await?;
    let rows = if llm_config.configured() {
        db.query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT DISTINCT s.id,
                      s.title,
                      s.path,
                      s.library_id,
                      s.locked_fields,
                      p.provider_item_id AS tmdb_id
               FROM media_items s
               JOIN media_items e ON e.item_type = 'Episode' AND e.lock_data = 0
               JOIN media_items parent ON parent.id = e.parent_id
               LEFT JOIN provider_ids p ON p.item_id = s.id AND p.provider = 'Tmdb'
               WHERE s.item_type = 'Series'
                 AND s.lock_data = 0
                 AND (parent.id = s.id OR parent.parent_id = s.id)
                 AND (
                     e.tmdb_metadata_version < ?
                     OR NOT EXISTS (
                         SELECT 1 FROM provider_ids ep
                         WHERE ep.item_id = e.id AND ep.provider = 'Tmdb'
                     )
                     OR e.overview IS NULL
                     OR btrim(e.overview) = ''
                     OR e.overview !~ '[一-龥]'
                     OR e.title = s.title
                     OR (s.production_year IS NOT NULL
                         AND e.title = CONCAT(s.title, ' ', s.production_year))
                     OR (e.production_year IS NOT NULL
                         AND e.title = CONCAT(s.title, ' ', e.production_year))
                     OR e.title LIKE '%][%'
                     OR NOT EXISTS (
                         SELECT 1 FROM image_assets ia
                         WHERE ia.item_id = e.id AND ia.image_type = 'Primary'
                     )
               )
               ORDER BY s.path"#,
            vec![TMDB_METADATA_VERSION.into()],
        ))
        .await?
    } else {
        Vec::new()
    };

    let mut repaired_series = 0usize;
    let total_batches = rows.len().div_ceil(20);
    for (batch_index, batch) in rows.chunks(20).enumerate() {
        for row in batch {
            let Ok(library_id) = row.get_str("library_id") else {
                continue;
            };
            let Some(episode_policy) = library_options
                .get(&library_id)
                .and_then(|options| options.automatic_policy("Episode", false))
            else {
                continue;
            };
            if !episode_policy.refresh_metadata && !episode_policy.refresh_images {
                continue;
            }

            let item_id = row.get_str("id")?;
            let locked_fields = row.get_opt_str("locked_fields").ok().flatten();
            if metadata_field_locked_storage(locked_fields.as_deref(), "Name")
                || metadata_field_locked_storage(locked_fields.as_deref(), "ProviderIds")
            {
                continue;
            }
            let title = row.get_str("title").unwrap_or_default();
            let path = row.get_str("path").unwrap_or_default();
            let (name, year) = match parse_lookup_title_year(Path::new(&path)) {
                Some((name, year)) if !should_skip_name_based_tmdb_lookup(&name) => (name, year),
                _ if !should_skip_name_based_tmdb_lookup(&title) => (title.clone(), None),
                _ => continue,
            };
            let metadata_language = preferred_metadata_language_for_item(db, &item_id).await;
            let candidate = match lookup_tmdb_id_by_name_with_llm_cleanup(
                client,
                api_key,
                tmdb_base_url,
                &name,
                year,
                true,
                &metadata_language,
                Some(&llm_config),
            )
            .await
            {
                Ok(candidate) => candidate,
                Err(error) => {
                    tracing::warn!(
                        "LLM episode metadata refresh search failed for '{name}': {}",
                        redact_tmdb_error(&error)
                    );
                    continue;
                }
            };
            let Some(candidate_id) = candidate else {
                continue;
            };
            let current_id = row.get_opt_str("tmdb_id").ok().flatten();
            if current_id.as_deref() == Some(candidate_id.as_str()) {
                continue;
            }

            crate::db::provider_ids::upsert(db, &item_id, "Tmdb", &candidate_id).await?;
            if let Some(series_policy) = library_options
                .get(&library_id)
                .and_then(|options| options.automatic_policy("Series", false))
            {
                if let Err(error) = fetch_and_apply_tmdb_metadata(
                    db,
                    &item_id,
                    "Series",
                    Path::new(&path),
                    api_key,
                    client,
                    tmdb_base_url,
                    series_policy,
                )
                .await
                {
                    tracing::warn!(
                        "LLM episode metadata refresh failed to update series '{name}': {error:#}"
                    );
                }
            }
            repaired_series += 1;
            tracing::info!(
                "LLM episode metadata refresh matched '{name}' -> tmdb-{candidate_id}{}",
                current_id
                    .as_deref()
                    .map(|id| format!(" (was tmdb-{id})"))
                    .unwrap_or_default()
            );
        }
        tracing::info!(
            "LLM episode metadata refresh series progress: {}/{} batch(es)",
            batch_index + 1,
            total_batches
        );
    }

    let refreshed = batch_fetch_episode_tmdb(db, api_key, client, tmdb_base_url).await?;
    let overview_refreshed =
        refresh_non_chinese_item_overviews(db, api_key, client, tmdb_base_url, &library_options)
            .await?;
    tracing::info!(
        "LLM episode metadata refresh completed: repaired {repaired_series} series, refreshed {refreshed} episode(s), backfilled {overview_refreshed} overview(s)"
    );
    Ok(refreshed + overview_refreshed)
}

async fn refresh_non_chinese_item_overviews(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    library_options: &HashMap<String, TmdbLibraryProviderOptions>,
) -> anyhow::Result<usize> {
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT mi.id, mi.item_type, mi.path, mi.library_id, mi.overview
               FROM media_items mi
               JOIN provider_ids p ON p.item_id = mi.id AND p.provider = 'Tmdb'
               WHERE mi.item_type IN ('Movie', 'Series', 'Season')
                 AND mi.lock_data = 0
                 AND (
                     mi.overview IS NULL
                     OR btrim(mi.overview) = ''
                     OR mi.overview !~ '[一-龥]'
                 )
               ORDER BY mi.path"#,
            vec![],
        ))
        .await?;

    let mut jobs = Vec::new();
    for row in rows {
        let Ok(item_id) = row.get_str("id") else {
            continue;
        };
        let Ok(item_type) = row.get_str("item_type") else {
            continue;
        };
        let Ok(library_id) = row.get_str("library_id") else {
            continue;
        };
        let path = row.get_str("path").unwrap_or_default();
        let Some(policy) = library_options
            .get(&library_id)
            .and_then(|options| options.automatic_policy(&item_type, true))
        else {
            continue;
        };
        if !policy.refresh_metadata {
            continue;
        }
        jobs.push((item_id, item_type, path, policy));
    }

    let language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    let mut pending_overviews = Vec::new();
    for (item_id, item_type, path, policy) in &jobs {
        let Some(overview) = tmdb_overview_source_for_item(
            db,
            client,
            api_key,
            tmdb_base_url,
            item_id,
            item_type,
            Path::new(path),
        )
        .await
        else {
            continue;
        };
        if item_needs_overview_translation(db, item_id, &overview, *policy).await {
            pending_overviews.push(overview);
        }
    }
    let cache = prefetch_overview_translations(db, client, &language, pending_overviews).await;

    let mut refreshed = 0usize;
    with_pretranslated_overviews(cache, async {
        for (item_id, item_type, path, policy) in jobs {
            if let Err(error) = fetch_and_apply_tmdb_metadata(
                db,
                &item_id,
                &item_type,
                Path::new(&path),
                api_key,
                client,
                tmdb_base_url,
                policy,
            )
            .await
            {
                tracing::warn!(
                    "failed to backfill Chinese overview for {item_type} {item_id}: {}",
                    redact_tmdb_error(&error)
                );
                continue;
            }
            refreshed += 1;
        }
    })
    .await;
    Ok(refreshed)
}

async fn item_needs_overview_translation(
    db: &DatabaseConnection,
    item_id: &str,
    source_overview: &str,
    policy: MetadataRefreshPolicy,
) -> bool {
    let source = source_overview.trim();
    if source.is_empty() || !policy.refresh_metadata {
        return false;
    }
    let Ok(Some(item)) = MediaItems::find_by_id(item_id.to_string()).one(db).await else {
        return false;
    };
    if metadata_field_locked(&item, "Overview") {
        return false;
    }
    let language = overview_language_for_item(db, item_id).await;
    if !language_prefers_chinese(&language) || overview_is_simplified_chinese(source) {
        return false;
    }
    if should_keep_existing_chinese_overview(item.overview.as_deref(), &language, policy) {
        return false;
    }
    let preserve_existing_metadata = policy.preserves_metadata();
    !preserve_existing_metadata
        || item
            .overview
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        || overview_needs_chinese_backfill(item.overview.as_deref(), &language)
}

async fn tmdb_overview_source_for_item(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    item_id: &str,
    item_type: &str,
    path: &Path,
) -> Option<String> {
    let tmdb_id = lookup_stored_tmdb_id(db, item_id)
        .await
        .ok()
        .flatten()
        .or_else(|| extract_tmdb_id(path))?;
    let metadata_language = preferred_metadata_language_for_item(db, item_id).await;
    let metadata_country_code = preferred_metadata_country_code_for_item(db, item_id).await;
    let is_tv = matches!(item_type, "Series" | "Season" | "Episode");
    let metadata = if is_tv {
        providers::tmdb_tv_details(
            client,
            api_key,
            &tmdb_id,
            tmdb_base_url,
            &metadata_language,
            &metadata_country_code,
        )
        .await
        .ok()?
    } else {
        providers::tmdb_movie_details(
            client,
            api_key,
            &tmdb_id,
            tmdb_base_url,
            &metadata_language,
            &metadata_country_code,
        )
        .await
        .ok()?
    };
    metadata
        .get("Overview")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| normalize_tmdb_overview(value, is_tv))
}

#[cfg(test)]
pub(crate) async fn item_ids_needing_chinese_overview_refresh(
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<Vec<String>> {
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT mi.id
               FROM media_items mi
               WHERE mi.item_type IN ('Movie', 'Series', 'Season', 'Episode')
                 AND mi.lock_data = 0
                 AND (
                     mi.overview IS NULL
                     OR btrim(mi.overview) = ''
                     OR mi.overview !~ '[一-龥]'
                 )
               ORDER BY mi.id"#,
            vec![],
        ))
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| row.get_str("id").ok())
        .collect())
}

fn episode_numbers_for_target(target: &EpisodeTmdbTarget) -> impl Iterator<Item = i64> {
    let end = target
        .episode_number_end
        .filter(|end| *end > target.episode_number)
        .unwrap_or(target.episode_number);
    target.episode_number..=end
}

fn record_tmdb_episode_fetch(
    result: anyhow::Result<Option<EpisodeTmdbResponse>>,
    episode_number: i64,
    episodes_by_number: &mut HashMap<i64, EpisodeTmdbResponse>,
) -> anyhow::Result<()> {
    if let Some(episode) = result? {
        episodes_by_number.insert(episode_number, episode);
    }
    Ok(())
}

fn tmdb_episode_response_for_target(
    episodes_by_number: &HashMap<i64, EpisodeTmdbResponse>,
    target: &EpisodeTmdbTarget,
) -> Option<EpisodeTmdbResponse> {
    let episodes = episode_numbers_for_target(target)
        .filter_map(|episode_number| episodes_by_number.get(&episode_number).cloned())
        .collect::<Vec<_>>();
    merge_tmdb_episode_responses(episodes)
}

fn merge_tmdb_episode_responses(episodes: Vec<EpisodeTmdbResponse>) -> Option<EpisodeTmdbResponse> {
    let mut episodes = episodes.into_iter();
    let mut merged = episodes.next()?;
    let mut names = Vec::new();
    if let Some(name) = merged
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        names.push(name.to_string());
    }
    let mut overviews = Vec::new();
    if let Some(overview) = merged
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|overview| !overview.is_empty())
    {
        overviews.push(overview.to_string());
    }

    for episode in episodes {
        if let Some(name) = episode
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            names.push(name.to_string());
        }
        if let Some(overview) = episode
            .overview
            .as_deref()
            .map(str::trim)
            .filter(|overview| !overview.is_empty())
        {
            overviews.push(overview.to_string());
        }
    }

    if !names.is_empty() {
        merged.name = Some(names.join(" / "));
    }
    if !overviews.is_empty() {
        merged.overview = Some(overviews.join(" / "));
    }
    Some(merged)
}

fn episode_title_candidate(
    tmdb_name: Option<&str>,
    current_title: &str,
    series_title: &str,
    series_year: Option<i64>,
    episode_number: i64,
    path: &str,
) -> Option<String> {
    if let Some(name) = tmdb_name.map(str::trim).filter(|name| !name.is_empty()) {
        if !is_generic_series_episode_title(name, series_title, series_year) {
            return Some(name.to_string());
        }
    }

    if is_replaceable_episode_title(current_title, series_title, series_year, path) {
        return local_episode_title_from_path(path)
            .filter(|title| !is_generic_series_episode_title(title, series_title, series_year))
            .or_else(|| Some(format!("Episode {episode_number}")));
    }

    None
}

fn is_generic_series_episode_title(
    title: &str,
    series_title: &str,
    series_year: Option<i64>,
) -> bool {
    let title = compact_title_for_compare(title);
    let series_title = compact_title_for_compare(series_title);
    if title.is_empty() || series_title.is_empty() {
        return false;
    }
    if title == series_title {
        return true;
    }
    series_year
        .map(|year| title == format!("{series_title}{year}"))
        .unwrap_or(false)
}

fn is_replaceable_episode_title(
    title: &str,
    series_title: &str,
    series_year: Option<i64>,
    path: &str,
) -> bool {
    is_generic_series_episode_title(title, series_title, series_year)
        || title.trim().contains("][")
        || local_episode_filename_prefix(path).is_some_and(|prefix| {
            compact_title_for_compare(title) == compact_title_for_compare(&prefix)
        })
}

fn compact_title_for_compare(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn local_episode_title_from_path(path: &str) -> Option<String> {
    let stem = Path::new(path).file_stem()?.to_str()?;
    let (_, marker) = find_episode_marker(stem)?;
    let tail = stem[marker..].trim_matches(|c: char| c.is_whitespace() || ".-_[]()".contains(c));
    let mut parts = Vec::new();
    for part in tail.split(['.', '_', '-']) {
        let part = part.trim_matches(|c: char| c.is_whitespace() || "[]()".contains(c));
        if part.is_empty() {
            continue;
        }
        if looks_like_technical_video_token(part) {
            break;
        }
        parts.push(part);
    }
    let title = parts.join(" ").trim().to_string();
    (!title.is_empty()).then_some(title)
}

fn local_episode_filename_prefix(path: &str) -> Option<String> {
    let stem = Path::new(path).file_stem()?.to_str()?;
    let (marker, _) = find_episode_marker(stem)?;
    let prefix = stem[..marker]
        .trim_matches(|c: char| c.is_whitespace() || ".-_[]()".contains(c))
        .trim()
        .to_string();
    (!prefix.is_empty()).then_some(prefix)
}

fn find_episode_marker(stem: &str) -> Option<(usize, usize)> {
    let bytes = stem.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].eq_ignore_ascii_case(&b's') {
            let mut cursor = index + 1;
            let season_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor == season_start
                || cursor >= bytes.len()
                || !bytes[cursor].eq_ignore_ascii_case(&b'e')
            {
                index += 1;
                continue;
            }
            cursor += 1;
            let episode_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor > episode_start {
                return Some((index, cursor));
            }
        }
        index += 1;
    }
    None
}

fn looks_like_technical_video_token(value: &str) -> bool {
    let value = value
        .trim()
        .trim_matches(|c: char| "[]()".contains(c))
        .to_ascii_lowercase();
    if value.is_empty() {
        return true;
    }
    if value.ends_with('p') && value[..value.len() - 1].chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if value.ends_with("fps") {
        return true;
    }
    matches!(
        value.as_str(),
        "web"
            | "webdl"
            | "web-dl"
            | "webrip"
            | "bluray"
            | "bdrip"
            | "hdr"
            | "hdr10"
            | "hdr10+"
            | "sdr"
            | "dv"
            | "hevc"
            | "h264"
            | "h265"
            | "x264"
            | "x265"
            | "avc"
            | "aac"
            | "hiveweb"
            | "pure@hiveweb"
    ) || value.contains("bit")
        || value.starts_with("h.")
}

/// Look up a stored TMDb ID from the provider_ids table for the given item
pub async fn lookup_stored_tmdb_id(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
) -> anyhow::Result<Option<String>> {
    crate::db::provider_ids::get(db, item_id, "Tmdb").await
}

fn usable_stored_metadata_language(language: Option<String>) -> Option<String> {
    language.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty()
            || crate::library::metadata::language_looks_like_iso639_2_stream_code(trimmed)
        {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

async fn library_preferred_metadata_language(db: &DatabaseConnection) -> String {
    crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN").await
}

async fn overview_language_for_item(db: &DatabaseConnection, item_id: &str) -> String {
    let library_language = library_preferred_metadata_language(db).await;
    if language_prefers_chinese(&library_language) {
        library_language
    } else {
        preferred_metadata_language_for_item(db, item_id).await
    }
}

async fn preferred_metadata_language_for_item(db: &DatabaseConnection, item_id: &str) -> String {
    if let Err(error) = repair_stream_derived_metadata_language_chain(db, item_id).await {
        tracing::debug!("failed to repair metadata language for {item_id}: {error:#}");
    }
    let item_language = db
        .query_one_raw(crate::db::helpers::pg_statement(
            r#"SELECT COALESCE(
                       NULLIF(item.preferred_metadata_language, ''),
                       NULLIF(parent.preferred_metadata_language, ''),
                       NULLIF(grandparent.preferred_metadata_language, '')
                   ) AS language
               FROM media_items item
               LEFT JOIN media_items parent ON parent.id = item.parent_id
               LEFT JOIN media_items grandparent ON grandparent.id = parent.parent_id
               WHERE item.id = ?"#,
            vec![item_id.into()],
        ))
        .await
        .ok()
        .flatten()
        .and_then(|row| row.get_opt_str("language").ok().flatten())
        .and_then(|language| usable_stored_metadata_language(Some(language)));

    match item_language {
        Some(language) => language,
        None => library_preferred_metadata_language(db).await,
    }
}

pub(crate) async fn repair_stream_derived_metadata_languages(
    db: &DatabaseConnection,
) -> anyhow::Result<usize> {
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT id
               FROM media_items
               WHERE preferred_metadata_language IS NOT NULL
                 AND btrim(preferred_metadata_language) <> ''"#,
            vec![],
        ))
        .await?;
    let mut repaired = 0usize;
    for row in rows {
        let Ok(item_id) = row.get_str("id") else {
            continue;
        };
        if repair_stream_derived_metadata_language(db, &item_id).await? {
            repaired += 1;
        }
    }
    if repaired > 0 {
        tracing::info!("cleared {repaired} stream-derived metadata language value(s)");
    }
    Ok(repaired)
}

pub(crate) async fn repair_stream_derived_metadata_language(
    db: &DatabaseConnection,
    item_id: &str,
) -> anyhow::Result<bool> {
    let Some(item) = MediaItems::find_by_id(item_id.to_string()).one(db).await? else {
        return Ok(false);
    };
    let Some(stored) = item
        .preferred_metadata_language
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(false);
    };
    if !crate::library::metadata::language_looks_like_stream_code(stored) {
        return Ok(false);
    }

    let parsed = crate::library::metadata::parse_sidecar_metadata_for_item(
        Path::new(&item.path),
        &item.item_type,
    )
    .await;
    if parsed
        .preferred_metadata_language
        .as_deref()
        .is_some_and(|language| language.eq_ignore_ascii_case(stored))
    {
        return Ok(false);
    }

    let mut active: media_items::ActiveModel = item.into();
    active.preferred_metadata_language = Set(None);
    active.updated_at = Set(now_unix());
    active.update(db).await?;
    Ok(true)
}

async fn repair_stream_derived_metadata_language_chain(
    db: &DatabaseConnection,
    item_id: &str,
) -> anyhow::Result<()> {
    let mut current_id = Some(item_id.to_string());
    for _ in 0..3 {
        let Some(id) = current_id.take() else {
            break;
        };
        repair_stream_derived_metadata_language(db, &id).await?;
        current_id = MediaItems::find_by_id(id)
            .one(db)
            .await?
            .map(|item| item.parent_id)
            .filter(|parent_id| !parent_id.trim().is_empty());
    }
    Ok(())
}

async fn preferred_metadata_country_code_for_item(
    db: &DatabaseConnection,
    item_id: &str,
) -> String {
    let item_country = db
        .query_one_raw(crate::db::helpers::pg_statement(
            r#"SELECT COALESCE(
                       NULLIF(item.preferred_metadata_country_code, ''),
                       NULLIF(parent.preferred_metadata_country_code, ''),
                       NULLIF(grandparent.preferred_metadata_country_code, '')
                   ) AS country_code
               FROM media_items item
               LEFT JOIN media_items parent ON parent.id = item.parent_id
               LEFT JOIN media_items grandparent ON grandparent.id = parent.parent_id
               WHERE item.id = ?"#,
            vec![item_id.into()],
        ))
        .await
        .ok()
        .flatten()
        .and_then(|row| row.get_opt_str("country_code").ok().flatten())
        .filter(|country| !country.trim().is_empty());

    match item_country {
        Some(country) => country,
        None => {
            crate::db::settings::get_non_empty_or_default(db, "MetadataCountryCode", "CN").await
        }
    }
}

async fn fetch_tmdb_display_name(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    tmdb_id: &str,
    item_type: &str,
) -> anyhow::Result<Option<String>> {
    let (endpoint, name_key) = match item_type {
        "Series" => (format!("tv/{tmdb_id}"), "name"),
        "Movie" => (format!("movie/{tmdb_id}"), "title"),
        _ => return Ok(None),
    };
    let response = client
        .get(tmdb::api_url(tmdb_base_url, &endpoint))
        .query(&[("api_key", api_key), ("language", "zh-CN")])
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    Ok(response
        .get(name_key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string))
}

async fn app_setting_is_true(db: &DatabaseConnection, key: &str) -> anyhow::Result<bool> {
    crate::db::settings::is_true(db, key).await
}

async fn set_app_setting(db: &DatabaseConnection, key: &str, value: &str) -> anyhow::Result<()> {
    crate::db::settings::set(db, key, value).await
}

async fn mark_tmdb_metadata_current(db: &DatabaseConnection, item_id: &str) -> anyhow::Result<()> {
    let item = MediaItems::find_by_id(item_id.to_string())
        .one(db)
        .await?
        .with_context(|| {
            format!("cannot mark missing media item {item_id} TMDb metadata current")
        })?;
    if item.tmdb_metadata_version == TMDB_METADATA_VERSION {
        return Ok(());
    }
    let mut active: media_items::ActiveModel = item.into();
    active.tmdb_metadata_version = Set(TMDB_METADATA_VERSION);
    active.updated_at = Set(now_unix());
    active.update(db).await?;
    Ok(())
}

/// Parse a folder name into (title, optional year) by cleaning provider tags
/// e.g. "X战警 (2000) {tmdb-36657}" → ("X战警", Some(2000))
pub(crate) fn parse_lookup_title_year(path: &Path) -> Option<(String, Option<i64>)> {
    let name = if path.is_file()
        || crate::strm::is_strm_path(path)
        || crate::library::classify::classify_media_path(path, "movies").is_some()
    {
        path.file_stem()?.to_str()?
    } else {
        path.file_name()?.to_str()?
    };
    let cleaned = clean_provider_tags(name);
    let year = lookup_year_regex()
        .captures_iter(name)
        .find(|captures| {
            let Some(year) = captures.name("year") else {
                return false;
            };
            !video_dimension_regex().find_iter(name).any(|dimension| {
                dimension.start() <= year.start() && year.start() < dimension.end()
            })
        })
        .and_then(|captures| captures.name("year"))
        .and_then(|year| year.as_str().parse::<i64>().ok());
    let fallback_title = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let naming_path = std::path::PathBuf::from(format!("{name}.mkv"));
    let parsed_title = clean_provider_tags(
        &crate::library::naming::parse_media_name(&naming_path, "movies").title,
    );
    let title = if parsed_title.is_empty() {
        fallback_title
    } else {
        parsed_title
    };
    let title = strip_trailing_media_format_hint(&title);
    if title.is_empty() {
        return None;
    }
    Some((title, year))
}

fn strip_trailing_media_format_hint(title: &str) -> String {
    let title = title.trim_end();
    for format in ["mp4", "mkv"] {
        for (open, close) in [('(', ')'), ('（', '）')] {
            let Some(start) = title.rfind(open) else {
                continue;
            };
            if !title.ends_with(close) {
                continue;
            }
            let value_start = start + open.len_utf8();
            let value_end = title.len() - close.len_utf8();
            if title
                .get(value_start..value_end)
                .is_some_and(|value| value.eq_ignore_ascii_case(format))
            {
                return title[..start]
                    .trim_end_matches(|ch| ch == ' ' || ch == '.')
                    .to_string();
            }
        }
    }
    title.to_string()
}

fn lookup_year_regex() -> &'static regex::Regex {
    static REGEX: OnceLock<regex::Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:^|[^0-9xX])(?P<year>18[89][0-9]|19[0-9]{2}|20[0-9]{2}|2100)(?:[^0-9xX]|$)",
        )
        .expect("lookup year regex must compile")
    })
}

fn video_dimension_regex() -> &'static regex::Regex {
    static REGEX: OnceLock<regex::Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex::Regex::new(r"(?i)\b[0-9]{3,5}\s*[x×]\s*[0-9]{3,5}\b")
            .expect("video dimension regex must compile")
    })
}

pub(crate) fn metadata_field_locked(item: &media_items::Model, field: &str) -> bool {
    metadata_field_locked_storage(item.locked_fields.as_deref(), field)
}

fn metadata_field_locked_storage(value: Option<&str>, field: &str) -> bool {
    value
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .is_some_and(|fields| {
            fields
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(field))
        })
}

fn merge_metadata_string_list(
    existing: Option<&str>,
    incoming: &[String],
    replace: bool,
) -> Option<String> {
    let mut values = if replace {
        Vec::new()
    } else {
        existing
            .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
            .unwrap_or_default()
    };
    for value in incoming.iter().map(|value| value.trim()) {
        if value.is_empty()
            || values
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(value))
        {
            continue;
        }
        values.push(value.to_string());
    }
    if values.is_empty() {
        None
    } else {
        serde_json::to_string(&values).ok()
    }
}

fn merge_remote_trailers(
    existing: Option<&str>,
    incoming: &[serde_json::Value],
    replace: bool,
) -> Option<String> {
    let mut values = if replace {
        Vec::new()
    } else {
        existing
            .and_then(|value| serde_json::from_str::<Vec<serde_json::Value>>(value).ok())
            .unwrap_or_default()
    };
    for trailer in incoming {
        let Some(url) = trailer
            .get("Url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        if values.iter().any(|existing| {
            existing
                .get("Url")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|existing| existing.eq_ignore_ascii_case(url))
        }) {
            continue;
        }
        values.push(trailer.clone());
    }
    (!values.is_empty())
        .then(|| serde_json::to_string(&values).ok())
        .flatten()
}

async fn upsert_tmdb_people(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    item_id: &str,
    metadata_people: &[TmdbPersonData],
) -> anyhow::Result<()> {
    if metadata_people.is_empty() {
        return Ok(());
    }

    let mut seen_names = std::collections::HashSet::new();
    let unique_people = metadata_people
        .iter()
        .filter(|(name, _, _, _, _)| seen_names.insert(name.trim().to_ascii_lowercase()))
        .cloned()
        .collect::<Vec<_>>();
    let now = now_unix();
    People::insert_many(unique_people.iter().map(|(name, _, _, _, tmdb_person_id)| {
        people::ActiveModel {
            id: Set(crate::util::stable_text_id(&format!(
                "people:{}",
                name.trim().to_ascii_lowercase()
            ))),
            name: Set(name.clone()),
            tmdb_id: Set(tmdb_person_id.clone()),
            created_at: Set(now),
            ..Default::default()
        }
    }))
    .on_conflict(
        OnConflict::column(people::Column::Name)
            .update_column(people::Column::TmdbId)
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;

    let names = unique_people
        .iter()
        .map(|(name, _, _, _, _)| name.clone())
        .collect::<Vec<_>>();
    let person_ids = People::find()
        .filter(people::Column::Name.is_in(names))
        .all(db)
        .await?
        .into_iter()
        .map(|person| (person.name.to_ascii_lowercase(), person.id))
        .collect::<HashMap<_, _>>();

    let mut seen_links = std::collections::HashSet::new();
    let links = metadata_people
        .iter()
        .enumerate()
        .filter_map(|(sort_order, (name, role, person_type, _, _))| {
            let person_id = person_ids.get(&name.to_ascii_lowercase())?.clone();
            if !seen_links.insert((person_id.clone(), person_type.to_ascii_lowercase())) {
                return None;
            }
            Some(media_people::ActiveModel {
                item_id: Set(item_id.to_string()),
                person_id: Set(person_id),
                role: Set(Some(role.clone())),
                person_type: Set(person_type.clone()),
                sort_order: Set(i64::try_from(sort_order).unwrap_or(i64::MAX)),
            })
        })
        .collect::<Vec<_>>();
    if !links.is_empty() {
        MediaPeople::insert_many(links)
            .on_conflict(
                OnConflict::columns([
                    media_people::Column::ItemId,
                    media_people::Column::PersonId,
                    media_people::Column::PersonType,
                ])
                .update_columns([media_people::Column::Role, media_people::Column::SortOrder])
                .to_owned(),
            )
            .exec_without_returning(db)
            .await?;
    }

    let image_jobs = unique_people
        .into_iter()
        .filter_map(|(name, _, _, image_url, _)| {
            Some((
                person_ids.get(&name.to_ascii_lowercase())?.clone(),
                name,
                image_url?,
            ))
        })
        .collect::<Vec<_>>();
    futures_util::stream::iter(image_jobs)
        .map(|(person_id, name, image_url)| async move {
            if let Err(error) =
                download_and_save_tmdb_image(db, client, &person_id, &image_url, "Primary").await
            {
                tracing::warn!("failed to download person image for {name}: {error:#}");
            }
        })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    Ok(())
}

async fn upsert_remote_provider_id(
    db: &DatabaseConnection,
    item_id: &str,
    provider: &str,
    provider_item_id: Option<String>,
    preserve_existing_metadata: bool,
) -> anyhow::Result<()> {
    let Some(provider_item_id) = provider_item_id.filter(|value| !value.trim().is_empty()) else {
        return Ok(());
    };
    if preserve_existing_metadata
        && ProviderIds::find()
            .filter(provider_ids::Column::ItemId.eq(item_id))
            .filter(provider_ids::Column::Provider.eq(provider))
            .one(db)
            .await?
            .is_some()
    {
        return Ok(());
    }
    crate::db::provider_ids::upsert(db, item_id, provider, &provider_item_id).await
}

/// Search TMDb by name+year and return the first match's TMDb ID
async fn lookup_tmdb_id_by_name(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    name: &str,
    year: Option<i64>,
    is_tv: bool,
    language: &str,
    llm_config: Option<&TmdbLlmConfig>,
) -> anyhow::Result<Option<String>> {
    let url = tmdb::api_url(
        tmdb_base_url,
        if is_tv { "search/tv" } else { "search/movie" },
    );
    let year_param = year.map(|value| value.to_string());
    let year_key = if is_tv { "first_air_date_year" } else { "year" };
    let mut results = Vec::new();
    for query in tmdb_search_query_variants(name) {
        // When a bilingual filename falls back to an ASCII/Latin title, ask
        // TMDb for an English response as well. Otherwise a zh-CN response can
        // contain only the localized title, leaving no shared tokens with the
        // Latin part of the original folder name.
        let query_language = if query != name && query.is_ascii() {
            "en-US"
        } else {
            language
        };
        let mut request = client.get(&url).query(&[
            ("api_key", api_key),
            ("query", query.as_str()),
            ("language", query_language),
        ]);
        if let Some(year_param) = year_param.as_deref() {
            request = request.query(&[(year_key, year_param)]);
        }
        let response = request
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        let Some(query_results) = response.get("results").and_then(|v| v.as_array()) else {
            continue;
        };
        if query_results.is_empty() {
            continue;
        }
        if query != name {
            tracing::debug!(
                "TMDb name search fell back from '{name}' to the shorter query '{query}'"
            );
        }
        results.extend(query_results.iter().cloned());
        break;
    }
    if results.is_empty() {
        return Ok(None);
    }

    // TMDb's result order is popularity-oriented, not filename-oriented. Taking
    // results[0] is therefore unsafe for localized titles, remakes, specials and
    // similarly named entries. Score the title and year first, and reject weak
    // candidates instead of silently storing a wrong provider id.
    let mut candidates = results
        .iter()
        .filter_map(|result| {
            let id = result.get("id").and_then(serde_json::Value::as_i64)?;
            let candidate_title = result
                .get(if is_tv { "name" } else { "title" })
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let original_title = result
                .get(if is_tv {
                    "original_name"
                } else {
                    "original_title"
                })
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let candidate_year = result
                .get(if is_tv {
                    "first_air_date"
                } else {
                    "release_date"
                })
                .and_then(serde_json::Value::as_str)
                .and_then(|date| date.get(..4))
                .and_then(|year| year.parse::<i64>().ok());
            let title_score = tmdb_title_match_score(name, candidate_title)
                .max(tmdb_title_match_score(name, original_title));
            let score = tmdb_candidate_score(title_score, year, candidate_year);
            (title_score > 0).then_some(TmdbSearchCandidate {
                id,
                title: candidate_title.to_string(),
                original_title: original_title.to_string(),
                title_score,
                score,
                candidate_year,
            })
        })
        .collect::<Vec<_>>();

    candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.title_score.cmp(&left.title_score))
            .then_with(|| right.candidate_year.cmp(&left.candidate_year))
            .then_with(|| left.id.cmp(&right.id))
    });

    let Some(best) = candidates.first() else {
        return Ok(None);
    };
    let close_second = candidates
        .get(1)
        .is_some_and(|second| best.score - second.score < 12);
    if llm_config.is_some_and(TmdbLlmConfig::configured)
        && (best.title_score < 100 || close_second)
        && let Some(id) = llm_select_tmdb_candidate(
            client,
            llm_config.expect("checked above"),
            name,
            year,
            is_tv,
            &candidates,
        )
        .await
    {
        tracing::info!(
            "TMDb LLM disambiguation selected tmdb-{id} for '{name}' (top_score={}, close_second={close_second})",
            best.score
        );
        return Ok(Some(id.to_string()));
    }
    // A weak title match is more dangerous than an unmatched item. In
    // particular, do not turn a generic folder into a popular unrelated title.
    if best.title_score < 55 || best.score < 45 {
        tracing::info!(
            "TMDb name search rejected low-confidence candidate for '{name}' (title_score={}, score={}, requested_year={year:?}, candidate_year={:?})",
            best.title_score,
            best.score,
            best.candidate_year
        );
        return Ok(None);
    }
    tracing::debug!(
        "TMDb name search selected tmdb-{} for '{name}' (title_score={}, score={}, requested_year={year:?}, candidate_year={:?})",
        best.id,
        best.title_score,
        best.score,
        best.candidate_year
    );
    Ok(Some(best.id.to_string()))
}

/// Return conservative fallback queries for noisy or bilingual folder names.
///
/// TMDb can return no results for a filename-style title such as
/// `Clevatess II-魔兽之王与虚假的勇者传承`, while the actual searchable title
/// is simply `Clevatess`. Keep the full title first, then try the parts before
/// common subtitle separators and meaningful Latin tokens. The caller still
/// scores the returned candidates against the original title and year, so this
/// only broadens discovery; it does not weaken the confidence check.
fn tmdb_search_query_variants(name: &str) -> Vec<String> {
    let mut variants = Vec::new();
    let mut push_unique = |value: &str| {
        let value = value.trim();
        if value.chars().count() >= 3
            && !variants
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(value))
        {
            variants.push(value.to_string());
        }
    };

    push_unique(name);
    for segment in name.split(['-', '–', '—', ':', '：', '/', '|']) {
        push_unique(segment);
        for token in segment.split_whitespace() {
            let latin_len = token
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .count();
            if latin_len >= 4 && token.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                push_unique(token);
            }
        }
    }
    variants
}

/// Retry a failed name lookup after asking the configured LLM to remove
/// release-group/codec/subtitle noise from the filename. The normalized title
/// is still sent through the normal TMDb search and confidence checks.
async fn lookup_tmdb_id_by_name_with_llm_cleanup(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    raw_name: &str,
    year: Option<i64>,
    is_tv: bool,
    language: &str,
    llm_config: Option<&TmdbLlmConfig>,
) -> anyhow::Result<Option<String>> {
    let initial = lookup_tmdb_id_by_name(
        client,
        api_key,
        tmdb_base_url,
        raw_name,
        year,
        is_tv,
        language,
        llm_config,
    )
    .await?;
    if initial.is_some() || !llm_config.is_some_and(TmdbLlmConfig::configured) {
        return Ok(initial);
    }

    let Some((normalized_name, normalized_year)) = llm_normalize_tmdb_lookup_name(
        client,
        llm_config.expect("checked above"),
        raw_name,
        year,
        is_tv,
    )
    .await
    else {
        return Ok(None);
    };
    if normalized_name.eq_ignore_ascii_case(raw_name.trim()) {
        return Ok(None);
    }
    let search_year = normalized_year.or(year);
    tracing::info!("TMDb LLM filename cleanup normalized {raw_name:?} -> {normalized_name:?}");
    lookup_tmdb_id_by_name(
        client,
        api_key,
        tmdb_base_url,
        &normalized_name,
        search_year,
        is_tv,
        language,
        llm_config,
    )
    .await
}

#[derive(Clone, Debug)]
struct TmdbSearchCandidate {
    id: i64,
    title: String,
    original_title: String,
    title_score: i64,
    score: i64,
    candidate_year: Option<i64>,
}

async fn llm_select_tmdb_candidate(
    client: &reqwest::Client,
    config: &TmdbLlmConfig,
    name: &str,
    year: Option<i64>,
    is_tv: bool,
    candidates: &[TmdbSearchCandidate],
) -> Option<i64> {
    let endpoint = llm_chat_completions_url(&config.base_url)?;
    let candidate_payload = candidates
        .iter()
        .take(8)
        .map(|candidate| {
            serde_json::json!({
                "tmdb_id": candidate.id,
                "title": candidate.title,
                "original_title": candidate.original_title,
                "year": candidate.candidate_year,
                "heuristic_score": candidate.score,
            })
        })
        .collect::<Vec<_>>();
    let media_type = if is_tv { "tv series" } else { "movie" };
    let candidate_json = serde_json::to_string(&candidate_payload).ok()?;
    let messages = serde_json::json!([
        {
            "role": "system",
            "content": "You are a conservative TMDB metadata disambiguator. Choose only a tmdb_id from the supplied candidates. Never invent an id. Return JSON only: {\"tmdb_id\": number|null, \"confidence\": \"high\"|\"medium\"|\"low\", \"reason\": \"short\"}. Return null when the title/year is ambiguous."
        },
        {
            "role": "user",
            "content": format!("media_type={media_type}; title={name:?}; year={year:?}; candidates={candidate_json}")
        }
    ]);
    let llm_client = llm_http_client(client, config);
    let response = llm_client
        .post(endpoint)
        .bearer_auth(&config.api_key)
        .timeout(std::time::Duration::from_secs(20))
        .json(&serde_json::json!({
            "model": config.model,
            "messages": messages,
            "temperature": 0,
            "max_tokens": 160,
        }))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    let content = response
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_str)?;
    let json_start = content.find('{')?;
    let json_end = content.rfind('}')?;
    let parsed = serde_json::from_str::<serde_json::Value>(&content[json_start..=json_end]).ok()?;
    let confidence = parsed
        .get("confidence")
        .and_then(serde_json::Value::as_str)?;
    if confidence.eq_ignore_ascii_case("low") {
        return None;
    }
    let selected = parsed.get("tmdb_id").and_then(serde_json::Value::as_i64)?;
    candidates
        .iter()
        .any(|candidate| candidate.id == selected)
        .then_some(selected)
}

async fn llm_normalize_tmdb_lookup_name(
    client: &reqwest::Client,
    config: &TmdbLlmConfig,
    raw_name: &str,
    year: Option<i64>,
    is_tv: bool,
) -> Option<(String, Option<i64>)> {
    let endpoint = llm_chat_completions_url(&config.base_url)?;
    let media_type = if is_tv { "TV series" } else { "movie" };
    let prompt =
        format!("media_type={media_type}; raw_filename={raw_name:?}; detected_year={year:?}");
    let messages = serde_json::json!([
        {
            "role": "system",
            "content": "Extract a clean official title for TMDB search from a noisy media filename. Remove release groups, codecs, resolution, subtitles, source/edition words, season ranges, and file noise. Keep the original language title when present; do not translate or invent a title. Return JSON only: {\"title\": string|null, \"year\": number|null}. Return null when the title cannot be determined."
        },
        {
            "role": "user",
            "content": prompt
        }
    ]);
    let llm_client = llm_http_client(client, config);
    let response = llm_client
        .post(endpoint)
        .bearer_auth(&config.api_key)
        .timeout(std::time::Duration::from_secs(20))
        .json(&serde_json::json!({
            "model": config.model,
            "messages": messages,
            "temperature": 0,
            "max_tokens": 120,
        }))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    let content = response
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_str)?;
    let json_start = content.find('{')?;
    let json_end = content.rfind('}')?;
    let parsed = serde_json::from_str::<serde_json::Value>(&content[json_start..=json_end]).ok()?;
    let title = parsed
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty() && title.len() <= 160)
        .map(ToString::to_string)?;
    let normalized_year = parsed
        .get("year")
        .and_then(serde_json::Value::as_i64)
        .filter(|year| (1880..=2100).contains(year));
    Some((title, normalized_year))
}

fn llm_chat_completions_url(base_url: &str) -> Option<String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() || base.contains('\n') || base.contains('\r') {
        return None;
    }
    Some(if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    })
}

fn tmdb_candidate_score(
    title_score: i64,
    requested_year: Option<i64>,
    candidate_year: Option<i64>,
) -> i64 {
    let year_score = match (requested_year, candidate_year) {
        (Some(requested), Some(candidate)) if requested == candidate => 35,
        (Some(requested), Some(candidate)) if (requested - candidate).abs() == 1 => 12,
        (Some(requested), Some(candidate)) if (requested - candidate).abs() >= 4 => -30,
        (Some(_), None) => -4,
        _ => 0,
    };
    title_score + year_score
}

fn tmdb_title_match_score(query: &str, candidate: &str) -> i64 {
    let query = normalize_tmdb_match_title(query);
    let candidate = normalize_tmdb_match_title(candidate);
    if query.is_empty() || candidate.is_empty() {
        return 0;
    }
    if query == candidate {
        return 100;
    }

    let query_compact = query.replace(' ', "");
    let candidate_compact = candidate.replace(' ', "");
    if query_compact == candidate_compact {
        return 96;
    }
    if query_compact.len() >= 3
        && (candidate_compact.contains(&query_compact)
            || query_compact.contains(&candidate_compact))
    {
        return 72;
    }

    let query_tokens = query
        .split_whitespace()
        .collect::<std::collections::HashSet<_>>();
    let candidate_tokens = candidate
        .split_whitespace()
        .collect::<std::collections::HashSet<_>>();
    if query_tokens.is_empty() || candidate_tokens.is_empty() {
        return 0;
    }
    let overlap = query_tokens.intersection(&candidate_tokens).count();
    let denominator = query_tokens.len().max(candidate_tokens.len());
    if overlap > 0 && overlap * 2 >= denominator {
        55
    } else {
        0
    }
}

fn normalize_tmdb_match_title(value: &str) -> String {
    clean_provider_tags(value)
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == ' ' {
                ch.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fill in missing TMDb metadata for existing Movie/Series items by searching by name
pub async fn fill_missing_tmdb(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("missing TMDb backfill skipped: no TMDb API key configured");
        return Ok(0);
    }

    let rows = db.query_all_raw(crate::db::helpers::pg_statement(
        r#"SELECT mi.id, mi.title, mi.path, mi.item_type FROM media_items mi WHERE mi.item_type IN ('Movie', 'Series') AND mi.lock_data = 0 AND NOT EXISTS (SELECT 1 FROM provider_ids p WHERE p.item_id = mi.id AND p.provider = 'Tmdb')"#,
        vec![],
    )).await?;

    if rows.is_empty() {
        return Ok(0);
    }

    let total = rows.len();
    tracing::info!("fill_missing_tmdb: {total} items need name-based TMDb lookup");
    let llm_config = load_tmdb_llm_config(db).await;

    let mut count = 0usize;

    for row in &rows {
        let Ok(item_id) = row.get_str("id") else {
            continue;
        };
        let title: String = row.get_str("title").unwrap_or_default();
        let item_type: String = row.get_str("item_type").unwrap_or_default();
        let path_str: String = row.get_str("path").unwrap_or_default();
        let is_tv = item_type == "Series";

        // Try to parse name from path first, fall back to title
        let (name, year) =
            parse_lookup_title_year(Path::new(&path_str)).unwrap_or_else(|| (title.clone(), None));
        if should_skip_name_based_tmdb_lookup(&name) {
            tracing::debug!("fill_missing_tmdb: skipped generic folder name '{name}'");
            continue;
        }

        let metadata_language = preferred_metadata_language_for_item(db, &item_id).await;
        match lookup_tmdb_id_by_name_with_llm_cleanup(
            client,
            api_key,
            tmdb_base_url,
            &name,
            year,
            is_tv,
            &metadata_language,
            Some(&llm_config),
        )
        .await
        {
            Ok(Some(tmdb_id)) => {
                let _ = crate::db::provider_ids::upsert(db, &item_id, "Tmdb", &tmdb_id).await;
                tracing::info!("fill_missing_tmdb: matched '{name}' → tmdb-{tmdb_id}");

                // Now fetch full metadata
                let _ = fetch_and_apply_tmdb_metadata(
                    db,
                    &item_id,
                    &item_type,
                    Path::new(&path_str),
                    api_key,
                    client,
                    tmdb_base_url,
                    MetadataRefreshPolicy::automatic(false),
                )
                .await;
                count += 1;
            }
            Ok(None) => {
                tracing::warn!("fill_missing_tmdb: no match for '{name}' (type: {item_type})");
            }
            Err(e) => {
                tracing::warn!(
                    "fill_missing_tmdb: search failed for '{name}': {}",
                    redact_tmdb_error(&e)
                );
            }
        }
    }

    tracing::info!("fill_missing_tmdb: filled {count}/{total} items");
    Ok(count)
}

/// Audit existing Movie/Series matches against their path names and repair
/// high-confidence mismatches. The LLM is only allowed to choose from TMDb's
/// returned candidates; it never receives permission to invent provider IDs.
///
/// This is deliberately a one-time startup pass. Set
/// `JELLYFIN_RS_TMDB_LLM_AUDIT_FORCE=true` to run it again after changing
/// naming or metadata-provider configuration.
pub async fn audit_existing_tmdb(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("TMDb LLM audit skipped: no TMDb API key configured");
        return Ok(0);
    }
    let llm_config = load_tmdb_llm_config(db).await;
    if !llm_config.configured() {
        tracing::info!("TMDb LLM audit skipped: LLM is not configured");
        return Ok(0);
    }

    let audit_lock = TMDB_LLM_AUDIT_LOCK.get_or_init(|| Mutex::new(()));
    let _audit_guard = audit_lock.lock().await;
    if !env_flag("JELLYFIN_RS_TMDB_LLM_AUDIT_FORCE")
        && app_setting_is_true(db, TMDB_LLM_AUDIT_KEY).await?
    {
        return Ok(0);
    }
    crate::db::settings::set(db, TMDB_LLM_AUDIT_STATUS_KEY, "running").await?;

    let limit = std::env::var("JELLYFIN_RS_TMDB_LLM_AUDIT_LIMIT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(500);
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT mi.id, mi.title, mi.path, mi.item_type, mi.locked_fields,
                      mi.tmdb_metadata_version,
                      p.provider_item_id AS tmdb_id,
                      CASE WHEN EXISTS (
                          SELECT 1 FROM image_assets ia
                          WHERE ia.item_id = mi.id AND ia.image_type = 'Primary'
                      ) THEN 1 ELSE 0 END AS has_primary_image
               FROM media_items mi
               LEFT JOIN provider_ids p
                 ON p.item_id = mi.id AND p.provider = 'Tmdb'
               WHERE mi.item_type IN ('Movie', 'Series')
                 AND mi.lock_data = 0
               ORDER BY mi.path
               LIMIT ?"#,
            vec![i64::try_from(limit).unwrap_or(i64::MAX).into()],
        ))
        .await?;

    if rows.is_empty() {
        set_app_setting(db, TMDB_LLM_AUDIT_KEY, "true").await?;
        crate::db::settings::set(db, TMDB_LLM_AUDIT_STATUS_KEY, "completed").await?;
        return Ok(0);
    }

    let total = rows.len();
    tracing::info!(
        "audit_existing_tmdb: checking {total} Movie/Series item(s) (llm_configured={})",
        llm_config.configured()
    );
    let mut repaired = 0usize;
    let mut failed = 0usize;

    for row in &rows {
        let Ok(item_id) = row.get_str("id") else {
            continue;
        };
        let item_type = row.get_str("item_type").unwrap_or_default();
        let title = row.get_str("title").unwrap_or_default();
        let path_str = row.get_str("path").unwrap_or_default();
        let locked_fields = row.get_opt_str("locked_fields").ok().flatten();
        if metadata_field_locked_storage(locked_fields.as_deref(), "Name")
            || metadata_field_locked_storage(locked_fields.as_deref(), "ProviderIds")
        {
            tracing::debug!("audit_existing_tmdb: skipped locked item {item_id} ({title})");
            continue;
        }

        let (name, year) = match parse_lookup_title_year(Path::new(&path_str)) {
            Some((name, year)) if !should_skip_name_based_tmdb_lookup(&name) => (name, year),
            _ if !should_skip_name_based_tmdb_lookup(&title) => (title.clone(), None),
            _ => continue,
        };
        let metadata_language = preferred_metadata_language_for_item(db, &item_id).await;
        let is_tv = item_type == "Series";
        let candidate = match lookup_tmdb_id_by_name_with_llm_cleanup(
            client,
            api_key,
            tmdb_base_url,
            &name,
            year,
            is_tv,
            &metadata_language,
            Some(&llm_config),
        )
        .await
        {
            Ok(candidate) => candidate,
            Err(error) => {
                failed += 1;
                tracing::warn!(
                    "audit_existing_tmdb: search failed for '{name}': {}",
                    redact_tmdb_error(&error)
                );
                continue;
            }
        };
        let Some(candidate_id) = candidate else {
            continue;
        };
        let current_id = row.get_opt_str("tmdb_id").ok().flatten();
        let metadata_version = row.get_opt_i64("tmdb_metadata_version").ok().flatten();
        let has_primary_image = row.get_bool_from_i64("has_primary_image").unwrap_or(false);
        let changed_id = current_id.as_deref() != Some(candidate_id.as_str());
        let needs_metadata = changed_id
            || !has_primary_image
            || metadata_version.unwrap_or(0) < TMDB_METADATA_VERSION;
        if !needs_metadata {
            continue;
        }

        if let Err(error) =
            crate::db::provider_ids::upsert(db, &item_id, "Tmdb", &candidate_id).await
        {
            failed += 1;
            tracing::warn!(
                "audit_existing_tmdb: failed to store tmdb-{candidate_id} for {item_id}: {error:#}"
            );
            continue;
        }

        match fetch_and_apply_tmdb_metadata(
            db,
            &item_id,
            &item_type,
            Path::new(&path_str),
            api_key,
            client,
            tmdb_base_url,
            MetadataRefreshPolicy::automatic(false),
        )
        .await
        {
            Ok(()) => {
                repaired += 1;
                tracing::info!(
                    "audit_existing_tmdb: {} '{}' -> tmdb-{candidate_id}{}",
                    if changed_id { "repaired" } else { "refreshed" },
                    name,
                    current_id
                        .as_deref()
                        .map(|id| format!(" (was tmdb-{id})"))
                        .unwrap_or_default()
                );
            }
            Err(error) => {
                failed += 1;
                tracing::warn!(
                    "audit_existing_tmdb: metadata refresh failed for '{name}' tmdb-{candidate_id}: {error:#}"
                );
            }
        }
    }

    if failed == 0 {
        set_app_setting(db, TMDB_LLM_AUDIT_KEY, "true").await?;
        crate::db::settings::set(db, TMDB_LLM_AUDIT_STATUS_KEY, "completed").await?;
    } else {
        crate::db::settings::set(db, TMDB_LLM_AUDIT_STATUS_KEY, "failed").await?;
        tracing::warn!("audit_existing_tmdb: {failed} item(s) failed; will retry on next startup");
    }
    tracing::info!("audit_existing_tmdb: repaired/refreshed {repaired}/{total} item(s)");
    Ok(repaired)
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// One-time backfill for libraries created before TMDb scraping updated item titles.
pub async fn refresh_existing_tmdb_titles(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("TMDb title backfill skipped: no TMDb API key configured");
        return Ok(0);
    }

    if app_setting_is_true(db, TMDB_TITLE_BACKFILL_KEY).await? {
        return Ok(0);
    }

    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT mi.id, mi.title, mi.item_type, mi.locked_fields, p.provider_item_id AS tmdb_id
               FROM media_items mi
               JOIN provider_ids p ON p.item_id = mi.id AND p.provider = 'Tmdb'
               WHERE mi.item_type IN ('Movie', 'Series') AND mi.lock_data = 0"#,
            vec![],
        ))
        .await?;

    let total = rows.len();
    if total == 0 {
        set_app_setting(db, TMDB_TITLE_BACKFILL_KEY, "true").await?;
        return Ok(0);
    }

    tracing::info!("refresh_existing_tmdb_titles: checking {total} TMDb item title(s)");
    let mut updated = 0usize;
    let mut failed = 0usize;
    for row in &rows {
        let item_id = match row.get_str("id") {
            Ok(value) => value,
            Err(_) => continue,
        };
        let current_title = row.get_str("title").unwrap_or_default();
        if metadata_field_locked_storage(
            row.get_opt_str("locked_fields").ok().flatten().as_deref(),
            "Name",
        ) {
            continue;
        }
        let item_type = row.get_str("item_type").unwrap_or_default();
        let tmdb_id = match row.get_str("tmdb_id") {
            Ok(value) => value,
            Err(_) => continue,
        };

        match fetch_tmdb_display_name(client, api_key, tmdb_base_url, &tmdb_id, &item_type).await {
            Ok(Some(title)) if title != current_title => {
                if let Some(item) = MediaItems::find_by_id(item_id.clone()).one(db).await? {
                    let mut active: media_items::ActiveModel = item.into();
                    active.title = Set(title);
                    active.updated_at = Set(now_unix());
                    active.update(db).await?;
                }
                updated += 1;
            }
            Ok(_) => {}
            Err(error) => {
                failed += 1;
                tracing::warn!(
                    "refresh_existing_tmdb_titles: failed for {item_id} tmdb-{tmdb_id}: {}",
                    redact_tmdb_error(&error)
                );
            }
        }
    }

    if failed == 0 {
        set_app_setting(db, TMDB_TITLE_BACKFILL_KEY, "true").await?;
    } else {
        tracing::warn!(
            "refresh_existing_tmdb_titles: {failed} title(s) failed; will retry on next startup"
        );
    }
    tracing::info!("refresh_existing_tmdb_titles: updated {updated}/{total} title(s)");
    Ok(updated)
}

/// Fetch TMDb metadata for a Series or Movie and store it in the database
pub async fn fetch_and_apply_tmdb_metadata(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    item_type: &str,
    path: &Path,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    policy: MetadataRefreshPolicy,
) -> anyhow::Result<()> {
    if !policy.refresh_metadata && !policy.refresh_images {
        return Ok(());
    }
    let preserve_existing_metadata = policy.preserves_metadata();
    let is_tv = item_type == "Series" || item_type == "Season" || item_type == "Episode";
    let llm_config = load_tmdb_llm_config(db).await;
    if let Err(error) = repair_stream_derived_metadata_language(db, item_id).await {
        tracing::warn!("failed to repair metadata language for {item_id}: {error:#}");
    }
    let metadata_language = preferred_metadata_language_for_item(db, item_id).await;
    let metadata_country_code = preferred_metadata_country_code_for_item(db, item_id).await;

    // Step 1: check for existing TMDb ID already stored (e.g. from NFO parsing)
    let mut tmdb_id = lookup_stored_tmdb_id(db, item_id)
        .await
        .ok()
        .flatten()
        .or_else(|| extract_tmdb_id(path));

    // Jellyfin resolves known external IDs through TMDb /find before falling
    // back to a name search. This avoids ambiguous localized/remake matches.
    if policy.refresh_metadata && tmdb_id.is_none() {
        match lookup_tmdb_id_by_stored_external_ids(
            db,
            item_id,
            client,
            api_key,
            tmdb_base_url,
            is_tv,
            &metadata_language,
        )
        .await
        {
            Ok(Some(id)) => {
                crate::db::provider_ids::upsert(db, item_id, "Tmdb", &id).await?;
                tmdb_id = Some(id);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    "TMDb external-id lookup failed for {item_type} {item_id}: {}",
                    redact_tmdb_error(&error)
                );
                return Ok(());
            }
        }
    }

    // Step 2: name-based search fallback — only for Movie and Series (Season names like "Season 1" are not searchable)
    if policy.refresh_metadata
        && tmdb_id.is_none()
        && (item_type == "Movie" || item_type == "Series")
    {
        if let Some((name, year)) = parse_lookup_title_year(path) {
            if should_skip_name_based_tmdb_lookup(&name) {
                tracing::debug!("TMDb name search skipped generic folder name '{name}'");
                return Ok(());
            }
            match lookup_tmdb_id_by_name_with_llm_cleanup(
                client,
                api_key,
                tmdb_base_url,
                &name,
                year,
                is_tv,
                &metadata_language,
                Some(&llm_config),
            )
            .await
            {
                Ok(Some(id)) => {
                    tmdb_id = Some(id);
                    // Store the found TMDb ID so next time we don't need to search
                    crate::db::provider_ids::upsert(db, item_id, "Tmdb", tmdb_id.as_ref().unwrap())
                        .await?;
                    tracing::info!(
                        "TMDb name search matched '{name}' → tmdb-{}",
                        tmdb_id.as_ref().unwrap()
                    );
                }
                Ok(None) => {
                    tracing::info!("TMDb name search found no results for '{name}'");
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(
                        "TMDb name search failed for '{name}': {}",
                        redact_tmdb_error(&e)
                    );
                    return Ok(());
                }
            }
        }
    }
    let Some(tmdb_id) = tmdb_id else {
        return Ok(());
    };
    if policy.refresh_metadata {
        crate::db::provider_ids::upsert(db, item_id, "Tmdb", &tmdb_id).await?;
    }
    let metadata = if is_tv {
        providers::tmdb_tv_details(
            client,
            api_key,
            &tmdb_id,
            tmdb_base_url,
            &metadata_language,
            &metadata_country_code,
        )
        .await
    } else {
        providers::tmdb_movie_details(
            client,
            api_key,
            &tmdb_id,
            tmdb_base_url,
            &metadata_language,
            &metadata_country_code,
        )
        .await
    };

    let metadata = match metadata {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                "TMDb API call failed for {tmdb_id} (type: {item_type}): {}",
                redact_tmdb_error(&e)
            );
            return Ok(());
        }
    };
    tracing::info!("TMDb metadata fetched for {item_type} {tmdb_id}");
    let title = metadata
        .get("Name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let overview_source = metadata
        .get("Overview")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|value| normalize_tmdb_overview(value, is_tv));
    let year = metadata.get("ProductionYear").and_then(|v| v.as_i64());
    let premiere_date = metadata
        .get("PremiereDate")
        .and_then(|v| v.as_str())
        .and_then(normalize_yyyy_mm_dd);
    let genres: Vec<String> = metadata
        .get("Genres")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let studios: Vec<String> = metadata
        .get("Studios")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let tags: Vec<String> = metadata
        .get("Tags")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let production_locations: Vec<String> = metadata
        .get("ProductionLocations")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let people: Vec<TmdbPersonData> = metadata
        .get("People")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    Some((
                        p.get("Name")?.as_str()?.to_string(),
                        p.get("Role")?.as_str()?.to_string(),
                        p.get("Type")?.as_str()?.to_string(),
                        p.get("ImageUrl").and_then(|v| {
                            v.as_str()
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        }),
                        p.get("ProviderIds")
                            .and_then(|ids| ids.get("Tmdb"))
                            .and_then(|id| id.as_str())
                            .filter(|id| !id.is_empty())
                            .map(ToString::to_string),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let people_with_images = people
        .iter()
        .filter(|(_, _, _, image, _)| image.is_some())
        .count();
    if people_with_images > 0 {
        tracing::info!(
            "Found {people_with_images} cast members with profile images for {item_type} {tmdb_id}"
        );
    }

    // Update media item
    let community_rating = metadata
        .get("CommunityRating")
        .and_then(|v| v.as_f64())
        .filter(|r| *r > 0.0);
    let official_rating = metadata
        .get("OfficialRating")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let runtime_ticks = metadata
        .get("RuntimeTicks")
        .and_then(|v| v.as_i64())
        .filter(|t| *t > 0);
    let original_title = metadata
        .get("OriginalTitle")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let tagline = metadata
        .get("Tagline")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let end_date = metadata
        .get("EndDate")
        .and_then(|value| value.as_str())
        .and_then(normalize_yyyy_mm_dd);
    let collection_name = metadata
        .get("CollectionName")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let original_language = metadata
        .get("OriginalLanguage")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let series_status = metadata
        .get("Status")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let home_page_url = metadata
        .get("HomePageUrl")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| value.starts_with("http://") || value.starts_with("https://"));
    let remote_trailers = metadata
        .get("RemoteTrailers")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut genres_locked = false;
    let mut studios_locked = false;
    let mut tags_locked = false;
    let mut cast_locked = false;
    if policy.refresh_metadata
        && let Some(item) = MediaItems::find_by_id(item_id.to_string()).one(db).await?
    {
        genres_locked = metadata_field_locked(&item, "Genres");
        studios_locked = metadata_field_locked(&item, "Studios");
        tags_locked = metadata_field_locked(&item, "Tags");
        let production_locations_locked = metadata_field_locked(&item, "ProductionLocations");
        cast_locked = metadata_field_locked(&item, "Cast");
        let mut active: media_items::ActiveModel = item.clone().into();
        if !metadata_field_locked(&item, "Name")
            && (!preserve_existing_metadata || item.title.trim().is_empty())
            && let Some(title) = title
        {
            active.title = Set(title.to_string());
        }
        if !metadata_field_locked(&item, "Overview") {
            let overview_language = overview_language_for_item(db, item_id).await;
            if should_keep_existing_chinese_overview(
                item.overview.as_deref(),
                &overview_language,
                policy,
            ) {
                // Keep the stored Simplified Chinese overview and skip translation.
            } else if let Some(source) = overview_source.as_deref()
                && (!preserve_existing_metadata
                    || item.overview.is_none()
                    || overview_needs_chinese_backfill(
                        item.overview.as_deref(),
                        &overview_language,
                    ))
                && let Some(localized) =
                    localized_overview_for_storage(db, client, source, &overview_language).await
            {
                active.overview = Set(Some(localized));
            }
        }
        if !preserve_existing_metadata || item.production_year.is_none() {
            active.production_year = Set(year);
        }
        if !preserve_existing_metadata || item.premiere_date.is_none() {
            active.premiere_date = Set(premiere_date.clone());
        }
        if !preserve_existing_metadata || item.community_rating.is_none() {
            active.community_rating = Set(community_rating);
        }
        if !preserve_existing_metadata || item.original_title.is_none() {
            active.original_title = Set(original_title.map(ToString::to_string));
        }
        if !preserve_existing_metadata || item.tagline.is_none() {
            active.tagline = Set(tagline.map(ToString::to_string));
        }
        if !preserve_existing_metadata || item.end_date.is_none() {
            active.end_date = Set(end_date);
        }
        if !preserve_existing_metadata || item.collection_name.is_none() {
            active.collection_name = Set(collection_name.map(ToString::to_string));
        }
        if !metadata_field_locked(&item, "OriginalLanguage")
            && (!preserve_existing_metadata || item.original_language.is_none())
        {
            active.original_language = Set(original_language.map(ToString::to_string));
        }
        if item_type == "Series" && (!preserve_existing_metadata || item.series_status.is_none()) {
            active.series_status = Set(series_status.map(ToString::to_string));
        }
        if !preserve_existing_metadata || item.home_page_url.is_none() {
            active.home_page_url = Set(home_page_url.map(ToString::to_string));
        }
        active.remote_trailers = Set(merge_remote_trailers(
            item.remote_trailers.as_deref(),
            &remote_trailers,
            !preserve_existing_metadata,
        ));
        if !production_locations_locked {
            active.production_locations = Set(merge_metadata_string_list(
                item.production_locations.as_deref(),
                &production_locations,
                !preserve_existing_metadata,
            ));
        }
        if !metadata_field_locked(&item, "OfficialRating")
            && (!preserve_existing_metadata || item.official_rating.is_none())
        {
            active.official_rating = Set(official_rating.map(ToString::to_string));
        }
        if item_type == "Series"
            && !metadata_field_locked(&item, "Runtime")
            && (!preserve_existing_metadata || item.runtime_ticks.is_none())
        {
            active.runtime_ticks = Set(runtime_ticks);
        }
        active.updated_at = Set(now_unix());
        active.update(db).await?;
    }

    // Store provider IDs
    if policy.refresh_metadata
        && let Some(remote_provider_ids) = metadata.get("ProviderIds")
    {
        if let Some(obj) = remote_provider_ids.as_object() {
            let existing_providers = if preserve_existing_metadata {
                ProviderIds::find()
                    .filter(provider_ids::Column::ItemId.eq(item_id))
                    .all(db)
                    .await?
                    .into_iter()
                    .map(|provider_id| provider_id.provider.to_ascii_lowercase())
                    .collect::<std::collections::HashSet<_>>()
            } else {
                std::collections::HashSet::new()
            };
            for (provider, id) in obj {
                if let Some(id_str) = id.as_str().filter(|s| !s.is_empty()) {
                    if existing_providers.contains(&provider.to_ascii_lowercase()) {
                        continue;
                    }
                    crate::db::provider_ids::upsert(db, item_id, provider.as_str(), id_str).await?;
                }
            }
        }
    }

    let preserve_local_genres = policy.refresh_metadata
        && preserve_existing_metadata
        && !genres_locked
        && MediaGenres::find()
            .filter(media_genres::Column::ItemId.eq(item_id))
            .one(db)
            .await?
            .is_some();
    if policy.refresh_metadata && !preserve_existing_metadata {
        if !genres_locked {
            MediaGenres::delete_many()
                .filter(media_genres::Column::ItemId.eq(item_id))
                .exec(db)
                .await?;
        }
        if !studios_locked {
            MediaStudios::delete_many()
                .filter(media_studios::Column::ItemId.eq(item_id))
                .exec(db)
                .await?;
        }
        if !tags_locked {
            MediaTags::delete_many()
                .filter(media_tags::Column::ItemId.eq(item_id))
                .exec(db)
                .await?;
        }
        if !cast_locked {
            MediaPeople::delete_many()
                .filter(media_people::Column::ItemId.eq(item_id))
                .exec(db)
                .await?;
        }
    }

    if policy.refresh_metadata && !genres_locked && !preserve_local_genres {
        crate::library::storage::merge_named_relations(
            db,
            item_id,
            "genres",
            "media_genres",
            "genre_id",
            &genres,
        )
        .await?;
    }
    if policy.refresh_metadata && !studios_locked {
        crate::library::storage::merge_named_relations(
            db,
            item_id,
            "studios",
            "media_studios",
            "studio_id",
            &studios,
        )
        .await?;
    }
    // Jellyfin merges local NFO tags with remote tags, while a normal remote
    // refresh replaces stale links. The links were cleared above when needed.
    if policy.refresh_metadata && !tags_locked {
        crate::library::storage::merge_named_relations(
            db,
            item_id,
            "tags",
            "media_tags",
            "tag_id",
            &tags,
        )
        .await?;
    }

    if policy.refresh_metadata && !cast_locked {
        upsert_tmdb_people(db, client, item_id, &people).await?;
    }

    // Download poster and backdrop images
    if policy.refresh_images
        && let Some(image_url) = metadata
            .get("ImageUrl")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        if remote_image_should_download(db, item_id, "Primary", policy.replace_images).await {
            let _ = download_and_save_tmdb_image(db, client, item_id, image_url, "Primary").await;
        }
    }
    // Also try to get backdrop from the original TMDb API response
    if policy.refresh_images
        && let Some(backdrop) = metadata.get("BackdropUrl").and_then(|v| v.as_str())
    {
        if remote_image_should_download(db, item_id, "Backdrop", policy.replace_images).await {
            let _ = download_and_save_tmdb_image(db, client, item_id, backdrop, "Backdrop").await;
        }
    }

    // Fetch additional images (logo, banner, art) from TMDb /images endpoint
    let images_url = if is_tv {
        tmdb::api_url(tmdb_base_url, &format!("tv/{tmdb_id}/images"))
    } else {
        tmdb::api_url(tmdb_base_url, &format!("movie/{tmdb_id}/images"))
    };
    let image_languages = tmdb_image_languages_param(&metadata_language);
    if policy.refresh_images
        && let Ok(resp) = client
            .get(&images_url)
            .query(&[
                ("api_key", api_key),
                ("include_image_language", image_languages.as_str()),
            ])
            .send()
            .await
    {
        if let Ok(images) = resp.json::<TmdbImagesResponse>().await {
            // Download logo (clearlogo)
            if let Some(logo) = images.preferred_logo(&metadata_language) {
                if remote_image_should_download(db, item_id, "Logo", policy.replace_images).await {
                    let url = tmdb::image_url(tmdb_base_url, "w500", &logo.file_path);
                    let _ = download_and_save_tmdb_image(db, client, item_id, &url, "Logo").await;
                }
            }
            // Jellyfin maps language-bearing backdrops (usually title art) to Thumb.
            if let Some(thumb) = images.preferred_thumb(&metadata_language)
                && remote_image_should_download(db, item_id, "Thumb", policy.replace_images).await
            {
                let url = tmdb::image_url(tmdb_base_url, "w1280", &thumb.file_path);
                let _ = download_and_save_tmdb_image(db, client, item_id, &url, "Thumb").await;
            }
        }
    }

    // For Season items, fetch season-specific poster from TMDb
    if policy.refresh_images && item_type == "Season" {
        if let Some(season_number) = extract_season_number(path) {
            // Get the parent series TMDb ID
            if let Some(series_tmdb_id) = get_parent_series_tmdb_id(db, item_id).await {
                let season_url = tmdb::api_url(
                    tmdb_base_url,
                    &format!("tv/{series_tmdb_id}/season/{season_number}"),
                );
                #[derive(serde::Deserialize)]
                struct TmdbSeason {
                    poster_path: Option<String>,
                }
                if let Ok(resp) = client
                    .get(&season_url)
                    .query(&[("api_key", api_key)])
                    .send()
                    .await
                {
                    if let Ok(season) = resp.json::<TmdbSeason>().await {
                        if let Some(poster) = season.poster_path {
                            let img_url = tmdb::image_url(tmdb_base_url, "w500", &poster);
                            let _ = download_and_save_tmdb_image(
                                db, client, item_id, &img_url, "Primary",
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    if policy.refresh_metadata {
        mark_tmdb_metadata_current(db, item_id).await?;
    }
    Ok(())
}

async fn remote_image_should_download(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    image_type: &str,
    replace_image: bool,
) -> bool {
    let existing = ImageAssets::find()
        .filter(image_assets::Column::ItemId.eq(item_id))
        .filter(image_assets::Column::ImageType.eq(image_type))
        .one(db)
        .await
        .ok()
        .flatten();
    let Some(existing) = existing else {
        return true;
    };
    if !replace_image {
        return false;
    }
    is_tmdb_image_asset(existing.etag.as_deref(), existing.path.as_deref())
}

fn is_tmdb_image_asset(etag: Option<&str>, path: Option<&str>) -> bool {
    etag.is_some_and(|etag| etag.starts_with("tmdb:"))
        || path.is_some_and(|path| {
            Path::new(path)
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("_tmdb"))
        })
}

pub async fn remove_tmdb_image_assets(
    db: &DatabaseConnection,
    item_id: &str,
) -> anyhow::Result<()> {
    let assets = ImageAssets::find()
        .filter(image_assets::Column::ItemId.eq(item_id))
        .all(db)
        .await?;
    for asset in assets {
        if !is_tmdb_image_asset(asset.etag.as_deref(), asset.path.as_deref()) {
            continue;
        }
        ImageAssets::delete_by_id(asset.id).exec(db).await?;
        if let Some(path) = asset.path.map(PathBuf::from)
            && path.starts_with(Path::new("data/images"))
        {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct TmdbFindResponse {
    #[serde(default)]
    movie_results: Vec<TmdbFindResult>,
    #[serde(default)]
    tv_results: Vec<TmdbFindResult>,
}

#[derive(serde::Deserialize)]
struct TmdbFindResult {
    id: i64,
}

async fn lookup_tmdb_id_by_stored_external_ids(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    is_tv: bool,
    metadata_language: &str,
) -> anyhow::Result<Option<String>> {
    for (providers, external_source) in [
        (&["Imdb", "IMDB"][..], "imdb_id"),
        (&["Tvdb", "TVDB"][..], "tvdb_id"),
    ] {
        let mut external_id = None;
        for provider in providers {
            if let Some(id) = crate::db::provider_ids::get(db, item_id, provider).await? {
                external_id = Some(id);
                break;
            }
        }
        let Some(external_id) = external_id else {
            continue;
        };
        if let Some(id) = lookup_tmdb_id_by_external_id(
            client,
            api_key,
            tmdb_base_url,
            &external_id,
            external_source,
            is_tv,
            metadata_language,
        )
        .await?
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

async fn lookup_tmdb_id_by_external_id(
    client: &reqwest::Client,
    api_key: &str,
    tmdb_base_url: Option<&str>,
    external_id: &str,
    external_source: &str,
    is_tv: bool,
    metadata_language: &str,
) -> anyhow::Result<Option<String>> {
    let response = client
        .get(tmdb::api_url(
            tmdb_base_url,
            &format!("find/{}", external_id.trim()),
        ))
        .query(&[
            ("api_key", api_key),
            ("external_source", external_source),
            ("language", metadata_language),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<TmdbFindResponse>()
        .await?;
    Ok(tmdb_find_result_id(&response, is_tv))
}

fn tmdb_find_result_id(response: &TmdbFindResponse, is_tv: bool) -> Option<String> {
    if is_tv {
        response.tv_results.first()
    } else {
        response.movie_results.first()
    }
    .map(|result| result.id.to_string())
}

async fn download_and_save_tmdb_image(
    db: &sea_orm::DatabaseConnection,
    client: &reqwest::Client,
    item_id: &str,
    url: &str,
    image_type: &str,
) -> anyhow::Result<()> {
    let response = client.get(url).send().await?.error_for_status()?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_METADATA_IMAGE_BYTES as u64)
    {
        anyhow::bail!("image is too large");
    }
    let bytes = response.bytes().await?;
    if bytes.len() > MAX_METADATA_IMAGE_BYTES {
        anyhow::bail!("image is too large");
    }
    let ext = crate::library::image_processing::detect_image_extension(&bytes)
        .ok_or_else(|| anyhow::anyhow!("TMDb image response was not a supported image"))?;
    let dir = std::path::PathBuf::from("data").join("images");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!(
        "{}_{}_tmdb.{}",
        crate::util::stable_text_id(item_id),
        image_type.to_ascii_lowercase(),
        ext
    ));
    tokio::fs::write(&path, &bytes).await?;
    let now = crate::util::now_unix();
    ImageAssets::insert(image_assets::ActiveModel {
        id: Set(crate::util::stable_text_id(&format!(
            "image-asset:{item_id}:{image_type}:0"
        ))),
        item_id: Set(item_id.to_string()),
        image_type: Set(image_type.to_string()),
        image_index: Set(0),
        path: Set(Some(path.to_string_lossy().to_string())),
        etag: Set(Some(format!("tmdb:{}", crate::util::stable_text_id(url)))),
        width: Set(None),
        height: Set(None),
        size_bytes: Set(Some(i64::try_from(bytes.len()).unwrap_or(i64::MAX))),
        created_at: Set(now),
        updated_at: Set(now),
        source: Set(Some(crate::library::images::IMAGE_SOURCE_TMDB.to_string())),
    })
    .on_conflict(
        OnConflict::columns([
            image_assets::Column::ItemId,
            image_assets::Column::ImageType,
            image_assets::Column::ImageIndex,
        ])
        .update_columns([
            image_assets::Column::Path,
            image_assets::Column::Etag,
            image_assets::Column::SizeBytes,
            image_assets::Column::UpdatedAt,
            image_assets::Column::Source,
        ])
        .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

fn extract_season_number(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    parse_season_number(name)
}

#[derive(serde::Deserialize)]
struct TmdbImagesResponse {
    #[serde(default)]
    logos: Vec<TmdbImageEntry>,
    #[serde(default)]
    backdrops: Vec<TmdbImageEntry>,
    #[serde(default)]
    #[allow(dead_code)]
    posters: Vec<TmdbImageEntry>,
}

impl TmdbImagesResponse {
    fn preferred_logo(&self, metadata_language: &str) -> Option<&TmdbImageEntry> {
        preferred_tmdb_image(&self.logos, metadata_language, |_| true)
    }

    fn preferred_thumb(&self, metadata_language: &str) -> Option<&TmdbImageEntry> {
        preferred_tmdb_image(&self.backdrops, metadata_language, |entry| {
            !image_has_no_language(entry)
        })
    }
}

fn preferred_tmdb_image<'a>(
    entries: &'a [TmdbImageEntry],
    metadata_language: &str,
    include: impl Fn(&TmdbImageEntry) -> bool,
) -> Option<&'a TmdbImageEntry> {
    let preferred = tmdb_image_language(metadata_language);
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| include(entry))
        .max_by_key(|(index, entry)| {
            (
                tmdb_image_language_priority(entry, preferred),
                (entry.vote_average.unwrap_or_default() * 10.0).round() as i64,
                entry.vote_count.unwrap_or_default(),
                std::cmp::Reverse(*index),
            )
        })
        .map(|(_, entry)| entry)
}

fn tmdb_image_language_priority(entry: &TmdbImageEntry, preferred: &str) -> i64 {
    if image_language_matches(entry, preferred) {
        4
    } else if image_language_matches(entry, "en") {
        3
    } else if image_has_no_language(entry) {
        2
    } else {
        0
    }
}

fn normalize_tmdb_overview(value: &str, is_tv: bool) -> String {
    if is_tv {
        value.to_string()
    } else {
        value.replace("\n\n", "\n")
    }
}

pub(crate) fn language_prefers_chinese(language: &str) -> bool {
    language.trim().to_ascii_lowercase().starts_with("zh")
}

pub(crate) fn overview_contains_chinese(text: &str) -> bool {
    crate::bangumi::overview_has_chinese_prose(text)
}

pub(crate) fn overview_is_simplified_chinese(text: &str) -> bool {
    crate::bangumi::overview_is_good_chinese(text)
}

pub(crate) fn overview_needs_chinese_backfill(overview: Option<&str>, language: &str) -> bool {
    if !language_prefers_chinese(language) {
        return false;
    }
    match overview.map(str::trim).filter(|value| !value.is_empty()) {
        None => true,
        Some(text) => !overview_is_simplified_chinese(text),
    }
}

fn should_keep_existing_chinese_overview(
    existing: Option<&str>,
    language: &str,
    policy: MetadataRefreshPolicy,
) -> bool {
    if !language_prefers_chinese(language) {
        return false;
    }
    // Daily automatic refresh currently replaces metadata, but an already
    // Simplified Chinese overview must stay put so it is not retranslated.
    // An explicit Replace All Metadata request can still overwrite it.
    if policy.replace_metadata && policy.force_refresh {
        return false;
    }
    existing
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some_and(overview_is_simplified_chinese)
}

fn overview_allowed_for_storage(
    localized: &str,
    source: &str,
    language: &str,
    llm_configured: bool,
) -> Option<String> {
    let localized = localized.trim();
    if localized.is_empty() {
        return None;
    }
    if !language_prefers_chinese(language) {
        return Some(localized.to_string());
    }
    if overview_is_simplified_chinese(localized) {
        return Some(localized.to_string());
    }
    if crate::bangumi::overview_is_primarily_japanese(localized)
        || crate::bangumi::overview_is_primarily_japanese(source)
        || crate::bangumi::overview_needs_bangumi_retry(Some(localized))
        || crate::bangumi::overview_needs_bangumi_retry(Some(source))
    {
        tracing::warn!(
            "TMDb overview translation did not produce Chinese text; leaving Japanese overview unstored"
        );
        return None;
    }
    if llm_configured {
        tracing::warn!(
            "TMDb overview translation failed or was incomplete; leaving source overview unstored"
        );
        return None;
    }
    Some(localized.to_string())
}

async fn localized_overview_for_storage(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    source: &str,
    language: &str,
) -> Option<String> {
    let localized = localize_tmdb_overview(db, client, source, language).await;
    let llm_configured = load_tmdb_llm_config(db).await.configured();
    overview_allowed_for_storage(&localized, source, language, llm_configured)
}

pub(crate) async fn localize_tmdb_overview(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    overview: &str,
    language: &str,
) -> String {
    let trimmed = overview.trim();
    let stripped = crate::bangumi::strip_appended_japanese_original(trimmed);
    if stripped.is_empty() || !language_prefers_chinese(language) {
        return trimmed.to_string();
    }
    if overview_is_simplified_chinese(&stripped) {
        return stripped;
    }
    if let Ok(cached) = PRETRANSLATED_OVERVIEWS.try_with(|cache| {
        cache
            .get(trimmed)
            .cloned()
            .or_else(|| cache.get(&stripped).cloned())
    }) {
        return match cached {
            Some(Some(translated)) if overview_is_simplified_chinese(&translated) => translated,
            Some(_) => stripped,
            None => translate_overview_without_cache(db, client, &stripped).await,
        };
    }
    translate_overview_without_cache(db, client, &stripped).await
}

async fn translate_overview_without_cache(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    trimmed: &str,
) -> String {
    let config = load_tmdb_llm_config(db).await;
    if !config.configured() {
        return trimmed.to_string();
    }
    match llm_translate_overview_to_zh(client, &config, trimmed).await {
        Some(translated) if overview_is_simplified_chinese(&translated) => translated,
        Some(_) => {
            tracing::warn!(
                "TMDb overview translation did not return Chinese text; keeping original"
            );
            trimmed.to_string()
        }
        None => {
            tracing::warn!("TMDb overview translation failed; keeping original overview");
            trimmed.to_string()
        }
    }
}

pub(crate) async fn prefetch_overview_translations(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    language: &str,
    overviews: impl IntoIterator<Item = String>,
) -> HashMap<String, Option<String>> {
    let mut unique = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for overview in overviews {
        let trimmed = overview.trim().to_string();
        if trimmed.is_empty()
            || !language_prefers_chinese(language)
            || overview_is_simplified_chinese(&trimmed)
            || !seen.insert(trimmed.clone())
        {
            continue;
        }
        unique.push(trimmed);
    }
    let mut cache = HashMap::new();
    if unique.is_empty() {
        return cache;
    }
    let config = load_tmdb_llm_config(db).await;
    if !config.configured() {
        for overview in unique {
            cache.insert(overview, None);
        }
        return cache;
    }
    for chunk in overview_translation_chunks(&unique) {
        if chunk.len() == 1 {
            let translated = llm_translate_overview_to_zh(client, &config, &chunk[0]).await;
            cache.insert(
                chunk[0].clone(),
                translated.filter(|value| overview_is_simplified_chinese(value)),
            );
            continue;
        }
        let translated = llm_translate_overviews_to_zh(client, &config, chunk).await;
        for overview in chunk {
            cache.insert(overview.clone(), translated.get(overview).cloned());
        }
    }
    cache
}

pub(crate) async fn with_pretranslated_overviews<F, T>(
    cache: HashMap<String, Option<String>>,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    PRETRANSLATED_OVERVIEWS.scope(cache, fut).await
}

fn overview_translation_chunks(overviews: &[String]) -> Vec<&[String]> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < overviews.len() {
        let mut end = start;
        let mut chars = 0usize;
        while end < overviews.len() && end - start < OVERVIEW_TRANSLATION_BATCH_SIZE {
            let next = overviews[end].chars().count();
            if end > start && chars + next > OVERVIEW_TRANSLATION_BATCH_MAX_CHARS {
                break;
            }
            chars += next;
            end += 1;
        }
        if end == start {
            end = start + 1;
        }
        chunks.push(&overviews[start..end]);
        start = end;
    }
    chunks
}

async fn llm_translate_overview_to_zh(
    client: &reqwest::Client,
    config: &TmdbLlmConfig,
    overview: &str,
) -> Option<String> {
    let content = llm_chat_completion(
        client,
        config,
        "Translate the media overview into natural Simplified Chinese. Stay faithful to the source text. Do not invent, omit, or add plot details, names, or commentary. Return JSON only: {\"overview\": string}.",
        overview,
        800,
        20,
    )
    .await?;
    parse_translated_overview(&content)
}

async fn llm_translate_overviews_to_zh(
    client: &reqwest::Client,
    config: &TmdbLlmConfig,
    overviews: &[String],
) -> HashMap<String, String> {
    let items = overviews
        .iter()
        .enumerate()
        .map(|(index, overview)| {
            serde_json::json!({
                "id": index.to_string(),
                "overview": overview,
            })
        })
        .collect::<Vec<_>>();
    let user_content = serde_json::json!({ "items": items }).to_string();
    let Some(content) = llm_chat_completion(
        client,
        config,
        "Translate each media overview into natural Simplified Chinese. Stay faithful to the source text. Do not invent, omit, or add plot details, names, or commentary. Return JSON only: {\"items\": [{\"id\": string, \"overview\": string}]}. Keep every input id exactly once.",
        &user_content,
        4_000,
        60,
    )
    .await
    else {
        tracing::warn!("TMDb overview batch translation failed; leaving source overviews unstored");
        return HashMap::new();
    };
    let parsed = parse_translated_overview_batch(&content, overviews.len());
    if parsed.len() != overviews.len() {
        tracing::warn!(
            "TMDb overview batch translation was incomplete ({}/{}); incomplete items will stay untranslated",
            parsed.len(),
            overviews.len()
        );
    }
    overviews
        .iter()
        .enumerate()
        .filter_map(|(index, overview)| {
            parsed
                .get(&index.to_string())
                .cloned()
                .map(|translated| (overview.clone(), translated))
        })
        .collect()
}

async fn llm_chat_completion(
    client: &reqwest::Client,
    config: &TmdbLlmConfig,
    system_prompt: &str,
    user_content: &str,
    max_tokens: u32,
    timeout_secs: u64,
) -> Option<String> {
    let endpoint = llm_chat_completions_url(&config.base_url)?;
    let llm_client = llm_http_client(client, config);
    let messages = serde_json::json!([
        {
            "role": "system",
            "content": system_prompt
        },
        {
            "role": "user",
            "content": user_content
        }
    ]);
    let response = llm_client
        .post(endpoint)
        .bearer_auth(&config.api_key)
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .json(&serde_json::json!({
            "model": config.model,
            "messages": messages,
            "temperature": 0,
            "max_tokens": max_tokens,
        }))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    response
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
}

fn parse_translated_overview(content: &str) -> Option<String> {
    let json_start = content.find('{')?;
    let json_end = content.rfind('}')?;
    let parsed = serde_json::from_str::<serde_json::Value>(&content[json_start..=json_end]).ok()?;
    parsed
        .get("overview")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 8_000)
        .map(ToString::to_string)
}

fn parse_translated_overview_batch(content: &str, expected: usize) -> HashMap<String, String> {
    let Some(json_start) = content.find('{') else {
        return HashMap::new();
    };
    let Some(json_end) = content.rfind('}') else {
        return HashMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content[json_start..=json_end])
    else {
        return HashMap::new();
    };
    let Some(items) = parsed.get("items").and_then(serde_json::Value::as_array) else {
        return HashMap::new();
    };
    let mut translated = HashMap::new();
    for item in items {
        let Some(id) = item.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Ok(index) = id.parse::<usize>() else {
            continue;
        };
        if index >= expected {
            continue;
        }
        let Some(overview) = item
            .get("overview")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 8_000)
            .filter(|value| overview_is_simplified_chinese(value))
        else {
            continue;
        };
        translated.insert(id.to_string(), overview.to_string());
    }
    translated
}

fn tmdb_image_language(metadata_language: &str) -> &str {
    metadata_language
        .split(['-', '_'])
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("en")
}

fn tmdb_image_languages_param(metadata_language: &str) -> String {
    let language = metadata_language.trim();
    if language.is_empty() || language.eq_ignore_ascii_case("en") {
        "en,null".to_string()
    } else {
        format!("{language},null,en")
    }
}

fn image_language_matches(entry: &TmdbImageEntry, language: &str) -> bool {
    entry
        .iso_639_1
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case(language))
}

fn image_has_no_language(entry: &TmdbImageEntry) -> bool {
    entry
        .iso_639_1
        .as_deref()
        .is_none_or(|language| language.is_empty() || language.eq_ignore_ascii_case("xx"))
}

#[derive(serde::Deserialize, Default)]
struct TmdbImageEntry {
    file_path: String,
    #[serde(default)]
    iso_639_1: Option<String>,
    #[serde(default)]
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<i64>,
}

async fn get_parent_series_tmdb_id(
    db: &DatabaseConnection,
    season_item_id: &str,
) -> Option<String> {
    let season = MediaItems::find_by_id(season_item_id.to_string())
        .one(db)
        .await
        .ok()??;
    crate::db::provider_ids::get(db, &season.parent_id, "Tmdb")
        .await
        .ok()?
}

fn should_skip_name_based_tmdb_lookup(name: &str) -> bool {
    let folded = fold_lookup_name(name);
    folded.is_empty() || is_season_lookup_name(name, &folded) || is_generic_container_name(&folded)
}

fn fold_lookup_name(name: &str) -> String {
    name.trim_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
        .chars()
        .map(|c| {
            if matches!(c, '.' | '_' | '-') {
                ' '
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_season_lookup_name(name: &str, folded: &str) -> bool {
    if folded == "season" || folded == "seasons" {
        return true;
    }
    if let Some(rest) = folded.strip_prefix("season ") {
        return rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(rest) = folded.strip_prefix('s') {
        return !rest.is_empty() && rest.len() <= 3 && rest.chars().all(|c| c.is_ascii_digit());
    }

    let trimmed = name.trim();
    if let Some(number) = trimmed
        .strip_prefix('第')
        .and_then(|value| value.strip_suffix('季'))
    {
        return !number.is_empty()
            && number
                .chars()
                .all(|c| c.is_ascii_digit() || "零一二三四五六七八九十百".contains(c));
    }

    false
}

fn is_generic_container_name(name: &str) -> bool {
    if name.len() == 4
        && name.starts_with(['1', '2'])
        && name.chars().all(|value| value.is_ascii_digit())
    {
        return true;
    }
    matches!(
        name,
        "media"
            | "movie"
            | "movies"
            | "film"
            | "films"
            | "video"
            | "videos"
            | "tv"
            | "tv show"
            | "tv shows"
            | "show"
            | "shows"
            | "series"
            | "music"
            | "audio"
            | "extra"
            | "extras"
            | "special"
            | "specials"
            | "sample"
            | "samples"
            | "subtitle"
            | "subtitles"
            | "subs"
            | "trailer"
            | "trailers"
            | "behind the scenes"
            | "featurette"
            | "featurettes"
            | "clouddrive"
            | "cloud drive"
            | "儿童"
    )
}

/// Search TMDb for a person by name and return the first match's TMDb ID
pub async fn search_person_tmdb(
    name: &str,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
    language: &str,
) -> anyhow::Result<Option<String>> {
    let url = tmdb::api_url(tmdb_base_url, "search/person");
    #[derive(serde::Deserialize)]
    struct TmdbSearchResults {
        results: Vec<TmdbSearchPerson>,
    }
    #[derive(serde::Deserialize)]
    struct TmdbSearchPerson {
        id: i64,
    }
    let resp: TmdbSearchResults = client
        .get(&url)
        .query(&[
            ("api_key", api_key),
            ("query", name),
            ("language", language),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp.results.into_iter().next().map(|p| p.id.to_string()))
}

/// Fetch person details from TMDb and update the database
#[derive(serde::Deserialize)]
struct TmdbPersonResponse {
    biography: Option<String>,
    imdb_id: Option<String>,
    homepage: Option<String>,
    birthday: Option<String>,
    deathday: Option<String>,
    place_of_birth: Option<String>,
}

async fn apply_tmdb_person_response(
    db: &sea_orm::DatabaseConnection,
    person_id: &str,
    tmdb_id: &str,
    response: TmdbPersonResponse,
) -> anyhow::Result<()> {
    if let Some(person) = People::find_by_id(person_id.to_string()).one(db).await? {
        let mut active: people::ActiveModel = person.into();
        if let Some(biography) = response.biography.filter(|value| !value.is_empty()) {
            active.overview = Set(Some(biography));
        }
        active.tmdb_id = Set(Some(tmdb_id.to_string()));
        active.imdb_id = Set(response.imdb_id.filter(|value| !value.trim().is_empty()));
        active.home_page_url = Set(response.homepage.filter(|value| !value.trim().is_empty()));
        active.premiere_date = Set(response.birthday.as_deref().and_then(normalize_yyyy_mm_dd));
        active.end_date = Set(response.deathday.as_deref().and_then(normalize_yyyy_mm_dd));
        active.production_locations = Set(response
            .place_of_birth
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| serde_json::to_string(&vec![value]).ok()));
        active.update(db).await?;
    }
    Ok(())
}

pub async fn fetch_person_tmdb(
    db: &sea_orm::DatabaseConnection,
    person_id: &str,
    tmdb_id: &str,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<()> {
    let url = tmdb::api_url(tmdb_base_url, &format!("person/{tmdb_id}"));
    let metadata_language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    let response: TmdbPersonResponse = client
        .get(&url)
        .query(&[
            ("api_key", api_key),
            ("language", metadata_language.as_str()),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    apply_tmdb_person_response(db, person_id, tmdb_id, response).await?;
    // Also try to fetch TMDb image
    let img_url = tmdb::api_url(tmdb_base_url, &format!("person/{tmdb_id}/images"));
    #[derive(serde::Deserialize)]
    struct TmdbPersonImages {
        profiles: Vec<TmdbPersonProfile>,
    }
    #[derive(serde::Deserialize)]
    struct TmdbPersonProfile {
        file_path: String,
    }
    if let Ok(resp) = client
        .get(&img_url)
        .query(&[("api_key", api_key)])
        .send()
        .await
        .and_then(|r| r.error_for_status())
    {
        if let Ok(images) = resp.json::<TmdbPersonImages>().await {
            if let Some(img) = images.profiles.first() {
                let img_url = tmdb::image_url(tmdb_base_url, "w780", &img.file_path);
                let _ =
                    download_and_save_tmdb_image(db, client, person_id, &img_url, "Primary").await;
            }
        }
    }
    Ok(())
}

/// Try to find and fetch TMDb metadata for a person by name
pub async fn try_fetch_person_tmdb(
    db: &sea_orm::DatabaseConnection,
    person_id: &str,
    person_name: &str,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) {
    if api_key.is_empty() {
        return;
    }
    let metadata_language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    match search_person_tmdb(
        person_name,
        api_key,
        client,
        tmdb_base_url,
        &metadata_language,
    )
    .await
    {
        Ok(Some(tmdb_id)) => {
            let _ =
                fetch_person_tmdb(db, person_id, &tmdb_id, api_key, client, tmdb_base_url).await;
        }
        Ok(None) => {}
        Err(e) => tracing::debug!("failed to search TMDb for person {person_name}: {e:#}"),
    }
}

/// Batch fetch TMDb metadata for people without biography.
/// Returns the number of people updated.
pub async fn batch_fetch_person_tmdb(
    db: &sea_orm::DatabaseConnection,
    api_key: &str,
    client: &reqwest::Client,
    tmdb_base_url: Option<&str>,
) -> anyhow::Result<usize> {
    if api_key.trim().is_empty() {
        tracing::info!("TMDb person backfill skipped: no TMDb API key configured");
        return Ok(0);
    }

    let people = People::find()
        .all(db)
        .await
        .context("failed to list people without biography")?;

    let mut count = 0;
    for person in people
        .into_iter()
        .filter(|person| {
            (person.overview.is_none() || person.tmdb_id.is_none()) && !person.name.is_empty()
        })
        .take(50)
    {
        try_fetch_person_tmdb(db, &person.id, &person.name, api_key, client, tmdb_base_url).await;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::{
        EpisodeTmdbCastMember, EpisodeTmdbCredits, EpisodeTmdbCrewMember, EpisodeTmdbResponse,
        EpisodeTmdbTarget, EpisodeTmdbVideo, EpisodeTmdbVideos, MetadataRefreshPolicy,
        OVERVIEW_TRANSLATION_BATCH_SIZE, TMDB_LLM_API_KEY_KEY, TMDB_LLM_BASE_URL_KEY,
        TMDB_LLM_ENABLED_KEY, TMDB_LLM_MODEL_KEY, TMDB_LLM_PROXY_KEY, TmdbEpisodeGroup,
        TmdbEpisodeGroupCollection, TmdbEpisodeGroupEpisode, TmdbFindResponse, TmdbImageEntry,
        TmdbImagesResponse, TmdbLibraryProviderOptions, TmdbLlmConfig, TmdbPersonResponse,
        apply_tmdb_person_response, batch_fetch_episode_tmdb, batch_fetch_episode_tmdb_unlocked,
        clean_provider_tags, clean_title_with_year, episode_remote_trailers,
        episode_title_candidate, extract_tmdb_id, fetch_and_apply_episode_tmdb_metadata,
        is_replaceable_episode_title, is_tmdb_image_asset,
        item_ids_needing_chinese_overview_refresh, language_prefers_chinese,
        llm_translate_overview_to_zh, llm_translate_overviews_to_zh, load_tmdb_llm_config,
        local_episode_title_from_path, localize_tmdb_overview, merge_metadata_string_list,
        merge_remote_trailers, metadata_field_locked_storage, normalize_tmdb_llm_proxy_url,
        normalize_tmdb_overview, overview_contains_chinese, overview_is_simplified_chinese,
        overview_needs_chinese_backfill, parse_lookup_title_year, parse_season_number,
        parse_translated_overview, parse_translated_overview_batch, prefetch_overview_translations,
        record_tmdb_episode_fetch, redact_tmdb_api_key, refresh_non_chinese_item_overviews,
        repair_stream_derived_metadata_language, repair_stream_derived_metadata_languages,
        resolve_tmdb_episode_group_mapping, should_skip_name_based_tmdb_lookup,
        tmdb_candidate_score, tmdb_credit_people, tmdb_episode_group_name_matches,
        tmdb_episode_group_type, tmdb_episode_response_for_target, tmdb_find_result_id,
        tmdb_search_query_variants, tmdb_title_match_score, upsert_tmdb_people,
    };
    use crate::{
        entities::{
            media_items::{self, Entity as MediaItems},
            media_people::{self, Entity as MediaPeople},
            media_streams::{self, Entity as MediaStreams},
            people::{self, Entity as People},
            provider_ids::{self, Entity as ProviderIds},
        },
        library::{
            metadata::parse_sidecar_metadata_for_item,
            storage::{ScannedMediaItem, upsert_media_item},
        },
    };
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn tmdb_error_redaction_hides_api_key_query_values() {
        let message = "error sending request for url (https://api.themoviedb.org/3/movie/1?api_key=secret123&language=zh-CN)";
        let redacted = redact_tmdb_api_key(message);
        assert!(!redacted.contains("secret123"));
        assert!(redacted.contains("api_key=<redacted>&language=zh-CN"));
    }

    #[test]
    fn library_type_options_control_tmdb_metadata_and_images_independently() {
        let options = TmdbLibraryProviderOptions::from_json(&serde_json::json!({
            "TypeOptions": [
                {
                    "Type": "Movie",
                    "MetadataFetchers": ["TheMovieDb"],
                    "ImageFetchers": []
                },
                {
                    "Type": "Episode",
                    "MetadataFetchers": [],
                    "ImageFetchers": ["themoviedb"]
                }
            ]
        }));

        let movie = options.automatic_policy("Movie", false).unwrap();
        assert!(movie.refresh_metadata);
        assert!(!movie.refresh_images);
        let episode = options.automatic_policy("episode", false).unwrap();
        assert!(!episode.refresh_metadata);
        assert!(episode.refresh_images);
        assert!(options.automatic_policy("Series", false).is_some());
    }

    #[test]
    fn empty_library_type_provider_lists_disable_tmdb() {
        let options = TmdbLibraryProviderOptions::from_json(&serde_json::json!({
            "typeOptions": [{
                "type": "Season",
                "metadataFetchers": [],
                "imageFetchers": []
            }]
        }));

        assert!(options.automatic_policy("Season", false).is_none());
        let defaults = TmdbLibraryProviderOptions::default()
            .automatic_policy("Season", true)
            .unwrap();
        assert!(defaults.refresh_metadata);
        assert!(defaults.refresh_images);
        assert!(!defaults.replace_metadata);
    }

    #[test]
    fn tmdb_image_assets_recognize_prefixed_and_legacy_cache_records() {
        assert!(is_tmdb_image_asset(Some("tmdb:abc"), None));
        assert!(is_tmdb_image_asset(
            Some("legacy-uuid"),
            Some("data/images/item_primary_tmdb.jpg")
        ));
        assert!(!is_tmdb_image_asset(
            Some("sidecar"),
            Some("/media/Movie/poster.jpg")
        ));
    }

    #[test]
    fn tmdb_find_selects_result_for_requested_media_type() {
        let response: TmdbFindResponse = serde_json::from_str(
            r#"{
                "movie_results": [{"id": 101}],
                "tv_results": [{"id": 202}]
            }"#,
        )
        .unwrap();

        assert_eq!(
            tmdb_find_result_id(&response, false).as_deref(),
            Some("101")
        );
        assert_eq!(tmdb_find_result_id(&response, true).as_deref(), Some("202"));
    }

    #[test]
    fn tmdb_movie_overview_collapses_double_newlines_only_for_movies() {
        assert_eq!(normalize_tmdb_overview("one\n\ntwo", false), "one\ntwo");
        assert_eq!(normalize_tmdb_overview("one\n\ntwo", true), "one\n\ntwo");
    }

    #[test]
    fn tmdb_images_follow_item_language_then_official_fallback_order() {
        let images = TmdbImagesResponse {
            logos: vec![
                TmdbImageEntry {
                    file_path: "/en.png".to_string(),
                    iso_639_1: Some("en".to_string()),
                    ..Default::default()
                },
                TmdbImageEntry {
                    file_path: "/neutral.png".to_string(),
                    iso_639_1: None,
                    ..Default::default()
                },
                TmdbImageEntry {
                    file_path: "/ja.png".to_string(),
                    iso_639_1: Some("ja".to_string()),
                    vote_average: Some(7.2),
                    vote_count: Some(20),
                },
                TmdbImageEntry {
                    file_path: "/ja-rated.png".to_string(),
                    iso_639_1: Some("ja".to_string()),
                    vote_average: Some(7.24),
                    vote_count: Some(30),
                },
            ],
            backdrops: vec![
                TmdbImageEntry {
                    file_path: "/en-backdrop.jpg".to_string(),
                    iso_639_1: Some("en".to_string()),
                    ..Default::default()
                },
                TmdbImageEntry {
                    file_path: "/ja-backdrop.jpg".to_string(),
                    iso_639_1: Some("ja".to_string()),
                    ..Default::default()
                },
            ],
            posters: Vec::new(),
        };

        assert_eq!(
            images.preferred_logo("ja-JP").unwrap().file_path,
            "/ja-rated.png"
        );
        assert_eq!(images.preferred_logo("fr-FR").unwrap().file_path, "/en.png");
        assert_eq!(
            images.preferred_thumb("ja-JP").unwrap().file_path,
            "/ja-backdrop.jpg"
        );
    }

    #[tokio::test]
    async fn tmdb_people_are_batch_linked_without_invalid_media_provider_ids() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let item_id = format!("movie-people-{}", uuid::Uuid::new_v4().simple());
        let item = ScannedMediaItem {
            id: item_id.clone(),
            title: "People Movie".to_string(),
            path: format!("/tmp/{item_id}.mkv"),
            item_type: "Movie".to_string(),
            modified_at: 1,
            created_at: 1,
            ..Default::default()
        };
        upsert_media_item(&db, &item).await.unwrap();
        let people = vec![
            (
                "Actor One".to_string(),
                "Lead".to_string(),
                "Actor".to_string(),
                None,
                Some("101".to_string()),
            ),
            (
                "Director One".to_string(),
                "Director".to_string(),
                "Director".to_string(),
                None,
                Some("202".to_string()),
            ),
        ];

        upsert_tmdb_people(&db, &reqwest::Client::new(), &item_id, &people)
            .await
            .unwrap();

        assert_eq!(
            MediaPeople::find()
                .filter(media_people::Column::ItemId.eq(&item_id))
                .count(&db)
                .await
                .unwrap(),
            2
        );
        let actor = People::find()
            .filter(people::Column::Name.eq("Actor One"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actor.tmdb_id.as_deref(), Some("101"));
        assert_eq!(
            ProviderIds::find()
                .filter(provider_ids::Column::ItemId.eq(&actor.id))
                .count(&db)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn tmdb_person_fields_round_trip_through_postgresql() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let id = format!("person-{}", uuid::Uuid::new_v4().simple());
        People::insert(people::ActiveModel {
            id: Set(id.clone()),
            name: Set(format!("Person {id}")),
            created_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(&db)
        .await
        .unwrap();

        apply_tmdb_person_response(
            &db,
            &id,
            "98765",
            TmdbPersonResponse {
                biography: Some("Biography".to_string()),
                imdb_id: Some("nm1234567".to_string()),
                homepage: Some("https://person.example".to_string()),
                birthday: Some("1980-02-03".to_string()),
                deathday: Some("2024-04-05".to_string()),
                place_of_birth: Some("Shanghai, China".to_string()),
            },
        )
        .await
        .unwrap();

        let person = People::find_by_id(&id).one(&db).await.unwrap().unwrap();
        assert_eq!(person.overview.as_deref(), Some("Biography"));
        assert_eq!(person.tmdb_id.as_deref(), Some("98765"));
        assert_eq!(person.imdb_id.as_deref(), Some("nm1234567"));
        assert_eq!(
            person.home_page_url.as_deref(),
            Some("https://person.example")
        );
        assert_eq!(person.premiere_date.as_deref(), Some("1980-02-03"));
        assert_eq!(person.end_date.as_deref(), Some("2024-04-05"));
        assert_eq!(
            person.production_locations.as_deref(),
            Some(r#"["Shanghai, China"]"#)
        );
    }

    #[test]
    fn metadata_string_lists_replace_or_merge_like_jellyfin() {
        let existing = r#"["United States","Japan"]"#;
        assert_eq!(
            merge_metadata_string_list(
                Some(existing),
                &["japan".to_string(), "Canada".to_string()],
                false,
            )
            .as_deref(),
            Some(r#"["United States","Japan","Canada"]"#)
        );
        assert_eq!(
            merge_metadata_string_list(Some(existing), &["Canada".to_string()], true).as_deref(),
            Some(r#"["Canada"]"#)
        );
        assert_eq!(merge_metadata_string_list(Some(existing), &[], true), None);
    }

    #[test]
    fn remote_trailers_merge_local_nfo_and_tmdb_without_duplicates() {
        let existing = r#"[{"Url":"https://www.youtube.com/watch?v=local"}]"#;
        let incoming = vec![
            serde_json::json!({
                "Name": "Duplicate",
                "Url": "https://www.youtube.com/watch?v=local"
            }),
            serde_json::json!({
                "Name": "TMDb Trailer",
                "Url": "https://www.youtube.com/watch?v=remote"
            }),
        ];
        let merged = merge_remote_trailers(Some(existing), &incoming, false).unwrap();
        let merged: Vec<serde_json::Value> = serde_json::from_str(&merged).unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["Url"], "https://www.youtube.com/watch?v=local");
        assert_eq!(merged[1]["Name"], "TMDb Trailer");
    }

    #[test]
    fn tmdb_episode_credits_preserve_cast_order_deduplicate_guests_and_map_crew() {
        let cast_member = |id: i64, name: &str, order: i64| EpisodeTmdbCastMember {
            id,
            name: name.to_string(),
            character: Some(format!("Role {name}")),
            profile_path: Some(format!("/{id}.jpg")),
            order,
        };
        let crew_member =
            |id: i64, name: &str, department: &str, job: &str| EpisodeTmdbCrewMember {
                id,
                name: name.to_string(),
                department: Some(department.to_string()),
                job: Some(job.to_string()),
                profile_path: None,
            };
        let duplicate_guest = cast_member(3, "Guest One", 1);
        let credits = EpisodeTmdbCredits {
            cast: vec![cast_member(2, "Cast Two", 2), cast_member(1, "Cast One", 0)],
            guest_stars: vec![duplicate_guest.clone()],
            crew: vec![
                crew_member(5, "Director", "Directing", "Director"),
                crew_member(6, "Writer", "Writing", "Screenplay"),
            ],
        };
        let people = tmdb_credit_people(
            Some(&credits),
            &[cast_member(4, "Guest Zero", 0), duplicate_guest],
            &[
                crew_member(7, "Producer", "Production", "Producer"),
                crew_member(8, "Ignored", "Camera", "Director"),
            ],
            Some("https://image.tmdb.test"),
        );

        let summary = people
            .iter()
            .map(|(name, _, person_type, _, id)| {
                (name.as_str(), person_type.as_str(), id.as_deref())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            vec![
                ("Cast One", "Actor", Some("1")),
                ("Cast Two", "Actor", Some("2")),
                ("Guest Zero", "GuestStar", Some("4")),
                ("Guest One", "GuestStar", Some("3")),
                ("Director", "Director", Some("5")),
                ("Writer", "Writer", Some("6")),
                ("Producer", "Producer", Some("7")),
            ]
        );
        assert_eq!(
            people[0].3.as_deref(),
            Some("https://image.tmdb.test/t/p/w185/1.jpg")
        );
    }

    #[test]
    fn tmdb_episode_external_ids_follow_appended_response_contract() {
        let episode: EpisodeTmdbResponse = serde_json::from_value(serde_json::json!({
            "id": 42,
            "episode_number": 3,
            "external_ids": {
                "imdb_id": "tt1234567",
                "tvdb_id": 7654321,
                "tvrage_id": 2468
            }
        }))
        .unwrap();
        let ids = episode.external_ids.unwrap();
        assert_eq!(ids.imdb_id.as_deref(), Some("tt1234567"));
        assert_eq!(ids.tvdb_id, Some(7_654_321));
        assert_eq!(ids.tvrage_id, Some(2_468));
    }

    #[test]
    fn clean_title_with_year_keeps_title_and_year() {
        assert_eq!(
            clean_title_with_year("Movie Name (2024) {tmdb-123}"),
            ("Movie Name".to_string(), Some(2024))
        );
        assert_eq!(
            clean_provider_tags("Show Name [tvdbid-123] {anidbid=456}"),
            "Show Name"
        );
    }

    #[test]
    fn tmdb_id_parser_accepts_common_folder_tags() {
        assert_eq!(
            extract_tmdb_id(Path::new("4 in love (2012) {tmdbid-42026}")).as_deref(),
            Some("42026")
        );
        assert_eq!(
            extract_tmdb_id(Path::new("Movie Name [tmdbid=123]")).as_deref(),
            Some("123")
        );
        assert_eq!(
            extract_tmdb_id(Path::new("Movie Name {edition} {tmdb-456}")).as_deref(),
            Some("456")
        );
    }

    #[test]
    fn name_based_tmdb_lookup_skips_generic_folder_names() {
        for name in ["Season 1", "S01", "第1季", "CloudDrive", "儿童"] {
            assert!(should_skip_name_based_tmdb_lookup(name), "{name}");
        }
        assert!(should_skip_name_based_tmdb_lookup("2025"));
        assert!(!should_skip_name_based_tmdb_lookup("Movie Name"));
    }

    #[test]
    fn decorated_cjk_season_folder_keeps_its_season_number() {
        assert_eq!(
            parse_season_number("老友记S02.Friends.1995.1080p.Blu-ray.x265"),
            Some(2)
        );
    }

    #[test]
    fn lookup_name_uses_jellyfin_file_naming_cleanup() {
        assert_eq!(
            parse_lookup_title_year(Path::new("Movie.Name.Extended.2024.2160p.BluRay.x265.mkv")),
            Some(("Movie Name".to_string(), Some(2024)))
        );
        assert_eq!(
            parse_lookup_title_year(Path::new("Movie.Name (2024) {tmdb-123}")),
            Some(("Movie Name".to_string(), Some(2024)))
        );
        assert_eq!(
            parse_lookup_title_year(Path::new("阿凡达1（2009）")),
            Some(("阿凡达1".to_string(), Some(2009)))
        );
        assert_eq!(
            parse_lookup_title_year(Path::new("罗小黑战记 (2019).(mp4).strm")),
            Some(("罗小黑战记".to_string(), Some(2019)))
        );
        assert_eq!(
            parse_lookup_title_year(Path::new("罗小黑战记 2 (2025).（mkv）.strm")),
            Some(("罗小黑战记 2".to_string(), Some(2025)))
        );
        assert_eq!(
            clean_title_with_year("美人心计【2010】"),
            ("美人心计".to_string(), Some(2010))
        );
    }

    #[test]
    fn lookup_name_does_not_treat_video_dimensions_as_year() {
        assert_eq!(
            parse_lookup_title_year(Path::new(
                "Ghost in the Shell S.A.C. 2nd GIG [1920 X 1040].mkv",
            ))
            .and_then(|(_, year)| year),
            None
        );
    }

    #[test]
    fn lookup_name_keeps_real_year_before_video_dimensions() {
        assert_eq!(
            parse_lookup_title_year(Path::new(
                "Ghost in the Shell S.A.C. (2002) [1920 X 1040].mkv",
            ))
            .and_then(|(_, year)| year),
            Some(2002)
        );
    }

    #[test]
    fn tmdb_name_matching_prefers_exact_title_and_year() {
        assert_eq!(
            tmdb_title_match_score("阿凡达：水之道", "阿凡达 水之道"),
            100
        );
        assert_eq!(tmdb_title_match_score("Black Mirror", "Black Mirror"), 100);
        assert_eq!(tmdb_candidate_score(100, Some(2022), Some(2022)), 135);
        assert_eq!(tmdb_candidate_score(100, Some(2022), Some(1950)), 70);
    }

    #[test]
    fn tmdb_search_variants_strip_bilingual_subtitles() {
        assert_eq!(
            tmdb_search_query_variants("Clevatess II-魔兽之王与虚假的勇者传承"),
            vec![
                "Clevatess II-魔兽之王与虚假的勇者传承",
                "Clevatess II",
                "Clevatess",
                "魔兽之王与虚假的勇者传承",
            ]
        );
        assert_eq!(
            tmdb_search_query_variants("克雷瓦提斯-魔兽之王与婴儿与尸之勇者"),
            vec![
                "克雷瓦提斯-魔兽之王与婴儿与尸之勇者",
                "克雷瓦提斯",
                "魔兽之王与婴儿与尸之勇者",
            ]
        );
    }

    #[test]
    fn metadata_field_locks_are_case_insensitive() {
        assert!(metadata_field_locked_storage(
            Some(r#"["Name","Overview"]"#),
            "overview"
        ));
        assert!(!metadata_field_locked_storage(
            Some(r#"["Name","Overview"]"#),
            "Genres"
        ));
        assert!(!metadata_field_locked_storage(Some("invalid"), "Name"));
    }

    #[test]
    fn season_number_parser_handles_common_folder_names() {
        assert_eq!(parse_season_number("Season 1"), Some(1));
        assert_eq!(parse_season_number("season_2"), Some(2));
        assert_eq!(parse_season_number("第3季"), Some(3));
        assert_eq!(parse_season_number("灵笼 第一季（2019）"), Some(1));
        assert_eq!(parse_season_number("灵笼 第二季（2025）"), Some(2));
        assert_eq!(parse_season_number("第十二季"), Some(12));
        assert_eq!(parse_season_number("S04"), Some(4));
        assert_eq!(parse_season_number("Specials"), Some(0));
        assert_eq!(parse_season_number("01"), Some(1));
        assert_eq!(parse_season_number("1st Season"), Some(1));
        assert_eq!(parse_season_number("Staffel 2"), Some(2));
        assert_eq!(parse_season_number("Temporada 3"), Some(3));
        assert_eq!(parse_season_number("Season11080p"), Some(1));
        assert_eq!(parse_season_number("Season 1 E01"), None);
    }

    #[test]
    fn tmdb_episode_range_merges_names_and_overviews_like_jellyfin() {
        let target = EpisodeTmdbTarget {
            episode_id: "episode-1".to_string(),
            current_title: "Show".to_string(),
            path: "/media/Show/S01E01-E03.mkv".to_string(),
            series_title: "Show".to_string(),
            series_year: Some(2024),
            episode_number: 1,
            episode_number_end: Some(3),
            refresh_policy: MetadataRefreshPolicy::automatic(false),
        };
        let episodes = HashMap::from([
            (
                1,
                episode_response(101, 1, "One", "Overview one", "2024-01-01", 7.1),
            ),
            (
                2,
                episode_response(102, 2, "Two", "Overview two", "2024-01-08", 7.2),
            ),
            (
                3,
                episode_response(103, 3, "Three", "Overview three", "2024-01-15", 7.3),
            ),
        ]);

        let merged = tmdb_episode_response_for_target(&episodes, &target).unwrap();

        assert_eq!(merged.id, Some(101));
        assert_eq!(merged.episode_number, Some(1));
        assert_eq!(merged.name.as_deref(), Some("One / Two / Three"));
        assert_eq!(
            merged.overview.as_deref(),
            Some("Overview one / Overview two / Overview three")
        );
        assert_eq!(merged.air_date.as_deref(), Some("2024-01-01"));
        assert_eq!(merged.vote_average, Some(7.1));
    }

    #[test]
    fn episode_tmdb_lookup_errors_are_not_treated_as_missing_results() {
        let mut episodes = HashMap::new();

        let result = record_tmdb_episode_fetch(
            Err(anyhow::anyhow!("temporary TMDb failure")),
            1,
            &mut episodes,
        );

        assert!(result.is_err());
        assert!(episodes.is_empty());
        assert!(record_tmdb_episode_fetch(Ok(None), 1, &mut episodes).is_ok());
    }

    #[test]
    fn tmdb_episode_group_type_matches_jellyfin_display_orders() {
        assert_eq!(tmdb_episode_group_type(Some("originalAirDate")), Some(1));
        assert_eq!(tmdb_episode_group_type(Some("absolute")), Some(2));
        assert_eq!(tmdb_episode_group_type(Some("dvd")), Some(3));
        assert_eq!(tmdb_episode_group_type(Some("digital")), Some(4));
        assert_eq!(tmdb_episode_group_type(Some("storyArc")), Some(5));
        assert_eq!(tmdb_episode_group_type(Some("production")), Some(6));
        assert_eq!(tmdb_episode_group_type(Some("tv")), Some(7));
        assert_eq!(tmdb_episode_group_type(Some("airdate")), None);
        assert_eq!(tmdb_episode_group_type(None), None);
    }

    #[test]
    fn tmdb_seasons_fallback_requires_a_season_group_name() {
        assert!(tmdb_episode_group_name_matches(Some("Seasons"), "Seasons"));
        assert!(tmdb_episode_group_name_matches(Some("季度"), "Seasons"));
        assert!(!tmdb_episode_group_name_matches(
            Some("Production"),
            "Seasons"
        ));
    }

    #[test]
    fn tmdb_episode_group_mapping_uses_zero_based_episode_order_like_jellyfin() {
        let group = TmdbEpisodeGroupCollection {
            groups: vec![TmdbEpisodeGroup {
                order: 1,
                episodes: vec![TmdbEpisodeGroupEpisode {
                    order: 74,
                    episode_number: 23,
                    season_number: 2,
                }],
            }],
        };

        assert_eq!(
            resolve_tmdb_episode_group_mapping(&group, 1, 75),
            Some((2, 23))
        );
        assert_eq!(resolve_tmdb_episode_group_mapping(&group, 1, 74), None);
    }

    #[test]
    fn tmdb_seasons_group_maps_local_second_season_to_tmdb_episode_offset() {
        let group = TmdbEpisodeGroupCollection {
            groups: vec![TmdbEpisodeGroup {
                order: 2,
                episodes: vec![TmdbEpisodeGroupEpisode {
                    order: 0,
                    episode_number: 13,
                    season_number: 1,
                }],
            }],
        };

        assert_eq!(
            resolve_tmdb_episode_group_mapping(&group, 2, 1),
            Some((1, 13))
        );
    }

    fn episode_response(
        id: i64,
        episode_number: i64,
        name: &str,
        overview: &str,
        air_date: &str,
        vote_average: f64,
    ) -> EpisodeTmdbResponse {
        EpisodeTmdbResponse {
            id: Some(id),
            episode_number: Some(episode_number),
            name: Some(name.to_string()),
            overview: Some(overview.to_string()),
            still_path: None,
            air_date: Some(air_date.to_string()),
            vote_average: Some(vote_average),
            guest_stars: Vec::new(),
            crew: Vec::new(),
            credits: None,
            external_ids: None,
            videos: None,
        }
    }

    #[test]
    fn tmdb_episode_trailers_follow_jellyfin_video_filter() {
        let mut episode = episode_response(101, 1, "One", "Overview", "2024-01-01", 7.1);
        episode.videos = Some(EpisodeTmdbVideos {
            results: vec![
                EpisodeTmdbVideo {
                    key: "trailer".to_string(),
                    name: "Trailer".to_string(),
                    site: "YouTube".to_string(),
                    video_type: "Trailer".to_string(),
                },
                EpisodeTmdbVideo {
                    key: "teaser".to_string(),
                    name: "Teaser".to_string(),
                    site: "youtube".to_string(),
                    video_type: "teaser".to_string(),
                },
                EpisodeTmdbVideo {
                    key: "clip".to_string(),
                    name: "Clip".to_string(),
                    site: "YouTube".to_string(),
                    video_type: "Clip".to_string(),
                },
            ],
        });

        let trailers = episode_remote_trailers(&episode);
        assert_eq!(trailers.len(), 2);
        assert_eq!(
            trailers[0]["Url"],
            "https://www.youtube.com/watch?v=trailer"
        );
        assert_eq!(trailers[1]["Name"], "Teaser");
    }

    #[test]
    fn episode_title_candidate_rejects_series_title_year_from_tmdb() {
        let path = "/media/镖人 (2023) {tmdb-107463}/Season 1/镖人.2023.S01E01.第1集.2160p.WEB-DL.H265.mp4";
        assert_eq!(
            episode_title_candidate(Some("镖人 2023"), "镖人 2023", "镖人", Some(2023), 1, path)
                .as_deref(),
            Some("第1集")
        );
    }

    #[test]
    fn episode_title_candidate_accepts_specific_tmdb_episode_name() {
        let path = "/media/镖人/Season 1/镖人.2023.S01E02.第2集.1080p.mkv";
        assert_eq!(
            episode_title_candidate(Some("双头蛇"), "镖人 2023", "镖人", Some(2023), 2, path)
                .as_deref(),
            Some("双头蛇")
        );
    }

    #[test]
    fn technical_filename_fragment_is_replaceable_episode_title() {
        assert!(is_replaceable_episode_title(
            "chs jpn][F17589F6",
            "攻壳机动队 STAND ALONE COMPLEX",
            Some(2002),
            "/media/攻壳机动队/Season 1/E01.mkv",
        ));
        assert!(!is_replaceable_episode_title(
            "硝烟弹雨",
            "攻壳机动队 STAND ALONE COMPLEX",
            Some(2002),
            "/media/攻壳机动队/Season 1/E01.mkv",
        ));
    }

    #[test]
    fn jojo_filename_prefix_is_replaceable_by_tmdb_episode_title() {
        let path = "/media/JOJO/Season 6/套马的汉子 - S06E04.(mp4).strm";
        assert!(is_replaceable_episode_title(
            "套马的汉子",
            "JOJO的奇妙冒险",
            Some(2012),
            path,
        ));
        assert_eq!(
            episode_title_candidate(
                Some("恶魔之掌"),
                "套马的汉子",
                "JOJO的奇妙冒险",
                Some(2012),
                4,
                path,
            )
            .as_deref(),
            Some("恶魔之掌")
        );
    }

    #[test]
    fn local_episode_title_from_path_uses_text_after_episode_marker() {
        assert_eq!(
            local_episode_title_from_path(
                "/media/show/Season 1/镖人.2023.S01E13.真相.2160p.WEB-DL.mkv"
            )
            .as_deref(),
            Some("真相")
        );
    }

    #[test]
    fn detects_chinese_and_non_chinese_overviews() {
        assert!(language_prefers_chinese("zh-CN"));
        assert!(overview_contains_chinese("这是一段中文简介。"));
        assert!(!overview_contains_chinese(
            "A young hero leaves home to save the village."
        ));
        assert!(!overview_contains_chinese("主人公は村を救うために旅立つ。"));
        assert!(overview_contains_chinese(
            "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。"
        ));
        assert!(overview_is_simplified_chinese(
            "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。"
        ));
        assert!(overview_needs_chinese_backfill(
            Some("A young hero leaves home to save the village."),
            "zh-CN"
        ));
        assert!(overview_needs_chinese_backfill(Some(""), "zh-CN"));
        assert!(overview_needs_chinese_backfill(None, "zh-CN"));
        assert!(overview_needs_chinese_backfill(
            Some("主人公は村を救うために旅立つ。"),
            "zh-CN"
        ));
        assert!(overview_needs_chinese_backfill(
            Some("少年离开家乡拯救村庄。\n[简介原文]\n主人公は村を救うために旅立つ。"),
            "zh-CN"
        ));
        assert!(!overview_needs_chinese_backfill(
            Some("这是一段中文简介。"),
            "zh-CN"
        ));
        assert!(!overview_needs_chinese_backfill(
            Some(
                "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。"
            ),
            "zh-CN"
        ));
        assert!(!overview_needs_chinese_backfill(
            Some("A young hero leaves home to save the village."),
            "en-US"
        ));
        assert_eq!(
            parse_translated_overview(r#"{"overview":"少年离开家乡拯救村庄。"}"#).as_deref(),
            Some("少年离开家乡拯救村庄。")
        );
        let batch = parse_translated_overview_batch(
            r#"{"items":[{"id":"1","overview":"第二段简介。"},{"id":"0","overview":"第一段简介。"}]}"#,
            2,
        );
        assert_eq!(batch.get("0").map(String::as_str), Some("第一段简介。"));
        assert_eq!(batch.get("1").map(String::as_str), Some("第二段简介。"));
        assert_eq!(OVERVIEW_TRANSLATION_BATCH_SIZE, 8);
    }

    #[test]
    fn llm_proxy_url_is_optional_and_accepts_socks_or_http() {
        assert!(normalize_tmdb_llm_proxy_url("").unwrap().is_none());
        assert_eq!(
            normalize_tmdb_llm_proxy_url("socks5h://127.0.0.1:18082")
                .unwrap()
                .as_deref(),
            Some("socks5h://127.0.0.1:18082")
        );
        assert_eq!(
            normalize_tmdb_llm_proxy_url("http://127.0.0.1:18082")
                .unwrap()
                .as_deref(),
            Some("http://127.0.0.1:18082")
        );
        assert!(normalize_tmdb_llm_proxy_url("ftp://127.0.0.1:18082").is_err());
    }

    #[tokio::test]
    async fn translates_non_chinese_overview_with_mocked_llm() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let base_url = spawn_mock_llm_server(
            r#"{"choices":[{"message":{"content":"{\"overview\":\"少年离开家乡拯救村庄。\"}"}}]}"#,
        )
        .await;
        crate::db::settings::set(&db, TMDB_LLM_ENABLED_KEY, "true")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_API_KEY_KEY, "test-key")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_BASE_URL_KEY, &base_url)
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_MODEL_KEY, "test-model")
            .await
            .unwrap();

        let client = reqwest::Client::new();
        let translated = localize_tmdb_overview(
            &db,
            &client,
            "A young hero leaves home to save the village.",
            "zh-CN",
        )
        .await;
        assert_eq!(translated, "少年离开家乡拯救村庄。");

        let unchanged = localize_tmdb_overview(&db, &client, "这是一段中文简介。", "zh-CN").await;
        assert_eq!(unchanged, "这是一段中文简介。");
    }

    #[tokio::test]
    async fn keeps_original_overview_when_llm_is_disabled_or_errors() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let client = reqwest::Client::new();
        crate::db::settings::set(&db, TMDB_LLM_ENABLED_KEY, "false")
            .await
            .unwrap();
        let original = "A young hero leaves home to save the village.";
        assert_eq!(
            localize_tmdb_overview(&db, &client, original, "zh-CN").await,
            original
        );

        let base_url = spawn_mock_llm_server("not-json").await;
        crate::db::settings::set(&db, TMDB_LLM_ENABLED_KEY, "true")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_API_KEY_KEY, "test-key")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_BASE_URL_KEY, &base_url)
            .await
            .unwrap();
        assert_eq!(
            localize_tmdb_overview(&db, &client, original, "zh-CN").await,
            original
        );

        let config = load_tmdb_llm_config(&db).await;
        assert!(
            llm_translate_overview_to_zh(&client, &config, original)
                .await
                .is_none()
        );
        let _ = TmdbLlmConfig {
            enabled: false,
            api_key: String::new(),
            base_url: String::new(),
            model: String::new(),
            proxy: None,
        };
    }

    #[tokio::test]
    async fn chinese_overview_refresh_selects_empty_and_latin_overviews_without_locking() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_overview_item(&db, "movie-en", "Movie", Some("English overview only.")).await;
        insert_overview_item(&db, "movie-zh", "Movie", Some("中文简介")).await;
        insert_overview_item(&db, "movie-empty", "Series", None).await;
        insert_overview_item(
            &db,
            "episode-en",
            "Episode",
            Some("Latin only episode plot."),
        )
        .await;

        let ids = item_ids_needing_chinese_overview_refresh(&db)
            .await
            .unwrap();
        assert!(ids.contains(&"movie-en".to_string()));
        assert!(ids.contains(&"movie-empty".to_string()));
        assert!(ids.contains(&"episode-en".to_string()));
        assert!(!ids.contains(&"movie-zh".to_string()));

        let locked = crate::entities::media_items::Entity::find_by_id("movie-en")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(locked.lock_data, 0);
    }

    async fn insert_overview_item(
        db: &sea_orm::DatabaseConnection,
        id: &str,
        item_type: &str,
        overview: Option<&str>,
    ) {
        crate::entities::media_items::Entity::insert(crate::entities::media_items::ActiveModel {
            id: sea_orm::Set(id.to_string()),
            title: sea_orm::Set(id.to_string()),
            path: sea_orm::Set(id.to_string()),
            library_id: sea_orm::Set(String::new()),
            parent_id: sea_orm::Set(String::new()),
            item_type: sea_orm::Set(item_type.to_string()),
            is_folder: sea_orm::Set(0),
            is_public: sea_orm::Set(1),
            overview: sea_orm::Set(overview.map(ToString::to_string)),
            lock_data: sea_orm::Set(0),
            modified_at: sea_orm::Set(1),
            created_at: sea_orm::Set(1),
            updated_at: sea_orm::Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn insert_library_overview_item(
        db: &sea_orm::DatabaseConnection,
        id: &str,
        item_type: &str,
        library_id: &str,
        overview: Option<&str>,
    ) {
        crate::entities::media_items::Entity::insert(crate::entities::media_items::ActiveModel {
            id: sea_orm::Set(id.to_string()),
            title: sea_orm::Set(id.to_string()),
            path: sea_orm::Set(format!("/media/{id}")),
            library_id: sea_orm::Set(library_id.to_string()),
            parent_id: sea_orm::Set(library_id.to_string()),
            item_type: sea_orm::Set(item_type.to_string()),
            is_folder: sea_orm::Set(0),
            is_public: sea_orm::Set(1),
            overview: sea_orm::Set(overview.map(ToString::to_string)),
            lock_data: sea_orm::Set(0),
            modified_at: sea_orm::Set(1),
            created_at: sea_orm::Set(1),
            updated_at: sea_orm::Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn spawn_mock_tmdb_movie_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0_u8; 8192];
                let read = tokio::io::AsyncReadExt::read(&mut socket, &mut buf)
                    .await
                    .unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (id, title, overview) = if request.contains("/movie/12") {
                    (12, "Movie Two", "The second hero protects the village.")
                } else if request.contains("/movie/13") {
                    (13, "Movie Three", "The third hero returns home.")
                } else {
                    (11, "Movie One", "The first hero leaves home.")
                };
                let body = format!(
                    "{{\"id\":{id},\"title\":\"{title}\",\"overview\":\"{overview}\",\"release_date\":\"2010-01-01\"}}"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    async fn spawn_mock_llm_server(body: &'static str) -> String {
        spawn_counting_llm_server(
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            body,
        )
        .await
    }

    async fn configure_test_llm(
        db: &sea_orm::DatabaseConnection,
        base_url: &str,
        proxy: Option<&str>,
    ) {
        crate::db::settings::set(db, TMDB_LLM_ENABLED_KEY, "true")
            .await
            .unwrap();
        crate::db::settings::set(db, TMDB_LLM_API_KEY_KEY, "test-key")
            .await
            .unwrap();
        crate::db::settings::set(db, TMDB_LLM_BASE_URL_KEY, base_url)
            .await
            .unwrap();
        crate::db::settings::set(db, TMDB_LLM_MODEL_KEY, "test-model")
            .await
            .unwrap();
        if let Some(proxy) = proxy {
            crate::db::settings::set(db, TMDB_LLM_PROXY_KEY, proxy)
                .await
                .unwrap();
        } else {
            let _ = crate::db::settings::delete(db, TMDB_LLM_PROXY_KEY).await;
        }
    }

    async fn spawn_counting_llm_server(
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        body: &'static str,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0_u8; 16_384];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    async fn spawn_http_proxy_llm_server(
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        body: &'static str,
    ) -> String {
        spawn_counting_llm_server(hits, body).await
    }

    #[tokio::test]
    async fn batches_multiple_overviews_into_one_llm_request() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"items\":[{\"id\":\"0\",\"overview\":\"第一位英雄离开家乡。\"},{\"id\":\"1\",\"overview\":\"第二位英雄守护村庄。\"},{\"id\":\"2\",\"overview\":\"第三位英雄返回家园。\"}]}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let config = load_tmdb_llm_config(&db).await;
        let sources = vec![
            "The first hero leaves home.".to_string(),
            "The second hero protects the village.".to_string(),
            "The third hero returns home.".to_string(),
        ];
        let translated =
            llm_translate_overviews_to_zh(&reqwest::Client::new(), &config, &sources).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            translated.get(&sources[0]).map(String::as_str),
            Some("第一位英雄离开家乡。")
        );
        assert_eq!(
            translated.get(&sources[1]).map(String::as_str),
            Some("第二位英雄守护村庄。")
        );
        assert_eq!(
            translated.get(&sources[2]).map(String::as_str),
            Some("第三位英雄返回家园。")
        );

        hits.store(0, std::sync::atomic::Ordering::SeqCst);
        let cache =
            prefetch_overview_translations(&db, &reqwest::Client::new(), "zh-CN", sources.clone())
                .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            cache.get(&sources[2]).and_then(|value| value.as_deref()),
            Some("第三位英雄返回家园。")
        );
    }

    #[tokio::test]
    async fn llm_proxy_is_optional_and_limited_to_llm_requests() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        let proxy_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tmdb_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let proxy_url = spawn_http_proxy_llm_server(
            proxy_hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"overview\":\"少年离开家乡拯救村庄。\"}"}}]}"#,
        )
        .await;
        let tmdb_base = spawn_counting_llm_server(tmdb_hits.clone(), r#"{"ok":true}"#).await;

        configure_test_llm(&db, "http://127.0.0.1:1", None).await;
        let direct = localize_tmdb_overview(
            &db,
            &reqwest::Client::new(),
            "A young hero leaves home to save the village.",
            "zh-CN",
        )
        .await;
        assert_eq!(direct, "A young hero leaves home to save the village.");
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        configure_test_llm(&db, "http://llm.example.invalid", Some(&proxy_url)).await;
        let translated = localize_tmdb_overview(
            &db,
            &reqwest::Client::new(),
            "A young hero leaves home to save the village.",
            "zh-CN",
        )
        .await;
        assert_eq!(translated, "少年离开家乡拯救村庄。");
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let tmdb_response = reqwest::Client::new()
            .get(format!("{tmdb_base}/3/movie/1"))
            .send()
            .await
            .unwrap();
        assert!(tmdb_response.status().is_success());
        assert_eq!(tmdb_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn initial_scan_nfo_stream_languages_still_get_chinese_episode_overviews() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "initial_scan_nfo_stream_languages",
            "南方公园",
            SOUTH_PARK_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(&db, &fixture, None, None).await;

        let parsed = parse_sidecar_metadata_for_item(&fixture.episode_path, "Episode").await;
        assert_eq!(parsed.preferred_metadata_language, None);
        let stored = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.preferred_metadata_language, None);
        assert_eq!(stored.lock_data, 0);

        let tmdb_base = spawn_mock_tmdb_episode_server().await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(false),
        )
        .await
        .unwrap();

        let refreshed = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.overview.as_deref(),
            Some("南方公园的男孩们遇到了外星人。")
        );
        assert_eq!(refreshed.lock_data, 0);
        assert_stream_languages_preserved(&db, &fixture.episode_id).await;
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_refresh_repairs_stored_stream_language_and_backfills_chinese_overview() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "daily_refresh_stored_stream_language",
            "我的英雄学院",
            MY_HERO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("jpn"),
            Some("Izuku Midoriya dreams of becoming a hero."),
        )
        .await;
        MediaItems::update(media_items::ActiveModel {
            id: Set(fixture.episode_id.clone()),
            tmdb_metadata_version: Set(4),
            premiere_date: Set(Some("2016-04-03".to_string())),
            production_year: Set(Some(2016)),
            ..Default::default()
        })
        .exec(&db)
        .await
        .unwrap();
        crate::db::provider_ids::upsert(&db, &fixture.episode_id, "Tmdb", "62085")
            .await
            .unwrap();

        let repaired = repair_stream_derived_metadata_languages(&db).await.unwrap();
        assert!(repaired >= 1);
        let repaired_item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(repaired_item.preferred_metadata_language, None);

        let tmdb_base = spawn_mock_tmdb_episode_server().await;
        let refreshed =
            batch_fetch_episode_tmdb(&db, "test-key", &reqwest::Client::new(), Some(&tmdb_base))
                .await
                .unwrap();
        assert!(refreshed >= 1);

        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            item.overview.as_deref(),
            Some("南方公园的男孩们遇到了外星人。")
        );
        assert_eq!(item.preferred_metadata_language, None);
        assert_eq!(item.lock_data, 0);
        assert_stream_languages_preserved(&db, &fixture.episode_id).await;
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_refresh_preserves_existing_chinese_overview_with_stream_language_nfo() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "preserve_chinese_overview_stream_language",
            "假面骑士Kabuto",
            KABUTO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("jpn"),
            Some("天道总司以假面骑士Kabuto的身份战斗。"),
        )
        .await;

        repair_stream_derived_metadata_language(&db, &fixture.episode_id)
            .await
            .unwrap();
        let tmdb_base = spawn_mock_tmdb_episode_server().await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(true),
        )
        .await
        .unwrap();

        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            item.overview.as_deref(),
            Some("天道总司以假面骑士Kabuto的身份战斗。")
        );
        assert_eq!(item.lock_data, 0);
        assert_stream_languages_preserved(&db, &fixture.episode_id).await;
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_replace_refresh_keeps_existing_chinese_overview_without_retranslating() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "daily_replace_keeps_chinese_overview",
            "假面骑士Kabuto",
            KABUTO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("jpn"),
            Some("天道总司以假面骑士Kabuto的身份战斗。"),
        )
        .await;
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"overview\":\"不应写入的新译文。\"}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let tmdb_base =
            spawn_mock_tmdb_episode_server_with_overview("主人公は仮面ライダーカブトとして戦う。")
                .await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(false),
        )
        .await
        .unwrap();

        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            item.overview.as_deref(),
            Some("天道总司以假面骑士Kabuto的身份战斗。")
        );
        assert_eq!(item.lock_data, 0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_replace_refresh_keeps_chinese_overview_with_inline_japanese_names() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        const OVERVIEW: &str = "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。历经每一次的成长，龙套开始认为自己的超能力是危险的存在，为了不让超能力失控，龙套无意识的压抑著情感。虽然只想平凡的度过每一天，但各种麻烦却接二连三找上他，随着被压抑的情感在内心一点点膨胀，龙套体内积累的力量似乎也正蠢蠢欲动......";
        let fixture = episode_nfo_fixture(
            "daily_replace_keeps_inline_japanese_chinese_overview",
            "灵能百分百",
            KABUTO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(&db, &fixture, Some("jpn"), Some(OVERVIEW)).await;
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"overview\":\"不应写入的新译文。\"}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let tmdb_base =
            spawn_mock_tmdb_episode_server_with_overview("主人公は村を救うために旅立つ。").await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(false),
        )
        .await
        .unwrap();

        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.overview.as_deref(), Some(OVERVIEW));
        assert_eq!(item.lock_data, 0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_refresh_skips_translator_for_chinese_episode_selected_for_missing_image() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "daily_skip_chinese_episode_missing_image",
            "假面骑士Kabuto",
            KABUTO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("jpn"),
            Some("天道总司以假面骑士Kabuto的身份战斗。"),
        )
        .await;
        MediaItems::update(media_items::ActiveModel {
            id: Set(fixture.season_id.clone()),
            overview: Set(Some("第一季讲述天道总司的战斗。".to_string())),
            tmdb_metadata_version: Set(4),
            production_year: Set(Some(2006)),
            premiere_date: Set(Some("2006-01-29".to_string())),
            ..Default::default()
        })
        .exec(&db)
        .await
        .unwrap();
        MediaItems::update(media_items::ActiveModel {
            id: Set(fixture.episode_id.clone()),
            tmdb_metadata_version: Set(4),
            production_year: Set(Some(2006)),
            premiere_date: Set(Some("2006-01-29".to_string())),
            ..Default::default()
        })
        .exec(&db)
        .await
        .unwrap();
        crate::db::provider_ids::upsert(&db, &fixture.episode_id, "Tmdb", "62085")
            .await
            .unwrap();
        crate::db::provider_ids::upsert(&db, &fixture.season_id, "Tmdb", "2190")
            .await
            .unwrap();

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"overview\":\"不应翻译已有中文简介。\"}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let tmdb_base =
            spawn_mock_tmdb_episode_server_with_overview("主人公は仮面ライダーカブトとして戦う。")
                .await;
        let refreshed = batch_fetch_episode_tmdb_unlocked(
            &db,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
        )
        .await
        .unwrap();
        assert!(refreshed >= 1);

        let episode = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            episode.overview.as_deref(),
            Some("天道总司以假面骑士Kabuto的身份战斗。")
        );
        assert_eq!(episode.lock_data, 0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn daily_refresh_skips_translator_for_chinese_season_selected_for_missing_image() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "daily_skip_chinese_season_missing_image",
            "假面骑士Kabuto",
            KABUTO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("jpn"),
            Some("天道总司以假面骑士Kabuto的身份战斗。"),
        )
        .await;
        MediaItems::update(media_items::ActiveModel {
            id: Set(fixture.season_id.clone()),
            overview: Set(Some("第一季讲述天道总司的战斗。".to_string())),
            season_number: Set(Some(1)),
            ..Default::default()
        })
        .exec(&db)
        .await
        .unwrap();
        MediaItems::update(media_items::ActiveModel {
            id: Set(fixture.episode_id.clone()),
            tmdb_metadata_version: Set(4),
            production_year: Set(Some(2006)),
            premiere_date: Set(Some("2006-01-29".to_string())),
            ..Default::default()
        })
        .exec(&db)
        .await
        .unwrap();
        crate::db::provider_ids::upsert(&db, &fixture.episode_id, "Tmdb", "62085")
            .await
            .unwrap();

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"overview\":\"不应翻译已有中文季简介。\"}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let tmdb_base =
            spawn_mock_tmdb_episode_server_with_overview("第一シーズンは主人公の戦いを描く。")
                .await;
        batch_fetch_episode_tmdb_unlocked(
            &db,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
        )
        .await
        .unwrap();

        let season = MediaItems::find_by_id(&fixture.season_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            season.overview.as_deref(),
            Some("第一季讲述天道总司的战斗。")
        );
        assert_eq!(season.lock_data, 0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn movie_overview_backfill_batches_translations_and_skips_chinese() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        insert_library_overview_item(
            &db,
            "movie-en-1",
            "Movie",
            "movies",
            Some("The first hero leaves home."),
        )
        .await;
        insert_library_overview_item(
            &db,
            "movie-en-2",
            "Movie",
            "movies",
            Some("The second hero protects the village."),
        )
        .await;
        insert_library_overview_item(
            &db,
            "movie-zh",
            "Movie",
            "movies",
            Some("第三位英雄返回家园。"),
        )
        .await;
        crate::db::provider_ids::upsert(&db, "movie-en-1", "Tmdb", "11")
            .await
            .unwrap();
        crate::db::provider_ids::upsert(&db, "movie-en-2", "Tmdb", "12")
            .await
            .unwrap();
        crate::db::provider_ids::upsert(&db, "movie-zh", "Tmdb", "13")
            .await
            .unwrap();

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm_base = spawn_counting_llm_server(
            hits.clone(),
            r#"{"choices":[{"message":{"content":"{\"items\":[{\"id\":\"0\",\"overview\":\"第一位英雄离开家乡。\"},{\"id\":\"1\",\"overview\":\"第二位英雄守护村庄。\"}]}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let tmdb_base = spawn_mock_tmdb_movie_server().await;
        let mut library_options = HashMap::new();
        library_options.insert("movies".to_string(), TmdbLibraryProviderOptions::default());
        refresh_non_chinese_item_overviews(
            &db,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            &library_options,
        )
        .await
        .unwrap();

        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        let first = MediaItems::find_by_id("movie-en-1")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let second = MediaItems::find_by_id("movie-en-2")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let chinese = MediaItems::find_by_id("movie-zh")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.overview.as_deref(), Some("第一位英雄离开家乡。"));
        assert_eq!(second.overview.as_deref(), Some("第二位英雄守护村庄。"));
        assert_eq!(chinese.overview.as_deref(), Some("第三位英雄返回家园。"));
        assert_eq!(first.lock_data, 0);
        assert_eq!(chinese.lock_data, 0);
    }

    #[tokio::test]
    async fn incomplete_batch_translation_does_not_store_japanese_overview() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "incomplete_batch_japanese_overview",
            "我的英雄学院",
            MY_HERO_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(&db, &fixture, Some("jpn"), None).await;
        let llm_base = spawn_mock_llm_server(
            r#"{"choices":[{"message":{"content":"{\"items\":[{\"id\":\"0\",\"overview\":\"主人公は村を救うために旅立つ。\"}]}"}}]}"#,
        )
        .await;
        configure_test_llm(&db, &llm_base, None).await;
        let sources = vec![
            "The first hero leaves home.".to_string(),
            "主人公は村を救うために旅立つ。".to_string(),
        ];
        let cache =
            prefetch_overview_translations(&db, &reqwest::Client::new(), "zh-CN", sources).await;
        assert!(cache.values().all(Option::is_none));

        let tmdb_base =
            spawn_mock_tmdb_episode_server_with_overview("主人公は村を救うために旅立つ。").await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(true),
        )
        .await
        .unwrap();
        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            item.overview.as_deref().is_none_or(|overview| {
                overview.trim().is_empty()
                    || !crate::bangumi::overview_contains_japanese_kana(overview)
            }),
            "Japanese source must not be stored after a failed translation: {:?}",
            item.overview
        );
        let _ = fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn english_tmdb_overview_is_translated_when_chinese_tmdb_text_is_missing() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        let fixture = episode_nfo_fixture(
            "translate_english_tmdb_overview",
            "南方公园",
            SOUTH_PARK_EPISODE_NFO,
        );
        persist_scanned_episode_fixture(
            &db,
            &fixture,
            Some("eng"),
            Some("The boys encounter aliens."),
        )
        .await;
        let llm_base = spawn_mock_llm_server(
            r#"{"choices":[{"message":{"content":"{\"overview\":\"男孩们遇到了外星人。\"}"}}]}"#,
        )
        .await;
        crate::db::settings::set(&db, TMDB_LLM_ENABLED_KEY, "true")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_API_KEY_KEY, "test-key")
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_BASE_URL_KEY, &llm_base)
            .await
            .unwrap();
        crate::db::settings::set(&db, TMDB_LLM_MODEL_KEY, "test-model")
            .await
            .unwrap();

        let tmdb_base = spawn_mock_tmdb_episode_server_with_overview(
            "The boys encounter aliens in South Park.",
        )
        .await;
        fetch_and_apply_episode_tmdb_metadata(
            &db,
            &fixture.episode_id,
            "test-key",
            &reqwest::Client::new(),
            Some(&tmdb_base),
            MetadataRefreshPolicy::automatic(true),
        )
        .await
        .unwrap();

        let item = MediaItems::find_by_id(&fixture.episode_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.overview.as_deref(), Some("男孩们遇到了外星人。"));
        assert_eq!(item.lock_data, 0);
        let _ = fs::remove_dir_all(&fixture.root);
    }

    const SOUTH_PARK_EPISODE_NFO: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?>
<episodedetails>
  <title>Cartman Gets an Anal Probe</title>
  <season>1</season>
  <episode>1</episode>
  <plot>The boys encounter aliens in South Park.</plot>
  <fileinfo>
    <streamdetails>
      <video><codec>h264</codec><width>1920</width><height>1080</height></video>
      <audio><codec>aac</codec><language>eng</language><channels>2</channels></audio>
      <subtitle><language>chi</language></subtitle>
    </streamdetails>
  </fileinfo>
</episodedetails>
"#;

    const MY_HERO_EPISODE_NFO: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?>
<episodedetails>
  <title>Izuku Midoriya: Origin</title>
  <season>1</season>
  <episode>1</episode>
  <plot>Izuku Midoriya dreams of becoming a hero.</plot>
  <fileinfo>
    <streamdetails>
      <audio><codec>aac</codec><language>jpn</language></audio>
      <subtitle><language>chi</language></subtitle>
    </streamdetails>
  </fileinfo>
</episodedetails>
"#;

    const KABUTO_EPISODE_NFO: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?>
<episodedetails>
  <title>The Strongest Man</title>
  <season>1</season>
  <episode>1</episode>
  <plot>Tendou Souji transforms into Kamen Rider Kabuto.</plot>
  <fileinfo>
    <streamdetails>
      <audio><codec>ac3</codec><language>jpn</language></audio>
      <subtitle><language>chi</language></subtitle>
    </streamdetails>
  </fileinfo>
</episodedetails>
"#;

    struct EpisodeNfoFixture {
        root: PathBuf,
        episode_path: PathBuf,
        series_id: String,
        season_id: String,
        episode_id: String,
        series_title: String,
    }

    fn episode_nfo_fixture(name: &str, series_title: &str, nfo: &str) -> EpisodeNfoFixture {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jellyfin-rs-nfo-lang-{name}-{nonce}"));
        let season = root.join(series_title).join("Season 01");
        fs::create_dir_all(&season).unwrap();
        fs::write(
            root.join(series_title).join("tvshow.nfo"),
            format!("<tvshow><title>{series_title}</title><tmdbid>2190</tmdbid></tvshow>"),
        )
        .unwrap();
        let episode_path = season.join(format!("{series_title} S01E01.strm"));
        fs::write(&episode_path, "https://example.test/episode.mkv").unwrap();
        fs::write(episode_path.with_extension("nfo"), nfo).unwrap();
        EpisodeNfoFixture {
            series_id: format!("series-{name}-{nonce}"),
            season_id: format!("season-{name}-{nonce}"),
            episode_id: format!("episode-{name}-{nonce}"),
            episode_path,
            series_title: series_title.to_string(),
            root,
        }
    }

    async fn persist_scanned_episode_fixture(
        db: &sea_orm::DatabaseConnection,
        fixture: &EpisodeNfoFixture,
        stored_language: Option<&str>,
        stored_overview: Option<&str>,
    ) {
        let parsed = parse_sidecar_metadata_for_item(&fixture.episode_path, "Episode").await;
        upsert_media_item(
            db,
            &ScannedMediaItem {
                id: fixture.series_id.clone(),
                title: fixture.series_title.clone(),
                path: fixture
                    .root
                    .join(&fixture.series_title)
                    .to_string_lossy()
                    .into_owned(),
                library_id: "tv".to_string(),
                parent_id: "tv".to_string(),
                item_type: "Series".to_string(),
                is_folder: true,
                modified_at: 1,
                created_at: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        upsert_media_item(
            db,
            &ScannedMediaItem {
                id: fixture.season_id.clone(),
                title: "Season 1".to_string(),
                path: fixture
                    .episode_path
                    .parent()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                library_id: "tv".to_string(),
                parent_id: fixture.series_id.clone(),
                item_type: "Season".to_string(),
                is_folder: true,
                season_number: Some(1),
                modified_at: 1,
                created_at: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        upsert_media_item(
            db,
            &ScannedMediaItem {
                id: fixture.episode_id.clone(),
                title: parsed
                    .title
                    .clone()
                    .unwrap_or_else(|| "Episode".to_string()),
                path: fixture.episode_path.to_string_lossy().into_owned(),
                library_id: "tv".to_string(),
                parent_id: fixture.season_id.clone(),
                item_type: "Episode".to_string(),
                overview: stored_overview
                    .map(ToString::to_string)
                    .or(parsed.overview.clone()),
                preferred_metadata_language: stored_language
                    .map(ToString::to_string)
                    .or(parsed.preferred_metadata_language.clone()),
                season_number: parsed.season_number.or(Some(1)),
                episode_number: parsed.episode_number.or(Some(1)),
                premiere_date: parsed.premiere_date.clone(),
                lock_data: Some(false),
                modified_at: 1,
                created_at: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::db::provider_ids::upsert(db, &fixture.series_id, "Tmdb", "2190")
            .await
            .unwrap();
        insert_stream(db, &fixture.episode_id, 1, "Audio", "jpn").await;
        insert_stream(db, &fixture.episode_id, 2, "Subtitle", "chi").await;
        if stored_language == Some("eng") {
            // Keep the English audio language used by South Park fixtures.
            MediaStreams::update(media_streams::ActiveModel {
                id: Set(format!("{}-1", fixture.episode_id)),
                language: Set(Some("eng".to_string())),
                ..Default::default()
            })
            .exec(db)
            .await
            .unwrap();
        }
    }

    async fn insert_stream(
        db: &sea_orm::DatabaseConnection,
        item_id: &str,
        index: i64,
        stream_type: &str,
        language: &str,
    ) {
        MediaStreams::insert(media_streams::ActiveModel {
            id: Set(format!("{item_id}-{index}")),
            item_id: Set(item_id.to_string()),
            stream_index: Set(index),
            stream_type: Set(stream_type.to_string()),
            language: Set(Some(language.to_string())),
            is_default: Set(0),
            is_forced: Set(0),
            is_hearing_impaired: Set(0),
            is_external: Set(0),
            created_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn assert_stream_languages_preserved(db: &sea_orm::DatabaseConnection, item_id: &str) {
        let streams = MediaStreams::find()
            .filter(media_streams::Column::ItemId.eq(item_id))
            .all(db)
            .await
            .unwrap();
        assert!(streams.iter().any(|stream| {
            stream.stream_type == "Audio"
                && matches!(stream.language.as_deref(), Some("eng" | "jpn"))
        }));
        assert!(streams.iter().any(|stream| {
            stream.stream_type == "Subtitle" && stream.language.as_deref() == Some("chi")
        }));
    }

    async fn spawn_mock_tmdb_episode_server() -> String {
        spawn_mock_tmdb_episode_server_with_overview("").await
    }

    async fn spawn_mock_tmdb_episode_server_with_overview(forced_overview: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0_u8; 8192];
                let read = tokio::io::AsyncReadExt::read(&mut socket, &mut buf)
                    .await
                    .unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let overview = if !forced_overview.is_empty() {
                    forced_overview
                } else if request.contains("language=zh-CN") || request.contains("language=zh") {
                    "南方公园的男孩们遇到了外星人。"
                } else {
                    "The boys encounter aliens in South Park."
                };
                let body = format!(
                    "{{\"id\":62085,\"episode_number\":1,\"name\":\"Episode 1\",\"overview\":\"{overview}\",\"air_date\":\"2016-04-03\",\"vote_average\":8.1}}"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }
}
