/// AltMount usenet playback provider.
///
/// AltMount streams NZB content straight from Usenet without downloading it first.
/// Playback uses its Stremio endpoint `POST /api/nzb/streams`: we hand it the NZB
/// (by URL, or as an uploaded file when AltMount cannot fetch the URL itself), it
/// imports the release and answers with ready-to-play stream URLs. Those URLs are
/// built from AltMount's own `stremio.base_url` and carry a `download_key`, so the
/// player can open them directly.
///
/// Credential checks, cache status and cleanup use AltMount's SABnzbd-compatible API
/// at `/sabnzbd/api`.
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::providers::{
    ProviderError,
    file_selection::{FileEntry, select_usenet_file_index},
};

use super::config_fields::{API_KEY_KEYS, CATEGORY_KEYS, URL_KEYS, str_field};

/// Seconds AltMount may spend importing before it answers. MediaFusion gives a
/// whole playback resolve 90 s (`playback_dedup::HOLDER_RESOLVE_TIMEOUT_SECS`),
/// so stay well inside it; AltMount answers as soon as the file is streamable.
const IMPORT_TIMEOUT_SECS: u64 = 70;

/// reqwest errors include the request URL, which carries `apikey=` for the
/// SABnzbd-compatible API. Strip it so keys never reach logs or the UI.
fn no_url(e: reqwest::Error) -> ProviderError {
    ProviderError::Http(e.without_url())
}

fn base_and_key(config: &Value) -> Result<(String, &str), ProviderError> {
    let base = str_field(config, URL_KEYS)
        .ok_or_else(|| ProviderError::api("AltMount: no url in config", "invalid_config.mp4"))?
        .trim_end_matches('/')
        .to_string();
    let api_key = str_field(config, API_KEY_KEYS).ok_or_else(|| {
        ProviderError::api("AltMount: no api_key in config", "invalid_config.mp4")
    })?;
    Ok((base, api_key))
}

fn download_key(api_key: &str) -> String {
    Sha256::digest(api_key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn nzb_file_name(stream_name: &str) -> String {
    let clean: String = stream_name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let clean = clean.trim();
    let clean = if clean.is_empty() { "download" } else { clean };
    if clean.to_lowercase().ends_with(".nzb") {
        clean.to_string()
    } else {
        format!("{clean}.nzb")
    }
}

fn base_form(category: &str, dkey: &str, season: i32, episode: i32) -> reqwest::multipart::Form {
    let mut form = reqwest::multipart::Form::new()
        .text("category", category.to_string())
        .text("timeout", IMPORT_TIMEOUT_SECS.to_string())
        .text("download_key", dkey.to_string());
    if season > 0 && episode > 0 {
        form = form
            .text("season", season.to_string())
            .text("episode", episode.to_string());
    }
    form
}

/// A failed `/api/nzb/streams` call. `retry_upload` is true only when AltMount
/// could not obtain the NZB itself (HTTP 400 "Failed to fetch NZB from URL",
/// or it was unreachable); a release AltMount fetched but could not import
/// would just fail again, so it is not retried.
struct PostError {
    retry_upload: bool,
    err: ProviderError,
}

/// One stream entry from `/api/nzb/streams`.
struct AltStream {
    url: String,
    name: String,
}

async fn post_streams(
    http: &reqwest::Client,
    base: &str,
    api_key: &str,
    form: reqwest::multipart::Form,
) -> Result<Vec<AltStream>, PostError> {
    let resp = http
        .post(format!("{base}/api/nzb/streams"))
        .header("X-Api-Key", api_key)
        .multipart(form)
        .timeout(Duration::from_secs(IMPORT_TIMEOUT_SECS + 10))
        .send()
        .await
        .map_err(|e| PostError {
            retry_upload: !e.is_timeout(),
            err: no_url(e),
        })?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let err = body.get("error");
        let msg = body
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| err.and_then(|v| v.as_str()))
            .or_else(|| err.and_then(|e| e.get("message")).and_then(|v| v.as_str()))
            .unwrap_or("request failed");
        let details = body
            .get("details")
            .or_else(|| err.and_then(|e| e.get("details")))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let video = match status.as_u16() {
            401 | 403 => "invalid_credentials.mp4",
            404 => "invalid_config.mp4",
            _ => "usenet_transfer_error.mp4",
        };
        return Err(PostError {
            retry_upload: status.as_u16() == 400,
            err: ProviderError::api(
                format!("AltMount: HTTP {status}: {msg} {details}")
                    .trim()
                    .to_string(),
                video,
            ),
        });
    }
    let streams: Vec<AltStream> = body
        .get("streams")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let url = s.get("url").and_then(|v| v.as_str())?.to_string();
                    let name = s
                        .get("title")
                        .or_else(|| s.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    Some(AltStream { url, name })
                })
                .collect()
        })
        .unwrap_or_default();
    if streams.is_empty() {
        return Err(PostError {
            retry_upload: false,
            err: ProviderError::api(
                "AltMount: no playable video in this release",
                "no_video_file_found.mp4",
            ),
        });
    }
    Ok(streams)
}

pub async fn validate_credentials(
    http: &reqwest::Client,
    config: &Value,
) -> Result<(), ProviderError> {
    let (base, api_key) = base_and_key(config)?;
    let v: Value = http
        .get(format!("{base}/sabnzbd/api"))
        .query(&[("mode", "version"), ("apikey", api_key), ("output", "json")])
        .send()
        .await
        .map_err(no_url)?
        .json()
        .await
        .map_err(no_url)?;
    if v.get("version").is_none() {
        return Err(ProviderError::api(
            "Failed to connect to AltMount (check URL and API key)",
            "invalid_credentials.mp4",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn get_url(
    http: &reqwest::Client,
    config: &Value,
    submission_url: &str,
    fallback_url: &str,
    stream_name: &str,
    filename: Option<&str>,
    season: i32,
    episode: i32,
    episode_air_date: Option<&str>,
) -> Result<String, ProviderError> {
    let (base, api_key) = base_and_key(config)?;
    let category = str_field(config, CATEGORY_KEYS)
        .map(str::to_string)
        .unwrap_or_else(|| if season > 0 { "tv" } else { "movies" }.to_string());
    let dkey = download_key(api_key);

    // Attempt 1: let AltMount fetch the NZB itself.
    let nzb_url = if !submission_url.is_empty() {
        submission_url
    } else {
        fallback_url
    };
    let mut result = Err(PostError {
        retry_upload: true,
        err: ProviderError::api(
            "AltMount: no NZB URL available",
            "usenet_transfer_error.mp4",
        ),
    });
    if !nzb_url.is_empty() {
        let form =
            base_form(&category, &dkey, season, episode).text("nzb_url", nzb_url.to_string());
        result = post_streams(http, &base, api_key, form).await;
    }

    // Attempt 2: download the NZB here and upload it (indexers that need our auth/UA).
    if let Err(ref e) = result
        && e.retry_upload
        && !fallback_url.is_empty()
    {
        tracing::debug!(
            "AltMount: could not fetch NZB by URL ({}), uploading NZB file instead",
            e.err
        );
        let bytes = super::fetch_nzb_bytes(http, fallback_url).await?;
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(nzb_file_name(stream_name))
            .mime_str("application/x-nzb")
            .map_err(|e| ProviderError::Other(format!("AltMount: mime error: {e}")))?;
        let form = base_form(&category, &dkey, season, episode).part("file", part);
        result = post_streams(http, &base, api_key, form).await;
    }

    let streams = result.map_err(|e| e.err)?;
    let files: Vec<FileEntry> = streams
        .iter()
        .enumerate()
        .map(|(index, s)| FileEntry {
            index,
            name: s.name.clone(),
            size: 0,
        })
        .collect();
    let idx = if files.len() == 1 {
        0
    } else {
        select_usenet_file_index(
            &files,
            stream_name,
            filename,
            if season > 0 { Some(season) } else { None },
            if episode > 0 { Some(episode) } else { None },
            episode_air_date,
        )?
    };
    Ok(streams[idx].url.clone())
}

async fn history_slots(http: &reqwest::Client, config: &Value) -> Vec<Value> {
    let Ok((base, api_key)) = base_and_key(config) else {
        return Vec::new();
    };
    let h: Value = match http
        .get(format!("{base}/sabnzbd/api"))
        .query(&[
            ("mode", "history"),
            ("limit", "500"),
            ("apikey", api_key),
            ("output", "json"),
        ])
        .send()
        .await
    {
        Ok(r) => r.json().await.unwrap_or(Value::Null),
        Err(_) => return Vec::new(),
    };
    h.get("history")
        .and_then(|h| h.get("slots"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

fn is_completed(slot: &Value) -> bool {
    matches!(
        slot.get("status").and_then(|v| v.as_str()),
        Some("Completed") | Some("Moved")
    )
}

pub async fn list_downloaded_names(http: &reqwest::Client, config: &Value) -> Vec<String> {
    history_slots(http, config)
        .await
        .iter()
        .filter(|s| is_completed(s))
        .filter_map(|s| s.get("name").and_then(|v| v.as_str()).map(str::to_string))
        .collect()
}

pub async fn delete_all(http: &reqwest::Client, config: &Value) -> Result<(), ProviderError> {
    let (base, api_key) = base_and_key(config)?;
    for slot in history_slots(http, config).await {
        if is_completed(&slot)
            && let Some(nzo_id) = slot.get("nzo_id").and_then(|v| v.as_str())
        {
            let _ = http
                .get(format!("{base}/sabnzbd/api"))
                .query(&[
                    ("mode", "history"),
                    ("name", "delete"),
                    ("value", nzo_id),
                    ("apikey", api_key),
                    ("output", "json"),
                ])
                .send()
                .await;
        }
    }
    Ok(())
}

pub async fn update_cache_status(
    http: &reqwest::Client,
    config: &Value,
    stream_names: &[String],
) -> std::collections::HashMap<String, bool> {
    let completed: std::collections::HashSet<String> = list_downloaded_names(http, config)
        .await
        .into_iter()
        .map(|n| n.to_lowercase())
        .collect();
    stream_names
        .iter()
        .map(|n| (n.clone(), completed.contains(&n.to_lowercase())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_key_is_sha256_hex() {
        assert_eq!(
            download_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn nzb_file_name_is_safe() {
        assert_eq!(nzb_file_name("Movie/Name: 2024"), "Movie_Name_ 2024.nzb");
        assert_eq!(nzb_file_name("x.NZB"), "x.NZB");
        assert_eq!(nzb_file_name("  "), "download.nzb");
    }
}
