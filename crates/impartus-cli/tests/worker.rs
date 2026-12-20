#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

const DOWNLOAD: &[&str] = &[
    "download",
    "--subject",
    "10",
    "--session",
    "20",
    "--ttid",
    "501",
    "--quality",
    "720",
    "--views",
    "left",
];

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_impartus"));
    cli.current_dir(dir)
        .env_clear()
        .kill_on_drop(true)
        .env(
            "PATH",
            if std::env::var_os("TEST_REAL_FFMPEG").is_some() {
                std::env::var_os("PATH").unwrap()
            } else {
                dir.as_os_str().to_owned()
            },
        )
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("IMPARTUS_TOKEN_CACHE", dir.join("cache"))
        .env("IMPARTUS_HTTP_TIMEOUT", "30s")
        .env("IMPARTUS_DOWNLOAD_LOCATION", dir.join("out"))
        .env("IMPARTUS_TEMP_DIR", dir.join("temp"))
        .args(args);
    cli
}

async fn run(dir: &Path, args: &[&str]) -> Output {
    tokio::time::timeout(Duration::from_secs(15), command(dir, args).output())
        .await
        .unwrap()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

async fn upstream(requests: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(&mut socket).lines();
                let line = lines.next_line().await.unwrap().unwrap();
                while lines
                    .next_line()
                    .await
                    .unwrap()
                    .is_some_and(|line| !line.is_empty())
                {}
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .split('?')
                    .next()
                    .unwrap();
                let body = match path {
                    "/api/auth/signin" => br#"{"success":true,"token":"test-session"}"#.to_vec(),
                    "/api/user/profile" => b"{}".to_vec(),
                    "/api/subjects" => br#"[{"subjectId":10,"sessionId":20,"subjectName":"OS","instituteId":7}]"#.to_vec(),
                    "/api/subjects/10/lectures/20" => br#"[{"ttid":501,"seqNo":1,"topic":"Paging","instituteId":7,"startTime":"2026-01-01T10:00:00Z","actualDuration":36,"noaudio":1}]"#.to_vec(),
                    "/api/fetchvideo" => b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720\n/media.m3u8\n".to_vec(),
                    "/media.m3u8" => format!("#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n{}#EXT-X-ENDLIST\n", "#EXTINF:1,\n/segment.ts\n".repeat(36)).into_bytes(),
                    "/segment.ts" => {
                        requests.fetch_add(1, Ordering::SeqCst);
                        include_bytes!("../../../gui/impartus-gui/fixtures/minimal_h264.ts").to_vec()
                    }
                    _ => panic!("unexpected upstream route"),
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });
    format!("http://{addr}/api")
}

#[tokio::test]
async fn worker_contract_and_legacy_pipeline_options() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    let version = success(run(dir, &["--version"]).await);
    assert!(version.starts_with(&format!("impartus {} ", impartus_core::VERSION)));
    assert_eq!(
        version.lines().nth(1).unwrap(),
        format!("Version: {}", impartus_core::VERSION)
    );
    let ffmpeg = dir.join("ffmpeg");
    fs::write(
        &ffmpeg,
        "#!/bin/sh\nfor last; do :; done\nprintf '\\000\\000\\000\\030ftypisom' > \"$last\"\n",
    )
    .unwrap();
    fs::set_permissions(ffmpeg, fs::Permissions::from_mode(0o700)).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let base = upstream(requests.clone()).await;
    let configure = |pipeline, workers, progress| {
        let cfg = json!({"username":"fixture", "password":"fixture", "baseUrl":base,
            "audioOnly":true, "skipNoAudio":true, "enableJitter":false, "apiRateLimit":20,
            "enablePipeline":pipeline, "decryptWorkersPerLecture":workers,
            "progressTracking":{"enabled":progress, "updateInterval":"500ms"}});
        fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
    };
    configure(true, 1, true);
    let courses: Value =
        serde_json::from_str(&success(run(dir, &["courses", "--json"]).await)).unwrap();
    let course = &courses["data"][0];
    assert_eq!(course["subjectId"], 10);
    assert_eq!(course["sessionId"], 20);
    assert_eq!(course["subjectName"], "OS");
    let lectures: Value = serde_json::from_str(&success(
        run(
            dir,
            &["lectures", "--subject", "10", "--session", "20", "--json"],
        )
        .await,
    ))
    .unwrap();
    let lecture = &lectures["data"][0];
    assert_eq!(lecture["ttid"], 501);
    assert_eq!(lecture["seqNo"], 1);
    assert_eq!(lecture["topic"], "Paging");
    assert_eq!(lecture["actualDuration"], 36);
    assert!(lecture["startTime"].is_string());
    let args = [
        DOWNLOAD,
        &["--events", "--audio-only=false", "--include-noaudio"],
    ]
    .concat();
    let mut reference = None;
    for (pipeline, workers) in [(false, 1), (true, 1), (true, 10), (false, 10)] {
        configure(pipeline, workers, true);
        let stream = success(run(dir, &args).await);
        let events: Vec<Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let last = events.last().unwrap();
        assert_eq!(last["event"], "job.completed");
        let manifest = &last["artifacts"][0];
        assert!(manifest["artifactId"].is_string());
        let path = Path::new(manifest["files"][0]["path"].as_str().unwrap());
        assert!(path.symlink_metadata().unwrap().is_file());
        assert!(
            path.canonicalize()
                .unwrap()
                .starts_with(dir.join("out").canonicalize().unwrap())
        );
        assert_eq!(path.extension().unwrap(), "mp4");
        assert_eq!(requests.swap(0, Ordering::SeqCst), 36);
        let result = (manifest["artifactId"].clone(), fs::read(path).unwrap());
        assert_eq!(&result, reference.get_or_insert_with(|| result.clone()));
        fs::remove_file(path).unwrap();
    }
    let human = [DOWNLOAD, &["--audio-only=false", "--include-noaudio"]].concat();
    let mut child = command(dir, &human)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let first = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, "Lecture 501: 0/36 chunks");
    child.kill().await.unwrap();
    // An interrupted renderer must not strand the resumable workspace.
    let json = success(run(dir, &[human.as_slice(), &["--json"]].concat()).await);
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap()["success"],
        true
    );
    let output = run(dir, &human).await;
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Lecture 501: 36/36 chunks"), "{stderr}");
    assert!(!stderr.contains("Paging"));
    configure(false, 1, false);
    success(run(dir, &human).await);
    let unsafe_path = dir.join("Token: Intro");
    let output = run(
        dir,
        &[
            args.as_slice(),
            &["--output", unsafe_path.to_str().unwrap()],
        ]
        .concat(),
    )
    .await;
    assert!(!output.status.success());
    let stream = String::from_utf8(output.stdout).unwrap();
    assert!(stream.lines().last().unwrap().contains("job.failed"));
    assert!(!stream.contains("Token: Intro"));
}
