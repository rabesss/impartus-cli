use chrono::Utc;
use impartus_core::artifact::{
    BuildInput, FileSpec, Manifest, ManifestLecture, ManifestSelection, Producer,
};
use impartus_core::library::Library;
use serde_json::Value;
use std::fs;

fn tempdir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_string()).collect()
}

async fn next_ndjson_line(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    pending: &mut String,
) -> String {
    loop {
        if let Some(pos) = pending.find('\n') {
            let line = pending[..pos].to_string();
            pending.drain(..=pos);
            return line;
        }
        let chunk = rx
            .recv()
            .await
            .expect("event stream closed before a terminal event");
        pending.push_str(&String::from_utf8(chunk).unwrap());
    }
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
    for flag in ["--version", "-v"] {
        let alias = impartus_cli::run(&s(&[flag, "--json"])).await;
        assert_eq!(alias.exit_code, 0, "{flag}: {}", alias.stderr);
        assert_eq!(alias.stdout, ver.stdout, "{flag}");
    }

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
async fn json_usage_errors_only_reserve_values_for_the_selected_command() {
    for args in [
        &["version", "--port", "--json"][..],
        &["doctor", "--subject", "--json"],
        &["library", "verify", "--config-path", "--json"],
        &["serve", "-S", "--json"],
        &["bogus", "--token-path", "--json"],
    ] {
        let result = impartus_cli::run(&s(args)).await;
        assert_ne!(result.exit_code, 0);
        assert!(result.stdout.is_empty());
        let error: Value = serde_json::from_str(&result.stderr).unwrap();
        assert_eq!(error["success"], false);
        assert_eq!(error["meta"]["mode"], "json");
    }

    for args in [
        &["doctor", "--token-path", "--json"][..],
        &["library", "verify", "--library-path", "--json"],
        &["lectures", "-S", "--json"],
        &["version", "--", "--json"],
    ] {
        let args = s(args);
        assert_eq!(
            impartus_cli::json_envelope::strip_global_json_flag(&args),
            (args, false)
        );
    }
}

#[test]
fn doctor_rejects_invalid_settings_instead_of_inspecting_a_fallback_cache() {
    let dir = tempdir().unwrap();
    for raw in [
        r#"{"numWorkers":99,"tokenCachePath":"custom.token"}"#,
        r#"{"numWorkers":"PRIVATE_VALUE","tokenCachePath":"custom.token"}"#,
        "{",
    ] {
        fs::write(dir.path().join("config.json"), raw).unwrap();
        for command in ["doctor", "serve"] {
            let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_impartus"));
            cli.current_dir(dir.path())
                .arg(command)
                .env_remove("IMPARTUS_NUM_WORKERS");
            cli.arg("--json");
            let output = cli.output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            let stderr = String::from_utf8(output.stderr).unwrap();
            let error: Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(error["success"], false);
            assert_eq!(error["meta"]["command"], command);
            assert!(stderr.contains("invalid config"), "{stderr}");
            assert!(!stderr.contains("PRIVATE_VALUE"));
            assert!(!stderr.contains(".token"));
        }
    }
}

#[cfg(unix)]
#[test]
fn doctor_checks_runtime_config_and_token_paths() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempdir().unwrap();
    let config = dir.path().join("config.json");
    let token = dir.path().join("custom.token");
    fs::write(&config, br#"{"tokenCachePath":"custom.token"}"#).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&token, b"fixture-token").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_impartus"))
        .current_dir(dir.path())
        .env_remove("IMPARTUS_TOKEN_CACHE")
        .args(["doctor", "--json", "--state-dir", "state"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stderr).unwrap();
    let token_check = report["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "token")
        .unwrap();
    assert_eq!(token_check["status"], "fail");
    assert!(
        token_check["detail"]
            .as_str()
            .unwrap()
            .contains("custom.token")
    );
}

// Library and watch state are Unix-only and fail closed elsewhere.
#[cfg(unix)]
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
    assert_eq!(lv["data"][0]["manifest"]["artifactId"], aid);
    assert_eq!(lv["data"][0]["files"][0]["present"], true);
    assert!(lv["data"][0]["files"][0]["lastVerifiedAt"].is_string());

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
    assert_eq!(sv["data"], lv["data"][0]);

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
    assert_eq!(vv["data"][0]["ok"], true);
    assert_eq!(
        vv["data"][0]["files"][0]["sha256"].as_str().unwrap().len(),
        64
    );

    fs::remove_file(dir.path().join("lecture_1.mp4")).unwrap();
    let missing = impartus_cli::run(&s(&[
        "library",
        "verify",
        &aid,
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    assert_eq!(missing.exit_code, 1);
    let failure: Value = serde_json::from_str(&missing.stderr).unwrap();
    assert_eq!(failure["success"], false);
    assert_eq!(failure["data"][0]["ok"], false);
    assert_eq!(failure["data"][0]["files"][0]["status"], "missing");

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
async fn optional_api_distinguishes_unavailable_storage_and_retries_initialization() {
    use impartus_core::doctor::DoctorOptions;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    let dir = tempdir().unwrap();
    let db = dir.path().join("unavailable.db");
    fs::create_dir(&db).unwrap();
    let state = Arc::new(impartus_cli::server::ServerState {
        library_path: db.clone(),
        doctor_opts: DoctorOptions {
            config_path: dir.path().join("config.json"),
            token_path: dir.path().join("token"),
            state_dir: dir.path().to_owned(),
            library_path: db.clone(),
            runtime_base: None,
            legacy_mpv_mode: true,
        },
    });
    let app = impartus_cli::server::build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://{addr}/api/v1/library/artifacts");
    let response = reqwest::get(&url).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let failure: Value = response.json().await.unwrap();
    assert_eq!(failure, serde_json::json!({"error": "library unavailable"}));

    fs::remove_dir(&db).unwrap();
    let response = reqwest::get(&url)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let empty: Value = response.json().await.unwrap();
    assert_eq!(empty, serde_json::json!({"artifacts":[]}));
    let doctor = reqwest::get(format!("http://{addr}/api/v1/doctor"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(doctor["ok"].is_boolean());
    let checks = doctor["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 7);
    for check in checks {
        assert!(check["name"].is_string() && check["detail"].is_string());
        assert!(matches!(
            check["status"].as_str(),
            Some("pass" | "warn" | "fail")
        ));
    }
    handle.abort();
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
    assert_eq!(health["service"], "impartus");
    assert_eq!(health["version"], impartus_core::VERSION);

    let arts: Value = reqwest::get(format!("http://{addr}/api/v1/library/artifacts"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(arts["artifacts"].as_array().unwrap().len(), 0);

    let client = reqwest::Client::new();
    let poisoned_host = client
        .get(format!("http://{addr}/api/v1/health"))
        .header("host", "attacker.example")
        .send()
        .await
        .unwrap();
    assert_eq!(poisoned_host.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(poisoned_host.text().await.unwrap(), "forbidden\n");

    let poisoned_origin = client
        .get(format!("http://{addr}/api/v1/health"))
        .header("origin", "http://attacker.example")
        .send()
        .await
        .unwrap();
    assert_eq!(poisoned_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let loopback_origin = client
        .get(format!("http://{addr}/api/v1/health"))
        .header("origin", format!("http://{addr}"))
        .send()
        .await
        .unwrap();
    assert_eq!(loopback_origin.status(), reqwest::StatusCode::OK);

    handle.abort();
}

// Library and watch state are Unix-only and fail closed elsewhere.
#[cfg(unix)]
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
                    },
                    {
                        "institute": "MIT",
                        "subjectName": "Ambiguous A",
                        "sessionName": "Fall 2026",
                        "professorName": "Prof. B",
                        "department": "CS",
                        "coverpic": "",
                        "sessionId": 80,
                        "professorId": 1,
                        "departmentId": 2,
                        "instituteId": 4,
                        "subjectId": 70,
                        "videoCount": 1,
                        "flippedLecturesCount": 0
                    },
                    {
                        "institute": "MIT",
                        "subjectName": "Ambiguous B",
                        "sessionName": "Fall 2026",
                        "professorName": "Prof. C",
                        "department": "CS",
                        "coverpic": "",
                        "sessionId": 80,
                        "professorId": 1,
                        "departmentId": 2,
                        "instituteId": 5,
                        "subjectId": 70,
                        "videoCount": 1,
                        "flippedLecturesCount": 0
                    }])
                    .to_string(),
                    "/api/subjects/10/lectures/20" => serde_json::json!([{
                        "ttid": 501,
                        "seqNo": 1,
                        "topic": "Virtual Memory",
                        "subjectDescription": null,
                        "instituteId": 7,
                        "subjectId": 10,
                        "sessionId": 20,
                        "noaudio": 0
                    }])
                    .to_string(),
                    "/api/subjects/30/lectures/40" => serde_json::json!([{
                        "ttid": 502,
                        "seqNo": 1,
                        "topic": "Foreign Scope",
                        "instituteId": 7,
                        "subjectId": 99,
                        "sessionId": 40,
                        "noaudio": 0
                    }])
                    .to_string(),
                    "/api/subjects/50/lectures/60" => serde_json::json!([{
                        "ttid": 503,
                        "seqNo": 1,
                        "topic": "Missing Institute",
                        "subjectId": 50,
                        "sessionId": 60,
                        "noaudio": 0
                    }])
                    .to_string(),
                    "/api/subjects/70/lectures/80" => serde_json::json!([{
                        "ttid": 504,
                        "seqNo": 1,
                        "topic": "Ambiguous Institute",
                        "subjectId": 70,
                        "sessionId": 80,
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

    // Scope fabrication is forbidden: mismatched, missing, and ambiguous
    // institute scope must fail before any download starts.
    let mismatch = impartus_cli::run(&s(&[
        "download",
        "-s",
        "30",
        "-S",
        "40",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
        "--json",
    ]))
    .await;
    assert_eq!(mismatch.exit_code, 1, "stderr={}", mismatch.stderr);
    assert!(
        mismatch
            .stderr
            .contains("subject scope mismatch for lecture 502"),
        "{}",
        mismatch.stderr
    );

    let missing = impartus_cli::run(&s(&[
        "download",
        "-s",
        "50",
        "-S",
        "60",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
        "--json",
    ]))
    .await;
    assert_eq!(missing.exit_code, 1, "stderr={}", missing.stderr);
    assert!(
        missing
            .stderr
            .contains("cannot resolve institute scope for subject=50 session=60"),
        "{}",
        missing.stderr
    );

    let ambiguous = impartus_cli::run(&s(&[
        "download",
        "-s",
        "70",
        "-S",
        "80",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
        "--json",
    ]))
    .await;
    assert_eq!(ambiguous.exit_code, 1, "stderr={}", ambiguous.stderr);
    assert!(
        ambiguous
            .stderr
            .contains("ambiguous institute scope for selected lectures"),
        "{}",
        ambiguous.stderr
    );

    srv.abort();
}

#[tokio::test]
async fn events_stream_before_completion_and_report_delivery_failures() {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, mpsc};

    struct ChannelWriter(mpsc::UnboundedSender<Vec<u8>>);
    impl std::io::Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.send(buf.to_vec()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "event sink closed")
            })?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct RejectingWriter;
    impl std::io::Write for RejectingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "sink rejected event",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let release = Arc::new(Notify::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn({
        let release = release.clone();
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let release = release.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    let route = path.split('?').next().unwrap_or(path);
                    if route == "/api/fetchvideo" {
                        release.notified().await;
                    }
                    let body = match route {
                        "/api/auth/signin" => {
                            r#"{"success":true,"token":"tok_stream_123"}"#.to_string()
                        }
                        "/api/subjects" => serde_json::json!([{
                            "institute": "MIT",
                            "subjectName": "Operating Systems",
                            "sessionName": "Fall 2026",
                            "sessionId": 20,
                            "instituteId": 7,
                            "subjectId": 10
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
        }
    });

    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let db_path = dir.path().join("library.db");
    fs::write(
        &cfg_path,
        serde_json::json!({
            "username": "student@example.com",
            "password": "secret",
            "baseUrl": format!("http://{addr}/api"),
            "tokenCachePath": dir.path().join(".token"),
            "downloadLocation": dir.path().join("dl"),
            "tempDirLocation": dir.path().join("tmp")
        })
        .to_string(),
    )
    .unwrap();
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let db_s = db_path.to_string_lossy().into_owned();
    let args = s(&[
        "download",
        "-s",
        "10",
        "-S",
        "20",
        "--events",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
    ]);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let run_args = args.clone();
    let mut run =
        tokio::spawn(
            async move { impartus_cli::run_streaming(&run_args, ChannelWriter(tx)).await },
        );
    let mut pending = String::new();
    let mut events: Vec<Value> = Vec::new();

    let first = tokio::time::timeout(
        Duration::from_secs(5),
        next_ndjson_line(&mut rx, &mut pending),
    )
    .await
    .expect("job.started must be delivered while the command is still running");
    let first: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["event"], "job.started");
    events.push(first);

    let second = tokio::time::timeout(
        Duration::from_secs(5),
        next_ndjson_line(&mut rx, &mut pending),
    )
    .await
    .expect("lecture.started must be delivered while the command is still running");
    let second: Value = serde_json::from_str(&second).unwrap();
    assert_eq!(second["event"], "lecture.started");
    events.push(second);

    let still_running = tokio::time::timeout(Duration::from_millis(50), &mut run).await;
    assert!(
        still_running.is_err(),
        "command finished before its event stream was observed live"
    );

    release.notify_one();
    let outcome = run.await.expect("streaming command task panicked");
    assert_eq!(outcome.exit_code, 1);
    assert!(outcome.stdout.is_empty(), "{}", outcome.stdout);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);

    while let Ok(chunk) = rx.try_recv() {
        pending.push_str(&String::from_utf8(chunk).unwrap());
    }
    while let Some(pos) = pending.find('\n') {
        let line = pending[..pos].to_string();
        pending.drain(..=pos);
        if !line.is_empty() {
            events.push(serde_json::from_str(&line).unwrap());
        }
    }

    let failed = events
        .iter()
        .find(|event| event["event"] == "lecture.failed")
        .expect("a failed lecture must emit a tagged lecture.failed event");
    assert!(
        !failed["artifactId"].as_str().unwrap_or("").is_empty(),
        "{failed}"
    );
    assert!(
        !failed["error"].as_str().unwrap_or("").is_empty(),
        "{failed}"
    );
    assert!(
        !failed["jobId"].as_str().unwrap_or("").is_empty(),
        "{failed}"
    );
    assert_eq!(failed["command"], "download");
    let terminal = events.last().expect("terminal event");
    assert_eq!(terminal["event"], "job.failed");
    assert_eq!(terminal["jobId"], failed["jobId"]);
    assert_eq!(terminal["command"], "download");
    assert_eq!(terminal["status"], "failed");

    let rejected = impartus_cli::run_streaming(
        &s(&[
            "watch",
            "-s",
            "10",
            "-S",
            "20",
            "--dry-run",
            "--once",
            "--events",
            "--config-path",
            &cfg_s,
            "--library-path",
            &db_s,
        ]),
        RejectingWriter,
    )
    .await;
    assert_eq!(rejected.exit_code, 1);
    assert!(rejected.stdout.is_empty());
    assert!(
        rejected.stderr.contains("failed to deliver watch event"),
        "{}",
        rejected.stderr
    );

    #[cfg(unix)]
    {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_impartus"))
            .args([
                "watch",
                "-s",
                "10",
                "-S",
                "20",
                "--events",
                "--config-path",
                &cfg_s,
                "--library-path",
                &db_s,
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            let started: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(started["event"], "job.started");
            assert!(
                std::process::Command::new("kill")
                    .args(["-INT", &child.id().unwrap().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            let mut terminal = started;
            while let Some(line) = lines.next_line().await.unwrap() {
                terminal = serde_json::from_str(&line).unwrap();
            }
            assert_eq!(terminal["event"], "job.canceled");
            assert_eq!(child.wait().await.unwrap().code(), Some(130));
        })
        .await
        .expect("watch must stop promptly on SIGINT");
    }

    srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn reuse_verified_checks_digests_and_emits_the_reuse_pair() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body = match path.as_str() {
                    "/api/auth/signin" => r#"{"success":true,"token":"tok_cli_123"}"#.to_string(),
                    "/api/subjects" => serde_json::json!([{
                        "institute": "MIT", "subjectName": "OS", "sessionName": "Fall",
                        "professorName": "A", "department": "CS", "coverpic": "",
                        "sessionId": 20, "professorId": 1, "departmentId": 2,
                        "instituteId": 7, "subjectId": 10, "videoCount": 1,
                        "flippedLecturesCount": 0
                    }])
                    .to_string(),
                    "/api/subjects/10/lectures/20" => serde_json::json!([{
                        "ttid": 501, "seqNo": 1, "topic": "Virtual Memory",
                        "instituteId": 7, "subjectId": 10, "sessionId": 20, "noaudio": 0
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
    fs::write(
        &cfg_path,
        serde_json::json!({
            "username": "student@example.com",
            "password": "secret",
            "baseUrl": format!("http://{addr}/api"),
            "tokenCachePath": dir.path().join(".token"),
            "downloadLocation": dir.path().join("dl"),
            "tempDirLocation": dir.path().join("tmp"),
            "views": "left"
        })
        .to_string(),
    )
    .unwrap();
    let mp4 = dir.path().join("lecture.mp4");
    fs::write(&mp4, b"\x00\x00\x00\x18ftypisom_original_bytes").unwrap();
    let manifest = Manifest::build(BuildInput {
        lecture: ManifestLecture {
            ttid: 501,
            institute_id: 7,
            subject_id: 10,
            session_id: 20,
            seq_no: 1,
            topic: "Virtual Memory".into(),
            start_time: String::new(),
            duration_seconds: 0,
            professor: String::new(),
            institute: String::new(),
            no_audio: false,
        },
        selection: ManifestSelection {
            views: "left".into(),
            quality: "720".into(),
            audio_only: false,
            audio_format: String::new(),
        },
        files: vec![FileSpec {
            path: mp4.clone(),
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
    Library::open(&db_path)
        .unwrap()
        .record_manifest(&manifest)
        .unwrap();

    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let db_s = db_path.to_string_lossy().into_owned();
    let args = s(&[
        "download",
        "-s",
        "10",
        "-S",
        "20",
        "--reuse-verified",
        "--events",
        "--config-path",
        &cfg_s,
        "--library-path",
        &db_s,
    ]);
    let events = |stdout: &str| -> Vec<Value> {
        stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };

    let reused = impartus_cli::run(&args).await;
    assert_eq!(reused.exit_code, 0, "stderr={}", reused.stderr);
    let names: Vec<String> = events(&reused.stdout)
        .iter()
        .map(|e| e["event"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        names,
        [
            "job.started",
            "lecture.started",
            "lecture.completed",
            "job.completed"
        ]
    );
    let completed = &events(&reused.stdout)[2];
    assert_eq!(completed["details"]["stage"], "artifact_reused");
    assert_eq!(completed["artifactId"], manifest.artifact_id);

    // Same size and container signature, different bytes: only a digest
    // check tells them apart, so the lecture must not be reused.
    fs::write(&mp4, b"\x00\x00\x00\x18ftypisom_tampered_bytes").unwrap();
    let tampered = impartus_cli::run(&args).await;
    assert_eq!(tampered.exit_code, 1, "stdout={}", tampered.stdout);
    assert!(
        events(&tampered.stdout)
            .iter()
            .all(|e| e["details"]["stage"] != "artifact_reused"),
        "{}",
        tampered.stdout
    );

    srv.abort();
}
