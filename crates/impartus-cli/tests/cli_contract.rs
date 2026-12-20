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

    let doctor_help = impartus_cli::run(&s(&["doctor", "--help", "--json"])).await;
    assert_eq!(doctor_help.exit_code, 0);
    let dh: Value = serde_json::from_str(&doctor_help.stdout).unwrap();
    assert_eq!(dh["data"]["command"], "doctor");
    assert!(
        dh["data"]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag == "--config-path <path>")
    );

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
    assert_eq!(lv["data"].as_array().unwrap().len(), 1);
    let record = &lv["data"][0];
    assert_eq!(record["manifest"]["artifactId"], aid);
    assert_eq!(record["files"][0]["path"], manifest.files[0].path);
    assert_eq!(record["files"][0]["present"], true);
    assert!(record["files"][0]["lastVerifiedAt"].is_string());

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
    assert_eq!(&sv["data"], record);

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
    assert_eq!(vv["data"].as_array().unwrap().len(), 1);
    assert_eq!(vv["data"][0]["artifactId"], aid);
    assert_eq!(vv["data"][0]["ok"], true);
    assert_eq!(
        vv["data"][0]["files"][0]["sha256"].as_str().unwrap().len(),
        64
    );

    // A replacement path should not erase the verification state of earlier paths.
    let replacement = dir.path().join("replacement.mp4");
    fs::rename(&manifest.files[0].path, &replacement).unwrap();
    let mut updated = manifest.clone();
    updated.files[0].path = replacement.to_str().unwrap().to_owned();
    Library::open(&db)
        .unwrap()
        .record_manifest(&updated)
        .unwrap();
    let failed = impartus_cli::run(&s(&[
        "library",
        "verify",
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    assert_eq!(failed.exit_code, 1);
    let fv: Value = serde_json::from_str(&failed.stderr).unwrap();
    assert_eq!(fv["data"][0]["ok"], false);
    assert_eq!(fv["data"][0]["files"][0]["status"], "missing");

    let list = impartus_cli::run(&s(&[
        "library",
        "list",
        "--library-path",
        &db_str,
        "--json",
    ]))
    .await;
    let lv: Value = serde_json::from_str(&list.stdout).unwrap();
    let record = &lv["data"][0];
    assert_eq!(record["manifest"]["files"].as_array().unwrap().len(), 1);
    assert_eq!(record["files"].as_array().unwrap().len(), 2);
    assert_eq!(record["files"][0]["present"], false);
    assert_eq!(
        record["files"][0]["sha256"],
        vv["data"][0]["files"][0]["sha256"]
    );
    assert_eq!(record["files"][1]["present"], true);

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
#[tokio::test(flavor = "current_thread")]
async fn library_failures_are_not_empty_results_and_slow_opens_do_not_block_health() {
    use impartus_core::doctor::DoctorOptions;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;

    let dir = tempdir().unwrap();
    let db = dir.path().join("library.db");
    fs::create_dir(&db).unwrap();

    let state = Arc::new(impartus_cli::server::ServerState {
        library_path: db.clone(),
        doctor_opts: DoctorOptions {
            config_path: dir.path().join("config.json"),
            token_path: dir.path().join("token"),
            state_dir: dir.path().join("state"),
            library_path: db.clone(),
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

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let api = format!("http://{addr}/api/v1");
    let artifacts = format!("{api}/library/artifacts");
    let assert_failure = || async {
        let response = http.get(&artifacts).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = response.json().await.unwrap();
        assert!(body.get("artifacts").is_none());
        assert_eq!(body["error"], "library unavailable");
    };
    assert_failure().await;
    fs::remove_dir(&db).unwrap();
    Library::open(&db).unwrap();
    let writer = rusqlite::Connection::open(&db).unwrap();
    for path in ["library/artifacts", "doctor"] {
        let start = Instant::now();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let request = http.get(format!("{api}/{path}")).send();
        tokio::pin!(request);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            result = &mut request => panic!("{path} completed while the writer held the lock: {result:?}"),
        }
        let health: Value = http
            .get(format!("{api}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");

        if path == "doctor" {
            // A cached WAL reader works during a write; opening a new handle would wait.
            let response = http.get(&artifacts).send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(
                response.json::<Value>().await.unwrap()["artifacts"],
                serde_json::json!([])
            );
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "blocked by {path}"
        );
        writer.execute_batch("ROLLBACK").unwrap();
        let response = request.await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        if path == "library/artifacts" {
            assert_eq!(
                response.json::<Value>().await.unwrap()["artifacts"],
                serde_json::json!([])
            );
        }
    }

    writer
        .execute_batch("ALTER TABLE artifacts RENAME TO archived_artifacts")
        .unwrap();
    assert_failure().await;
    handle.abort();
}

#[tokio::test]
async fn empty_library_json_results_are_arrays() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("library.db");
    for subcommand in ["list", "verify"] {
        let result = impartus_cli::run(&s(&[
            "library",
            subcommand,
            "--library-path",
            db.to_str().unwrap(),
            "--json",
        ]))
        .await;
        assert_eq!(result.exit_code, 0);
        let value: Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(value["data"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn json_usage_errors_only_consume_values_for_the_selected_command() {
    use impartus_cli::json_envelope::strip_global_json_flag;
    for args in [
        &["version", "--port", "--json"][..],
        &["courses", "--subject", "--json"],
        &["library", "list", "--port", "--json"],
        &["doctor", "--subject", "--json"],
        &["serve", "--port=invalid", "--json"],
    ] {
        let result = impartus_cli::run(&s(args)).await;
        assert_ne!(result.exit_code, 0);
        let error: Value = serde_json::from_str(&result.stderr).unwrap();
        assert_eq!(error["success"], false);
        assert_eq!(error["meta"]["mode"], "json");
    }
    for args in [
        &["lectures", "-s", "--json"][..],
        &["serve", "--port", "--json"],
        &["doctor", "--token-path", "--json"],
        &["library", "show", "--library-path", "--json"],
        &["library", "show", "--", "--json"],
    ] {
        assert_eq!(strip_global_json_flag(&s(args)), (s(args), false));
    }
    let result = impartus_cli::run(&s(&["version", "--port", "--help", "--json"])).await;
    let help: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(help["data"]["command"], "version");
}
