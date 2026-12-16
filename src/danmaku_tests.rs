// Comment-URL and parse coverage for the danmaku client.
//
// `include!`d from the end of `danmaku.rs` so the request building and the
// response parsing are testable without a network round trip: the URL is the
// part that silently broke comment loading once already, and it is exactly the
// kind of thing a compiler cannot check.

#[cfg(test)]
mod client_tests {
    use super::client::{DanmakuRequest, parse_comment};
    use serde_json::Value;

    fn request(base: &str, token: &str) -> DanmakuRequest {
        DanmakuRequest::from_parts(base, token)
    }

    #[test]
    fn the_comment_url_carries_no_trimmer_flags() {
        // `?duration=true` made `danmu_api` trim comments against the upstream
        // episode duration and answer `count: 0` for an episode that serves 44
        // comments when asked plainly. Nothing in the URL may reintroduce it.
        let url = request("https://danmu.example", "TOKEN").comment_url(10773);
        assert_eq!(url, "https://danmu.example/TOKEN/api/v2/comment/10773");
        assert!(!url.contains("duration"), "comment URL must not trim: {url}");
        assert!(!url.contains('?'), "comment URL must not carry a query: {url}");
    }

    #[test]
    fn the_comment_url_keeps_the_token_prefix() {
        let url = request("https://danmu.example/", "").comment_url(5);
        assert_eq!(url, "https://danmu.example//api/v2/comment/5");
    }

    #[test]
    fn a_string_comment_parses() {
        let line = Value::String("183.00,1,16777215,[youku],hello".to_string());
        let comment = parse_comment(&line).expect("a plain string comment must parse");
        assert_eq!(&*comment.text, "hello");
        assert!((comment.time_seconds - 183.0).abs() < f64::EPSILON);
    }

    #[test]
    fn an_object_comment_parses() {
        let entry = Value::Object(
            [
                ("p".to_string(), Value::String("12.5,1,16777215".to_string())),
                ("m".to_string(), Value::String("hi".to_string())),
            ]
            .into_iter()
            .collect(),
        );
        let comment = parse_comment(&entry).expect("a p/m comment must parse");
        assert_eq!(&*comment.text, "hi");
        assert!((comment.time_seconds - 12.5).abs() < f64::EPSILON);
    }
}
