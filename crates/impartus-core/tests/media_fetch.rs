use std::sync::{Arc, Mutex};

use impartus_core::client::ImpartusClient;
use impartus_core::config::Config;
use impartus_core::error::Error;
use impartus_core::models::Lecture;
use impartus_core::secrets::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);

struct Mock {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn mock(host: &str, replies: Vec<Reply>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        for (status, headers, body) in replies {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            seen.lock().unwrap().push(head);
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            let _ = stream.write_all(out.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    });
    Mock {
        base: format!("http://{host}:{port}"),
        requests,
    }
}

fn login_reply() -> Reply {
    (
        200,
        vec![("Content-Type", "application/json".into())],
        br#"{"success":true,"token":"tok_test_123"}"#.to_vec(),
    )
}

async fn signed_in(api: &Mock, strict: bool) -> ImpartusClient {
    signed_in_with_budget(api, strict, "3m").await
}

async fn signed_in_with_budget(api: &Mock, strict: bool, retry_budget: &str) -> ImpartusClient {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        retry_budget: retry_budget.into(),
        username: "student@example.com".into(),
        password: SecretString::from("pw".to_string()),
        base_url: format!("{}/api", api.base),
        token_cache_path: dir.path().join(".token"),
        strict_media_origins: strict,
        ..Config::default()
    };
    cfg.apply_defaults();
    cfg.validate().unwrap();
    let client = ImpartusClient::from_config(&cfg).unwrap();
    client.login(&cfg).await.unwrap();
    client
}

fn lecture() -> Lecture {
    serde_json::from_value(serde_json::json!({"ttid": 7, "topic": "t", "seqNo": 1})).unwrap()
}

#[tokio::test]
async fn playlist_references_resolve_against_the_redirected_url() {
    let api = mock(
        "127.0.0.1",
        vec![
            login_reply(),
            (
                302,
                vec![("Location", "/moved/real/index.m3u8".into())],
                vec![],
            ),
            (200, vec![], b"#EXTM3U\n#EXTINF:2,\nseg0.ts\n".to_vec()),
        ],
    )
    .await;
    let client = signed_in(&api, false).await;
    let parsed = client
        .get_parsed_playlist(&format!("{}/old/index.m3u8", api.base), &lecture())
        .await
        .unwrap();
    assert_eq!(
        parsed.first_view_urls,
        vec![format!("{}/moved/real/seg0.ts", api.base)]
    );
}

#[tokio::test]
async fn media_responses_over_the_limit_are_refused() {
    let api = mock(
        "127.0.0.1",
        vec![login_reply(), (200, vec![], vec![7u8; 64])],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/seg.ts", api.base)).unwrap();
    let err = client.get_media_bytes_limited(&url, 16).await.unwrap_err();
    assert!(err.to_string().contains("maximum size"), "{err}");
}

#[tokio::test]
async fn redirects_between_two_unlisted_origins_are_refused() {
    let api = mock("127.0.0.1", vec![login_reply()]).await;
    let other = mock("localhost", vec![]).await;
    let first = mock(
        "localhost",
        vec![(
            302,
            vec![("Location", format!("{}/seg.ts", other.base))],
            vec![],
        )],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/seg.ts", first.base)).unwrap();
    let err = client.get_media_bytes(&url).await.unwrap_err();
    assert!(err.to_string().contains("another unlisted origin"), "{err}");
    assert!(other.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redirect_from_unlisted_origin_back_to_the_api_gets_no_session() {
    let api = mock(
        "127.0.0.1",
        vec![login_reply(), (200, vec![], b"ok".to_vec())],
    )
    .await;
    let cdn = mock(
        "localhost",
        vec![(
            302,
            vec![(
                "Location",
                format!("{}/api/seg.ts?token=tok_test_123&sig=1", api.base),
            )],
            vec![],
        )],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/seg.ts", cdn.base)).unwrap();
    assert_eq!(client.get_media_bytes(&url).await.unwrap(), b"ok");
    let seen = api.requests.lock().unwrap();
    let media = seen.last().unwrap().to_ascii_lowercase();
    assert!(!media.contains("authorization:"), "{media}");
    assert!(!media.contains("tok_test_123"), "{media}");
}

#[tokio::test]
async fn token_outside_the_query_is_never_sent_to_an_unlisted_origin() {
    let api = mock("127.0.0.1", vec![login_reply()]).await;
    let cdn = mock("localhost", vec![(200, vec![], b"x".to_vec())]).await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/media/tok_test_123/seg.ts", cdn.base)).unwrap();
    let err = client.get_media_bytes(&url).await.unwrap_err();
    assert!(err.to_string().contains("refused to send"), "{err}");
    assert!(!err.to_string().contains("tok_test_123"));
    assert!(cdn.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unlisted_origin_gets_signed_query_bytes_without_the_token() {
    let api = mock("127.0.0.1", vec![login_reply()]).await;
    let cdn = mock("localhost", vec![(200, vec![], b"ok".to_vec())]).await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!(
        "{}/seg.ts?Signature=a%2fb~c%20d&token=tok_test_123;Expires=1",
        cdn.base
    ))
    .unwrap();
    assert_eq!(client.get_media_bytes(&url).await.unwrap(), b"ok");
    let seen = cdn.requests.lock().unwrap();
    let line = seen[0].lines().next().unwrap();
    assert_eq!(line, "GET /seg.ts?Signature=a%2fb~c%20d;Expires=1 HTTP/1.1");
    assert!(!seen[0].contains("tok_test_123"));
}

#[tokio::test]
async fn decryption_key_fetch_validates_length_and_size() {
    let mut key = vec![0xAA, 0xBB];
    key.extend(1u8..=16);
    let api = mock(
        "127.0.0.1",
        vec![
            login_reply(),
            (200, vec![], key),
            (200, vec![], vec![1u8; 9]),
            (200, vec![], vec![1u8; 4096]),
        ],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = format!("{}/key", api.base);
    let derived = client.fetch_decryption_key(&url).await.unwrap();
    assert_eq!(
        derived.as_slice(),
        (1u8..=16).rev().collect::<Vec<_>>().as_slice()
    );
    assert!(client.fetch_decryption_key(&url).await.is_err());
    let err = client.fetch_decryption_key(&url).await.unwrap_err();
    assert!(err.to_string().contains("maximum size"), "{err}");
}

#[tokio::test]
async fn transient_media_failures_are_retried_within_the_budget() {
    let api = mock(
        "127.0.0.1",
        vec![
            login_reply(),
            (503, vec![], vec![]),
            (429, vec![("Retry-After", "0".into())], vec![]),
            (200, vec![], b"ok".to_vec()),
        ],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/seg.ts", api.base)).unwrap();
    assert_eq!(client.get_media_bytes(&url).await.unwrap(), b"ok");
    assert_eq!(api.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn zero_retry_budget_and_auth_failures_are_not_retried() {
    let api = mock(
        "127.0.0.1",
        vec![login_reply(), (503, vec![], vec![]), (200, vec![], vec![])],
    )
    .await;
    let client = signed_in_with_budget(&api, false, "0s").await;
    let url = url::Url::parse(&format!("{}/seg.ts", api.base)).unwrap();
    let err = client.get_media_bytes(&url).await.unwrap_err();
    assert!(err.to_string().contains("503"), "{err}");
    assert_eq!(api.requests.lock().unwrap().len(), 2);

    let api = mock(
        "127.0.0.1",
        vec![login_reply(), (401, vec![], vec![]), (200, vec![], vec![])],
    )
    .await;
    let client = signed_in(&api, false).await;
    let url = url::Url::parse(&format!("{}/seg.ts", api.base)).unwrap();
    assert!(client.get_media_bytes(&url).await.is_err());
    assert_eq!(api.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn strict_mode_reports_unlisted_http_origins_as_policy_refusals() {
    let api = mock("127.0.0.1", vec![login_reply()]).await;
    let strict = signed_in(&api, true).await;
    let unlisted = url::Url::parse("http://unlisted-cdn.example.com/seg.ts").unwrap();
    let err = strict.get_media_bytes(&unlisted).await.unwrap_err();
    assert!(
        matches!(&err, Error::StrictMediaOriginRefused { origin } if origin == "http://unlisted-cdn.example.com"),
        "{err}"
    );

    let listed_with_userinfo = url::Url::parse(&format!(
        "http://user:pw@{}/seg.ts",
        api.base.trim_start_matches("http://")
    ))
    .unwrap();
    let err = strict
        .get_media_bytes(&listed_with_userinfo)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("userinfo"), "{err}");
    assert_eq!(api.requests.lock().unwrap().len(), 1);

    let api = mock("127.0.0.1", vec![login_reply()]).await;
    let lax = signed_in(&api, false).await;
    let err = lax.get_media_bytes(&unlisted).await.unwrap_err();
    assert!(err.to_string().contains("must use https"), "{err}");
}
