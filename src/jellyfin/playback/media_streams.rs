use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::Context;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
};
use serde_json::Value as JsonValue;

use crate::{
    entities::{
        libraries::{self, Entity as Libraries},
        media_items::{self, Entity as MediaItems},
        media_streams::{Entity as MediaStreams, Model as MediaStreamModel},
        user_data::{self, Entity as UserData},
    },
    library::models::{
        MediaItem, MediaStreamRow, MediaStreamSelectionPreferences, SubtitlePlaybackMode,
        apply_media_source_user_preferences, child_video_source_json_for_item,
    },
    library::reconcile::source_priority_score,
};

type EpisodeVersionKey = (String, Option<i64>, i64);

#[derive(Clone)]
struct VideoSourceRow {
    id: String,
    title: String,
    path: String,
    container: String,
    runtime_ticks: Option<i64>,
    size_bytes: Option<i64>,
}

impl From<media_items::Model> for VideoSourceRow {
    fn from(item: media_items::Model) -> Self {
        Self {
            id: item.id,
            title: item.title,
            path: item.path,
            container: item.container.unwrap_or_else(|| "bin".to_string()),
            runtime_ticks: item.runtime_ticks,
            size_bytes: item.size_bytes,
        }
    }
}

impl From<&MediaItem> for VideoSourceRow {
    fn from(item: &MediaItem) -> Self {
        Self {
            id: item.id.clone(),
            title: item.title.clone(),
            path: item.path.clone(),
            container: item.container.clone().unwrap_or_else(|| "bin".to_string()),
            runtime_ticks: item.runtime_ticks,
            size_bytes: item.size_bytes,
        }
    }
}

/// 仅查询分集多版本/子视频源所需的窄列，避免读取 `overview` 等大文本字段。
#[derive(Clone, FromQueryResult)]
struct NarrowEpisodeSourceRow {
    id: String,
    title: String,
    path: String,
    parent_id: String,
    is_public: i64,
    container: Option<String>,
    size_bytes: Option<i64>,
    runtime_ticks: Option<i64>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

impl From<NarrowEpisodeSourceRow> for VideoSourceRow {
    fn from(item: NarrowEpisodeSourceRow) -> Self {
        Self {
            id: item.id,
            title: item.title,
            path: item.path,
            container: item.container.unwrap_or_else(|| "bin".to_string()),
            runtime_ticks: item.runtime_ticks,
            size_bytes: item.size_bytes,
        }
    }
}

async fn fetch_narrow_source_rows(
    db: &sea_orm::DatabaseConnection,
    parent_ids: &[String],
    item_type: &str,
) -> anyhow::Result<Vec<NarrowEpisodeSourceRow>> {
    if parent_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for chunk in parent_ids.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, title, path, parent_id, is_public, container, size_bytes, runtime_ticks, season_number, episode_number
             FROM media_items
             WHERE parent_id IN ({placeholders}) AND item_type = ?"
        );
        let mut values: Vec<sea_orm::Value> = chunk.iter().map(|id| id.as_str().into()).collect();
        values.push(item_type.into());
        let query_rows = db
            .query_all_raw(crate::db::helpers::pg_statement(&sql, values))
            .await
            .with_context(|| format!("failed to batch find {item_type} sources"))?;
        for query_row in &query_rows {
            rows.push(
                NarrowEpisodeSourceRow::from_query_result(query_row, "")
                    .context("failed to decode narrow episode source row")?,
            );
        }
    }
    Ok(rows)
}

fn stack_info_for_source(row: &VideoSourceRow) -> Option<(String, i64)> {
    let parsed = crate::library::naming::parse_media_name(Path::new(&row.path), "movies");
    Some((parsed.stack_key?, parsed.stack_part?))
}

fn retain_primary_stack_parts(rows: &mut Vec<VideoSourceRow>) {
    // 每行仅解析一次 stack 信息，避免在 retain 与 sort 比较器中重复解析文件名。
    let mut annotated: Vec<(VideoSourceRow, Option<(String, i64)>)> = rows
        .drain(..)
        .map(|row| {
            let info = stack_info_for_source(&row);
            (row, info)
        })
        .collect();
    let mut first_parts = HashMap::<String, i64>::new();
    for (_, info) in &annotated {
        if let Some((key, part)) = info {
            first_parts
                .entry(key.clone())
                .and_modify(|first| *first = (*first).min(*part))
                .or_insert(*part);
        }
    }
    annotated.retain(|(_, info)| {
        info.as_ref()
            .is_none_or(|(key, part)| first_parts.get(key) == Some(part))
    });
    annotated.sort_by(|(left, left_info), (right, right_info)| {
        right_info
            .is_some()
            .cmp(&left_info.is_some())
            .then_with(|| left.title.cmp(&right.title))
    });
    rows.extend(annotated.into_iter().map(|(row, _)| row));
}

fn retain_primary_stack_parts_by_parent(rows: &mut Vec<(String, VideoSourceRow)>) {
    let mut first_parts = HashMap::<(String, String), i64>::new();
    for (parent_id, row) in rows.iter() {
        if let Some((key, part)) = stack_info_for_source(row) {
            first_parts
                .entry((parent_id.clone(), key))
                .and_modify(|first| *first = (*first).min(part))
                .or_insert(part);
        }
    }
    rows.retain(|(parent_id, row)| {
        stack_info_for_source(row)
            .is_none_or(|(key, part)| first_parts.get(&(parent_id.clone(), key)) == Some(&part))
    });
    rows.sort_by(|(left_parent, left), (right_parent, right)| {
        left_parent.cmp(right_parent).then_with(|| {
            stack_info_for_source(right)
                .is_some()
                .cmp(&stack_info_for_source(left).is_some())
                .then_with(|| left.title.cmp(&right.title))
        })
    });
}

fn sort_video_sources_by_preference(rows: &mut [VideoSourceRow]) {
    rows.sort_by(|left, right| {
        source_priority_score(&right.path)
            .cmp(&source_priority_score(&left.path))
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.path.cmp(&right.path))
    });
}

fn sort_video_sources_by_parent_preference(rows: &mut [(String, VideoSourceRow)]) {
    rows.sort_by(|(left_parent, left), (right_parent, right)| {
        left_parent.cmp(right_parent).then_with(|| {
            source_priority_score(&right.path)
                .cmp(&source_priority_score(&left.path))
                .then_with(|| left.title.cmp(&right.title))
                .then_with(|| left.path.cmp(&right.path))
        })
    });
}

async fn visible_parent_id_set(
    db: &sea_orm::DatabaseConnection,
    parent_ids: &HashSet<String>,
) -> anyhow::Result<HashSet<String>> {
    // 批量校验去重后的父级 ID 可见性（属于库或公开媒体项），替代循环内的 N+1 查询。
    let non_empty: Vec<String> = parent_ids
        .iter()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect();
    if non_empty.is_empty() {
        return Ok(HashSet::new());
    }

    let mut visible = HashSet::new();
    for chunk in non_empty.chunks(500) {
        let libs = Libraries::find()
            .filter(libraries::Column::Id.is_in(chunk.iter().cloned()))
            .all(db)
            .await
            .context("failed to batch check parent library visibility")?;
        for lib in libs {
            visible.insert(lib.id);
        }

        let remaining: Vec<String> = chunk
            .iter()
            .filter(|id| !visible.contains(id.as_str()))
            .cloned()
            .collect();
        if !remaining.is_empty() {
            let parents = MediaItems::find()
                .filter(media_items::Column::Id.is_in(remaining))
                .filter(media_items::Column::IsPublic.ne(0))
                .all(db)
                .await
                .context("failed to batch check parent item visibility")?;
            for parent in parents {
                visible.insert(parent.id);
            }
        }
    }
    Ok(visible)
}

async fn visible_media_item(
    db: &sea_orm::DatabaseConnection,
    item: &media_items::Model,
) -> anyhow::Result<bool> {
    if item.is_public == 0 {
        return Ok(false);
    }
    if item.parent_id.is_empty() {
        return Ok(true);
    }
    if Libraries::find_by_id(item.parent_id.clone())
        .one(db)
        .await
        .context("failed to check parent library visibility")?
        .is_some()
    {
        return Ok(true);
    }
    Ok(MediaItems::find_by_id(item.parent_id.clone())
        .one(db)
        .await
        .context("failed to check parent item visibility")?
        .is_some_and(|parent| parent.is_public != 0))
}

pub(crate) async fn media_streams_for_item(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
) -> anyhow::Result<Vec<JsonValue>> {
    let models = MediaStreams::find()
        .filter(crate::entities::media_streams::Column::ItemId.eq(item_id))
        .filter(
            crate::entities::media_streams::Column::StreamType
                .ne(crate::library::storage::MEDIA_PROBE_FAILURE_STREAM_TYPE),
        )
        .order_by_asc(crate::entities::media_streams::Column::StreamIndex)
        .all(db)
        .await
        .with_context(|| format!("failed to list media streams for item: {item_id}"))?;
    Ok(models
        .iter()
        .map(|model| media_stream_model_to_json(model, item_id))
        .collect())
}

pub(crate) async fn media_streams_for_items(
    db: &sea_orm::DatabaseConnection,
    item_ids: &[String],
) -> anyhow::Result<HashMap<String, Vec<JsonValue>>> {
    let mut stream_map: HashMap<String, Vec<JsonValue>> = HashMap::new();
    if item_ids.is_empty() {
        return Ok(stream_map);
    }

    for chunk in item_ids.chunks(500) {
        let models = MediaStreams::find()
            .filter(
                crate::entities::media_streams::Column::ItemId
                    .is_in(chunk.iter().map(|id| id.as_str())),
            )
            .filter(
                crate::entities::media_streams::Column::StreamType
                    .ne(crate::library::storage::MEDIA_PROBE_FAILURE_STREAM_TYPE),
            )
            .order_by_asc(crate::entities::media_streams::Column::ItemId)
            .order_by_asc(crate::entities::media_streams::Column::StreamIndex)
            .all(db)
            .await
            .with_context(|| "failed to list media streams for episode versions")?;

        for model in &models {
            let item_id = model.item_id.clone();
            let stream = media_stream_model_to_json(model, &item_id);
            stream_map.entry(item_id).or_default().push(stream);
        }
    }

    Ok(stream_map)
}

pub(crate) async fn apply_user_stream_preferences_to_sources(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    item_id: &str,
    media_sources: &mut [JsonValue],
) -> anyhow::Result<()> {
    if media_sources.is_empty() {
        return Ok(());
    }

    let mut item_ids = vec![item_id.to_string()];
    item_ids.extend(
        media_sources
            .iter()
            .filter_map(|source| source.get("Id").and_then(JsonValue::as_str))
            .filter(|id| !id.is_empty())
            .map(ToString::to_string),
    );
    item_ids.sort();
    item_ids.dedup();

    let base_preferences = user_stream_preferences_from_config(
        &crate::jellyfin::auth::user_configuration(db, user_id).await,
    );
    let remembered = user_stream_memory_by_item_id(db, user_id, &item_ids).await?;

    apply_preferences_to_sources_with_memory(
        item_id,
        media_sources,
        &base_preferences,
        &remembered,
    );

    Ok(())
}

pub(crate) async fn apply_user_stream_preferences_to_source_map(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    source_map: &mut HashMap<String, Vec<JsonValue>>,
) -> anyhow::Result<()> {
    if source_map.is_empty() {
        return Ok(());
    }

    let mut item_ids = Vec::new();
    for (item_id, sources) in source_map.iter() {
        item_ids.push(item_id.clone());
        item_ids.extend(
            sources
                .iter()
                .filter_map(|source| source.get("Id").and_then(JsonValue::as_str))
                .filter(|id| !id.is_empty())
                .map(ToString::to_string),
        );
    }
    item_ids.sort();
    item_ids.dedup();

    let base_preferences = user_stream_preferences_from_config(
        &crate::jellyfin::auth::user_configuration(db, user_id).await,
    );
    let remembered = user_stream_memory_by_item_id(db, user_id, &item_ids).await?;

    for (item_id, sources) in source_map.iter_mut() {
        apply_preferences_to_sources_with_memory(item_id, sources, &base_preferences, &remembered);
    }

    Ok(())
}

fn apply_preferences_to_sources_with_memory(
    item_id: &str,
    media_sources: &mut [JsonValue],
    base_preferences: &MediaStreamSelectionPreferences,
    remembered: &HashMap<String, (Option<i64>, Option<i64>)>,
) {
    for source in media_sources {
        let source_id = source.get("Id").and_then(JsonValue::as_str);
        let mut preferences = base_preferences.clone();
        if let Some((audio, subtitle)) = source_id
            .and_then(|id| remembered.get(id))
            .or_else(|| remembered.get(item_id))
            .copied()
        {
            preferences.remembered_audio_stream_index = audio;
            preferences.remembered_subtitle_stream_index = subtitle;
        }
        apply_media_source_user_preferences(source, &preferences);
    }
}

fn user_stream_preferences_from_config(config: &JsonValue) -> MediaStreamSelectionPreferences {
    MediaStreamSelectionPreferences {
        audio_languages: normalize_user_language(config, "AudioLanguagePreference"),
        subtitle_languages: normalize_user_language(config, "SubtitleLanguagePreference"),
        subtitle_mode: SubtitlePlaybackMode::from_jellyfin_value(
            config.get("SubtitleMode").and_then(JsonValue::as_str),
        ),
        play_default_audio_track: config
            .get("PlayDefaultAudioTrack")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true),
        remember_audio_selections: config
            .get("RememberAudioSelections")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true),
        remember_subtitle_selections: config
            .get("RememberSubtitleSelections")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true),
        remembered_audio_stream_index: None,
        remembered_subtitle_stream_index: None,
    }
}

fn normalize_user_language(config: &JsonValue, key: &str) -> Vec<String> {
    config
        .get(key)
        .and_then(JsonValue::as_str)
        .map(crate::jellyfin::system::normalize_language_codes)
        .unwrap_or_default()
}

async fn user_stream_memory_by_item_id(
    db: &sea_orm::DatabaseConnection,
    user_id: &str,
    item_ids: &[String],
) -> anyhow::Result<HashMap<String, (Option<i64>, Option<i64>)>> {
    let mut remembered = HashMap::new();
    if item_ids.is_empty() {
        return Ok(remembered);
    }

    for chunk in item_ids.chunks(500) {
        let rows = UserData::find()
            .filter(user_data::Column::UserId.eq(user_id))
            .filter(user_data::Column::ItemId.is_in(chunk.iter().map(|id| id.as_str())))
            .all(db)
            .await
            .context("failed to load remembered media stream selections")?;
        for row in rows {
            remembered.insert(
                row.item_id,
                (row.audio_stream_index, row.subtitle_stream_index),
            );
        }
    }

    Ok(remembered)
}

fn media_stream_model_to_json(model: &MediaStreamModel, item_id: &str) -> JsonValue {
    MediaStreamRow {
        stream_index: model.stream_index,
        stream_type: model.stream_type.clone(),
        codec: model.codec.clone(),
        profile: model.profile.clone(),
        codec_tag: model.codec_tag.clone(),
        language: model.language.clone(),
        title: model.title.clone(),
        comment: model.comment.clone(),
        bit_rate: model.bit_rate,
        width: model.width,
        height: model.height,
        aspect_ratio: model.aspect_ratio.clone(),
        average_frame_rate: model.average_frame_rate,
        real_frame_rate: model.real_frame_rate,
        reference_frame_rate: model.reference_frame_rate,
        channels: model.channels,
        channel_layout: model.channel_layout.clone(),
        sample_rate: model.sample_rate,
        bit_depth: model.bit_depth,
        ref_frames: model.ref_frames,
        is_interlaced: model.is_interlaced != 0,
        is_avc: model.is_avc.map(|value| value != 0),
        is_anamorphic: model.is_anamorphic.map(|value| value != 0),
        pixel_format: model.pixel_format.clone(),
        level: model.level,
        color_range: model.color_range.clone(),
        color_space: model.color_space.clone(),
        color_transfer: model.color_transfer.clone(),
        color_primaries: model.color_primaries.clone(),
        time_base: model.time_base.clone(),
        codec_time_base: model.codec_time_base.clone(),
        nal_length_size: model.nal_length_size.clone(),
        rotation: model.rotation,
        video_range: model.video_range.clone(),
        video_range_type: model.video_range_type.clone(),
        hdr10_plus_present_flag: model.hdr10_plus_present_flag.map(|value| value != 0),
        is_default: model.is_default != 0,
        is_forced: model.is_forced != 0,
        is_hearing_impaired: model.is_hearing_impaired != 0,
        is_original: model.is_original.map(|value| value != 0),
        path: model.path.clone(),
        is_external: model.is_external != 0,
    }
    .to_jellyfin_json(item_id)
}

/// For Movie folders, find child Video items and return their media sources
pub(crate) async fn child_video_sources(
    db: &sea_orm::DatabaseConnection,
    parent_id: &str,
    include_private: bool,
) -> anyhow::Result<Vec<JsonValue>> {
    let rows = MediaItems::find()
        .filter(media_items::Column::ParentId.eq(parent_id))
        .filter(media_items::Column::ItemType.eq("Video"))
        .order_by_asc(media_items::Column::Title)
        .all(db)
        .await
        .with_context(|| format!("failed to find video children for: {parent_id}"))?;

    let mut visible_rows = Vec::new();
    for row in rows {
        if !include_private && !visible_media_item(db, &row).await? {
            continue;
        }
        visible_rows.push(VideoSourceRow::from(row));
    }
    retain_primary_stack_parts(&mut visible_rows);
    sort_video_sources_by_preference(&mut visible_rows);

    let mut sources = Vec::new();
    for row in visible_rows {
        let video_id = row.id;
        let title = row.title;
        let path = row.path;
        let source_name = media_source_file_name(&path, &title);
        let container = row.container;
        let size = row.size_bytes;
        let runtime_ticks = row.runtime_ticks;

        // Add media streams for this video
        let streams = media_streams_for_item(db, &video_id)
            .await
            .unwrap_or_default();

        let source = child_video_source_json_for_item(
            parent_id,
            &video_id,
            &source_name,
            &path,
            &container,
            size,
            runtime_ticks,
            streams,
        );
        sources.push(source);
    }

    Ok(sources)
}

/// For Movie/Episode folders, batch load their child Video files as MediaSourceInfo entries.
pub(crate) async fn batch_child_video_sources(
    db: &sea_orm::DatabaseConnection,
    parent_ids: &[String],
    include_private: bool,
    include_streams: bool,
) -> anyhow::Result<HashMap<String, Vec<JsonValue>>> {
    let mut source_map: HashMap<String, Vec<JsonValue>> = HashMap::new();
    if parent_ids.is_empty() {
        return Ok(source_map);
    }

    let visible_parents = if include_private {
        HashSet::new()
    } else {
        let parent_set: HashSet<String> = parent_ids.iter().cloned().collect();
        visible_parent_id_set(db, &parent_set).await?
    };

    let mut source_rows: Vec<(String, VideoSourceRow)> = Vec::new();
    for chunk in parent_ids.chunks(500) {
        let rows = MediaItems::find()
            .filter(media_items::Column::ParentId.is_in(chunk.iter().cloned()))
            .filter(media_items::Column::ItemType.eq("Video"))
            .order_by_asc(media_items::Column::ParentId)
            .order_by_asc(media_items::Column::Title)
            .all(db)
            .await
            .with_context(|| "failed to batch find child video sources")?;
        for row in rows {
            if !include_private
                && (row.is_public == 0
                    || (!row.parent_id.is_empty() && !visible_parents.contains(&row.parent_id)))
            {
                continue;
            }
            source_rows.push((row.parent_id.clone(), VideoSourceRow::from(row)));
        }
    }
    retain_primary_stack_parts_by_parent(&mut source_rows);
    sort_video_sources_by_parent_preference(&mut source_rows);

    let stream_map = if include_streams {
        let mut source_ids = source_rows
            .iter()
            .map(|(_, row)| row.id.clone())
            .collect::<Vec<_>>();
        source_ids.sort();
        source_ids.dedup();
        media_streams_for_items(db, &source_ids)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    for (parent_id, row) in source_rows {
        source_map
            .entry(parent_id.clone())
            .or_default()
            .push(child_video_source_json_for_item(
                &parent_id,
                &row.id,
                &media_source_file_name(&row.path, &row.title),
                &row.path,
                &row.container,
                row.size_bytes,
                row.runtime_ticks,
                stream_map.get(&row.id).cloned().unwrap_or_default(),
            ));
    }

    Ok(source_map)
}

/// For episode rows that represent one file/version, return all sibling files
/// for the same season/episode as MediaSourceInfo entries.
pub(crate) async fn episode_version_sources(
    db: &sea_orm::DatabaseConnection,
    item: &MediaItem,
    include_private: bool,
) -> anyhow::Result<Vec<JsonValue>> {
    if item.item_type != "Episode" || item.is_folder || item.episode_number.is_none() {
        return Ok(Vec::new());
    }

    let children = MediaItems::find()
        .filter(media_items::Column::ParentId.eq(&item.id))
        .filter(media_items::Column::ItemType.eq("Video"))
        .all(db)
        .await
        .with_context(|| format!("failed to find child episode versions for: {}", item.id))?;
    let mut rows = if children.is_empty() {
        let mut query = MediaItems::find()
            .filter(media_items::Column::ParentId.eq(&item.parent_id))
            .filter(media_items::Column::ItemType.eq("Episode"))
            .filter(media_items::Column::EpisodeNumber.eq(item.episode_number.unwrap_or_default()));
        query = if let Some(season_number) = item.season_number {
            query.filter(media_items::Column::SeasonNumber.eq(season_number))
        } else {
            query.filter(media_items::Column::SeasonNumber.is_null())
        };
        query
            .all(db)
            .await
            .with_context(|| format!("failed to find episode versions for: {}", item.id))?
    } else {
        children
    };
    let uses_child_versions = rows
        .first()
        .is_some_and(|row| row.parent_id == item.id && row.item_type == "Video");
    let mut visible_rows = uses_child_versions
        .then(|| vec![VideoSourceRow::from(item)])
        .unwrap_or_default();
    for row in rows.drain(..) {
        if include_private || visible_media_item(db, &row).await? {
            visible_rows.push(VideoSourceRow::from(row));
        }
    }
    let mut rows = visible_rows;
    retain_primary_stack_parts(&mut rows);
    sort_episode_version_sources_for_item(&mut rows, &item.id);

    let mut sources = Vec::new();
    for row in rows {
        let source_id = row.id;
        let title = row.title;
        let path = row.path;
        let source_name = media_source_file_name(&path, &title);
        let container = row.container;
        let size = row.size_bytes;
        let runtime_ticks = row.runtime_ticks;
        let streams = media_streams_for_item(db, &source_id)
            .await
            .unwrap_or_default();
        sources.push(child_video_source_json_for_item(
            &item.id,
            &source_id,
            &source_name,
            &path,
            &container,
            size,
            runtime_ticks,
            streams,
        ));
    }

    Ok(sources)
}

pub(crate) async fn batch_episode_version_sources(
    db: &sea_orm::DatabaseConnection,
    items: &[MediaItem],
    include_private: bool,
    include_streams: bool,
) -> anyhow::Result<HashMap<String, Vec<JsonValue>>> {
    let episode_items: Vec<&MediaItem> = items
        .iter()
        .filter(|item| {
            item.item_type == "Episode" && !item.is_folder && item.episode_number.is_some()
        })
        .collect();
    if episode_items.is_empty() {
        return Ok(HashMap::new());
    }

    let mut episode_keys = episode_items
        .iter()
        .filter_map(|item| episode_version_key(item))
        .collect::<Vec<_>>();
    episode_keys.sort();
    episode_keys.dedup();

    let episode_key_set = episode_keys.iter().cloned().collect::<HashSet<_>>();
    let parent_ids = episode_keys
        .iter()
        .map(|(parent_id, _, _)| parent_id.clone())
        .collect::<HashSet<_>>();
    let parent_id_list = parent_ids.iter().cloned().collect::<Vec<_>>();
    let episode_ids = episode_items
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();

    let (visible_episode_parents_res, rows_res, child_rows_res) = tokio::join!(
        async {
            if include_private {
                Ok(HashSet::new())
            } else {
                visible_parent_id_set(db, &parent_ids).await
            }
        },
        fetch_narrow_source_rows(db, &parent_id_list, "Episode"),
        fetch_narrow_source_rows(db, &episode_ids, "Video"),
    );
    let visible_episode_parents = visible_episode_parents_res?;
    let rows = rows_res?;
    let child_rows = child_rows_res?;

    let mut grouped: HashMap<EpisodeVersionKey, Vec<VideoSourceRow>> = HashMap::new();
    for row in rows {
        if !include_private
            && (row.is_public == 0
                || (!row.parent_id.is_empty() && !visible_episode_parents.contains(&row.parent_id)))
        {
            continue;
        }
        let Some(episode_number) = row.episode_number else {
            continue;
        };
        let key = (row.parent_id.clone(), row.season_number, episode_number);
        if episode_key_set.contains(&key) {
            grouped
                .entry(key)
                .or_default()
                .push(VideoSourceRow::from(row));
        }
    }

    let visible_child_parents = if include_private || child_rows.is_empty() {
        HashSet::new()
    } else {
        let child_parent_ids: HashSet<String> = child_rows
            .iter()
            .filter(|row| row.is_public != 0)
            .map(|row| row.parent_id.clone())
            .collect();
        visible_parent_id_set(db, &child_parent_ids).await?
    };
    let mut child_grouped: HashMap<String, Vec<VideoSourceRow>> = HashMap::new();
    for row in child_rows {
        if include_private
            || (row.is_public != 0
                && (row.parent_id.is_empty() || visible_child_parents.contains(&row.parent_id)))
        {
            child_grouped
                .entry(row.parent_id.clone())
                .or_default()
                .push(VideoSourceRow::from(row));
        }
    }

    let stream_map = if include_streams {
        let mut source_ids: Vec<String> = grouped
            .values()
            .flat_map(|rows| rows.iter().map(|row| row.id.clone()))
            .collect();
        source_ids.extend(
            child_grouped
                .values()
                .flat_map(|rows| rows.iter().map(|row| row.id.clone())),
        );
        source_ids.extend(
            episode_items
                .iter()
                .filter(|item| child_grouped.contains_key(&item.id))
                .map(|item| item.id.clone()),
        );
        source_ids.sort();
        source_ids.dedup();
        media_streams_for_items(db, &source_ids)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let mut source_map: HashMap<String, Vec<JsonValue>> = HashMap::new();
    for item in episode_items {
        let Some(key) = episode_version_key(item) else {
            continue;
        };
        let mut rows = if let Some(children) = child_grouped.get(&item.id) {
            let mut rows = Vec::with_capacity(children.len() + 1);
            rows.push(VideoSourceRow::from(item));
            rows.extend(children.clone());
            retain_primary_stack_parts(&mut rows);
            rows
        } else if let Some(rows) = grouped.get(&key) {
            rows.clone()
        } else {
            continue;
        };
        sort_episode_version_sources_for_item(&mut rows, &item.id);

        let sources = rows
            .iter()
            .map(|row| {
                child_video_source_json_for_item(
                    &item.id,
                    &row.id,
                    &media_source_file_name(&row.path, &row.title),
                    &row.path,
                    &row.container,
                    row.size_bytes,
                    row.runtime_ticks,
                    stream_map.get(&row.id).cloned().unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>();
        if !sources.is_empty() {
            source_map.insert(item.id.clone(), sources);
        }
    }

    Ok(source_map)
}

fn episode_version_key(item: &MediaItem) -> Option<EpisodeVersionKey> {
    Some((
        item.parent_id.clone(),
        item.season_number,
        item.episode_number?,
    ))
}

fn sort_episode_version_sources_for_item(rows: &mut [VideoSourceRow], item_id: &str) {
    rows.sort_by(|a, b| {
        let a_rank = if a.id == item_id { 0 } else { 1 };
        let b_rank = if b.id == item_id { 0 } else { 1 };
        a_rank
            .cmp(&b_rank)
            .then_with(|| compare_size_desc_nulls_last(a.size_bytes, b.size_bytes))
            .then_with(|| a.path.cmp(&b.path))
    });
}

fn compare_size_desc_nulls_last(a: Option<i64>, b: Option<i64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn media_source_file_name(path: &str, fallback_title: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback_title);
    crate::library::naming::media_source_display_name(path, name)
}

pub async fn subtitle_stream_path(
    db: &sea_orm::DatabaseConnection,
    item_id: &str,
    stream_index: i64,
) -> anyhow::Result<Option<String>> {
    let model = MediaStreams::find()
        .filter(crate::entities::media_streams::Column::ItemId.eq(item_id))
        .filter(crate::entities::media_streams::Column::StreamIndex.eq(stream_index))
        .filter(crate::entities::media_streams::Column::StreamType.eq("Subtitle"))
        .filter(crate::entities::media_streams::Column::IsExternal.eq(1_i64))
        .one(db)
        .await
        .with_context(|| format!("failed to find subtitle stream: {item_id}:{stream_index}"))?;
    Ok(model.and_then(|m| m.path))
}

#[cfg(test)]
mod tests {
    use super::{
        VideoSourceRow, batch_episode_version_sources, child_video_sources,
        episode_version_sources, media_streams_for_item, retain_primary_stack_parts,
        sort_video_sources_by_preference,
    };
    use crate::entities::{
        media_items::{self, Entity as MediaItems},
        media_streams::{self, Entity as MediaStreams},
    };
    use crate::library::models::MediaItem;
    use sea_orm::{DatabaseConnection, EntityTrait, Set};

    #[test]
    fn multipart_files_are_not_exposed_as_alternate_media_sources() {
        let mut rows = [
            ("4k-2", "/movies/Movie/Movie 4K CD2.mkv"),
            ("1080-1", "/movies/Movie/Movie 1080p CD1.mkv"),
            ("standalone", "/movies/Movie/Movie Directors Cut.mkv"),
            ("4k-1", "/movies/Movie/Movie 4K CD1.mkv"),
            ("1080-2", "/movies/Movie/Movie 1080p CD2.mkv"),
        ]
        .into_iter()
        .map(|(id, path)| VideoSourceRow {
            id: id.to_string(),
            title: id.to_string(),
            path: path.to_string(),
            container: "mkv".to_string(),
            runtime_ticks: None,
            size_bytes: None,
        })
        .collect::<Vec<_>>();

        retain_primary_stack_parts(&mut rows);
        let ids = rows.into_iter().map(|row| row.id).collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&"4k-1".to_string()));
        assert!(ids.contains(&"1080-1".to_string()));
        assert!(ids.contains(&"standalone".to_string()));
    }

    #[test]
    fn xunlei_source_precedes_fallback_source() {
        let mut rows = vec![
            VideoSourceRow {
                id: "quark".to_string(),
                title: "Episode".to_string(),
                path: "/media/番/穹庐下的魔女 (2026)/S01E01.strm".to_string(),
                container: "strm".to_string(),
                runtime_ticks: None,
                size_bytes: Some(10_000),
            },
            VideoSourceRow {
                id: "xunlei".to_string(),
                title: "Episode".to_string(),
                path: "/media/迅雷-番/穹庐下的魔女 (2026)/S01E01.strm".to_string(),
                container: "strm".to_string(),
                runtime_ticks: None,
                size_bytes: Some(1_000),
            },
        ];

        sort_video_sources_by_preference(&mut rows);
        assert_eq!(rows[0].id, "xunlei");
    }

    #[tokio::test]
    async fn child_video_sources_hide_private_versions_unless_requested() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        for (id, parent_id, item_type, is_folder, is_public) in [
            ("movie", "", "Movie", 1_i64, 1_i64),
            ("public", "movie", "Video", 0_i64, 1_i64),
            ("private", "movie", "Video", 0_i64, 0_i64),
            ("private-parent", "", "Movie", 1_i64, 0_i64),
            ("hidden-child", "private-parent", "Video", 0_i64, 1_i64),
        ] {
            insert_test_media_item(
                &db,
                id,
                id,
                &format!("/tmp/{id}.mkv"),
                "",
                parent_id,
                item_type,
                is_folder,
                is_public,
                None,
                None,
                None,
            )
            .await;
        }

        assert_eq!(
            child_video_sources(&db, "movie", false)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            child_video_sources(&db, "movie", true).await.unwrap().len(),
            2
        );
        assert_eq!(
            child_video_sources(&db, "private-parent", false)
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            child_video_sources(&db, "private-parent", true)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn media_streams_hide_probe_failure_markers() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_test_media_item(
            &db,
            "movie",
            "Movie",
            "/tmp/movie.mkv",
            "movies",
            "movies",
            "Movie",
            0,
            1,
            Some(100),
            None,
            None,
        )
        .await;
        for (id, index, stream_type) in [
            ("stream-video", 0_i64, "Video"),
            (
                "stream-failure",
                -1_i64,
                crate::library::storage::MEDIA_PROBE_FAILURE_STREAM_TYPE,
            ),
        ] {
            MediaStreams::insert(media_streams::ActiveModel {
                id: Set(id.to_string()),
                item_id: Set("movie".to_string()),
                stream_index: Set(index),
                stream_type: Set(stream_type.to_string()),
                created_at: Set(1),
                ..Default::default()
            })
            .exec_without_returning(&db)
            .await
            .unwrap();
        }

        let streams = media_streams_for_item(&db, "movie").await.unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0]["Type"], "Video");
    }

    #[tokio::test]
    async fn episode_version_sources_group_sibling_files_by_episode_number() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };

        for (id, title, parent_id, item_type, is_public, path, season, episode, size) in [
            (
                "season",
                "Season 1",
                "series",
                "Season",
                1_i64,
                "/tmp/show/Season 1",
                Some(1_i64),
                None,
                None,
            ),
            (
                "ep-1080",
                "Pilot",
                "season",
                "Episode",
                1_i64,
                "/tmp/show/Season 1/Show.S01E01.1080p.mkv",
                Some(1),
                Some(1),
                Some(100_i64),
            ),
            (
                "ep-2160",
                "Pilot",
                "season",
                "Episode",
                1_i64,
                "/tmp/show/Season 1/Show.S01E01.2160p.HDR.mkv",
                Some(1),
                Some(1),
                Some(200),
            ),
            (
                "ep-private",
                "Pilot",
                "season",
                "Episode",
                0_i64,
                "/tmp/show/Season 1/Show.S01E01.2160p.DV.mkv",
                Some(1),
                Some(1),
                Some(300),
            ),
            (
                "ep-2",
                "Second",
                "season",
                "Episode",
                1_i64,
                "/tmp/show/Season 1/Show.S01E02.1080p.mkv",
                Some(1),
                Some(2),
                Some(400),
            ),
        ] {
            insert_test_media_item(
                &db,
                id,
                title,
                path,
                "tv",
                parent_id,
                item_type,
                if item_type == "Season" { 1 } else { 0 },
                is_public,
                size,
                season,
                episode,
            )
            .await;
        }

        let item = episode_item("ep-1080", 100);

        let public_sources = episode_version_sources(&db, &item, false).await.unwrap();
        assert_eq!(
            public_sources
                .iter()
                .map(|source| source["Id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["ep-1080", "ep-2160"]
        );
        assert_eq!(public_sources[0]["Name"], "Show.S01E01.1080p.mkv");
        assert_eq!(public_sources[1]["Name"], "Show.S01E01.2160p.HDR.mkv");

        let admin_sources = episode_version_sources(&db, &item, true).await.unwrap();
        assert_eq!(admin_sources.len(), 3);
        assert!(
            admin_sources
                .iter()
                .any(|source| source["Id"] == "ep-private")
        );

        let mut second_item = episode_item("ep-2", 400);
        second_item.title = "Second".to_string();
        second_item.path = "/tmp/show/Season 1/Show.S01E02.1080p.mkv".to_string();
        second_item.episode_number = Some(2);

        let batch_sources = batch_episode_version_sources(&db, &[item, second_item], false, false)
            .await
            .unwrap();
        assert_eq!(
            batch_sources
                .get("ep-1080")
                .unwrap()
                .iter()
                .map(|source| source["Id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["ep-1080", "ep-2160"]
        );
        assert_eq!(
            batch_sources
                .get("ep-2")
                .unwrap()
                .iter()
                .map(|source| source["Id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["ep-2"]
        );
    }

    #[tokio::test]
    async fn episode_version_sources_include_owned_video_children() {
        let Some(db) = crate::db::test_db().await else {
            return;
        };
        insert_test_media_item(
            &db,
            "owned-episode",
            "Pilot",
            "/tmp/show/Season 1/Show.S01E01.2160p.mkv",
            "tv",
            "season",
            "Episode",
            0,
            1,
            Some(200),
            Some(1),
            Some(1),
        )
        .await;
        insert_test_media_item(
            &db,
            "owned-1080",
            "Pilot",
            "/tmp/show/Season 1/Show.S01E01.1080p.mkv",
            "tv",
            "owned-episode",
            "Video",
            0,
            1,
            Some(100),
            Some(1),
            Some(1),
        )
        .await;
        let mut item = episode_item("owned-episode", 200);
        item.path = "/tmp/show/Season 1/Show.S01E01.2160p.mkv".to_string();

        let sources = episode_version_sources(&db, &item, false).await.unwrap();
        assert_eq!(
            sources
                .iter()
                .map(|source| source["Id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["owned-episode", "owned-1080"]
        );
        let batch = batch_episode_version_sources(&db, &[item], false, false)
            .await
            .unwrap();
        assert_eq!(batch["owned-episode"].len(), 2);
    }

    fn episode_item(id: &str, size_bytes: i64) -> MediaItem {
        MediaItem {
            id: id.to_string(),
            title: "Pilot".to_string(),
            path: format!("/tmp/show/Season 1/Show.S01E01.1080p.{id}.mkv"),
            library_id: "tv".to_string(),
            collection_type: "tvshows".to_string(),
            parent_id: "season".to_string(),
            item_type: "Episode".to_string(),
            extra_type: None,
            video_type: None,
            iso_type: None,
            video_3d_format: None,
            is_folder: false,
            container: Some("mkv".to_string()),
            overview: None,
            official_rating: None,
            custom_rating: None,
            extended_video_type: None,
            original_title: None,
            sort_name: None,
            forced_sort_name: None,
            lock_data: false,
            locked_fields: Vec::new(),
            tagline: None,
            collection_name: None,
            original_language: None,
            series_status: None,
            home_page_url: None,
            remote_trailers: Vec::new(),
            production_locations: Vec::new(),
            production_year: None,
            premiere_date: None,
            end_date: None,
            runtime_ticks: None,
            display_order: None,
            size_bytes: Some(size_bytes),
            season_number: Some(1),
            episode_number: Some(1),
            episode_number_end: None,
            community_rating: None,
            critic_rating: None,
            created_at: 1,
            modified_at: 1,
            is_public: true,
            is_favorite: false,
            played: false,
            playback_position_ticks: 0,
            played_percentage: None,
            play_count: 0,
            last_played_at: None,
            image_tags: None,
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_test_media_item(
        db: &DatabaseConnection,
        id: &str,
        title: &str,
        path: &str,
        library_id: &str,
        parent_id: &str,
        item_type: &str,
        is_folder: i64,
        is_public: i64,
        size_bytes: Option<i64>,
        season_number: Option<i64>,
        episode_number: Option<i64>,
    ) {
        MediaItems::insert(media_items::ActiveModel {
            id: Set(id.to_string()),
            title: Set(title.to_string()),
            path: Set(path.to_string()),
            library_id: Set(library_id.to_string()),
            parent_id: Set(parent_id.to_string()),
            item_type: Set(item_type.to_string()),
            is_folder: Set(is_folder),
            is_public: Set(is_public),
            container: Set(Some("mkv".to_string())),
            size_bytes: Set(size_bytes),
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
}
