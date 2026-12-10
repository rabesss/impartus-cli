use chrono::Utc;
use impartus_core::artifact::{
    BuildInput, FileSpec, Manifest, ManifestLecture, ManifestSelection, Producer,
};
use impartus_core::library::Library;
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_string()).collect()
}

#[tokio::test]
async fn root_json_emits_tui_free_capabilities_and_bare_exits_2() {
    let bare = impartus_cli::run(&[]).await;
    assert_eq!(bare.exit_code, 2);
    assert!(bare.stdout.is_empty());
    assert!(bare.stderr.contains("impartus"));

    let root = impartus_cli::run(&s(&["--json"])).await;
    assert_eq!(root.exit_code, 0);
    let parsed: Value = serde_json::from_str(&root.stdout).unwrap();
    assert_eq!(parsed["success"], true);
    assert_eq!(parsed["meta"]["command"], "help");
    assert_eq!(parsed["data"]["defaultMode"], "cli");
    let cmds = parsed["data"]["commands"].as_array().unwrap();
    assert!(!cmds.iter().any(|c| c["name"] == "tui"));

    let tui = impartus_cli::run(&s(&["tui", "--json"])).await;
    assert_eq!(tui.exit_code, 2);
    let tui_err: Value = serde_json::from_str(&tui.stderr).unwrap();
    assert_eq!(tui_err["success"], false);
    assert_eq!(tui_err["meta"]["command"], "tui");
}

#[tokio::test]
async fn static_help_json_and_version_contract() {
    let ver = impartus_cli::run(&s(&["version", "--json"])).await;
    assert_eq!(ver.exit_code, 0);
    let v: Value = serde_json::from_str(&ver.stdout).unwrap();
    assert_eq!(v["data"]["name"], "impartus");
    assert_eq!(v["meta"]["command"], "version");

    let dl_help = impartus_cli::run(&s(&["download", "--help", "--json"])).await;
    assert_eq!(dl_help.exit_code, 0);
    let dh: Value = serde_json::from_str(&dl_help.stdout).unwrap();
    assert_eq!(dh["data"]["command"], "download");
    assert!(dh["data"]["flags"].as_array().unwrap().len() >= 5);

    let lib_help = impartus_cli::run(&s(&["help", "library", "verify", "--json"])).await;
    assert_eq!(lib_help.exit_code, 0);
    let lh: Value = serde_json::from_str(&lib_help.stdout).unwrap();
    assert_eq!(lh["meta"]["command"], "library.verify");
    assert_eq!(lh["data"]["command"], "library.verify");
}

#[tokio::test]
async fn library_list_show_verify_and_serve_json_contract() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("library.db");
    let mp4 = dir.path().join("lecture_1.mp4");
    fs::write(&mp4, b"\x00\x00\x00\x18ftypisom_sample_bytes").unwrap();

    let manifest = Manifest::build(BuildInput {
        lecture: ManifestLecture {
            ttid: 101,
            institute_id: 1,
            subject_id: 2,
            session_id: 3,
            seq_no: 1,
            topic: "Intro to Rust".into(),
            start_time: "2026-01-01T00:00:00Z".into(),
            duration_seconds: 1800,
            professor: "Prof".into(),
            institute: "Inst".into(),
            no_audio: false,
        },
        selection: ManifestSelection {
            views: "left".into(),
            quality: "720".into(),
            audio_only: false,
            audio_format: String::new(),
        },
        files: vec![FileSpec {
            path: mp4,
            role: "video".into(),
            view: "left".into(),
            container: "mp4".into(),
            sha256: None,
            verify_container: true,
        }],
        produced_at: Utc::now(),
        producer: Producer {
            name: "impartus-cli".into(),
            version: "0.1.0".into(),
        },
    })
    .unwrap();
    let aid = manifest.artifact_id.clone();

    {
        let mut lib = Library::open(&db).unwrap();
        lib.record_manifest(&manifest).unwrap();
    }

    let db_str = db.to_string_lossy().into_owned();

    let list = impartus_cli::run(&s(&[
        "library",
        "list",
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    assert_eq!(list.exit_code, 0);
    let lv: Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!(lv["meta"]["command"], "library.list");
    assert_eq!(lv["data"]["artifacts"][0], aid);

    let show = impartus_cli::run(&s(&[
        "library",
        "show",
        &aid,
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    assert_eq!(show.exit_code, 0);
    let sv: Value = serde_json::from_str(&show.stdout).unwrap();
    assert_eq!(sv["meta"]["command"], "library.show");
    assert_eq!(sv["data"]["artifactId"], aid);

    let verify = impartus_cli::run(&s(&[
        "library",
        "verify",
        &aid,
        "--hash",
        "--container",
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    assert_eq!(verify.exit_code, 0);
    let vv: Value = serde_json::from_str(&verify.stdout).unwrap();
    assert_eq!(vv["meta"]["command"], "library.verify");
    assert_eq!(vv["data"]["ok"], true);
    assert_eq!(
        vv["data"]["results"][0]["files"][0]["sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );

    // serve --json non-blocking contract
    let serve_ok = impartus_cli::run(&s(&["serve", "--port", "9090", "--json"])).await;
    assert_eq!(serve_ok.exit_code, 0);
    let srv: Value = serde_json::from_str(&serve_ok.stdout).unwrap();
    assert_eq!(srv["data"]["status"], "ready");
    assert_eq!(srv["data"]["port"], 9090);
    assert_eq!(srv["data"]["health"], "http://localhost:9090/api/v1/health");

    let serve_bad = impartus_cli::run(&s(&["serve", "--port", "0", "--json"])).await;
    assert_eq!(serve_bad.exit_code, 1);
}

#[cfg(feature = "server")]
#[tokio::test]
async fn optional_axum_server_serves_health_and_library_on_loopback() {
    use impartus_core::doctor::DoctorOptions;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    let dir = tempdir().unwrap();
    let db = dir.path().join("library.db");
    let _ = Library::open(&db).unwrap();

    let state = Arc::new(impartus_cli::server::ServerState {
        library_path: db.clone(),
        doctor_opts: DoctorOptions {
            config_path: dir.path().join("config.json"),
            token_path: dir.path().join("token"),
            state_dir: dir.path().join("state"),
            library_path: db,
            runtime_base: Some(dir.path().join("rt")),
            legacy_mpv_mode: true,
        },
    });
    let app = impartus_cli::server::build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let health: Value = reqwest::get(format!("http://{addr}/api/v1/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let arts: Value = reqwest::get(format!("http://{addr}/api/v1/library/artifacts"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(arts["artifacts"].as_array().unwrap().len(), 0);

    handle.abort();
}

#[tokio::test]
async fn courses_lectures_watch_download_and_play_cli_contracts() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = match path {
                    "/api/auth/signin" => r#"{"success":true,"token":"tok_cli_123"}"#.to_string(),
                    "/api/subjects" => serde_json::json!([{
                        "institute": "MIT",
                        "subjectName": "Operating Systems",
                        "sessionName": "Fall 2026",
                        "professorName": "Prof. A",
                        "department": "CS",
                        "coverpic": "",
                        "sessionId": 20,
                        "professorId": 1,
                        "departmentId": 2,
                        "instituteId": 7,
                        "subjectId": 10,
                        "videoCount": 1,
                        "flippedLecturesCount": 0
                    }])
                    .to_string(),
                    "/api/subjects/10/lectures/20" => serde_json::json!([{
                        "ttid": 501,
                        "seqNo": 1,
                        "topic": "Virtual Memory",
                        "instituteId": 7,
                        "subjectId": 10,
                        "sessionId": 20,
                        "noaudio": 0
                    }])
                    .to_string(),
                    _ => "{}".to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let db_path = dir.path().join("library.db");
    let tok_path = dir.path().join(".token");
    fs::write(
        &cfg_path,
        serde_json::json!({
            "username": "student@example.com",
            "password": "secret",
            "baseUrl": format!("http://{addr}/api"),
            "tokenCachePath": tok_path,
            "downloadLocation": dir.path().join("dl"),
            "tempDirLocation": dir.path().join("tmp")
        })
        .to_string(),
    )
    .unwrap();
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let db_s = db_path.to_string_lossy().into_owned();

    // courses authenticates via login() and returns JSON array
    let courses = impartus_cli::run(&s(&["courses", "--config-path", &cfg_s, "--json"])).await;
    assert_eq!(courses.exit_code, 0, "stderr={}", courses.stderr);
    let cv: Value = serde_json::from_str(&courses.stdout).unwrap();
    assert_eq!(cv["success"], true);
    assert_eq!(cv["data"][0]["subjectName"], "Operating Systems");

    // lectures authenticates via login() and returns JSON array
    let lectures = impartus_cli::run(&s(&[
        "lectures",
        "-s",
        "10",
        "-S",
        "20",
        "--config-path",
        &cfg_s,
        "--json",
    ]))
    .await;
    assert_eq!(lectures.exit_code, 0, "stderr={}", lectures.stderr);
    let lv: Value = serde_json::from_str(&lectures.stdout).unwrap();
    assert_eq!(lv["data"][0]["ttid"], 501);

    // watch --dry-run --once --json lists 1 new lecture
    let watch = impartus_cli::run(&s(&[
        "watch",
        "-s",
        "10",
        "-S",
        "20",
        "--dry-run",
        "--once",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
        "--json",
    ]))
    .await;
    assert_eq!(watch.exit_code, 0, "stderr={}", watch.stderr);
    let wv: Value = serde_json::from_str(&watch.stdout).unwrap();
    assert_eq!(wv["data"]["status"], "completed");
    assert_eq!(wv["data"]["cycle"]["listed"], 1);
    assert_eq!(wv["data"]["cycle"]["new"], 1);

    // Disallowed flag combinations fail fast
    let bad_dl = impartus_cli::run(&s(&[
        "download", "-s", "10", "-S", "20", "--events", "--json",
    ]))
    .await;
    assert_eq!(bad_dl.exit_code, 1);
    assert!(bad_dl.stderr.contains("cannot combine --json and --events"));

    let bad_play = impartus_cli::run(&s(&["play", "-s", "10", "-S", "20", "--json"])).await;
    assert_eq!(bad_play.exit_code, 1);
    let pv: Value = serde_json::from_str(&bad_play.stderr).unwrap();
    assert_eq!(pv["meta"]["command"], "play");
    assert_eq!(pv["success"], false);

    srv.abort();
}
