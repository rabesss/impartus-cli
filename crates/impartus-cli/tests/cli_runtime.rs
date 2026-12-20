use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_impartus"));
    cmd.kill_on_drop(true)
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir)
        .env("TOKIO_WORKER_THREADS", "1");
    cmd
}

fn write_private(path: &Path, data: &str) {
    fs::write(path, data).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn config(dir: &Path, url: &str) {
    write_private(
        &dir.join("config.json"),
        &json!({
            "username": "student",
            "password": "stub-password",
            "baseUrl": url,
            "tokenCachePath": "custom.cache"
        })
        .to_string(),
    );
}

#[tokio::test]
async fn listings_authenticate_before_requesting_metadata_and_stop_on_rejection() {
    for (args, endpoint, field) in [
        (&["courses"][..], "/api/subjects", "subjectName"),
        (
            &["lectures", "-s", "17", "-S", "8"],
            "/api/subjects/17/lectures/8",
            "topic",
        ),
    ] {
        for reject in [false, true] {
            let dir = tempdir().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            config(
                dir.path(),
                &format!("http://{}/api", listener.local_addr().unwrap()),
            );
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = requests.clone();
            let app = Router::new().fallback(
                move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                    let seen = seen.clone();
                    async move {
                        seen.lock()
                            .unwrap()
                            .push((method.clone(), uri.path().to_owned()));
                        if method == Method::POST && uri.path() == "/api/auth/signin" {
                            let submitted: Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(
                                submitted,
                                json!({"username": "student", "password": "stub-password"})
                            );
                            if reject {
                                return (StatusCode::UNAUTHORIZED, Json(json!({})));
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({"token": "stub-session", "success": true})),
                            );
                        }
                        if method == Method::GET
                            && uri.path() == endpoint
                            && headers
                                .get("authorization")
                                .is_some_and(|v| v == "Bearer stub-session")
                        {
                            return (
                                StatusCode::OK,
                                Json(json!([{(field): "Introductory seminar"}])),
                            );
                        }
                        (StatusCode::BAD_REQUEST, Json(json!({})))
                    }
                },
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let output = timeout(
                Duration::from_secs(10),
                cli(dir.path()).args(args).arg("--json").output(),
            )
            .await
            .unwrap()
            .unwrap();
            server.abort();
            let mut expected = vec![(Method::POST, "/api/auth/signin".to_owned())];
            assert_eq!(output.status.success(), !reject);
            if reject {
                let error: Value = serde_json::from_slice(&output.stderr).unwrap();
                assert!(output.stdout.is_empty());
                assert_eq!(error["success"], false);
                assert_eq!(error["meta"]["command"], args[0]);
                assert!(error["error"]["message"].as_str().unwrap().contains("401"));
                assert!(!dir.path().join("custom.cache").exists());
            } else {
                expected.push((Method::GET, endpoint.to_owned()));
                let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(output.stderr.is_empty());
                assert_eq!(payload["data"][0][field], "Introductory seminar");
                assert!(dir.path().join("custom.cache").is_file());
            }
            assert_eq!(*requests.lock().unwrap(), expected);
            for stream in [output.stdout, output.stderr] {
                assert!(!String::from_utf8_lossy(&stream).contains("stub-"));
            }
        }
    }
}

fn assert_paths(report: &Value, config_path: &str, token_path: &str) {
    let checks = report["checks"].as_array().unwrap();
    for (name, expected) in [("config", config_path), ("token", token_path)] {
        let check = checks.iter().find(|check| check["name"] == name).unwrap();
        assert_eq!(check["status"], "pass", "{check}");
        assert_eq!(check["detail"], expected);
    }
}

#[tokio::test]
async fn doctor_uses_runtime_config_and_cache_with_flag_then_env_precedence() {
    let dir = tempdir().unwrap();
    config(dir.path(), "https://example.invalid");
    write_private(
        &dir.path().join("alternative.json"),
        &json!({
            "username": "student", "password": "stub-password",
            "baseUrl": "https://example.invalid", "tokenCachePath": "alternative.cache"
        })
        .to_string(),
    );
    for (config, env, flag, expected) in [
        (None, None, None, "custom.cache"),
        (Some("alternative.json"), None, None, "alternative.cache"),
        (None, Some("env.cache"), None, "env.cache"),
        (None, Some("env.cache"), Some("flag.cache"), "flag.cache"),
        (None, Some(""), None, ".token"),
    ] {
        write_private(&dir.path().join(expected), "stub-session");
        let mut cmd = cli(dir.path());
        cmd.args(["doctor", "--legacy-mpv-mode", "--json"]);
        if let Some(path) = config {
            cmd.args(["--config-path", path]);
        }
        if let Some(path) = env {
            cmd.env("IMPARTUS_TOKEN_CACHE", path);
        }
        if let Some(path) = flag {
            cmd.args(["--token-path", path]);
        }
        let output = cmd.output().await.unwrap();
        let bytes = if output.status.success() {
            output.stdout
        } else {
            output.stderr
        };
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_paths(
            &envelope["data"],
            config.unwrap_or("./config.json"),
            expected,
        );
    }
}

#[cfg(feature = "server")]
#[tokio::test]
async fn live_serve_uses_the_same_project_config_and_custom_cache_as_doctor() {
    let dir = tempdir().unwrap();
    config(dir.path(), "https://example.invalid");
    write_private(&dir.path().join("custom.cache"), "stub-session");
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let mut child = cli(dir.path())
        .args(["serve", "--port", &addr.port().to_string()])
        .spawn()
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let report: Value = timeout(Duration::from_secs(10), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "server exited during startup"
            );
            if let Ok(response) = client
                .get(format!("http://{addr}/api/v1/doctor"))
                .send()
                .await
            {
                break response.error_for_status().unwrap().json().await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    child.kill().await.unwrap();
    assert_paths(&report, "./config.json", "custom.cache");
}

#[tokio::test]
async fn invalid_config_does_not_fall_back_to_an_unrelated_cache() {
    let dir = tempdir().unwrap();
    write_private(
        &dir.path().join("config.json"),
        r#"{"numWorkers":"invalid","tokenCachePath":"other.cache"}"#,
    );
    write_private(&dir.path().join(".token"), "stub-session");
    let output = cli(dir.path())
        .args(["doctor", "--legacy-mpv-mode", "--json"])
        .output()
        .await
        .unwrap();
    let envelope: Value = serde_json::from_slice(&output.stderr).unwrap();
    let checks = envelope["data"]["checks"].as_array().unwrap();
    let cache = checks
        .iter()
        .find(|check| check["name"] == "token")
        .unwrap();
    assert_eq!(cache["status"], "fail");
    assert_ne!(cache["detail"], ".token");
}
