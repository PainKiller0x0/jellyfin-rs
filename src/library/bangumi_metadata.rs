use anyhow::Context;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, Set};

use crate::{
    bangumi::{
        self, BangumiConfig, BangumiSubject, match_episode, pick_subject_match, subject_matches,
    },
    db::row_ext::QueryResultExt,
    entities::media_items::{self, Entity as MediaItems},
};

pub async fn fill_missing_bangumi(
    db: &DatabaseConnection,
    client: &reqwest::Client,
) -> anyhow::Result<usize> {
    let mut config = bangumi::load_config(db).await;
    if !config.enabled {
        tracing::info!("Bangumi metadata fallback skipped: provider is disabled");
        return Ok(0);
    }
    config.rate_limit = std::time::Duration::from_millis(250);

    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            r#"SELECT mi.id, mi.overview
               FROM media_items mi
               WHERE mi.item_type IN ('Movie', 'Series', 'Season', 'Episode')
                 AND mi.lock_data = 0
                 AND mi.is_public = 1
                 AND (mi.extra_type IS NULL OR btrim(mi.extra_type) = '')
                 AND (
                     mi.overview IS NULL
                     OR btrim(mi.overview) = ''
                     OR mi.overview ~ '[ぁ-ゖァ-ヺ]'
                 )
               ORDER BY CASE mi.item_type
                   WHEN 'Series' THEN 0
                   WHEN 'Movie' THEN 1
                   WHEN 'Season' THEN 2
                   ELSE 3
               END, mi.id"#,
            vec![],
        ))
        .await?;

    let mut filled = 0usize;
    let mut pending = Vec::new();
    for row in rows {
        let Ok(item_id) = row.get_str("id") else {
            continue;
        };
        let overview = row.get_opt_str("overview").ok().flatten();
        if !bangumi::overview_needs_bangumi_retry(overview.as_deref()) {
            continue;
        }
        match plan_bangumi_overview_fill(db, client, &config, &item_id).await {
            Ok(BangumiFillPlan::Done(true)) => filled += 1,
            Ok(BangumiFillPlan::Done(false)) => {}
            Ok(BangumiFillPlan::Translate {
                item,
                overview,
                retrying_existing,
            }) => pending.push((item, overview, retrying_existing)),
            Err(error) => {
                tracing::warn!("Bangumi fallback failed for {item_id}: {error:#}");
            }
        }
    }

    let language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    let cache = crate::library::tmdb_metadata::prefetch_overview_translations(
        db,
        client,
        &language,
        pending
            .iter()
            .map(|(_, overview, _)| bangumi::strip_appended_japanese_original(overview)),
    )
    .await;
    crate::library::tmdb_metadata::with_pretranslated_overviews(cache, async {
        for (item, overview, retrying_existing) in pending {
            match apply_bangumi_overview_fill(db, client, &item, &overview, retrying_existing).await
            {
                Ok(true) => filled += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!("Bangumi fallback failed for {}: {error:#}", item.id);
                }
            }
        }
    })
    .await;
    Ok(filled)
}

enum BangumiFillPlan {
    Done(bool),
    Translate {
        item: media_items::Model,
        overview: String,
        retrying_existing: bool,
    },
}

pub async fn fill_bangumi_overview_for_item(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    item_id: &str,
) -> anyhow::Result<bool> {
    let config = bangumi::load_config(db).await;
    fill_bangumi_overview_for_item_with_config(db, client, &config, item_id).await
}

pub(crate) async fn fill_bangumi_overview_for_item_with_config(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item_id: &str,
) -> anyhow::Result<bool> {
    match plan_bangumi_overview_fill(db, client, config, item_id).await? {
        BangumiFillPlan::Done(filled) => Ok(filled),
        BangumiFillPlan::Translate {
            item,
            overview,
            retrying_existing,
        } => apply_bangumi_overview_fill(db, client, &item, &overview, retrying_existing).await,
    }
}

async fn plan_bangumi_overview_fill(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item_id: &str,
) -> anyhow::Result<BangumiFillPlan> {
    if !config.enabled {
        return Ok(BangumiFillPlan::Done(false));
    }
    let Some(item) = MediaItems::find_by_id(item_id.to_string()).one(db).await? else {
        return Ok(BangumiFillPlan::Done(false));
    };
    if item.lock_data != 0 {
        return Ok(BangumiFillPlan::Done(false));
    }
    if crate::library::tmdb_metadata::metadata_field_locked(&item, "Overview") {
        return Ok(BangumiFillPlan::Done(false));
    }
    if !item_eligible_for_bangumi(&item) {
        return Ok(BangumiFillPlan::Done(false));
    }
    if !bangumi::overview_needs_bangumi_retry(item.overview.as_deref()) {
        return Ok(BangumiFillPlan::Done(false));
    }
    if !matches!(
        item.item_type.as_str(),
        "Movie" | "Series" | "Season" | "Episode"
    ) {
        return Ok(BangumiFillPlan::Done(false));
    }
    if item.item_type == "Season" && item.season_number == Some(0) {
        tracing::debug!("Bangumi fallback skipped specials season for {}", item.id);
        return Ok(BangumiFillPlan::Done(false));
    }

    let retrying_existing = item
        .overview
        .as_deref()
        .is_some_and(bangumi::overview_contains_japanese_kana);
    if let Some(stripped) = stripped_retry_overview(item.overview.as_deref()) {
        let mut active: media_items::ActiveModel = item.clone().into();
        active.overview = Set(Some(stripped));
        active.updated_at = Set(crate::util::now_unix());
        active.update(db).await?;
        return Ok(BangumiFillPlan::Done(true));
    }

    let overview = match item.item_type.as_str() {
        "Episode" => match episode_overview(db, client, config, &item).await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("Bangumi episode fallback failed for {item_id}: {error:#}");
                return Ok(BangumiFillPlan::Done(false));
            }
        },
        "Season" => match season_overview(db, client, config, &item).await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("Bangumi season fallback failed for {item_id}: {error:#}");
                return Ok(BangumiFillPlan::Done(false));
            }
        },
        _ => match subject_overview(db, client, config, &item, None).await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("Bangumi fallback failed for {item_id}: {error:#}");
                return Ok(BangumiFillPlan::Done(false));
            }
        },
    };
    let Some(overview) = overview.filter(|value| !value.trim().is_empty()) else {
        return Ok(BangumiFillPlan::Done(false));
    };
    Ok(BangumiFillPlan::Translate {
        item,
        overview,
        retrying_existing,
    })
}

async fn apply_bangumi_overview_fill(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    item: &media_items::Model,
    overview: &str,
    retrying_existing: bool,
) -> anyhow::Result<bool> {
    let Some(localized) = localize_overview(db, client, overview).await else {
        tracing::warn!(
            "Bangumi overview for {} was left empty because translation failed or the result was still Japanese",
            item.id
        );
        if retrying_existing && item_has_bangumi_id(db, item).await? {
            let mut active: media_items::ActiveModel = item.clone().into();
            active.overview = Set(None);
            active.updated_at = Set(crate::util::now_unix());
            active.update(db).await?;
        }
        return Ok(false);
    };
    let mut active: media_items::ActiveModel = item.clone().into();
    active.overview = Set(Some(localized));
    active.updated_at = Set(crate::util::now_unix());
    active.update(db).await?;
    Ok(true)
}

async fn subject_overview(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item: &media_items::Model,
    season_number: Option<i64>,
) -> anyhow::Result<Option<String>> {
    let Some(subject) = resolve_subject(db, client, config, item, season_number).await? else {
        return Ok(None);
    };
    crate::db::provider_ids::upsert(
        db,
        &item.id,
        bangumi::BANGUMI_PROVIDER,
        &subject.id.to_string(),
    )
    .await?;
    Ok(non_empty(&bangumi::clean_overview(&subject.summary)))
}

async fn season_overview(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item: &media_items::Model,
) -> anyhow::Result<Option<String>> {
    subject_overview(db, client, config, item, item.season_number).await
}

async fn episode_overview(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item: &media_items::Model,
) -> anyhow::Result<Option<String>> {
    let Some(episode_number) = item.episode_number.filter(|value| *value > 0) else {
        tracing::debug!(
            "Bangumi episode fallback skipped because episode number is unknown for {}",
            item.id
        );
        return Ok(None);
    };
    let Some(season_number) = item.season_number.filter(|value| *value >= 1) else {
        tracing::debug!(
            "Bangumi episode fallback skipped specials or unknown season for {}",
            item.id
        );
        return Ok(None);
    };
    let Some(series) = parent_series(db, item).await? else {
        return Ok(None);
    };
    let Some(subject) = resolve_season_subject(
        db,
        client,
        config,
        &series,
        season_number,
        item.production_year.or(series.production_year),
    )
    .await?
    else {
        return Ok(None);
    };
    if season_number <= 1 {
        crate::db::provider_ids::upsert(
            db,
            &series.id,
            bangumi::BANGUMI_PROVIDER,
            &subject.id.to_string(),
        )
        .await?;
    } else if item.parent_id != series.id {
        crate::db::provider_ids::upsert(
            db,
            &item.parent_id,
            bangumi::BANGUMI_PROVIDER,
            &subject.id.to_string(),
        )
        .await?;
    }

    let episodes = bangumi::get_episodes(client, config, &subject.id.to_string()).await?;
    let Some(episode) = match_episode(&episodes, episode_number) else {
        tracing::debug!(
            "Bangumi episode fallback found no conservative match for {} S{season_number}E{episode_number}",
            item.id
        );
        return Ok(None);
    };
    crate::db::provider_ids::upsert(
        db,
        &item.id,
        bangumi::BANGUMI_PROVIDER,
        &episode.id.to_string(),
    )
    .await?;
    Ok(non_empty(&bangumi::clean_overview(&episode.desc)))
}

async fn resolve_subject(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    item: &media_items::Model,
    season_number: Option<i64>,
) -> anyhow::Result<Option<BangumiSubject>> {
    if item.item_type == "Season" {
        let Some(series) = parent_series(db, item).await? else {
            return Ok(None);
        };
        return resolve_season_subject(
            db,
            client,
            config,
            &series,
            match season_number.or(item.season_number) {
                Some(value) if value >= 1 => value,
                _ => return Ok(None),
            },
            item.production_year.or(series.production_year),
        )
        .await;
    }

    if let Some(stored) =
        crate::db::provider_ids::get(db, &item.id, bangumi::BANGUMI_PROVIDER).await?
    {
        match bangumi::get_subject(client, config, &stored).await {
            Ok(subject) => return Ok(Some(subject)),
            Err(error) => {
                tracing::warn!(
                    "Bangumi stored subject {stored} lookup failed for {}: {error:#}",
                    item.id
                );
                return Ok(None);
            }
        }
    }

    search_subject(
        client,
        config,
        &[
            item.title.as_str(),
            item.original_title.as_deref().unwrap_or(""),
        ],
        item.production_year,
        season_number.or(if item.item_type == "Series" {
            Some(1)
        } else {
            None
        }),
    )
    .await
}

async fn resolve_season_subject(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &BangumiConfig,
    series: &media_items::Model,
    season_number: i64,
    year: Option<i64>,
) -> anyhow::Result<Option<BangumiSubject>> {
    if let Some(stored) =
        crate::db::provider_ids::get(db, &series.id, bangumi::BANGUMI_PROVIDER).await?
    {
        let subject = match bangumi::get_subject(client, config, &stored).await {
            Ok(subject) => subject,
            Err(error) => {
                tracing::warn!(
                    "Bangumi stored series subject {stored} lookup failed for {}: {error:#}",
                    series.id
                );
                return Ok(None);
            }
        };
        if season_number <= 1 {
            let detected = bangumi::detect_season_number(&subject.name)
                .or_else(|| bangumi::detect_season_number(&subject.name_cn));
            if detected.is_none() || detected == Some(1) {
                return Ok(Some(subject));
            }
        } else if bangumi::detect_season_number(&subject.name)
            .or_else(|| bangumi::detect_season_number(&subject.name_cn))
            == Some(season_number)
        {
            return Ok(Some(subject));
        } else if let Some(related) =
            related_season_subject(client, config, &subject, series, season_number).await?
        {
            return Ok(Some(related));
        }
    }

    if season_number <= 1 {
        return search_subject(
            client,
            config,
            &[
                series.title.as_str(),
                series.original_title.as_deref().unwrap_or(""),
            ],
            year.or(series.production_year),
            Some(1),
        )
        .await;
    }

    let season_queries = season_search_titles(series, season_number);
    let title_refs = season_queries
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    search_subject(client, config, &title_refs, year, Some(season_number)).await
}

async fn related_season_subject(
    client: &reqwest::Client,
    config: &BangumiConfig,
    series_subject: &BangumiSubject,
    series: &media_items::Model,
    season_number: i64,
) -> anyhow::Result<Option<BangumiSubject>> {
    let related =
        bangumi::get_related_subjects(client, config, &series_subject.id.to_string()).await?;
    let titles = [
        series.title.as_str(),
        series.original_title.as_deref().unwrap_or(""),
        series_subject.name.as_str(),
        series_subject.name_cn.as_str(),
    ];
    for candidate in related {
        if !matches!(candidate.subject_type, 2 | 6) {
            continue;
        }
        let detected = bangumi::detect_season_number(&candidate.name)
            .or_else(|| bangumi::detect_season_number(&candidate.name_cn));
        if detected != Some(season_number) {
            continue;
        }
        let subject = BangumiSubject {
            id: candidate.id,
            subject_type: candidate.subject_type,
            name: candidate.name,
            name_cn: candidate.name_cn,
            ..Default::default()
        };
        if subject_matches(&subject, &titles, None, Some(season_number)) {
            return bangumi::get_subject(client, config, &subject.id.to_string())
                .await
                .map(Some);
        }
    }
    Ok(None)
}

async fn search_subject(
    client: &reqwest::Client,
    config: &BangumiConfig,
    titles: &[&str],
    year: Option<i64>,
    season_number: Option<i64>,
) -> anyhow::Result<Option<BangumiSubject>> {
    for title in titles
        .iter()
        .copied()
        .filter(|value| !value.trim().is_empty())
    {
        let results = bangumi::search_subjects(client, config, title).await?;
        if let Some(matched) = pick_subject_match(&results, titles, year, season_number) {
            return bangumi::get_subject(client, config, &matched.id.to_string())
                .await
                .map(Some);
        }
    }
    Ok(None)
}

fn season_search_titles(series: &media_items::Model, season_number: i64) -> Vec<String> {
    let mut titles = Vec::new();
    for base in [
        series.title.as_str(),
        series.original_title.as_deref().unwrap_or(""),
    ] {
        let base = base.trim();
        if base.is_empty() {
            continue;
        }
        titles.push(format!("{base} 第{season_number}季"));
        titles.push(format!("{base} Season {season_number}"));
        titles.push(base.to_string());
    }
    titles
}

async fn parent_series(
    db: &DatabaseConnection,
    item: &media_items::Model,
) -> anyhow::Result<Option<media_items::Model>> {
    if item.item_type == "Series" {
        return Ok(Some(item.clone()));
    }
    let Some(parent) = MediaItems::find_by_id(item.parent_id.clone())
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    if parent.item_type == "Series" {
        return Ok(Some(parent));
    }
    if parent.item_type == "Season" {
        return MediaItems::find_by_id(parent.parent_id)
            .one(db)
            .await
            .context("failed to load parent series for Bangumi fallback");
    }
    Ok(None)
}

async fn localize_overview(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    overview: &str,
) -> Option<String> {
    let language =
        crate::db::settings::get_non_empty_or_default(db, "PreferredMetadataLanguage", "zh-CN")
            .await;
    let cleaned = bangumi::strip_appended_japanese_original(overview);
    if !crate::library::tmdb_metadata::language_prefers_chinese(&language) {
        return non_empty(&cleaned);
    }
    if bangumi::overview_is_good_chinese(&cleaned) {
        return Some(cleaned);
    }

    let translated =
        crate::library::tmdb_metadata::localize_tmdb_overview(db, client, &cleaned, &language)
            .await;
    let translated = bangumi::strip_appended_japanese_original(&translated);
    if bangumi::overview_is_good_chinese(&translated) {
        return Some(translated);
    }
    None
}

fn stripped_retry_overview(overview: Option<&str>) -> Option<String> {
    let overview = overview.map(str::trim).filter(|value| !value.is_empty())?;
    if !bangumi::overview_contains_japanese_kana(overview) {
        return None;
    }
    let stripped = bangumi::strip_appended_japanese_original(overview);
    (stripped != overview && bangumi::overview_is_good_chinese(&stripped)).then_some(stripped)
}

async fn item_has_bangumi_id(
    db: &DatabaseConnection,
    item: &media_items::Model,
) -> anyhow::Result<bool> {
    if crate::db::provider_ids::get(db, &item.id, bangumi::BANGUMI_PROVIDER)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    if let Some(series) = parent_series(db, item).await? {
        return Ok(
            crate::db::provider_ids::get(db, &series.id, bangumi::BANGUMI_PROVIDER)
                .await?
                .is_some(),
        );
    }
    Ok(false)
}

fn item_eligible_for_bangumi(item: &media_items::Model) -> bool {
    if item.is_public == 0 {
        return false;
    }
    if item
        .extra_type
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
    {
        return false;
    }
    if bangumi::title_looks_like_extra_or_special(&item.title)
        || item
            .original_title
            .as_deref()
            .is_some_and(bangumi::title_looks_like_extra_or_special)
    {
        return false;
    }
    true
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub async fn fill_bangumi_overview_for_item_or_warn(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    item_id: &str,
) {
    if let Err(error) = fill_bangumi_overview_for_item(db, client, item_id).await {
        tracing::warn!("Bangumi fallback failed for {item_id}: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bangumi::{BANGUMI_PROVIDER, BangumiConfig};
    use crate::entities::media_items;
    use sea_orm::{EntityTrait, Set};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn bangumi_fallback_fills_empty_overview_without_locking_or_overwriting() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(
            &db,
            "series-empty",
            "Series",
            "葬送的芙莉莲",
            None,
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "series-filled",
            "Series",
            "已有简介",
            Some("TMDb 已有中文简介"),
            None,
            None,
        )
        .await;

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = BangumiConfig {
            enabled: true,
            base_url,
            proxy_secret: Some("secret".to_string()),
            access_token: Some("token".to_string()),
            user_agent: crate::bangumi::DEFAULT_USER_AGENT.to_string(),
            rate_limit: std::time::Duration::ZERO,
        };

        assert!(
            fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-empty"
            )
            .await
            .unwrap()
        );
        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-filled"
            )
            .await
            .unwrap()
        );

        let filled = MediaItems::find_by_id("series-empty")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            filled.overview.as_deref(),
            Some("勇者一行击败魔王之后的故事。")
        );
        assert_eq!(filled.lock_data, 0);
        assert_eq!(
            crate::db::provider_ids::get(&db, "series-empty", BANGUMI_PROVIDER)
                .await
                .unwrap()
                .as_deref(),
            Some("100")
        );

        let preserved = MediaItems::find_by_id("series-filled")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preserved.overview.as_deref(), Some("TMDb 已有中文简介"));
        assert_eq!(preserved.lock_data, 0);

        let requests = captured.lock().unwrap().clone();
        assert!(requests.iter().any(|request| {
            request.contains("POST /v0/search/subjects")
                && request
                    .to_ascii_lowercase()
                    .contains("user-agent: painkiller0x0/jellyfin-rs")
                && request
                    .to_ascii_lowercase()
                    .contains("x-proxy-secret: secret")
                && request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer token")
        }));
    }

    #[tokio::test]
    async fn bangumi_fallback_fails_gracefully_on_http_errors() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(&db, "movie-error", "Movie", "龙猫", None, None, None).await;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured, 503).await;
        let config = BangumiConfig {
            enabled: true,
            base_url,
            proxy_secret: None,
            access_token: None,
            user_agent: crate::bangumi::DEFAULT_USER_AGENT.to_string(),
            rate_limit: std::time::Duration::ZERO,
        };

        let result = fill_bangumi_overview_for_item_with_config(
            &db,
            &reqwest::Client::new(),
            &config,
            "movie-error",
        )
        .await;
        assert!(result.is_err() || matches!(result, Ok(false)));

        let stored = MediaItems::find_by_id("movie-error")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.overview.as_deref().unwrap_or("").is_empty());
        assert_eq!(stored.lock_data, 0);
    }

    #[tokio::test]
    async fn bangumi_episode_fallback_matches_season_conservatively() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(
            &db,
            "series-aot",
            "Series",
            "进击的巨人",
            Some("系列简介"),
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "season-aot-2",
            "Season",
            "Season 2",
            None,
            Some("series-aot"),
            Some(2),
        )
        .await;
        insert_episode(&db, "episode-aot-s02e01", "season-aot-2", 2, 1).await;
        crate::db::provider_ids::upsert(&db, "series-aot", BANGUMI_PROVIDER, "200")
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured, 200).await;
        let config = BangumiConfig {
            enabled: true,
            base_url,
            proxy_secret: None,
            access_token: None,
            user_agent: crate::bangumi::DEFAULT_USER_AGENT.to_string(),
            rate_limit: std::time::Duration::ZERO,
        };

        assert!(
            fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "episode-aot-s02e01"
            )
            .await
            .unwrap()
        );
        let episode = MediaItems::find_by_id("episode-aot-s02e01")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            episode.overview.as_deref(),
            Some("第二季第一集：战士们再次出现。")
        );
        assert_eq!(episode.lock_data, 0);
    }

    #[tokio::test]
    async fn bangumi_specials_season_zero_does_not_receive_main_episode_overview() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(
            &db,
            "series-86",
            "Series",
            "86",
            Some("系列简介"),
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "season-86-0",
            "Season",
            "Specials",
            None,
            Some("series-86"),
            Some(0),
        )
        .await;
        insert_episode(&db, "episode-86-s00e01", "season-86-0", 0, 1).await;
        crate::db::provider_ids::upsert(&db, "series-86", BANGUMI_PROVIDER, "8600")
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = test_config(base_url);

        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "episode-86-s00e01"
            )
            .await
            .unwrap()
        );
        let episode = MediaItems::find_by_id("episode-86-s00e01")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(episode.overview.as_deref().unwrap_or("").is_empty());
        assert_eq!(episode.lock_data, 0);
        let requests = captured.lock().unwrap().clone();
        assert!(
            !requests
                .iter()
                .any(|request| request.contains("GET /v0/episodes")),
            "season 0 specials must not fetch main-season Bangumi episodes"
        );
    }

    #[tokio::test]
    async fn bangumi_hidden_extras_are_not_matched_to_unrelated_subjects() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_extra_movie(
            &db,
            "gridman-extra-hidden",
            "Gridman Universe 制作特辑",
            false,
            Some("Featurette"),
        )
        .await;
        insert_extra_movie(
            &db,
            "gridman-extra-public",
            "Gridman Universe Interview",
            true,
            Some("Interview"),
        )
        .await;

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = test_config(base_url);

        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "gridman-extra-hidden"
            )
            .await
            .unwrap()
        );
        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "gridman-extra-public"
            )
            .await
            .unwrap()
        );

        for id in ["gridman-extra-hidden", "gridman-extra-public"] {
            let item = MediaItems::find_by_id(id).one(&db).await.unwrap().unwrap();
            assert!(item.overview.as_deref().unwrap_or("").is_empty());
            assert_eq!(item.lock_data, 0);
            assert!(
                crate::db::provider_ids::get(&db, id, BANGUMI_PROVIDER)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bangumi_translation_failure_does_not_store_japanese() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        crate::db::settings::set(&db, "PreferredMetadataLanguage", "zh-CN")
            .await
            .unwrap();
        crate::db::settings::set(
            &db,
            crate::library::tmdb_metadata::TMDB_LLM_ENABLED_KEY,
            "true",
        )
        .await
        .unwrap();
        crate::db::settings::set(
            &db,
            crate::library::tmdb_metadata::TMDB_LLM_API_KEY_KEY,
            "test-key",
        )
        .await
        .unwrap();
        crate::db::settings::set(
            &db,
            crate::library::tmdb_metadata::TMDB_LLM_BASE_URL_KEY,
            "http://127.0.0.1:9",
        )
        .await
        .unwrap();
        insert_item(
            &db,
            "series-japanese",
            "Series",
            "葬送的芙莉莲",
            None,
            None,
            None,
        )
        .await;

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server_with_summary(
            captured,
            200,
            "勇者一行が魔王を倒した後の物語。",
        )
        .await;
        let config = test_config(base_url);

        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-japanese"
            )
            .await
            .unwrap()
        );
        let stored = MediaItems::find_by_id("series-japanese")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.overview.as_deref().unwrap_or("").is_empty());
        assert_eq!(stored.lock_data, 0);
    }

    #[tokio::test]
    async fn bangumi_retry_strips_mixed_overview_and_keeps_chinese() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(
            &db,
            "series-mixed",
            "Series",
            "葬送的芙莉莲",
            Some("勇者一行击败魔王之后的故事。\n\n勇者一行が魔王を倒した後の物語。"),
            None,
            None,
        )
        .await;
        crate::db::provider_ids::upsert(&db, "series-mixed", BANGUMI_PROVIDER, "100")
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = test_config(base_url);

        assert!(
            fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-mixed"
            )
            .await
            .unwrap()
        );
        let stored = MediaItems::find_by_id("series-mixed")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.overview.as_deref(),
            Some("勇者一行击败魔王之后的故事。")
        );
        assert_eq!(stored.lock_data, 0);
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bangumi_retry_keeps_chinese_overview_with_inline_japanese_names() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        const OVERVIEW: &str = "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。历经每一次的成长，龙套开始认为自己的超能力是危险的存在，为了不让超能力失控，龙套无意识的压抑著情感。虽然只想平凡的度过每一天，但各种麻烦却接二连三找上他，随着被压抑的情感在内心一点点膨胀，龙套体内积累的力量似乎也正蠢蠢欲动......";
        insert_item(
            &db,
            "series-mob",
            "Series",
            "灵能百分百",
            Some(OVERVIEW),
            None,
            None,
        )
        .await;
        crate::db::provider_ids::upsert(&db, "series-mob", BANGUMI_PROVIDER, "100")
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = test_config(base_url);

        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-mob"
            )
            .await
            .unwrap()
        );
        assert!(
            !fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-mob"
            )
            .await
            .unwrap()
        );
        let stored = MediaItems::find_by_id("series-mob")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.overview.as_deref(), Some(OVERVIEW));
        assert_eq!(stored.lock_data, 0);
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bangumi_retry_strips_japanese_original_appendix() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_item(
            &db,
            "series-appendix",
            "Series",
            "葬送的芙莉莲",
            Some("勇者一行击败魔王之后的故事。\n[简介原文]\n勇者一行が魔王を倒した後の物語。"),
            None,
            None,
        )
        .await;
        crate::db::provider_ids::upsert(&db, "series-appendix", BANGUMI_PROVIDER, "100")
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_bangumi_server(captured.clone(), 200).await;
        let config = test_config(base_url);

        assert!(
            fill_bangumi_overview_for_item_with_config(
                &db,
                &reqwest::Client::new(),
                &config,
                "series-appendix"
            )
            .await
            .unwrap()
        );
        let stored = MediaItems::find_by_id("series-appendix")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.overview.as_deref(),
            Some("勇者一行击败魔王之后的故事。")
        );
        assert_eq!(stored.lock_data, 0);
        assert!(captured.lock().unwrap().is_empty());
    }

    fn test_config(base_url: String) -> BangumiConfig {
        BangumiConfig {
            enabled: true,
            base_url,
            proxy_secret: None,
            access_token: None,
            user_agent: crate::bangumi::DEFAULT_USER_AGENT.to_string(),
            rate_limit: std::time::Duration::ZERO,
        }
    }

    async fn insert_extra_movie(
        db: &DatabaseConnection,
        id: &str,
        title: &str,
        is_public: bool,
        extra_type: Option<&str>,
    ) {
        media_items::Entity::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(title.to_string()),
            path: Set(format!("/tmp/{id}")),
            library_id: Set("lib".to_string()),
            parent_id: Set(String::new()),
            item_type: Set("Movie".to_string()),
            extra_type: Set(extra_type.map(ToString::to_string)),
            is_folder: Set(0),
            is_public: Set(i64::from(is_public)),
            production_year: Set(Some(2023)),
            lock_data: Set(0),
            modified_at: Set(1),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn insert_item(
        db: &DatabaseConnection,
        id: &str,
        item_type: &str,
        title: &str,
        overview: Option<&str>,
        parent_id: Option<&str>,
        season_number: Option<i64>,
    ) {
        media_items::Entity::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(title.to_string()),
            path: Set(format!("/tmp/{id}")),
            library_id: Set("lib".to_string()),
            parent_id: Set(parent_id.unwrap_or("").to_string()),
            item_type: Set(item_type.to_string()),
            is_folder: Set(i64::from(item_type != "Movie" && item_type != "Episode")),
            is_public: Set(1),
            overview: Set(overview.map(ToString::to_string)),
            production_year: Set(Some(if title.contains("巨人") { 2013 } else { 2023 })),
            season_number: Set(season_number),
            lock_data: Set(0),
            modified_at: Set(1),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn insert_episode(
        db: &DatabaseConnection,
        id: &str,
        parent_id: &str,
        season_number: i64,
        episode_number: i64,
    ) {
        media_items::Entity::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(format!("Episode {episode_number}")),
            path: Set(format!("/tmp/{id}")),
            library_id: Set("lib".to_string()),
            parent_id: Set(parent_id.to_string()),
            item_type: Set("Episode".to_string()),
            is_folder: Set(0),
            is_public: Set(1),
            season_number: Set(Some(season_number)),
            episode_number: Set(Some(episode_number)),
            lock_data: Set(0),
            modified_at: Set(1),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn spawn_mock_bangumi_server(captured: Arc<Mutex<Vec<String>>>, status: u16) -> String {
        spawn_mock_bangumi_server_with_summary(
            captured,
            status,
            "勇者一行击败魔王之后的故事。\n脚本：xxx / 演出：yyy / 分镜：zzz",
        )
        .await
    }

    async fn spawn_mock_bangumi_server_with_summary(
        captured: Arc<Mutex<Vec<String>>>,
        status: u16,
        summary: &'static str,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let captured = captured.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let n = tokio::io::AsyncReadExt::read(&mut socket, &mut buf)
                        .await
                        .unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    captured.lock().unwrap().push(request.clone());
                    let (code, body) = mock_bangumi_response(&request, status, summary);
                    let reason = if code == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ =
                        tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn mock_bangumi_response(request: &str, status: u16, summary: &str) -> (u16, String) {
        if status != 200 {
            return (status, r#"{"title":"unavailable"}"#.to_string());
        }
        if request.starts_with("POST /v0/search/subjects") {
            if request.contains("进击的巨人") && request.contains("第二季")
                || request.contains("Season 2")
            {
                return (
                    200,
                    r#"{"data":[{"id":201,"type":2,"name":"進撃の巨人 Season 2","name_cn":"进击的巨人 第二季","summary":"第二季简介","date":"2017-04-01"}]}"#
                        .to_string(),
                );
            }
            if request.contains("进击的巨人") {
                return (
                    200,
                    r#"{"data":[{"id":200,"type":2,"name":"進撃の巨人","name_cn":"进击的巨人","summary":"第一季简介","date":"2013-04-07"}]}"#
                        .to_string(),
                );
            }
            if request.contains("Gridman") {
                return (
                    200,
                    r#"{"data":[{"id":900,"type":2,"name":"電光超人グリッドマン","name_cn":"电光超人古立特","summary":" unrelated","date":"1993-04-03"}]}"#
                        .to_string(),
                );
            }
            if request.contains("86") {
                return (
                    200,
                    r#"{"data":[{"id":8600,"type":2,"name":"86―エイティシックス―","name_cn":"86","summary":"第一季简介","date":"2021-04-11"}]}"#
                        .to_string(),
                );
            }
            return (
                200,
                format!(
                    r#"{{"data":[{{"id":100,"type":2,"name":"葬送のフリーレン","name_cn":"葬送的芙莉莲","summary":{},"date":"2023-09-29"}}]}}"#,
                    serde_json::to_string(summary).unwrap()
                ),
            );
        }
        if request.starts_with("GET /v0/subjects/100 ") || request.contains("GET /v0/subjects/100?")
        {
            return (
                200,
                format!(
                    r#"{{"id":100,"type":2,"name":"葬送のフリーレン","name_cn":"葬送的芙莉莲","summary":{},"date":"2023-09-29"}}"#,
                    serde_json::to_string(summary).unwrap()
                ),
            );
        }
        if request.contains("GET /v0/subjects/8600") {
            return (
                200,
                r#"{"id":8600,"type":2,"name":"86―エイティシックス―","name_cn":"86","summary":"第一季简介","date":"2021-04-11"}"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/episodes") && request.contains("subject_id=8600") {
            return (
                200,
                r#"{"data":[{"id":8601,"type":0,"name":"アンダーテイカー","name_cn":"","sort":1,"ep":1,"desc":"シンは仲間を失いながらも戦場を進む。"}],"total":1}"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/subjects/200/subjects") {
            return (
                200,
                r#"[{"id":201,"type":2,"name":"進撃の巨人 Season 2","name_cn":"进击的巨人 第二季","relation":"续集"}]"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/subjects/200") {
            return (
                200,
                r#"{"id":200,"type":2,"name":"進撃の巨人","name_cn":"进击的巨人","summary":"第一季简介","date":"2013-04-07"}"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/subjects/201") {
            return (
                200,
                r#"{"id":201,"type":2,"name":"進撃の巨人 Season 2","name_cn":"进击的巨人 第二季","summary":"第二季简介","date":"2017-04-01"}"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/episodes") && request.contains("subject_id=201") {
            return (
                200,
                r#"{"data":[{"id":20101,"type":0,"name":"獣の巨人","name_cn":"","sort":1,"ep":1,"desc":"第二季第一集：战士们再次出现。"}],"total":1}"#
                    .to_string(),
            );
        }
        if request.contains("GET /v0/episodes") && request.contains("subject_id=200") {
            return (
                200,
                r#"{"data":[{"id":20001,"type":0,"name":"二千年後の君へ","name_cn":"","sort":1,"ep":1,"desc":"第一季第一集，不应写到第二季。"}],"total":1}"#
                    .to_string(),
            );
        }
        (404, r#"{"title":"not found"}"#.to_string())
    }
}
