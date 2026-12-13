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
// desktop UI must never wait on it. `reqwest::blocking` creates a runtime per
// client and panics if that happens on a thread that already drives one, so a
// client is only ever built and dropped inside `DanmakuRequest::run`, which the
// job calls on its own thread.
use reqwest::blocking::Client;
use serde_json::{Value, json};

use super::model::{DanmakuComment, DanmakuMatch, DanmakuMode, DanmakuTrack};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// One request, fully described: everything a background job needs is plain
/// data, so the job never captures a client built on the UI thread.
pub(crate) struct DanmakuRequest {
    api_base: String,
    api_token: String,
}

impl DanmakuRequest {
    pub(crate) fn from_parts(api_base: &str, api_token: &str) -> Self {
        Self {
            api_base: api_base.to_string(),
            api_token: api_token.to_string(),
        }
    }

    /// Build the client on the thread that is about to use it, then run `f`
    /// with it. `reqwest::blocking` starts its own runtime inside the client,
    /// and that runtime panics when it is created or dropped from a thread that
    /// already drives an async executor, so this must never happen on the UI
    /// thread.
    fn run<T>(&self, f: impl FnOnce(&Client) -> Result<T>) -> Result<T> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("无法创建弹幕 HTTP 客户端")?;
        f(&client)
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
    pub(crate) fn search(self, title: &str) -> Result<Vec<DanmakuMatch>> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        let (matches, _) = self.run(|client| self.match_episodes(client, file_name))?;
        if matches.is_empty() {
            bail!("未匹配到弹幕剧集");
        }
        Ok(matches)
    }

    /// Pull the comments of one explicit candidate.
    pub(crate) fn comments_for(self, matched: DanmakuMatch) -> Result<DanmakuTrack> {
        let episode_id = matched.episode_id;
        let comments = self.run(|client| self.comments(client, episode_id))?;
        Ok(DanmakuTrack::new(comments, Some(matched.title)).with_episode_id(Some(episode_id)))
    }

    /// One round trip: match the title, then fetch the best candidate.
    ///
    /// Both calls share one client and one runtime, created and dropped inside
    /// this function, so the job never touches a client built elsewhere.
    pub(crate) fn load_with_matches(
        self,
        title: &str,
    ) -> Result<(DanmakuTrack, Vec<DanmakuMatch>)> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        self.run(|client| {
            let (matches, _) = self.match_episodes(client, file_name)?;
            let first = matches
                .first()
                .cloned()
                .ok_or_else(|| anyhow!("弹幕匹配结果为空"))?;
            let comments = self.comments(client, first.episode_id)?;
            let track = DanmakuTrack::new(comments, Some(first.title))
                .with_episode_id(Some(first.episode_id));
            Ok((track, matches))
        })
    }

    fn match_episodes(
        &self,
        client: &Client,
        file_name: &str,
    ) -> Result<(Vec<DanmakuMatch>, Option<i64>)> {
        let url = self.endpoint("/api/v2/match");
        let body = json!({ "fileName": file_name, "fileHash": "" });
        tracing::debug!(target: "tiny_player::danmaku", %url, file_name, "matching danmaku");
        let response = client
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

    fn comments(&self, client: &Client, episode_id: i64) -> Result<Vec<DanmakuComment>> {
        let url = self.endpoint(&format!(
            "/api/v2/comment/{episode_id}?format=json&duration=true"
        ));
        tracing::debug!(target: "tiny_player::danmaku", %url, episode_id, "loading danmaku comments");
        let response = client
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
    // `danmu_api` names the upstream site in `type`; other builds spell the same
    // thing `source` or `sourceName`. Accept all three, and an integer `type`
    // (the dandanplay protocol uses a number) by stringifying it.
    let source = ["type", "source", "sourceName"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(|value| value.trim().to_string())
        .or_else(|| {
            entry
                .get("type")
                .and_then(Value::as_i64)
                .map(|kind| match kind {
                    0 => "dandanplay".to_string(),
                    other => other.to_string(),
                })
        })
        .unwrap_or_default();
    Some(DanmakuMatch {
        episode_id,
        title,
        source,
    })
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
        let without = DanmakuRequest::from_parts("http://host:9321", "");
        assert_eq!(
            without.endpoint("/api/v2/match"),
            "http://host:9321/api/v2/match"
        );

        let with = DanmakuRequest::from_parts("http://host:9321", "87654321");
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
                title: "Title - EP1".into(),
                source: String::new(),
            })
        );
        let bare = json!({ "episodeId": 9 });
        assert_eq!(
            parse_match(&bare),
            Some(DanmakuMatch {
                episode_id: 9,
                title: "9".into(),
                source: String::new(),
            })
        );
        assert!(parse_match(&json!({ "animeTitle": "no id" })).is_none());
    }

    #[test]
    fn parses_the_upstream_source_of_a_candidate() {
        // The three spellings `danmu_api` builds use, plus the numeric form of
        // the dandanplay protocol.
        for (key, value) in [
            ("type", json!("bilibili")),
            ("source", json!("bilibili")),
            ("sourceName", json!("bilibili")),
        ] {
            let entry = json!({ "episodeId": 3, key: value });
            assert_eq!(
                parse_match(&entry).map(|matched| matched.source),
                Some("bilibili".to_string()),
                "{key} names the source"
            );
        }
        let numeric = json!({ "episodeId": 3, "type": 0 });
        assert_eq!(
            parse_match(&numeric).map(|matched| matched.source),
            Some("dandanplay".to_string()),
            "type 0 is dandanplay itself"
        );
        let numeric_other = json!({ "episodeId": 3, "type": 2 });
        assert_eq!(
            parse_match(&numeric_other).map(|matched| matched.source),
            Some("2".to_string())
        );
        // A service that does not report a source must not be mislabelled.
        let bare = json!({ "episodeId": 3 });
        assert_eq!(
            parse_match(&bare).map(|matched| matched.source_label().to_string()),
            Some(String::new())
        );
    }

    #[test]
    fn the_source_prefers_type_over_the_other_spellings() {
        let entry = json!({
            "episodeId": 3,
            "type": "bilibili",
            "source": "tencent",
        });
        assert_eq!(
            parse_match(&entry).map(|matched| matched.source),
            Some("bilibili".to_string())
        );
    }
}
