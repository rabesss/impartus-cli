use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use impartus_core::client::ImpartusClient;
use impartus_core::config::Config;
use impartus_core::downloader::{ChunkDownload, DownloadEvent, download_view_chunks};
use impartus_core::error::Error;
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
        .encrypt_padded_b2b_mut::<Pkcs7>(plain1, &mut enc1)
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
        },
        Some(tx),
    )
    .await
    .unwrap();

    assert_eq!(paths.len(), 2);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"already-downloaded");
    assert_eq!(std::fs::read(&paths[1]).unwrap(), plain1);

    let mut seen = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, DownloadEvent::ChunkCompleted { .. }) {
            seen += 1;
        }
    }
    assert_eq!(seen, 2);
}
