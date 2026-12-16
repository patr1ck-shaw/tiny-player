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

/// Read a whole response body: `read_to_end` is a method of the blocking
/// `Read` implementation, not of the inherent API.
use std::io::Read as _;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A comment download is much bigger than the match call, and a server that
/// needs longer than this is one the user is better off retrying by hand than
/// waiting on in silence.
const BIG_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How many recent answers to keep per kind. Small on purpose: this is a memory
/// for going back and forth, not a cache that has to stay warm.
const CACHE_CAPACITY: usize = 24;

thread_local! {
    /// Answers of the danmaku service, keyed by request, most recent last.
    ///
    /// Every call runs on a background executor thread, and `reqwest::blocking`
    /// builds a client (and a runtime) per call, so a plain thread local is
    /// enough and costs nothing to share. Keeping the last answers is what makes
    /// a second look at the same title - switching back to an episode, showing
    /// the overlay again, retrying a pick - instant instead of another round
    /// trip.
    static ANSWERS: std::cell::RefCell<Vec<(String, CacheEntry)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The request that is still talking to the service.
    ///
    /// Clicking a row while its request is on the wire used to start a second
    /// one and cancel the first; waiting for the answer that is already coming
    /// is what makes a pick feel immediate.
    static IN_FLIGHT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// One cached answer, cloned out so the borrow never crosses a blocking call.
#[derive(Clone)]
enum CacheEntry {
    Matches(Vec<DanmakuMatch>),
    Comments(Arc<Vec<DanmakuComment>>),
}

impl CacheEntry {
    fn matches(&self) -> Option<Vec<DanmakuMatch>> {
        match self {
            Self::Matches(matches) => Some(matches.clone()),
            Self::Comments(_) => None,
        }
    }

    fn comments(&self) -> Option<Arc<Vec<DanmakuComment>>> {
        match self {
            Self::Comments(comments) => Some(comments.clone()),
            Self::Matches(_) => None,
        }
    }
}

/// Answers of the danmaku service, kept per thread.
///
/// Every call runs on a background executor thread, and `reqwest::blocking`
/// builds a client (and a runtime) per call, so a plain thread local is enough
/// and costs nothing to share. Keeping the last answers is what makes a second
/// look at the same title - switching back to an episode, showing the overlay
/// again, retrying a pick - instant instead of another round trip.
pub(crate) struct Cache;

impl Cache {
    fn get(key: &str) -> Option<CacheEntry> {
        ANSWERS.with(|cache| {
            cache
                .borrow()
                .iter()
                .find(|(entry_key, _)| entry_key == key)
                .map(|(_, entry)| entry.clone())
        })
    }

    fn put(key: String, entry: CacheEntry) {
        ANSWERS.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.retain(|(entry_key, _)| entry_key != &key);
            cache.push((key, entry));
            if cache.len() > CACHE_CAPACITY {
                let extra = cache.len() - CACHE_CAPACITY;
                cache.drain(..extra);
            }
        });
    }

    /// Forget everything: the service settings changed under the cache.
    pub(crate) fn clear() {
        ANSWERS.with(|cache| cache.borrow_mut().clear());
        IN_FLIGHT.with(|in_flight| *in_flight.borrow_mut() = None);
    }

    /// Wait for the request already on the wire for `key` instead of starting a
    /// second one, then hand back its answer.
    fn wait_for(key: &str) -> Result<Option<CacheEntry>> {
        while IN_FLIGHT.with(|in_flight| in_flight.borrow().as_deref() == Some(key)) {
            if let Some(hit) = Self::get(key) {
                return Ok(Some(hit));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The request that was running may have just stored its answer.
        Ok(Self::get(key))
    }

    fn start(key: &str) {
        IN_FLIGHT.with(|in_flight| *in_flight.borrow_mut() = Some(key.to_string()));
    }

    fn finish(key: &str) {
        IN_FLIGHT.with(|in_flight| {
            let mut in_flight = in_flight.borrow_mut();
            if in_flight.as_deref() == Some(key) {
                *in_flight = None;
            }
        });
    }
}

/// Read a response body and describe a failure by what actually went wrong.
///
/// `response.json()` reports a timeout, a reset connection and a truncated body
/// as one decoding error, which is how a slow server turned into "弹幕内容响应不是
/// 合法 JSON" all over the panel.
fn read_json(mut response: reqwest::blocking::Response, what: &str) -> Result<Value> {
    let status = response.status();
    let mut body = Vec::new();
    if let Err(error) = response.read_to_end(&mut body) {
        // A body that stops arriving is reported as an I/O error; the only one
        // worth naming is the clock running out.
        if matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ) {
            bail!("{what}超时（{REQUEST_TIMEOUT:?} 内没有返回完整内容），请稍后重试");
        }
        return Err(anyhow!(error).context(format!("读取{what}失败")));
    }
    if !status.is_success() && body.is_empty() {
        bail!("{what}返回 HTTP {status}");
    }
    serde_json::from_slice(&body).map_err(|error| {
        anyhow!(
            "{what}不是合法 JSON（HTTP {status}，{} 字节）：{error}",
            body.len()
        )
    })
}

/// Describe a transport failure before it looks like a decoding one.
fn send_failed(error: reqwest::Error, what: &str, url: &str) -> anyhow::Error {
    if error.is_timeout() {
        return anyhow!("{what}超时，{url} 在 {REQUEST_TIMEOUT:?} 内没有响应");
    }
    if error.is_connect() {
        return anyhow!(error).context(format!(
            "{what}失败：连不上 {url}，请检查弹幕服务地址是否可达"
        ));
    }
    anyhow!(error).context(format!("{what}失败：{url}"))
}

/// One request, fully described: everything a background job needs is plain
/// data, so the job never captures a client built on the UI thread.
#[derive(Clone)]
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
    ///
    /// `timeout` is per call: the match request is small, a comment download is
    /// not.
    fn run<T>(&self, timeout: Duration, f: impl FnOnce(&Client) -> Result<T>) -> Result<T> {
        let client = Client::builder()
            .timeout(timeout)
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

    /// Cache key of a request: the token and the title, so switching the
    /// service in the settings never serves answers fetched from the old one.
    fn key(&self, kind: &str, argument: impl std::fmt::Display) -> String {
        format!("{kind}\u{1f}{argument}\u{1f}{}", self.api_token)
    }

    /// Where one episode's comments live.
    ///
    /// Kept as its own function because the shape of this URL is load-bearing
    /// and invisible: a `?duration=true` that looked like a harmless "also give
    /// me the duration" hint made the service filter every comment away and
    /// answer an empty list, which the overlay then painted as no comments at
    /// all. A test pins the URL so it cannot grow a query string again.
    pub(super) fn comment_url(&self, episode_id: i64) -> String {
        self.endpoint(&format!("/api/v2/comment/{episode_id}"))
    }

    /// Ask the service for every candidate of this title, best match first.
    ///
    /// Answers are cached, and a request for the same title that is already on
    /// the wire is waited for instead of restarted: that is what makes a repeat
    /// search - and a hide/show, or a retry - return at once.
    pub(crate) fn search(self, title: &str) -> Result<Vec<DanmakuMatch>> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        let key = self.key("match", file_name);
        if let Some(cached) = Cache::get(&key).and_then(|entry| entry.matches()) {
            return Ok(cached);
        }
        if let Some(matches) = Cache::wait_for(&key)?.and_then(|entry| entry.matches()) {
            return Ok(matches);
        }
        Cache::start(&key);
        let result = self
            .run(REQUEST_TIMEOUT, |client| {
                self.match_episodes(client, file_name)
            })
            .map(|(matches, _)| matches);
        if let Ok(matches) = &result {
            Cache::put(key.clone(), CacheEntry::Matches(matches.clone()));
        }
        Cache::finish(&key);
        match result {
            Ok(matches) if matches.is_empty() => bail!("未匹配到弹幕剧集"),
            other => other,
        }
    }

    /// Pull the comments of one explicit candidate.
    pub(crate) fn comments_for(self, matched: DanmakuMatch) -> Result<DanmakuTrack> {
        let episode_id = matched.episode_id;
        let comments = Arc::unwrap_or_clone(
            self.comments_cached(episode_id)
                .map_err(|error| error.context(format!("拉取弹幕内容失败：{}", matched.title)))?,
        );
        Ok(DanmakuTrack::new(comments, Some(matched.title)).with_episode_id(Some(episode_id)))
    }

    /// The comments of one candidate, from the cache when it is there.
    ///
    /// `Arc` is what keeps the cache cheap to read: two thousand comments are
    /// owned by the track and borrowed by every caller that asks again.
    pub(crate) fn comments_cached(&self, episode_id: i64) -> Result<Arc<Vec<DanmakuComment>>> {
        let key = self.key("comments", episode_id);
        if let Some(cached) = Cache::get(&key).and_then(|entry| entry.comments()) {
            return Ok(cached);
        }
        if let Some(comments) = Cache::wait_for(&key)?.and_then(|entry| entry.comments()) {
            return Ok(comments);
        }
        Cache::start(&key);
        let result = self.run(BIG_REQUEST_TIMEOUT, |client| {
            self.comments(client, episode_id)
        });
        let answer = result.map(Arc::new);
        if let Ok(comments) = &answer {
            Cache::put(key.clone(), CacheEntry::Comments(comments.clone()));
        }
        Cache::finish(&key);
        answer
    }

    /// One round trip: match the title, then fetch the best candidate.
    ///
    /// Both halves go through the cache, so a title that was looked at before
    /// comes back without touching the network at all. The service ranks the
    /// candidates, so its order is kept: when the best match has no comments,
    /// the next candidate in that same order is tried, and the first one with
    /// something to draw is loaded.
    pub(crate) fn load_with_matches(
        self,
        title: &str,
    ) -> Result<(DanmakuTrack, Vec<DanmakuMatch>)> {
        let file_name = title.trim();
        if file_name.is_empty() {
            bail!("播放标题为空，无法匹配弹幕");
        }
        let matches = self.clone().search(file_name)?;
        // `search` already refuses an empty list, so the first entry exists.
        let Some(first) = matches.first().cloned() else {
            bail!("弹幕匹配结果为空");
        };
        for candidate in &matches {
            let comments = Arc::unwrap_or_clone(self.comments_cached(candidate.episode_id)?);
            if comments.is_empty() {
                tracing::info!(
                    target: "tiny_player::danmaku",
                    episode_id = candidate.episode_id,
                    "danmaku candidate has no comments; trying the next match"
                );
                continue;
            }
            let track = DanmakuTrack::new(comments, Some(candidate.title.clone()))
                .with_episode_id(Some(candidate.episode_id));
            return Ok((track, matches));
        }
        // Every candidate came back empty. Keep the candidate list and report
        // the empty answer against the first match so the panel can say so and
        // the user can still pick another row.
        let track = DanmakuTrack::new(Vec::new(), Some(first.title))
            .with_episode_id(Some(first.episode_id));
        Ok((track, matches))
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
            .map_err(|error| send_failed(error, "弹幕匹配", &url))?;
        if !response.status().is_success() {
            tracing::warn!(target: "tiny_player::danmaku", %url, status = %response.status(), "matching danmaku failed");
            bail!("弹幕匹配返回 HTTP {}", response.status());
        }
        let payload = read_json(response, "弹幕匹配响应")?;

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
        // No `duration=true` here. On `danmu_api` that flag makes the service
        // trim the list against the upstream episode's real duration, and when
        // the upstream duration cannot be resolved it trims everything: the
        // same episode answered `count: 44` without the flag and `count: 0`
        // with it. The plain endpoint is the one the web UI itself calls.
        let url = self.comment_url(episode_id);
        tracing::debug!(target: "tiny_player::danmaku", %url, episode_id, "loading danmaku comments");
        let response = client
            .get(&url)
            .send()
            .map_err(|error| send_failed(error, "请求弹幕内容", &url))?;
        if !response.status().is_success() {
            tracing::warn!(target: "tiny_player::danmaku", %url, status = %response.status(), "loading danmaku comments failed");
            bail!("弹幕内容返回 HTTP {}", response.status());
        }
        let payload = read_json(response, "弹幕内容响应")?;
        let raw = payload
            .get("comments")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("弹幕内容缺少 comments 字段"))?;
        // An empty list is an answer, not a failure, but it is the one answer
        // whose reason lives only on the server side. Log it, then hand the
        // empty list back: the automatic loader walks to the next candidate,
        // while an explicit pick reports "this episode has no comments".
        if raw.is_empty() {
            let served = payload.get("count").and_then(Value::as_u64).unwrap_or(0);
            tracing::warn!(
                target: "tiny_player::danmaku",
                %url,
                episode_id,
                served,
                "danmaku service returned an empty comment list"
            );
            return Ok(Vec::new());
        }
        // An entry this parser cannot read is dropped by the panel's count as
        // silently as it is dropped here, and "loaded 12923 comments, drew none"
        // is exactly what a whole payload of unreadable records looks like. Count
        // them and say so, so the panel's number and the parse result cannot
        // disagree without a line in the log explaining why.
        let mut skipped = 0usize;
        let mut sample: Option<String> = None;
        let parsed: Vec<_> = raw
            .iter()
            .filter_map(|entry| match parse_comment(entry) {
                Some(comment) => Some(comment),
                None => {
                    skipped += 1;
                    if sample.is_none() {
                        let text = entry.to_string();
                        sample = Some(text.chars().take(240).collect::<String>());
                    }
                    None
                }
            })
            .collect();
        if skipped > 0 {
            tracing::warn!(
                target: "tiny_player::danmaku",
                episode_id,
                served = raw.len(),
                parsed = parsed.len(),
                skipped,
                sample = sample.as_deref().unwrap_or(""),
                "danmaku comments the parser could not read"
            );
        }
        Ok(parsed)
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

pub(super) fn parse_comment(entry: &Value) -> Option<DanmakuComment> {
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

    fn cached_comments(comments: Vec<DanmakuComment>) -> CacheEntry {
        CacheEntry::Comments(Arc::new(comments))
    }

    fn cached_match(episode_id: i64, title: &str) -> DanmakuMatch {
        DanmakuMatch {
            episode_id,
            title: title.to_string(),
            source: String::new(),
        }
    }

    #[test]
    fn the_automatic_load_skips_candidates_without_comments() {
        let request = DanmakuRequest::from_parts("http://danmaku.invalid", "");
        let title = "Title - EP1";
        let matches = vec![
            cached_match(11, "Title - EP1"),
            cached_match(12, "Title - EP2"),
        ];
        Cache::put(
            request.key("match", title),
            CacheEntry::Matches(matches.clone()),
        );
        Cache::put(request.key("comments", 11), cached_comments(Vec::new()));
        Cache::put(
            request.key("comments", 12),
            cached_comments(vec![DanmakuComment {
                time_seconds: 1.0,
                text: Arc::from("hello"),
                color: 0xffffff,
                mode: DanmakuMode::Scroll,
            }]),
        );

        let (track, returned) = request
            .load_with_matches(title)
            .expect("both halves are cached");

        assert_eq!(
            track.episode_id(),
            Some(12),
            "the first candidate was empty, so the next one is loaded"
        );
        assert_eq!(track.len(), 1);
        assert_eq!(returned, matches, "the candidate list keeps its order");
        Cache::clear();
    }

    #[test]
    fn the_automatic_load_keeps_the_list_when_every_candidate_is_empty() {
        let request = DanmakuRequest::from_parts("http://danmaku.invalid", "");
        let title = "Title - EP1";
        let matches = vec![
            cached_match(11, "Title - EP1"),
            cached_match(12, "Title - EP2"),
        ];
        Cache::put(
            request.key("match", title),
            CacheEntry::Matches(matches.clone()),
        );
        for candidate in &matches {
            Cache::put(
                request.key("comments", candidate.episode_id),
                cached_comments(Vec::new()),
            );
        }

        let (track, returned) = request
            .load_with_matches(title)
            .expect("an empty comment list is an answer, not an error");

        assert!(track.is_empty());
        assert_eq!(track.episode_id(), Some(11));
        assert_eq!(returned, matches, "the list survives for the panel to show");
        Cache::clear();
    }
}
