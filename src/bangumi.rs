use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::Context;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

pub const DEFAULT_BASE_URL: &str = "https://api.bgm.tv";
pub const DEFAULT_USER_AGENT: &str = "PainKiller0x0/jellyfin-rs";
pub const BANGUMI_PROVIDER: &str = "Bangumi";
pub(crate) const BANGUMI_ENABLED_KEY: &str = "bangumi_enabled";
pub(crate) const BANGUMI_BASE_URL_KEY: &str = "bangumi_base_url";
pub(crate) const BANGUMI_PROXY_SECRET_KEY: &str = "bangumi_proxy_secret";
pub(crate) const BANGUMI_ACCESS_TOKEN_KEY: &str = "bangumi_access_token";
const PROXY_SECRET_HEADER: HeaderName = HeaderName::from_static("x-proxy-secret");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RATE_LIMIT: Duration = Duration::from_millis(250);

static LAST_REQUEST_AT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct BangumiConfig {
    pub enabled: bool,
    pub base_url: String,
    pub proxy_secret: Option<String>,
    pub access_token: Option<String>,
    pub user_agent: String,
    pub rate_limit: Duration,
}

impl Default for BangumiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: DEFAULT_BASE_URL.to_string(),
            proxy_secret: None,
            access_token: None,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            rate_limit: DEFAULT_RATE_LIMIT,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BangumiSubject {
    #[serde(default)]
    pub id: i64,
    #[serde(default, rename = "type")]
    pub subject_type: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub name_cn: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BangumiEpisode {
    #[serde(default)]
    pub id: i64,
    #[serde(default, rename = "type")]
    pub episode_type: i64,
    #[serde(default)]
    pub sort: Option<f64>,
    #[serde(default)]
    pub ep: Option<f64>,
    #[serde(default)]
    pub desc: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct BangumiSearchResponse {
    #[serde(default)]
    data: Vec<BangumiSubject>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct BangumiEpisodePage {
    #[serde(default)]
    data: Vec<BangumiEpisode>,
    #[serde(default)]
    total: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BangumiRelatedSubject {
    #[serde(default)]
    pub id: i64,
    #[serde(default, rename = "type")]
    pub subject_type: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub name_cn: String,
}

pub fn normalize_base_url(base_url: &str) -> anyhow::Result<String> {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        return Ok(DEFAULT_BASE_URL.to_string());
    }
    if base_url.len() > 2048 {
        anyhow::bail!("Bangumi base URL is too long");
    }
    if base_url
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        anyhow::bail!("Bangumi base URL contains invalid characters");
    }
    let normalized = if base_url.contains("://") {
        base_url.to_string()
    } else {
        format!("https://{base_url}")
    };
    let parsed = reqwest::Url::parse(&normalized)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        anyhow::bail!("Bangumi base URL must be an http(s) URL");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        anyhow::bail!("Bangumi base URL must not contain query or fragment");
    }
    Ok(normalized.trim_end_matches('/').to_string())
}

pub fn api_url(base_url: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

pub fn request_headers(config: &BangumiConfig) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&config.user_agent).context("invalid Bangumi User-Agent")?,
    );
    if let Some(secret) = config
        .proxy_secret
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        headers.insert(
            PROXY_SECRET_HEADER,
            HeaderValue::from_str(secret).context("invalid Bangumi proxy secret")?,
        );
    }
    if let Some(token) = config
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let value = if token.to_ascii_lowercase().starts_with("bearer ") {
            token.to_string()
        } else {
            format!("Bearer {token}")
        };
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&value).context("invalid Bangumi access token")?,
        );
    }
    Ok(headers)
}

pub async fn load_config(db: &sea_orm::DatabaseConnection) -> BangumiConfig {
    let env_base = std::env::var("JELLYFIN_RS_BANGUMI_BASE_URL").unwrap_or_default();
    let env_secret = std::env::var("JELLYFIN_RS_BANGUMI_PROXY_SECRET").ok();
    let env_token = std::env::var("JELLYFIN_RS_BANGUMI_ACCESS_TOKEN").ok();
    let enabled_default = !matches!(
        std::env::var("JELLYFIN_RS_BANGUMI_ENABLED")
            .unwrap_or_else(|_| "true".to_string())
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no"
    );

    let stored_base =
        crate::db::settings::get_non_empty_or_default(db, BANGUMI_BASE_URL_KEY, env_base.trim())
            .await;
    let base_url = normalize_base_url(&stored_base).unwrap_or_else(|error| {
        tracing::warn!("Ignoring invalid Bangumi base URL: {error:#}");
        DEFAULT_BASE_URL.to_string()
    });

    BangumiConfig {
        enabled: crate::db::settings::get_bool(db, BANGUMI_ENABLED_KEY, enabled_default).await,
        base_url,
        proxy_secret: first_non_empty(
            crate::db::settings::get(db, BANGUMI_PROXY_SECRET_KEY)
                .await
                .ok()
                .flatten(),
            env_secret,
        ),
        access_token: first_non_empty(
            crate::db::settings::get(db, BANGUMI_ACCESS_TOKEN_KEY)
                .await
                .ok()
                .flatten(),
            env_token,
        ),
        user_agent: DEFAULT_USER_AGENT.to_string(),
        rate_limit: DEFAULT_RATE_LIMIT,
    }
}

fn first_non_empty(primary: Option<String>, fallback: Option<String>) -> Option<String> {
    primary
        .into_iter()
        .chain(fallback)
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

pub async fn search_subjects(
    client: &reqwest::Client,
    config: &BangumiConfig,
    keyword: &str,
) -> anyhow::Result<Vec<BangumiSubject>> {
    let url = format!(
        "{}?limit=10",
        api_url(&config.base_url, "v0/search/subjects")
    );
    let response = send(
        config,
        client.post(url).json(&json!({
            "keyword": keyword,
            "sort": "match",
            "filter": { "type": [2, 6] }
        })),
    )
    .await?;
    let parsed = response
        .json::<BangumiSearchResponse>()
        .await
        .context("failed to decode Bangumi search response")?;
    Ok(parsed.data)
}

pub async fn get_subject(
    client: &reqwest::Client,
    config: &BangumiConfig,
    subject_id: &str,
) -> anyhow::Result<BangumiSubject> {
    let url = api_url(
        &config.base_url,
        &format!("v0/subjects/{}", subject_id.trim()),
    );
    send(config, client.get(url))
        .await?
        .json::<BangumiSubject>()
        .await
        .context("failed to decode Bangumi subject")
}

pub async fn get_related_subjects(
    client: &reqwest::Client,
    config: &BangumiConfig,
    subject_id: &str,
) -> anyhow::Result<Vec<BangumiRelatedSubject>> {
    let url = api_url(
        &config.base_url,
        &format!("v0/subjects/{}/subjects", subject_id.trim()),
    );
    send(config, client.get(url))
        .await?
        .json::<Vec<BangumiRelatedSubject>>()
        .await
        .context("failed to decode Bangumi related subjects")
}

pub async fn get_episodes(
    client: &reqwest::Client,
    config: &BangumiConfig,
    subject_id: &str,
) -> anyhow::Result<Vec<BangumiEpisode>> {
    let mut episodes = Vec::new();
    let mut offset = 0usize;
    loop {
        let url = format!(
            "{}?subject_id={}&type=0&limit=100&offset={offset}",
            api_url(&config.base_url, "v0/episodes"),
            subject_id.trim()
        );
        let page = send(config, client.get(url))
            .await?
            .json::<BangumiEpisodePage>()
            .await
            .context("failed to decode Bangumi episodes")?;
        let count = page.data.len();
        episodes.extend(page.data);
        offset += count;
        if count == 0 || offset as i64 >= page.total || count < 100 {
            break;
        }
        if offset > 1000 {
            break;
        }
    }
    Ok(episodes)
}

async fn send(
    config: &BangumiConfig,
    builder: reqwest::RequestBuilder,
) -> anyhow::Result<reqwest::Response> {
    throttle(config.rate_limit).await;
    let response = builder
        .headers(request_headers(config)?)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("Bangumi request failed")?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("Bangumi API returned HTTP {status}");
    }
    Ok(response)
}

async fn throttle(delay: Duration) {
    if delay.is_zero() {
        return;
    }
    let lock = LAST_REQUEST_AT.get_or_init(|| Mutex::new(None));
    let mut last = lock.lock().await;
    if let Some(previous) = *last {
        let elapsed = previous.elapsed();
        if elapsed < delay {
            tokio::time::sleep(delay - elapsed).await;
        }
    }
    *last = Some(Instant::now());
}

pub fn pick_subject_match<'a>(
    subjects: &'a [BangumiSubject],
    titles: &[&str],
    year: Option<i64>,
    season_number: Option<i64>,
) -> Option<&'a BangumiSubject> {
    let mut best: Option<(&BangumiSubject, i32)> = None;
    for subject in subjects {
        if !matches!(subject.subject_type, 2 | 6) {
            continue;
        }
        let Some(score) = subject_match_score(subject, titles, year, season_number) else {
            continue;
        };
        if best.is_none_or(|(_, best_score)| score > best_score) {
            best = Some((subject, score));
        }
    }
    best.map(|(subject, _)| subject)
}

pub fn subject_matches(
    subject: &BangumiSubject,
    titles: &[&str],
    year: Option<i64>,
    season_number: Option<i64>,
) -> bool {
    subject_match_score(subject, titles, year, season_number).is_some()
}

fn subject_match_score(
    subject: &BangumiSubject,
    titles: &[&str],
    year: Option<i64>,
    season_number: Option<i64>,
) -> Option<i32> {
    let subject_titles = [subject.name.as_str(), subject.name_cn.as_str()];
    let mut title_score = 0;
    for title in titles
        .iter()
        .copied()
        .filter(|value| !value.trim().is_empty())
    {
        for candidate in subject_titles {
            if candidate.trim().is_empty() {
                continue;
            }
            if titles_equivalent(title, candidate) {
                title_score = title_score.max(100);
            } else if titles_loosely_match(title, candidate) {
                title_score = title_score.max(70);
            }
        }
    }
    if title_score == 0 {
        return None;
    }

    if let (Some(expected), Some(actual)) = (year, subject_year(subject))
        && (expected - actual).abs() > 1
    {
        return None;
    }

    let detected_season =
        detect_season_number(&subject.name).or_else(|| detect_season_number(&subject.name_cn));
    match (season_number, detected_season) {
        (Some(expected), Some(actual)) if expected != actual => return None,
        (Some(expected), None) if expected > 1 => return None,
        (None | Some(1), Some(actual)) if actual > 1 => return None,
        _ => {}
    }

    let mut score = title_score;
    if year.is_some() && year == subject_year(subject) {
        score += 10;
    }
    if season_number.is_some() && season_number == detected_season {
        score += 15;
    }
    Some(score)
}

pub fn match_episode(episodes: &[BangumiEpisode], episode_number: i64) -> Option<&BangumiEpisode> {
    let exact_ep = episodes.iter().find(|episode| {
        episode.episode_type == 0 && episode_number_of(episode.ep) == Some(episode_number)
    });
    if exact_ep.is_some() {
        return exact_ep;
    }
    let sort_matches = episodes
        .iter()
        .filter(|episode| {
            episode.episode_type == 0 && episode_number_of(episode.sort) == Some(episode_number)
        })
        .collect::<Vec<_>>();
    if sort_matches.len() == 1 {
        return Some(sort_matches[0]);
    }
    None
}

pub fn clean_overview(value: &str) -> String {
    let mut lines = value.lines().map(str::trim_end).collect::<Vec<_>>();
    while let Some(last) = lines.last() {
        if last.trim().is_empty() || is_staff_credit_line(last) {
            lines.pop();
            continue;
        }
        break;
    }
    lines.join("\n").trim().to_string()
}

pub fn detect_season_number(title: &str) -> Option<i64> {
    let lower = title.to_ascii_lowercase();
    const PATTERNS: &[(&str, i64)] = &[
        ("season 2", 2),
        ("season 3", 3),
        ("season 4", 4),
        ("season 5", 5),
        ("2nd season", 2),
        ("3rd season", 3),
        ("4th season", 4),
        ("5th season", 5),
        ("s2", 2),
        ("s3", 3),
        ("s4", 4),
        ("s5", 5),
    ];
    for (pattern, season) in PATTERNS {
        if lower.contains(pattern) {
            return Some(*season);
        }
    }
    for season in 2..=10 {
        let markers = [
            format!("第{season}季"),
            format!("第{season}期"),
            format!("{season}期"),
        ];
        if markers.iter().any(|marker| title.contains(marker)) {
            return Some(season);
        }
    }
    const CN: &[(&str, i64)] = &[
        ("第二季", 2),
        ("第三季", 3),
        ("第四季", 4),
        ("第五季", 5),
        ("第2季", 2),
        ("第3季", 3),
        ("第4季", 4),
        ("第5季", 5),
    ];
    CN.iter()
        .find(|(marker, _)| title.contains(marker))
        .map(|(_, season)| *season)
}

fn is_staff_credit_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let prefixes = [
        "脚本",
        "腳本",
        "演出",
        "分镜",
        "分鏡",
        "导演",
        "導演",
        "作画",
        "作畫",
        "原画",
        "原畫",
        "系列构成",
        "系列構成",
        "构成",
        "構成",
        "製作",
        "制作",
        "Staff",
        "staff",
    ];
    prefixes.iter().any(|prefix| {
        trimmed.starts_with(prefix)
            && trimmed
                .chars()
                .nth(prefix.chars().count())
                .is_some_and(|ch| matches!(ch, '：' | ':' | '/' | '／'))
    }) || (trimmed.contains("脚本：") || trimmed.contains("演出：") || trimmed.contains("分镜："))
        && trimmed.contains('/')
}

fn titles_equivalent(left: &str, right: &str) -> bool {
    normalize_title(left) == normalize_title(right)
}

fn titles_loosely_match(left: &str, right: &str) -> bool {
    let left = normalize_title(left);
    let right = normalize_title(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let (short, long) = if left.chars().count() <= right.chars().count() {
        (left, right)
    } else {
        (right, left)
    };
    if short.chars().count() < 4 || !long.contains(&short) {
        return false;
    }
    let remainder = long.replacen(&short, "", 1);
    remainder.is_empty() || remainder_looks_like_season_or_year(&remainder)
}

fn remainder_looks_like_season_or_year(remainder: &str) -> bool {
    let trimmed = remainder.trim();
    if trimmed.is_empty() {
        return true;
    }
    detect_season_number(trimmed).is_some()
        || trimmed.chars().all(|ch| ch.is_ascii_digit())
        || matches!(
            trimmed,
            "剧场版" | "劇場版" | "movie" | "themovie" | "ova" | "oad"
        )
}

pub fn title_looks_like_extra_or_special(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "trailer",
        "teaser",
        "featurette",
        "behind the scenes",
        "making of",
        "interview",
        "deleted scene",
        "extra",
        "bonus",
        "pv",
        "cm",
        "特典",
        "花絮",
        "预告",
        "預告",
        "特辑",
        "特輯",
        "映像特典",
        "制作特辑",
        "製作特輯",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

pub fn overview_contains_japanese_kana(text: &str) -> bool {
    text.chars().any(is_japanese_kana)
}

pub fn overview_is_good_chinese(text: &str) -> bool {
    let trimmed = text.trim();
    overview_has_chinese_prose(trimmed) && strip_appended_japanese_original(trimmed) == trimmed
}

pub fn overview_has_chinese_prose(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.chars().any(is_han_char) && !overview_is_primarily_japanese(trimmed)
}

pub fn overview_is_primarily_japanese(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || !overview_contains_japanese_kana(trimmed) {
        return false;
    }
    let han = trimmed.chars().filter(|ch| is_han_char(*ch)).count();
    let kana = trimmed.chars().filter(|ch| is_japanese_kana(*ch)).count();
    if han == 0 {
        return kana >= 2;
    }
    let grammar_hits = japanese_grammar_hit_count(trimmed);
    if grammar_hits >= 2 {
        return true;
    }
    if grammar_hits >= 1 && !has_chinese_narrative_markers(trimmed) {
        return true;
    }
    kana >= 8 && kana * 2 >= han && !has_chinese_narrative_markers(trimmed)
}

pub fn overview_needs_bangumi_retry(overview: Option<&str>) -> bool {
    match overview.map(str::trim).filter(|value| !value.is_empty()) {
        None => true,
        Some(text) => !overview_is_good_chinese(text) && overview_contains_japanese_kana(text),
    }
}

/// Keep a leading Chinese synopsis and drop a Japanese original that was
/// appended after it. Inline Japanese names or words inside Chinese prose are
/// left unchanged. Pure Japanese text is returned unchanged so callers can
/// refuse to store it.
pub fn strip_appended_japanese_original(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || !overview_contains_japanese_kana(trimmed) {
        return trimmed.to_string();
    }
    if let Some(stripped) = strip_japanese_original_appendix(trimmed) {
        return stripped;
    }
    if let Some(stripped) = strip_trailing_japanese_paragraphs(trimmed) {
        return stripped;
    }
    if let Some(stripped) = strip_trailing_japanese_sentences(trimmed) {
        return stripped;
    }
    trimmed.to_string()
}

fn is_japanese_kana(ch: char) -> bool {
    let cp = ch as u32;
    (0x3040..=0x30FF).contains(&cp) && cp != 0x30FB
}

fn is_han_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

fn has_chinese_narrative_markers(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '的' | '了'
                | '是'
                | '在'
                | '和'
                | '与'
                | '也'
                | '都'
                | '就'
                | '把'
                | '被'
                | '从'
                | '对'
                | '为'
                | '这'
                | '那'
                | '他'
                | '她'
                | '们'
                | '着'
                | '过'
                | '吗'
                | '吧'
        )
    })
}

fn japanese_kana_runs(text: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if is_japanese_kana(ch) {
            current.push(ch);
            continue;
        }
        if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

fn japanese_grammar_hit_count(text: &str) -> usize {
    japanese_kana_runs(text)
        .iter()
        .filter(|run| is_japanese_grammar_run(run))
        .count()
}

fn is_japanese_grammar_run(run: &str) -> bool {
    matches!(
        run,
        "は" | "が"
            | "を"
            | "に"
            | "へ"
            | "で"
            | "と"
            | "も"
            | "の"
            | "や"
            | "か"
            | "ね"
            | "よ"
            | "した"
            | "して"
            | "する"
            | "ます"
            | "です"
            | "ない"
            | "った"
            | "って"
            | "ている"
            | "ました"
            | "ません"
            | "だった"
            | "から"
            | "まで"
            | "より"
            | "など"
            | "という"
            | "として"
    )
}

const JAPANESE_ORIGINAL_MARKERS: &[&str] = &[
    "[简介原文]",
    "【简介原文】",
    "[簡介原文]",
    "【簡介原文】",
    "简介原文：",
    "简介原文:",
    "簡介原文：",
    "簡介原文:",
];

fn strip_japanese_original_appendix(text: &str) -> Option<String> {
    for marker in JAPANESE_ORIGINAL_MARKERS {
        let Some(index) = text.find(marker) else {
            continue;
        };
        let prefix = text[..index].trim();
        let suffix = text[index + marker.len()..].trim();
        if prefix.is_empty() || suffix.is_empty() {
            continue;
        }
        if overview_has_chinese_prose(prefix)
            && (overview_is_primarily_japanese(suffix) || overview_contains_japanese_kana(suffix))
        {
            return Some(prefix.to_string());
        }
    }
    None
}

fn strip_trailing_japanese_paragraphs(text: &str) -> Option<String> {
    let paragraphs = text
        .split("\n\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if paragraphs.len() < 2 {
        return None;
    }
    let mut kept = Vec::new();
    for paragraph in &paragraphs {
        if overview_has_chinese_prose(paragraph) {
            kept.push(*paragraph);
            continue;
        }
        break;
    }
    if kept.is_empty() || kept.len() == paragraphs.len() {
        return None;
    }
    if paragraphs[kept.len()..]
        .iter()
        .any(|paragraph| overview_is_primarily_japanese(paragraph))
    {
        return Some(kept.join("\n\n"));
    }
    None
}

fn strip_trailing_japanese_sentences(text: &str) -> Option<String> {
    let mut candidate = None;
    for (index, ch) in text.char_indices() {
        if !matches!(ch, '。' | '！' | '？') {
            continue;
        }
        let end = index + ch.len_utf8();
        let prefix = text[..end].trim();
        let suffix = text[end..].trim();
        if suffix.is_empty() {
            continue;
        }
        if overview_has_chinese_prose(prefix) && overview_is_primarily_japanese(suffix) {
            candidate = Some(prefix.to_string());
        }
    }
    candidate
}

fn normalize_title(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(ch))
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

fn subject_year(subject: &BangumiSubject) -> Option<i64> {
    subject
        .date
        .as_deref()
        .and_then(|date| date.get(..4))
        .and_then(|year| year.parse().ok())
}

fn episode_number_of(value: Option<f64>) -> Option<i64> {
    let value = value?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let rounded = value.round();
    ((value - rounded).abs() < f64::EPSILON).then_some(rounded as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> BangumiConfig {
        BangumiConfig {
            enabled: true,
            base_url: "https://bgm-api.painkiller.top/".to_string(),
            proxy_secret: Some("proxy-secret".to_string()),
            access_token: Some("token-123".to_string()),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            rate_limit: Duration::ZERO,
        }
    }

    #[test]
    fn bangumi_base_url_strips_trailing_slash_and_builds_paths() {
        assert_eq!(
            normalize_base_url(" https://bgm-api.painkiller.top/ ").unwrap(),
            "https://bgm-api.painkiller.top"
        );
        assert_eq!(
            api_url("https://bgm-api.painkiller.top/", "/v0/subjects/8"),
            "https://bgm-api.painkiller.top/v0/subjects/8"
        );
        assert_eq!(normalize_base_url("").unwrap(), DEFAULT_BASE_URL);
    }

    #[test]
    fn bangumi_request_headers_include_user_agent_secret_and_bearer() {
        let headers = request_headers(&test_config()).unwrap();
        assert_eq!(
            headers
                .get(USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some(DEFAULT_USER_AGENT)
        );
        assert_eq!(
            headers
                .get(PROXY_SECRET_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("proxy-secret")
        );
        assert_eq!(
            headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer token-123")
        );
    }

    #[test]
    fn subject_match_requires_reasonable_title_and_season() {
        let subjects = vec![
            BangumiSubject {
                id: 1,
                subject_type: 2,
                name: "仮面ライダーエグゼイド".to_string(),
                name_cn: "假面骑士Ex-Aid".to_string(),
                date: Some("2016-10-02".to_string()),
                ..Default::default()
            },
            BangumiSubject {
                id: 2,
                subject_type: 2,
                name: "进击的巨人 第二季".to_string(),
                name_cn: "进击的巨人 第二季".to_string(),
                date: Some("2017-04-01".to_string()),
                ..Default::default()
            },
        ];
        let matched = pick_subject_match(
            &subjects,
            &["假面骑士Ex-Aid", "仮面ライダーエグゼイド"],
            Some(2016),
            Some(1),
        )
        .unwrap();
        assert_eq!(matched.id, 1);
        assert!(pick_subject_match(&subjects, &["进击的巨人"], Some(2013), Some(1)).is_none());
        assert_eq!(
            pick_subject_match(&subjects, &["进击的巨人"], Some(2017), Some(2))
                .unwrap()
                .id,
            2
        );
        assert!(
            pick_subject_match(&subjects, &["Gridman Universe 制作特辑"], Some(2023), None)
                .is_none()
        );
    }

    #[test]
    fn extra_titles_are_detected_and_unrelated_subjects_are_rejected() {
        assert!(title_looks_like_extra_or_special(
            "Gridman Universe 制作特辑"
        ));
        assert!(!title_looks_like_extra_or_special("Gridman Universe"));
        let subjects = vec![BangumiSubject {
            id: 9,
            subject_type: 2,
            name: "電光超人グリッドマン".to_string(),
            name_cn: "电光超人古立特".to_string(),
            date: Some("1993-04-03".to_string()),
            ..Default::default()
        }];
        assert!(pick_subject_match(&subjects, &["Gridman Universe"], Some(2023), None).is_none());
    }

    #[test]
    fn mixed_overview_strips_appended_japanese_original() {
        assert_eq!(
            strip_appended_japanese_original(
                "少年离开家乡拯救村庄。\n\n主人公は村を救うために旅立つ。"
            ),
            "少年离开家乡拯救村庄。"
        );
        assert_eq!(
            strip_appended_japanese_original("主人公は村を救うために旅立つ。"),
            "主人公は村を救うために旅立つ。"
        );
        assert_eq!(
            strip_appended_japanese_original(
                "少年离开家乡拯救村庄。主人公は村を救うために旅立つ。"
            ),
            "少年离开家乡拯救村庄。"
        );
        assert_eq!(
            strip_appended_japanese_original(
                "少年离开家乡拯救村庄。\n[简介原文]\n主人公は村を救うために旅立つ。"
            ),
            "少年离开家乡拯救村庄。"
        );
        assert!(overview_needs_bangumi_retry(Some(
            "少年离开家乡拯救村庄。主人公は村を救うために旅立つ。"
        )));
        assert!(!overview_needs_bangumi_retry(Some(
            "少年离开家乡拯救村庄。"
        )));
        assert!(overview_is_good_chinese("少年离开家乡拯救村庄。"));
        assert!(!overview_is_good_chinese("主人公は村を救うために旅立つ。"));
        assert!(overview_is_primarily_japanese(
            "主人公は村を救うために旅立つ。"
        ));
        assert!(overview_needs_bangumi_retry(Some(
            "主人公は村を救うために旅立つ。"
        )));
    }

    #[test]
    fn chinese_overview_with_inline_japanese_names_is_preserved() {
        const MOB_PSYCHO: &str = "平凡的中学二年级少年影山茂夫，因其微弱的存在感与名字茂夫的谐音被周遭人称为龙套（モブ），但不起眼的他其实是强大的天生超能力者。历经每一次的成长，龙套开始认为自己的超能力是危险的存在，为了不让超能力失控，龙套无意识的压抑著情感。虽然只想平凡的度过每一天，但各种麻烦却接二连三找上他，随着被压抑的情感在内心一点点膨胀，龙套体内积累的力量似乎也正蠢蠢欲动......";
        const SLIME_S1: &str = "电视动画《关于我转生变成史莱姆这档事》 改编自以伏濑著作、みっつばー负责插画的同名轻小说为原作的川上泰树所创作的同名漫画，于2018年3月宣布了动画化的消息 。动画由8bit负责制作 ，于2018年10月1日至2019年3月25日每周一在TOKYO MX、BS11首播，全25话。";
        const YOUR_FORMA: &str = "脑的缝线，通称「YOUR FORMA」。那项曾在1992年拯救人类于病毒性脑炎大流行中的医疗技术，如今已进化为日常生活不可或缺的脑侵入型信息终端。所见、所闻，甚至情感，在所有一切都被记录的世界中，而重大犯罪的调查工作，已成为能够潜入记忆集合（机忆）的特别搜查官“电索官”的职责。世界上最年轻的电索官——天才少女江户枝茅（エチカ・ヒエダ）。因过于出众的才能而孤立的她，被安排了一个新的搭档，一名拥有金发碧眼的人型机器人（阿米克斯），名叫哈罗德。最强搭档登场，所有的秘密，终将无所遁形！！！";
        const TENNIS: &str = "S3（单打三）是入江以压倒性的实力胜出，在球场上开始了第二场比赛，跡部对阵忍足。忍足说道“差不多可以让月亮闪耀了吧”，跡部回了一句“太阳还没下山呢”。支撑冰帝的“月与太阳”即将碰撞。S2（单打二）的第二场比赛是柳马对千石。千石在失掉发球局后，反击已经开始。另一方面，在D2（双打二）中，面对种ヶ岛＆白石组合，丸井竟然使出了令人意想不到的“双刀流”――！";
        const EVA: &str = "第三新东京市在多次经受使徒侵袭之后，到处是战斗遗留下来的废墟。在夕阳西沉的湖边，真嗣遇见了一位少年，他就是由 Seele 来的第五适格者，渚薰。经过沟通，真嗣对这位少年产生了好感，但渚薰的真实面目却是第十七使徒。他带领着二号机，来到 NERV 地下的亚当处。但在追来的真嗣面前，他却要求真嗣将他杀死。\r\n\r\n（在系列节目的开始就设定了这个人型的使徒 —— 渚薰。据说原本打算早几话就让他出场的，但根据作角色设计的贞本义行先生的意思，想让这位角色显得更为珍贵一些。结果，虽然只是在一话中出场的配角，却在 96 年角川 NEW TYPE 读者人气角色排行榜中排在男性角色的第三位，由此可见角色设计的成功之处。第 24 话中有关渚薰的画面设计，都是由副监督摩砂雪来作画，而真嗣的部分也由贞本义行来出马，在制作上也是下了较大力量的。关于这话的标题，是所有标题中含义最多的一个，シ者，既可以译成“使者”，也可译作“死者”，同时，将这两个字合起来就成“渚”，也就是渚薰的姓氏。副标题是开始与结束，敲击天国的大门，这句话意味着寻求死亡的渚薰。“开始与结束”可能是表示“生与死”。）";
        const SAKAMOTO_HAUNTED: &str = "在游乐园的鬼屋中，坂本一行遭到了どんでん会（Donden-Kai）的杀手——博伊尔和带黑的袭击。与博伊尔的战斗中，坂本的杀手时代记忆逐渐复苏，为了守护深爱的家人，他进入全力模式，与博伊尔展开了一场真正的生死对决！与此同时，辛和露也在与博伊尔的搭档带黑的激战中陷入苦战。而另一边，杀手组织杀连直属的特务部队“ORDER”也开始行动，调查最近在杀手界接连发生的某起事件……";
        const SAKAMOTO_HARD: &str = "从杀手时代的同期·南云口中得知，自己被悬赏10亿后，坂本意识到自己成了所有杀手争夺的目标。尽管杀手们接连不断地出现，坂本仍然全力守护着在游乐园度假的家人，不让杀戮破坏这难得的平静时光。与此同时，新在战斗中击败了一名使用剧毒的杀手，并察觉到杀手公司“どんでん会”（Donden-Kai）正在幕后操控这一切！然而，坂本一家的噩梦还远未结束。应葵和女儿花的请求，坂本一行进入鬼屋游玩——却没想到，那里早已被杀手公司的王牌杀手组合超·武斗派双人组「波伊尔 & 带黑」设下埋伏！在黑暗逼仄的鬼屋中，坂本将如何应对这场致命的伏击！？";
        const VIGILANTE: &str = "在个性“滑走”的训练过程中，浩一遇见了“涡轮英雄”英杰纽姆。这位重视速度与团队合作的英雄看中了浩一的个性，并邀请他加入自己的事务所。与此同时，鸣羽田街头出现了一位“飙车族”敌人（敌ヴィラン），不断进行危险驾驶并挑衅他人，制造事故。在英杰纽姆与敌人之间展开一场“赌上性命的较量”之中，浩一将做出怎样的选择……？";
        const SAKAMOTO_SHIMO: &str = "为了查明悬赏金的委托人，坂本一行潜入了どんでん会（Donden-Kai）。然而，他们发现这个组织已经被神秘人物“✕（斯拉）”彻底摧毁，陷入崩溃状态。与此同时，杀连直属的特务部队ORDER也开始行动，这一异常事态让坂本感到前所未有的危机感。就在这时，商店街举办了一场生存游戏（Survival Game）大赛，冠军奖金高达100万日元！坂本和辛为了奖金参赛，并与一个呆萌但实力非凡的狙击手眞霜平助组队。然而，这场比赛似乎并不只是普通的游戏……";

        for original in [
            MOB_PSYCHO,
            SLIME_S1,
            YOUR_FORMA,
            TENNIS,
            EVA,
            SAKAMOTO_HAUNTED,
            SAKAMOTO_HARD,
            VIGILANTE,
            SAKAMOTO_SHIMO,
        ] {
            assert_eq!(
                strip_appended_japanese_original(original),
                original,
                "inline Japanese names must not truncate Chinese overviews"
            );
            assert_eq!(
                strip_appended_japanese_original(&strip_appended_japanese_original(original)),
                original
            );
            assert!(overview_is_good_chinese(original));
            assert!(overview_has_chinese_prose(original));
            assert!(!overview_is_primarily_japanese(original));
            assert!(!overview_needs_bangumi_retry(Some(original)));
        }
    }

    #[test]
    fn episode_match_prefers_ep_and_rejects_ambiguous_sort() {
        let episodes = vec![
            BangumiEpisode {
                id: 11,
                episode_type: 0,
                ep: Some(1.0),
                sort: Some(1.0),
                desc: "第一集简介".to_string(),
            },
            BangumiEpisode {
                id: 12,
                episode_type: 0,
                ep: Some(2.0),
                sort: Some(2.0),
                desc: "第二集简介".to_string(),
            },
        ];
        assert_eq!(match_episode(&episodes, 2).unwrap().id, 12);
        assert!(match_episode(&episodes, 9).is_none());
    }

    #[test]
    fn bangumi_overview_strips_trailing_staff_credits() {
        let cleaned =
            clean_overview("少年踏上旅途。\n\n脚本：虚渊玄 / 演出：新房昭之 / 分镜：尾石达也\n");
        assert_eq!(cleaned, "少年踏上旅途。");
    }
}
