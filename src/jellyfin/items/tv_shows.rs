use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use anyhow::Context;
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Response},
};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};

use crate::{
    app::state::AppState,
    db::row_ext::QueryResultExt,
    jellyfin::item_queries::{self, attach_item_image_tags, batch_item_provider_ids},
    jellyfin::{auth::query_user_id_or_request, common::internal_error},
    library::{models::MediaItem, reconcile::source_priority_score},
};

/// Deduplicate episodes by (parent_id, season_number, episode_number).
/// When multiple video files exist for the same episode, prefer the configured
/// source priority first, then metadata completeness and file size.
fn deduplicate_episodes(
    items: Vec<MediaItem>,
    provider_map: &HashMap<String, Value>,
) -> Vec<MediaItem> {
    let mut map: HashMap<(String, i64, i64), MediaItem> = HashMap::new();
    for item in items {
        let key = (
            item.parent_id.clone(),
            item.season_number.unwrap_or(0),
            item.episode_number.unwrap_or(0),
        );
        let should_replace = match map.get(&key) {
            Some(existing) => {
                episode_representative_score(&item, provider_map)
                    > episode_representative_score(existing, provider_map)
            }
            None => true,
        };
        if should_replace {
            map.insert(key, item);
        }
    }
    let mut result: Vec<_> = map.into_values().collect();
    result.sort_by(|a, b| {
        a.season_number
            .unwrap_or(0)
            .cmp(&b.season_number.unwrap_or(0))
            .then_with(|| {
                a.episode_number
                    .unwrap_or(0)
                    .cmp(&b.episode_number.unwrap_or(0))
            })
            .then_with(|| a.title.cmp(&b.title))
    });
    result
}

fn episode_representative_score<'a>(
    item: &'a MediaItem,
    provider_map: &HashMap<String, Value>,
) -> (u8, u8, i64, &'a str) {
    let has_provider = provider_map
        .get(&item.id)
        .and_then(Value::as_object)
        .is_some_and(|providers| !providers.is_empty());
    let has_primary_image = item
        .image_tags
        .as_ref()
        .and_then(|tags| tags.get("Primary"))
        .and_then(Value::as_str)
        .is_some_and(|tag| !tag.is_empty());
    let has_overview = item
        .overview
        .as_deref()
        .is_some_and(|overview| !overview.trim().is_empty());
    let metadata_score =
        (has_provider as u8) * 4 + (has_primary_image as u8) * 2 + (has_overview as u8);
    (
        source_priority_score(&item.path),
        metadata_score,
        item.size_bytes.unwrap_or(0),
        item.id.as_str(),
    )
}

pub async fn show_seasons(
    State(state): State<Arc<AppState>>,
    Path(show_id): Path<String>,
    Extension(request_user_id): Extension<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let user_id = query_user_id_or_request(&query, &request_user_id);
    let start_index = query_usize(&query, &["StartIndex", "startIndex"], 0);
    let limit = query_limit(&query);
    match child_items_by_type(&state.db, &user_id, &show_id, "Season").await {
        Ok(mut items) => {
            let mut virtual_counts = HashMap::new();
            if items.is_empty() {
                match flat_season_items(&state.db, &user_id, &show_id).await {
                    Ok(flat_seasons) => {
                        for flat_season in flat_seasons {
                            virtual_counts.insert(
                                flat_season.item.id.clone(),
                                (flat_season.episode_count, flat_season.played_count),
                            );
                            items.push(flat_season.item);
                        }
                    }
                    Err(error) => return internal_error(error),
                }
            }
            let total = items.len();
            let page = items
                .into_iter()
                .skip(start_index)
                .take(limit)
                .collect::<Vec<_>>();
            let mut json_items = super::enrich_item_list_with_options(
                &state.db,
                &user_id,
                page,
                super::ListEnrichOptions::from_query(&query),
            )
            .await;
            for item in &mut json_items {
                if let Some(id) = item.get("Id").and_then(Value::as_str)
                    && let Some((episode_count, played_count)) = virtual_counts.get(id)
                {
                    item["SeriesId"] = json!(show_id);
                    apply_virtual_season_counts(item, *episode_count, *played_count);
                }
            }
            Json(json!({ "Items": json_items, "TotalRecordCount": total, "StartIndex": start_index }))
                .into_response()
        }
        Err(error) => internal_error(error),
    }
}

pub async fn show_episodes(
    State(state): State<Arc<AppState>>,
    Path(show_id): Path<String>,
    Extension(request_user_id): Extension<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let user_id = query_user_id_or_request(&query, &request_user_id);
    let start_index = query_usize(&query, &["StartIndex", "startIndex"], 0);
    let limit = query_limit(&query);
    let result = if let Some(season_id) = query_value(&query, &["SeasonId", "seasonId"]) {
        match resolve_flat_season_for_series(&state.db, &user_id, &show_id, season_id).await {
            Ok(Some(season_number)) => {
                child_episodes_for_season_number(&state.db, &user_id, &show_id, season_number).await
            }
            Ok(None) => child_items_by_type(&state.db, &user_id, season_id, "Episode").await,
            Err(error) => Err(error),
        }
    } else {
        descendant_episodes(&state.db, &user_id, &show_id).await
    };
    match result {
        Ok(items) => {
            let total = items.len();
            let page = items
                .into_iter()
                .skip(start_index)
                .take(limit)
                .collect::<Vec<_>>();
            let json_items = super::enrich_episode_list_with_options(
                &state.db,
                &user_id,
                page,
                super::ListEnrichOptions::from_query(&query),
            )
            .await;
            Json(json!({ "Items": json_items, "TotalRecordCount": total, "StartIndex": start_index }))
                .into_response()
        }
        Err(error) => internal_error(error),
    }
}

const FLAT_SEASON_ID_PREFIX: &str = "jellyfin-rs-flat-season-";

pub(crate) fn flat_season_id(series_id: &str, season_number: i64) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("{FLAT_SEASON_ID_PREFIX}{series_id}-{season_number}").as_bytes(),
    )
    .to_string()
}

pub(crate) async fn resolve_flat_season_id(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    id: &str,
) -> anyhow::Result<Option<(String, i64)>> {
    if uuid::Uuid::parse_str(id).is_err() && !id.starts_with(FLAT_SEASON_ID_PREFIX) {
        return Ok(None);
    }
    if item_queries::find_media_item(db, user_id, id)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    // Keep virtual identities stable without inserting synthetic rows into the library.
    let series_visible = item_queries::visible_media_item_sql("series");
    let sql = format!(
        "SELECT DISTINCT series.id, COALESCE(episode.season_number, 0) AS season_number
         FROM media_items series JOIN media_items episode ON episode.parent_id = series.id
         WHERE series.item_type = 'Series' AND {series_visible}
         AND episode.item_type = 'Episode' AND episode.is_public = 1
         AND NOT EXISTS (SELECT 1 FROM media_items season WHERE season.parent_id = series.id
                         AND season.item_type = 'Season' AND season.is_public = 1)"
    );
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(&sql, vec![]))
        .await?;
    for row in rows {
        let series_id = row.get_str("id")?;
        let number = row.get_i64("season_number")?;
        if id == flat_season_id(&series_id, number)
            || id == format!("{FLAT_SEASON_ID_PREFIX}{series_id}-{number}")
        {
            if item_queries::find_media_item(db, user_id, &series_id)
                .await?
                .is_some()
            {
                return Ok(Some((series_id, number)));
            }
        }
    }
    Ok(None)
}

/// 仅查询指定 `show_id` 下扁平季编号，避免全库扫描无 Season 剧集。
async fn resolve_flat_season_for_series(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    show_id: &str,
    season_id: &str,
) -> anyhow::Result<Option<i64>> {
    if uuid::Uuid::parse_str(season_id).is_err() && !season_id.starts_with(FLAT_SEASON_ID_PREFIX) {
        return Ok(None);
    }
    let Some(series) = item_queries::find_media_item(db, user_id, show_id).await? else {
        return Ok(None);
    };
    if series.item_type != "Series" {
        return Ok(None);
    }
    let episode_visible = item_queries::visible_media_item_sql("episode");
    let season_visible = item_queries::visible_media_item_sql("season");
    let sql = format!(
        "SELECT DISTINCT COALESCE(episode.season_number, 0) AS season_number
         FROM media_items episode
         WHERE episode.parent_id = ?
           AND episode.item_type = 'Episode'
           AND {episode_visible}
           AND NOT EXISTS (
               SELECT 1 FROM media_items season
               WHERE season.parent_id = ?
                 AND season.item_type = 'Season'
                 AND {season_visible}
           )"
    );
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            &sql,
            vec![show_id.into(), show_id.into()],
        ))
        .await?;
    for row in rows {
        let number = row.get_i64("season_number")?;
        if season_id == flat_season_id(show_id, number)
            || season_id == format!("{FLAT_SEASON_ID_PREFIX}{show_id}-{number}")
        {
            return Ok(Some(number));
        }
    }
    Ok(None)
}

struct FlatSeason {
    item: MediaItem,
    episode_count: i64,
    played_count: i64,
}

async fn flat_season_items(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    series_id: &str,
) -> anyhow::Result<Vec<FlatSeason>> {
    let seasons = child_items_by_type(db, user_id, series_id, "Season").await?;
    if !seasons.is_empty() {
        return Ok(Vec::new());
    }
    let Some(mut series) = item_queries::find_media_item(db, user_id, series_id).await? else {
        return Ok(Vec::new());
    };
    if series.item_type != "Series" {
        return Ok(Vec::new());
    }

    let mut episodes = child_items_by_type(db, user_id, series_id, "Episode").await?;
    if episodes.is_empty() {
        return Ok(Vec::new());
    }
    let _ = attach_item_image_tags(db, std::slice::from_mut(&mut series)).await;

    let mut grouped = BTreeMap::<i64, Vec<MediaItem>>::new();
    for episode in episodes.drain(..) {
        grouped
            .entry(episode.season_number.unwrap_or(0))
            .or_default()
            .push(episode);
    }

    Ok(grouped
        .into_iter()
        .map(|(season_number, episodes)| {
            let episode_count = episodes.len() as i64;
            let played_count = episodes.iter().filter(|episode| episode.played).count() as i64;
            let mut item = series.clone();
            item.id = flat_season_id(series_id, season_number);
            item.title = if season_number == 0 {
                "Specials".to_string()
            } else {
                format!("Season {season_number}")
            };
            item.parent_id = series_id.to_string();
            item.item_type = "Season".to_string();
            item.is_folder = true;
            item.season_number = Some(season_number);
            item.episode_number = None;
            item.episode_number_end = None;
            item.series_name = Some(series.title.clone());
            item.is_favorite = false;
            item.played = false;
            item.playback_position_ticks = 0;
            item.played_percentage = None;
            item.play_count = 0;
            item.last_played_at = None;
            FlatSeason {
                item,
                episode_count,
                played_count,
            }
        })
        .collect())
}

pub(crate) async fn flat_season_episodes_for_id(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    season_id: &str,
) -> anyhow::Result<Option<Vec<MediaItem>>> {
    let Some((series_id, season_number)) = resolve_flat_season_id(db, user_id, season_id).await?
    else {
        return Ok(None);
    };
    let episodes =
        child_episodes_for_season_number(db, user_id, &series_id, season_number).await?;
    if episodes.is_empty() {
        return Ok(None);
    }
    Ok(Some(episodes))
}

pub(crate) async fn flat_season_json_by_id(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    season_id: &str,
) -> anyhow::Result<Option<Value>> {
    let Some((series_id, season_number)) = resolve_flat_season_id(db, user_id, season_id).await?
    else {
        return Ok(None);
    };
    let Some(season) = flat_season_items(db, user_id, &series_id)
        .await?
        .into_iter()
        .find(|season| season.item.season_number == Some(season_number))
    else {
        return Ok(None);
    };
    let mut value = season.item.to_jellyfin_json();
    value["SeriesId"] = json!(series_id);
    value["SeriesName"] = json!(season.item.series_name);
    apply_virtual_season_counts(&mut value, season.episode_count, season.played_count);
    Ok(Some(value))
}

fn apply_virtual_season_counts(value: &mut Value, episode_count: i64, played_count: i64) {
    let unplayed_count = (episode_count - played_count).max(0);
    value["ChildCount"] = json!(episode_count);
    value["RecursiveItemCount"] = json!(episode_count);
    value["EpisodeCount"] = json!(episode_count);
    value["UserData"]["UnplayedItemCount"] = json!(unplayed_count);
}

fn query_value<'a>(query: &'a HashMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    query
        .iter()
        .find(|(key, _)| keys.iter().any(|wanted| key.eq_ignore_ascii_case(wanted)))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

fn query_usize(query: &HashMap<String, String>, keys: &[&str], default: usize) -> usize {
    query_value(query, keys)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

fn query_limit(query: &HashMap<String, String>) -> usize {
    query_value(query, &["Limit", "limit"])
        .and_then(|value| value.parse::<usize>().ok())
        .map(|limit| limit.min(200))
        .unwrap_or(usize::MAX)
}

async fn child_items_by_type(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    parent_id: &str,
    item_type: &str,
) -> anyhow::Result<Vec<MediaItem>> {
    child_items_by_type_filtered(db, user_id, parent_id, item_type, None).await
}

async fn child_episodes_for_season_number(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    parent_id: &str,
    season_number: i64,
) -> anyhow::Result<Vec<MediaItem>> {
    child_items_by_type_filtered(db, user_id, parent_id, "Episode", Some(season_number)).await
}

async fn child_items_by_type_filtered(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    parent_id: &str,
    item_type: &str,
    season_number: Option<i64>,
) -> anyhow::Result<Vec<MediaItem>> {
    let order = if item_type == "Episode" {
        "ORDER BY media_items.season_number ASC, media_items.episode_number ASC"
    } else if item_type == "Season" {
        "ORDER BY media_items.season_number ASC NULLS LAST, media_items.title ASC"
    } else {
        "ORDER BY media_items.title ASC"
    };
    let season_filter = if season_number.is_some() {
        " AND COALESCE(media_items.season_number, 0) = ?"
    } else {
        ""
    };
    let mut values: Vec<sea_orm::Value> = vec![user_id.into(), parent_id.into(), item_type.into()];
    if let Some(number) = season_number {
        values.push(number.into());
    }
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            &crate::jellyfin::item_queries::media_item_select_sql(&format!(
                "WHERE media_items.parent_id = ? AND media_items.item_type = ? AND {}{season_filter} {order}",
                item_queries::visible_media_item_sql("media_items")
            )),
            values,
        ))
        .await
        .with_context(|| format!("failed to list {item_type} children for: {parent_id}"))?;
    let mut items = rows
        .iter()
        .map(MediaItem::from_query_result)
        .collect::<Result<Vec<_>, _>>()
        .context("failed to decode show child items")?;
    let mut provider_map = HashMap::new();
    if !items.is_empty() {
        let _ = attach_item_image_tags(db, &mut items).await;
        if item_type == "Episode" {
            let ids = items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>();
            provider_map = batch_item_provider_ids(db, &ids).await.unwrap_or_default();
        }
    }
    if item_type == "Episode" && items.len() > 1 {
        items = deduplicate_episodes(items, &provider_map);
    }
    Ok(items)
}

async fn descendant_episodes(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    show_id: &str,
) -> anyhow::Result<Vec<MediaItem>> {
    let rows = db
        .query_all_raw(crate::db::helpers::pg_statement(
            &format!(
                r#"WITH RECURSIVE tree(id) AS (SELECT media_items.id FROM media_items WHERE media_items.id = ? AND {} UNION ALL SELECT media_items.id FROM media_items JOIN tree ON media_items.parent_id = tree.id WHERE {}) {} WHERE media_items.id IN (SELECT id FROM tree WHERE id <> ?) AND media_items.item_type = 'Episode' AND {} ORDER BY media_items.title ASC"#,
                item_queries::visible_media_item_sql("media_items"),
                item_queries::visible_media_item_sql("media_items"),
                crate::jellyfin::item_queries::media_item_select_sql("").trim()
                ,
                item_queries::visible_media_item_sql("media_items")
            ),
            vec![show_id.into(), user_id.into(), show_id.into()],
        ))
        .await
        .with_context(|| format!("failed to list episodes for show: {show_id}"))?;
    let mut items = rows
        .iter()
        .map(MediaItem::from_query_result)
        .collect::<Result<Vec<_>, _>>()
        .context("failed to decode show episodes")?;
    let mut provider_map = HashMap::new();
    if !items.is_empty() {
        let _ = attach_item_image_tags(db, &mut items).await;
        let ids = items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>();
        provider_map = batch_item_provider_ids(db, &ids).await.unwrap_or_default();
    }
    if items.len() > 1 {
        items = deduplicate_episodes(items, &provider_map);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::{
        MediaItem, child_items_by_type, descendant_episodes, episode_representative_score,
        flat_season_id, show_episodes, show_seasons,
    };
    use crate::entities::{
        image_assets::{self, Entity as ImageAssets},
        libraries::{self, Entity as Libraries},
        media_items::{self, Entity as MediaItems},
    };
    use axum::{
        body::to_bytes,
        extract::{Extension, Path, Query, State},
        response::IntoResponse,
    };
    use sea_orm::{DatabaseConnection, EntityTrait, Set};
    use serde_json::{Value, json};
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::{RwLock, broadcast};
    use uuid::Uuid;

    #[tokio::test]
    async fn show_child_queries_hide_private_tree_members() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(&db, "series", "Series", "tv", "Series", 1, 1, None, None).await;
        insert_item(
            &db,
            "season-public",
            "S1",
            "series",
            "Season",
            1,
            1,
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "season-private",
            "S2",
            "series",
            "Season",
            1,
            0,
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "episode-public",
            "E1",
            "season-public",
            "Episode",
            0,
            1,
            Some(1),
            Some(1),
        )
        .await;
        insert_item(
            &db,
            "episode-private",
            "E2",
            "season-public",
            "Episode",
            0,
            0,
            Some(1),
            Some(2),
        )
        .await;
        insert_item(
            &db,
            "episode-under-private-season",
            "E3",
            "season-private",
            "Episode",
            0,
            1,
            Some(2),
            Some(1),
        )
        .await;

        let seasons = child_items_by_type(&db, "u1", "series", "Season")
            .await
            .unwrap();
        assert_eq!(seasons.len(), 1);
        assert_eq!(seasons[0].id, "season-public");

        let enriched = crate::jellyfin::items::enrich_item_list(&db, "u1", seasons).await;
        assert_eq!(enriched[0]["RecursiveItemCount"], 1);

        let episodes = descendant_episodes(&db, "u1", "series").await.unwrap();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].id, "episode-public");

        let private_parent = descendant_episodes(&db, "u1", "season-private")
            .await
            .unwrap();
        assert!(private_parent.is_empty());

        let private_season_children = child_items_by_type(&db, "u1", "season-private", "Episode")
            .await
            .unwrap();
        assert!(private_season_children.is_empty());
    }

    #[tokio::test]
    async fn show_episodes_returns_paged_query_result() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(&db, "series", "Series", "tv", "Series", 1, 1, None, None).await;
        insert_item(&db, "season", "S1", "series", "Season", 1, 1, None, None).await;
        insert_item(
            &db,
            "episode-1",
            "E1",
            "season",
            "Episode",
            0,
            1,
            Some(1),
            Some(1),
        )
        .await;
        insert_item(
            &db,
            "episode-2",
            "E2",
            "season",
            "Episode",
            0,
            1,
            Some(1),
            Some(2),
        )
        .await;

        let state = Arc::new(test_state(db));
        let mut query = HashMap::new();
        query.insert("UserId".to_string(), "u1".to_string());
        query.insert("StartIndex".to_string(), "1".to_string());
        query.insert("Limit".to_string(), "1".to_string());
        let response = show_episodes(
            State(state),
            Path("series".to_string()),
            Extension("u1".to_string()),
            Query(query),
        )
        .await
        .into_response();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(value["TotalRecordCount"], 2);
        assert_eq!(value["StartIndex"], 1);
        let items = value["Items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["Id"], "episode-2");
    }

    #[tokio::test]
    async fn show_episodes_prefers_metadata_rich_duplicate_over_larger_file() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(&db, "series", "Series", "tv", "Series", 1, 1, None, None).await;
        insert_item(&db, "season", "S1", "series", "Season", 1, 1, None, None).await;
        insert_episode_with_size(
            &db,
            "large-generic",
            "Series 2023",
            "season",
            Some(1),
            Some(2),
            10_000,
            None,
        )
        .await;
        insert_episode_with_size(
            &db,
            "smaller-scraped",
            "Real Episode",
            "season",
            Some(1),
            Some(2),
            8_000,
            Some("scraped overview"),
        )
        .await;
        crate::db::provider_ids::upsert(&db, "smaller-scraped", "Tmdb", "episode-tmdb")
            .await
            .unwrap();
        ImageAssets::insert(image_assets::ActiveModel {
            id: Set("image-1".to_string()),
            item_id: Set("smaller-scraped".to_string()),
            image_type: Set("Primary".to_string()),
            image_index: Set(0),
            etag: Set(Some("etag-1".to_string())),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(&db)
        .await
        .unwrap();

        let episodes = child_items_by_type(&db, "u1", "season", "Episode")
            .await
            .unwrap();

        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].id, "smaller-scraped");
        assert_eq!(episodes[0].image_tags, Some(json!({"Primary": "etag-1"})));
    }

    #[test]
    fn show_episode_source_priority_beats_metadata_completeness() {
        let quark = MediaItem {
            id: "quark".to_string(),
            path: "/media/番/穹庐下的魔女 (2026)/S01E01.strm".to_string(),
            overview: Some("scraped overview".to_string()),
            size_bytes: Some(10_000),
            ..Default::default()
        };
        let xunlei = MediaItem {
            id: "xunlei".to_string(),
            path: "/media/迅雷-番/穹庐下的魔女 (2026)/S01E01.strm".to_string(),
            size_bytes: Some(1_000),
            ..Default::default()
        };
        let mut provider_map = std::collections::HashMap::new();
        provider_map.insert(quark.id.clone(), json!({"Tmdb": "episode-tmdb"}));

        assert!(
            episode_representative_score(&xunlei, &provider_map)
                > episode_representative_score(&quark, &provider_map)
        );
    }

    #[test]
    fn flat_season_ids_are_stable_client_guids() {
        let id = flat_season_id("series-id-with-hyphens", 12);
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        assert_eq!(id, flat_season_id("series-id-with-hyphens", 12));
        assert_ne!(id, flat_season_id("series-id-with-hyphens", 1));
    }

    #[tokio::test]
    async fn enrich_season_list_counts_duplicate_episode_versions_once() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(&db, "series", "Series", "tv", "Series", 1, 1, None, None).await;
        insert_item(&db, "season", "S1", "series", "Season", 1, 1, None, None).await;
        insert_item(
            &db,
            "episode-1080p",
            "Episode",
            "season",
            "Episode",
            0,
            1,
            Some(1),
            Some(1),
        )
        .await;
        insert_item(
            &db,
            "episode-2160p",
            "Episode",
            "season",
            "Episode",
            0,
            1,
            Some(1),
            Some(1),
        )
        .await;

        let seasons = child_items_by_type(&db, "u1", "series", "Season")
            .await
            .unwrap();
        let enriched = crate::jellyfin::items::enrich_item_list(&db, "u1", seasons).await;

        assert_eq!(enriched[0]["ChildCount"], 1);
        assert_eq!(enriched[0]["RecursiveItemCount"], 1);
    }

    #[tokio::test]
    async fn show_seasons_returns_start_index() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(&db, "series", "Series", "tv", "Series", 1, 1, None, None).await;
        insert_item(&db, "season-1", "S1", "series", "Season", 1, 1, None, None).await;

        let state = Arc::new(test_state(db));
        let mut query = HashMap::new();
        query.insert("userId".to_string(), "u1".to_string());
        let response = show_seasons(
            State(state),
            Path("series".to_string()),
            Extension("u1".to_string()),
            Query(query),
        )
        .await
        .into_response();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(value["TotalRecordCount"], 1);
        assert_eq!(value["StartIndex"], 0);
    }

    #[tokio::test]
    async fn flat_series_exposes_virtual_season_and_episode_children() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_library(&db).await;
        insert_item(
            &db,
            "flat-series",
            "Flat Series",
            "tv",
            "Series",
            1,
            1,
            None,
            None,
        )
        .await;
        insert_item(
            &db,
            "flat-episode-1",
            "Episode 1",
            "flat-series",
            "Episode",
            0,
            1,
            Some(1),
            Some(1),
        )
        .await;
        insert_item(
            &db,
            "flat-episode-2",
            "Episode 2",
            "flat-series",
            "Episode",
            0,
            1,
            Some(1),
            Some(2),
        )
        .await;
        insert_item(
            &db,
            "flat-season-2-episode-1",
            "Season 2 Episode 1",
            "flat-series",
            "Episode",
            0,
            1,
            Some(2),
            Some(1),
        )
        .await;

        let state = Arc::new(test_state(db));
        let mut query = HashMap::new();
        query.insert("UserId".to_string(), "u1".to_string());
        let response = show_seasons(
            State(state.clone()),
            Path("flat-series".to_string()),
            Extension("u1".to_string()),
            Query(query),
        )
        .await
        .into_response();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["TotalRecordCount"], 2);
        let season = &value["Items"][0];
        assert_eq!(season["Type"], "Season");
        assert_eq!(season["Name"], "Season 1");
        assert_eq!(season["SeriesId"], "flat-series");
        assert_eq!(season["IndexNumber"], 1);
        assert_eq!(season["ChildCount"], 2);
        let second_season = &value["Items"][1];
        assert_eq!(second_season["Type"], "Season");
        assert_eq!(second_season["Name"], "Season 2");
        assert_eq!(second_season["IndexNumber"], 2);
        assert_eq!(second_season["ChildCount"], 1);
        let season_id = season["Id"].as_str().unwrap().to_string();
        assert!(uuid::Uuid::parse_str(&season_id).is_ok());
        assert_eq!(
            super::resolve_flat_season_id(&state.db, "u1", &season_id)
                .await
                .unwrap(),
            Some(("flat-series".to_string(), 1))
        );
        assert_eq!(
            super::resolve_flat_season_id(&state.db, "u1", "jellyfin-rs-flat-season-flat-series-1")
                .await
                .unwrap(),
            Some(("flat-series".to_string(), 1))
        );
        let season_detail = super::flat_season_json_by_id(&state.db, "u1", &season_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(season_detail["Id"], season_id);
        assert_eq!(season_detail["ParentId"], "flat-series");
        let query = HashMap::from([("ParentId".to_string(), season_id.clone())]);
        let response = crate::jellyfin::items::user_items(
            State(state.clone()),
            Path("u1".to_string()),
            Query(query),
        )
        .await;
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let children: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(children["TotalRecordCount"], 2);
        assert_eq!(children["Items"][0]["SeasonId"], season_id);
        let query = HashMap::from([("SeasonId".to_string(), season_id.clone())]);
        let response = show_episodes(
            State(state.clone()),
            Path("wrong-series".to_string()),
            Extension("u1".to_string()),
            Query(query),
        )
        .await;
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let wrong_series: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(wrong_series["TotalRecordCount"], 0);

        let mut query = HashMap::new();
        query.insert("UserId".to_string(), "u1".to_string());
        query.insert("SeasonId".to_string(), season_id.clone());
        let response = show_episodes(
            State(state.clone()),
            Path("flat-series".to_string()),
            Extension("u1".to_string()),
            Query(query),
        )
        .await
        .into_response();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["TotalRecordCount"], 2);
        for episode in value["Items"].as_array().unwrap() {
            assert_eq!(episode["SeasonId"], season_id);
            assert_eq!(episode["ParentId"], season_id);
            assert_eq!(episode["SeriesId"], "flat-series");
        }
        assert_eq!(
            value["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["Id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["flat-episode-1", "flat-episode-2"]
        );
        sea_orm::ConnectionTrait::execute_raw(
            &state.db,
            crate::db::helpers::pg_statement(
                "UPDATE media_items SET is_public = 0 WHERE id = ?",
                vec!["flat-series".into()],
            ),
        )
        .await
        .unwrap();
        assert!(
            super::resolve_flat_season_id(&state.db, "u1", &season_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn insert_library(db: &sea_orm::DatabaseConnection) {
        Libraries::insert(libraries::ActiveModel {
            id: Set("tv".to_string()),
            name: Set("TV".to_string()),
            collection_type: Set("tvshows".to_string()),
            created_at: Set(1),
            updated_at: Set(1),
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_item(
        db: &sea_orm::DatabaseConnection,
        id: &str,
        title: &str,
        parent_id: &str,
        item_type: &str,
        is_folder: i64,
        is_public: i64,
        season_number: Option<i64>,
        episode_number: Option<i64>,
    ) {
        MediaItems::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(title.to_string()),
            path: Set(id.to_string()),
            library_id: Set("tv".to_string()),
            parent_id: Set(parent_id.to_string()),
            item_type: Set(item_type.to_string()),
            is_folder: Set(is_folder),
            is_public: Set(is_public),
            season_number: Set(season_number),
            episode_number: Set(episode_number),
            modified_at: Set(1),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    async fn insert_episode_with_size(
        db: &sea_orm::DatabaseConnection,
        id: &str,
        title: &str,
        parent_id: &str,
        season_number: Option<i64>,
        episode_number: Option<i64>,
        size_bytes: i64,
        overview: Option<&str>,
    ) {
        MediaItems::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(title.to_string()),
            path: Set(id.to_string()),
            library_id: Set("tv".to_string()),
            parent_id: Set(parent_id.to_string()),
            item_type: Set("Episode".to_string()),
            is_folder: Set(0),
            is_public: Set(1),
            overview: Set(overview.map(ToString::to_string)),
            season_number: Set(season_number),
            episode_number: Set(episode_number),
            size_bytes: Set(Some(size_bytes)),
            modified_at: Set(1),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    fn test_state(db: DatabaseConnection) -> crate::app::state::AppState {
        let (ws_event_tx, _) = broadcast::channel(4);
        crate::app::state::AppState {
            user_id: Uuid::new_v5(&Uuid::NAMESPACE_URL, b"test"),
            access_token: "test-token".to_string(),
            db,
            media_dirs: Vec::new(),
            http_client: reqwest::Client::new(),
            tmdb_api_key: RwLock::new(None),
            tmdb_proxy_url: Arc::new(RwLock::new(None)),
            tmdb_http_client: Arc::new(RwLock::new(reqwest::Client::new())),
            douban_cookie: RwLock::new(None),
            scan_lock: tokio::sync::Mutex::new(()),
            scan_task: Default::default(),
            chapter_image_task_cancel: tokio::sync::Mutex::new(None),
            playback_sessions: RwLock::new(HashMap::new()),
            session_capabilities: RwLock::new(HashMap::new()),
            admin_http_log_seq: std::sync::atomic::AtomicU64::new(0),
            admin_http_logs: RwLock::new(std::collections::VecDeque::new()),
            playback_distribution: RwLock::new(crate::app::state::PlaybackDistribution::default()),
            ws_event_tx,
            sa_config: crate::config::StrmAssistantConfig::default(),
            intro_detector: Arc::new(crate::intro_skip::detector::IntroDetector::default()),
            queue_manager: Arc::new(crate::queue::QueueManager::default()),
        }
    }
}
