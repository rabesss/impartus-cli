use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use impartus_core::client::ImpartusClient;
use impartus_core::config::Config;
use impartus_core::downloader::{
    ChunkDownload, DownloadEvent, DownloadLectureOptions, download_lecture, download_view_chunks,
};
use impartus_core::error::Error;
use impartus_core::models::{Lecture, ParsedPlaylist};
use impartus_core::secrets::SecretString;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;
use zeroize::Zeroizing;

async fn spawn_mock_server(
    responses: Vec<(u16, String, Vec<u8>)>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let handle = tokio::spawn(async move {
        for (status, content_type, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    });
    (base, handle)
}

#[tokio::test]
async fn login_writes_0600_cache_and_strict_media_origins_refuses_unlisted() {
    let dir = tempdir().unwrap();
    let cache = dir.path().join(".token");

    let login_json = br#"{"success":true,"token":"tok_live_123","message":"ok"}"#.to_vec();
    let (base, _srv) = spawn_mock_server(vec![(200, "application/json".into(), login_json)]).await;

    let mut cfg = Config {
        username: "student@example.com".into(),
        password: SecretString::from("hunter2".to_string()),
        base_url: format!("{base}/api"),
        token_cache_path: cache.clone(),
        strict_media_origins: true,
        ..Config::default()
    };
    cfg.apply_defaults();
    cfg.validate().unwrap();

    let client = ImpartusClient::from_config(&cfg).unwrap();
    assert!(!client.is_authenticated().await);
    client.login(&cfg).await.unwrap();
    assert!(client.is_authenticated().await);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    #[cfg(not(unix))]
    assert!(
        !cache.exists(),
        "non-Unix builds must not persist the session token"
    );

    // Strict media origin refusal happens before sending any request.
    let unlisted = Url::parse("https://unlisted-cdn.example.com/seg0.ts").unwrap();
    let err = client.get_media_bytes(&unlisted).await.unwrap_err();
    assert!(matches!(err, Error::StrictMediaOriginRefused { .. }));

    client.logout(Some(&cache)).await.unwrap();
    assert!(!client.is_authenticated().await);
    assert!(!cache.exists());
}

#[tokio::test]
async fn download_view_chunks_decrypts_resumes_and_emits_events() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // Pre-populate chunk 0 to verify resume skips re-fetching it.
    let pre_chunk = ws.join("left_00000.ts");
    std::fs::write(&pre_chunk, b"already-downloaded").unwrap();

    // Encrypt chunk 1 with AES-128-CBC zero IV.
    let key = [0x42u8; 16];
    let iv = [0u8; 16];
    let plain1 = b"decrypted-segment-one";
    let mut enc1 = vec![0u8; plain1.len() + 16];
    let enc_len = cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &iv)
        .unwrap()
        .encrypt_padded_b2b::<Pkcs7>(plain1, &mut enc1)
        .unwrap()
        .len();
    enc1.truncate(enc_len);

    let login_json = br#"{"success":true,"token":"tok_dl_456"}"#.to_vec();
    let (base, _srv) = spawn_mock_server(vec![
        (200, "application/json".into(), login_json),
        (200, "video/mp2t".into(), enc1),
    ])
    .await;

    let mut cfg = Config {
        username: "u@example.com".into(),
        password: SecretString::from("p".to_string()),
        base_url: format!("{base}/api"),
        token_cache_path: dir.path().join(".token"),
        ..Config::default()
    };
    cfg.apply_defaults();
    cfg.validate().unwrap();

    let client = ImpartusClient::from_config(&cfg).unwrap();
    client.login(&cfg).await.unwrap();

    let (tx, mut rx) = mpsc::channel(8);
    let urls = vec![format!("{base}/seg0.ts"), format!("{base}/seg1.ts")];
    let paths = download_view_chunks(
        &client,
        ChunkDownload {
            chunk_urls: &urls,
            aes_key: Some(Arc::new(Zeroizing::new(key.to_vec()))),
            workspace_dir: &ws,
            prefix: "left",
            workers: 2,
            ttid: 101,
            durable: false,
        },
        Some(tx),
    )
    .await
    .unwrap();

    assert_eq!(paths.len(), 2);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"already-downloaded");
    assert_eq!(std::fs::read(&paths[1]).unwrap(), plain1);

    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let DownloadEvent::ChunkCompleted { resumed, .. } = ev {
            seen.push(resumed);
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, [false, true]);
}

fn scope_test_playlist(institute_id: i64) -> ParsedPlaylist {
    ParsedPlaylist {
        key_url: None,
        title: "Resume Topic".into(),
        first_view_urls: vec!["http://127.0.0.1:9/seg0.ts".into()],
        second_view_urls: Vec::new(),
        first_durations: vec![1.0],
        second_durations: Vec::new(),
        id: 55,
        institute_id,
        subject_id: 10,
        session_id: 20,
        seq_no: 1,
        has_multiple_views: false,
    }
}

fn scope_test_lecture(institute_id: i64) -> Lecture {
    Lecture {
        ttid: 55,
        institute_id,
        subject_id: 10,
        session_id: 20,
        seq_no: 1,
        topic: "Resume Topic".into(),
        ..Lecture::default()
    }
}

fn scope_test_config(dir: &std::path::Path) -> Config {
    Config {
        base_url: "http://127.0.0.1:9/api".into(),
        token_cache_path: dir.join(".token"),
        download_location: dir.join("downloads"),
        temp_dir_location: dir.join("temp"),
        views: "left".into(),
        quality: "720".into(),
        ..Config::default()
    }
}

#[tokio::test]
async fn download_lecture_rejects_missing_or_mismatched_institute_scope() {
    let dir = tempdir().unwrap();
    let mut cfg = scope_test_config(dir.path());
    cfg.apply_defaults();
    cfg.validate_without_credentials().unwrap();
    let client = ImpartusClient::from_config(&cfg).unwrap();

    let missing = scope_test_playlist(0);
    let err = download_lecture(
        &client,
        &cfg,
        &scope_test_lecture(0),
        DownloadLectureOptions {
            pre_parsed: Some(&missing),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    match err {
        Error::InvalidSelection(message) => {
            assert!(message.contains("institute"), "unexpected error: {message}");
        }
        other => panic!("expected InvalidSelection, got {other:?}"),
    }
    assert!(
        !cfg.temp_dir_location.exists(),
        "scope failure must not create a scratch workspace"
    );

    let mismatched = scope_test_playlist(8);
    let err = download_lecture(
        &client,
        &cfg,
        &scope_test_lecture(7),
        DownloadLectureOptions {
            pre_parsed: Some(&mismatched),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        Error::InvalidSelection(message) if message.contains("mismatch")
    ));
}

#[cfg(unix)]
fn write_fake_ffmpeg(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("fake-ffmpeg-ok.sh");
    // Writes a minimal ISO-BMFF header to the output path (the last
    // argument), which is what the manifest container check reads.
    let body =
        "#!/bin/sh\nfor last; do :; done\nprintf '\\000\\000\\000\\030ftypisom' > \"$last\"\n";
    std::fs::write(&path, body).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_options_leave_encrypted_chunk_processing_unchanged() {
    let dir = tempdir().unwrap();
    let ffmpeg = write_fake_ffmpeg(dir.path());
    // Inspect the local segment passed to the muxer rather than a synthetic output header.
    std::fs::write(
        &ffmpeg,
        r#"#!/bin/sh
set -eu
for arg; do
    case $arg in *.m3u8) playlist=$arg;; esac
done
cmp "${playlist%/*}/left_00000.ts" "${0%/*}/expected"
printf '\000\000\000\030ftypisom' > "$arg"
"#,
    )
    .unwrap();
    let plain = b"fixture media";
    std::fs::write(dir.path().join("expected"), plain).unwrap();
    let mut encrypted = [0; 32];
    let segment = cbc::Encryptor::<aes::Aes128>::new_from_slices(&[7; 16], &[0; 16])
        .unwrap()
        .encrypt_padded_b2b::<Pkcs7>(plain, &mut encrypted)
        .unwrap()
        .to_vec();
    for (pipeline, workers) in [(false, 1), (true, 10)] {
        let (base, server) = spawn_mock_server(vec![
            (
                200,
                "application/json".into(),
                br#"{"success":true,"token":"test-session"}"#.to_vec(),
            ),
            (200, "application/octet-stream".into(), vec![7; 18]),
            (200, "video/mp2t".into(), segment.clone()),
        ])
        .await;
        let cfg = Config {
            base_url: format!("{base}/api"),
            username: "fixture".into(),
            password: SecretString::from("fixture".to_string()),
            enable_pipeline: pipeline,
            decrypt_workers_per_lecture: workers,
            enable_jitter: false,
            token_cache_path: dir.path().join(format!("cache-{workers}")),
            ..scope_test_config(dir.path())
        };
        cfg.validate().unwrap();
        let client = ImpartusClient::from_config(&cfg).unwrap();
        client.login(&cfg).await.unwrap();
        let playlist = ParsedPlaylist {
            key_url: Some(format!("{base}/key")),
            first_view_urls: vec![format!("{base}/segment.ts")],
            ..scope_test_playlist(7)
        };
        download_lecture(
            &client,
            &cfg,
            &scope_test_lecture(7),
            DownloadLectureOptions {
                pre_parsed: Some(&playlist),
                ffmpeg_bin: Some(&ffmpeg),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        server.await.unwrap();
    }
}

#[cfg(unix)]
fn resume_workspace_dirs(base: &std::path::Path, ttid: i64) -> Vec<std::path::PathBuf> {
    let prefix = format!(".rust-lecture-{ttid}-resume-");
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                && entry
                    .file_name()
                    .to_str()
                    .map(|name| name.starts_with(&prefix))
                    .unwrap_or(false)
        })
        .map(|entry| entry.path())
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn download_lecture_resumes_failed_workspace_and_cleans_on_success() {
    let dir = tempdir().unwrap();
    let login_json = br#"{"success":true,"token":"tok_resume_456"}"#.to_vec();
    let (base, server) = spawn_mock_server(vec![
        (200, "application/json".into(), login_json),
        (200, "video/mp2t".into(), b"segment-zero".to_vec()),
        (500, "text/plain".into(), b"segment failure".to_vec()),
        (200, "video/mp2t".into(), b"segment-one".to_vec()),
    ])
    .await;

    let mut cfg = Config {
        retry_budget: "0s".into(),
        username: "u@example.com".into(),
        password: SecretString::from("p".to_string()),
        base_url: format!("{base}/api"),
        token_cache_path: dir.path().join(".token"),
        download_location: dir.path().join("downloads"),
        temp_dir_location: dir.path().join("temp"),
        views: "left".into(),
        quality: "720".into(),
        download_workers_per_lecture: 1,
        http_timeout: "30s".into(),
        ..Config::default()
    };
    cfg.apply_defaults();
    cfg.validate().unwrap();

    let client = ImpartusClient::from_config(&cfg).unwrap();
    client.login(&cfg).await.unwrap();

    let playlist = ParsedPlaylist {
        key_url: None,
        title: "Resume Topic".into(),
        first_view_urls: vec![format!("{base}/seg0.ts"), format!("{base}/seg1.ts")],
        second_view_urls: Vec::new(),
        first_durations: vec![1.0, 1.0],
        second_durations: Vec::new(),
        id: 321,
        institute_id: 7,
        subject_id: 11,
        session_id: 22,
        seq_no: 3,
        has_multiple_views: false,
    };
    let lecture = Lecture {
        ttid: 321,
        institute_id: 7,
        subject_id: 11,
        session_id: 22,
        seq_no: 3,
        topic: "Resume Topic".into(),
        ..Lecture::default()
    };
    let ffmpeg = write_fake_ffmpeg(dir.path());

    let first = download_lecture(
        &client,
        &cfg,
        &lecture,
        DownloadLectureOptions {
            pre_parsed: Some(&playlist),
            ffmpeg_bin: Some(&ffmpeg),
            ..Default::default()
        },
    )
    .await;
    assert!(first.is_err(), "chunk failure should fail the download");

    let workspaces = resume_workspace_dirs(&cfg.temp_dir_location, 321);
    assert_eq!(workspaces.len(), 1, "failed run must keep its workspace");
    let workspace = &workspaces[0];
    assert_eq!(
        std::fs::read(workspace.join("left_00000.ts")).unwrap(),
        b"segment-zero"
    );
    assert!(!workspace.join("left_00001.ts").exists());
    assert!(workspace.join("resume.json").exists());
    assert!(workspace.join(".lock").exists());

    let done = download_lecture(
        &client,
        &cfg,
        &lecture,
        DownloadLectureOptions {
            pre_parsed: Some(&playlist),
            ffmpeg_bin: Some(&ffmpeg),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(done.manifest.lecture.institute_id, 7);
    assert_eq!(done.manifest.selection.views, "left");
    assert_eq!(done.manifest.files.len(), 1);
    let output = std::fs::read(&done.manifest.files[0].path).unwrap();
    assert!(output.len() > 8 && &output[4..8] == b"ftyp");

    assert!(resume_workspace_dirs(&cfg.temp_dir_location, 321).is_empty());
    let leftover = std::fs::read_dir(&cfg.temp_dir_location)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
    assert!(!leftover, "successful download must remove its workspace");

    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("mock server should have served exactly four requests")
        .unwrap();
}

#[cfg(not(unix))]
#[test]
fn private_library_state_fails_closed_off_unix() {
    let dir = tempdir().unwrap();
    let Err(err) = impartus_core::library::Library::open(&dir.path().join("library.db")) else {
        panic!("library opened without Unix permission checks");
    };
    assert!(matches!(err, Error::InvalidConfig(_)), "{err}");
}
