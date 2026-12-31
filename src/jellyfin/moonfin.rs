use std::collections::HashMap;

use axum::{
    Json,
    extract::Query,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Lightweight Moonfin compatibility stubs. These endpoints return the empty
/// shapes Moonfin clients parse, without enabling plugin features.
pub async fn ping(Query(_query): Query<HashMap<String, String>>) -> Response {
    Json(json!({
        "installed": false,
        "version": "0.0.0",
        "settingsSyncEnabled": false,
        "serverName": "jellyfin-rs",
        "seerrEnabled": false,
        "seerrUrl": null,
        "mdblistAvailable": false,
        "tmdbAvailable": false,
        "tmdbThumbsSupported": false,
        "tmdbPersonLinksSupported": false,
        "tmdbReviewsSupported": false,
        "tmdbDetailsSupported": false,
        "discoverChartsSupported": false,
        "messagesSupported": false,
        "pinSupported": false,
        "incompleteRecordingsSupported": false,
        "recordingOwnersSupported": false,
        "extendedCompleteShowingsSupported": false,
        "recommendationsSupported": false,
        "smartSearchEnabled": false,
        "calendarAvailable": false,
        "calendarDaysBack": 0,
        "calendarDaysAhead": 0,
        "calendarReminders": false,
        "arrQueueAvailable": false,
        "socketRelay": false,
        "pushSupported": false,
        "notificationCenter": false,
        "avatarsSupported": false,
        "defaultSettings": {},
    }))
    .into_response()
}

pub async fn games_libraries() -> Response {
    Json(json!([])).into_response()
}

pub async fn pin_status() -> Response {
    Json(json!({ "enabled": false })).into_response()
}

pub async fn pin_write() -> Response {
    Json(json!({ "enabled": false })).into_response()
}

pub async fn poster_badges_items(Query(_query): Query<HashMap<String, String>>) -> Response {
    Json(json!({
        "enabled": false,
        "version": "",
        "maxPerCorner": 1,
        "items": {},
    }))
    .into_response()
}

pub async fn anime_markers_items(Query(_query): Query<HashMap<String, String>>) -> Response {
    Json(json!({
        "enabled": false,
        "items": {},
    }))
    .into_response()
}

pub async fn anime_markers_series(Query(_query): Query<HashMap<String, String>>) -> Response {
    Json(json!({
        "enabled": false,
        "matched": false,
        "pending": false,
        "episodes": {},
        "seasons": {},
    }))
    .into_response()
}

pub async fn tmdb_next_episode(Query(_query): Query<HashMap<String, String>>) -> Response {
    Json(json!({
        "success": false,
        "airDate": null,
        "seasonNumber": null,
        "episodeNumber": null,
        "name": null,
        "error": "Moonfin TMDb next-episode lookup is not available",
    }))
    .into_response()
}

pub async fn watch_party_config() -> Response {
    Json(json!({
        "enabled": false,
        "chat": false,
        "reactions": false,
        "alerts": false,
        "everyone_control_allowed": false,
        "max_members": 0,
        "version": 0,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        anime_markers_items, anime_markers_series, games_libraries, pin_status, ping,
        poster_badges_items, tmdb_next_episode, watch_party_config,
    };
    use axum::{body::to_bytes, extract::Query, response::IntoResponse};
    use serde_json::Value;
    use std::collections::HashMap;

    async fn json_body(response: axum::response::Response) -> Value {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn moonfin_stubs_return_parseable_empty_payloads() {
        let ping = json_body(ping(Query(HashMap::new())).await.into_response()).await;
        assert_eq!(ping["installed"], false);
        assert_eq!(ping["settingsSyncEnabled"], false);

        let libraries = json_body(games_libraries().await.into_response()).await;
        assert!(libraries.as_array().unwrap().is_empty());

        let pin = json_body(pin_status().await.into_response()).await;
        assert_eq!(pin["enabled"], false);

        let badges = json_body(
            poster_badges_items(Query(HashMap::from([(
                "ids".to_string(),
                "a,b".to_string(),
            )])))
            .await
            .into_response(),
        )
        .await;
        assert_eq!(badges["enabled"], false);
        assert!(badges["items"].as_object().unwrap().is_empty());

        let marker_items = json_body(
            anime_markers_items(Query(HashMap::from([("ids".to_string(), "a".to_string())])))
                .await
                .into_response(),
        )
        .await;
        assert_eq!(marker_items["enabled"], false);

        let marker_series = json_body(
            anime_markers_series(Query(HashMap::from([(
                "seriesId".to_string(),
                "series-1".to_string(),
            )])))
            .await
            .into_response(),
        )
        .await;
        assert_eq!(marker_series["enabled"], false);
        assert!(marker_series["episodes"].as_object().unwrap().is_empty());

        let next_episode = json_body(
            tmdb_next_episode(Query(HashMap::from([(
                "tmdbId".to_string(),
                "1".to_string(),
            )])))
            .await
            .into_response(),
        )
        .await;
        assert_eq!(next_episode["success"], false);

        let watch_party = json_body(watch_party_config().await.into_response()).await;
        assert_eq!(watch_party["enabled"], false);
        assert_eq!(watch_party["max_members"], 0);
    }
}
