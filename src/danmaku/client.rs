//! Client for a `danmu_api` compatible endpoint.
//!
//! The service speaks the dandanplay v2 protocol, so only two calls are
//! needed: match a playback title to an episode id, then pull that episode's
//! comments. Everything is blocking; callers run it on the background
//! executor.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
// Blocking on purpose: the service is called from a background job, and the
// desktop UI must never wait on it. The client is only ever built and dropped
// inside that job, because `reqwest::blocking` creates its own runtime.
use reqwest::blocking::Client;
use serde_json::{Value, json};

use super::model::{DanmakuComment, DanmakuMatch, DanmakuMode, DanmakuTrack};
use super::settings::DanmakuSettings;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) struct DanmakuClient {
    http: Client,
    api_base: String,
    api_token: String,
}

impl DanmakuClient {
    pub(crate) fn new(settings: &DanmakuSettings) -> Result<Self> {
        Self::built(&settings.api_base, &settings.api_token)
    }

    /// `{base}` or `{base}/{token}` depending on whether a token is configured.
    fn endpoint(&self, path: &str) -> String {
        if self.api_token.is_empty() {
            format!("{}{}", self.api_base, path)
        } else {
            format!("{}/{}{}", self.api_base, self.api_token, path)
        }
    }

    /// Ask the service for every candidate of this title, best match first.
    pub(crate) fn search(&self, title: &str) -> Result<Vec<DanmakuMatch>> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        let (matches, _) = self.match_episodes(file_name)?;
        if matches.is_empty() {
            bail!("未匹配到弹幕剧集");
        }
        Ok(matches)
    }

    /// Pull the comments of one explicit candidate.
    pub(crate) fn comments_for(mut self, matched: DanmakuMatch) -> Result<DanmakuTrack> {
        let episode_id = matched.episode_id;
        // The client is not needed past this call, and a client built on one
        // thread and dropped on another tears down its own runtime there.
        drop(std::mem::replace(
            &mut self,
            Self {
                http: Client::new(),
                api_base: String::new(),
                api_token: String::new(),
            },
        ));
        let comments = self.comments(episode_id)?;
        Ok(DanmakuTrack::new(comments, Some(matched.title)).with_episode_id(Some(episode_id)))
    }

    /// One round trip: match the title, then fetch the best candidate.
    ///
    /// The comment request runs on its own client, built inside the same
    /// closure that sends it. `reqwest::blocking` creates a runtime per client
    /// and refuses to build or drop one on a thread that is already driving
    /// another; a client captured from this scope would do exactly that here.
    pub(crate) fn load_with_matches(
        &self,
        title: &str,
    ) -> Result<(DanmakuTrack, Vec<DanmakuMatch>)> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        let (matches, _) = self.match_episodes(file_name)?;
        let first = matches
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("弹幕匹配结果为空"))?;
        let track = DanmakuClient::built(&self.api_base, &self.api_token)?.comments_for(first)?;
        Ok((track, matches))
    }

    /// Build a client from plain parts, so a call can make its own inside the
    /// worker thread that is going to use it.
    pub(crate) fn built(api_base: &str, api_token: &str) -> Result<Self> {
        let http = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("无法创建弹幕 HTTP 客户端")?;
        Ok(Self {
            http,
            api_base: api_base.to_string(),
            api_token: api_token.to_string(),
        })
    }

    fn match_episodes(&self, file_name: &str) -> Result<(Vec<DanmakuMatch>, Option<i64>)> {
        let url = self.endpoint("/api/v2/match");
        let body = json!({ "fileName": file_name, "fileHash": "" });
        tracing::debug!(target: "tiny_player::danmaku", %url, file_name, "matching danmaku");
        let response = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .with_context(|| format!("请求弹幕匹配失败：{url}"))?;
        if !response.status().is_success() {
            tracing::warn!(target: "tiny_player::danmaku", %url, status = %response.status(), "matching danmaku failed");
            bail!("弹幕匹配返回 HTTP {}", response.status());
        }
        let payload: Value = response.json().context("弹幕匹配响应不是合法 JSON")?;

        let matched = payload
            .get("isMatched")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !matched {
            tracing::warn!(target: "tiny_player::danmaku", %file_name, "service did not match the title");
            bail!("未匹配到弹幕剧集");
        }
        let raw = payload
            .get("matches")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("弹幕匹配结果为空"))?;
        let matches: Vec<DanmakuMatch> = raw.iter().filter_map(parse_match).collect();
        if matches.is_empty() {
            bail!("弹幕匹配结果缺少 episodeId");
        }
        let best = matches.first().map(|entry| entry.episode_id);
        Ok((matches, best))
    }

    fn comments(&self, episode_id: i64) -> Result<Vec<DanmakuComment>> {
        let url = self.endpoint(&format!(
            "/api/v2/comment/{episode_id}?format=json&duration=true"
        ));
        tracing::debug!(target: "tiny_player::danmaku", %url, episode_id, "loading danmaku comments");
        let response = self
            .http
            .get(&url)
            .send()
            .with_context(|| format!("请求弹幕内容失败：{url}"))?;
        if !response.status().is_success() {
            tracing::warn!(target: "tiny_player::danmaku", %url, status = %response.status(), "loading danmaku comments failed");
            bail!("弹幕内容返回 HTTP {}", response.status());
        }
        let payload: Value = response.json().context("弹幕内容响应不是合法 JSON")?;
        let raw = payload
            .get("comments")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("弹幕内容缺少 comments 字段"))?;
        Ok(raw.iter().filter_map(parse_comment).collect())
    }
}

/// danmu_api returns either `{"p": "...", "m": "..."}` objects or
/// bare `"time,mode,color,uid,text"` strings. Accept both.
fn parse_match(entry: &Value) -> Option<DanmakuMatch> {
    let episode_id = entry.get("episodeId").and_then(Value::as_i64)?;
    let anime_title = entry
        .get("animeTitle")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let episode_title = entry
        .get("episodeTitle")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let title = match (anime_title.is_empty(), episode_title.is_empty()) {
        (false, false) => format!("{anime_title} - {episode_title}"),
        (false, true) => anime_title.to_string(),
        (true, false) => episode_title.to_string(),
        (true, true) => episode_id.to_string(),
    };
    Some(DanmakuMatch { episode_id, title })
}

fn parse_comment(entry: &Value) -> Option<DanmakuComment> {
    let (parameters, text) = match entry {
        Value::String(line) => {
            let mut parts = line.splitn(5, ',');
            let time = parts.next()?;
            let mode = parts.next()?;
            let color = parts.next()?;
            let _uid = parts.next();
            let text = parts.next()?;
            (format!("{time},{mode},{color}"), text.to_string())
        }
        Value::Object(map) => {
            let parameters = map.get("p").and_then(Value::as_str)?;
            let text = map.get("m").and_then(Value::as_str)?;
            (parameters.to_string(), text.to_string())
        }
        _ => return None,
    };

    let mut fields = parameters.split(',');
    let time_seconds = fields.next()?.trim().parse::<f64>().ok()?;
    let mode = fields.next()?.trim().parse::<u8>().unwrap_or(1);
    let color = fields
        .next()
        .and_then(|field| field.trim().parse::<u32>().ok())
        .unwrap_or(0xffffff);

    if text.trim().is_empty() {
        return None;
    }
    Some(DanmakuComment {
        time_seconds,
        text: Arc::from(text.as_str()),
        color,
        mode: DanmakuMode::from_wire(mode),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dandanplay_object_entries() {
        let entry = json!({ "cid": 1, "p": "12.50,1,16711680,abc", "m": "hello" });
        let comment = parse_comment(&entry).expect("comment");
        assert!((comment.time_seconds - 12.5).abs() < f64::EPSILON);
        assert_eq!(comment.text.as_ref(), "hello");
        assert_eq!(comment.color, 0xff0000);
        assert_eq!(comment.mode, DanmakuMode::Scroll);
    }

    #[test]
    fn parses_flat_string_entries() {
        let entry = Value::String("3.25,5,16777215,uid,top text".into());
        let comment = parse_comment(&entry).expect("comment");
        assert_eq!(comment.mode, DanmakuMode::Top);
        assert_eq!(comment.text.as_ref(), "top text");
    }

    #[test]
    fn rejects_malformed_entries() {
        assert!(parse_comment(&json!({ "p": "not-a-number,1,0", "m": "x" })).is_none());
        assert!(parse_comment(&json!({ "m": "missing p" })).is_none());
        assert!(parse_comment(&json!({ "p": "1.0,1,0", "m": "   " })).is_none());
    }

    #[test]
    fn endpoint_includes_token_only_when_present() {
        let without = DanmakuClient {
            http: Client::new(),
            api_base: "http://host:9321".into(),
            api_token: String::new(),
        };
        assert_eq!(
            without.endpoint("/api/v2/match"),
            "http://host:9321/api/v2/match"
        );

        let with = DanmakuClient {
            http: Client::new(),
            api_base: "http://host:9321".into(),
            api_token: "87654321".into(),
        };
        assert_eq!(
            with.endpoint("/api/v2/match"),
            "http://host:9321/87654321/api/v2/match"
        );
    }

    #[test]
    fn parses_match_candidates_with_titles() {
        let full = json!({ "episodeId": 7, "animeTitle": "Title", "episodeTitle": "EP1" });
        assert_eq!(
            parse_match(&full),
            Some(DanmakuMatch {
                episode_id: 7,
                title: "Title - EP1".into()
            })
        );
        let bare = json!({ "episodeId": 9 });
        assert_eq!(
            parse_match(&bare),
            Some(DanmakuMatch {
                episode_id: 9,
                title: "9".into()
            })
        );
        assert!(parse_match(&json!({ "animeTitle": "no id" })).is_none());
    }
}
