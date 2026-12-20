//! Native desktop streaming GUI for Impartus built with `anomalyco/rune` + `rune-kit`
//! directly on top of `impartus-core`.

#![forbid(unsafe_code)]

mod backend;
mod state;
mod ui;

use rune::{App, AppSpec, KeyEvent, Tx, Waker};
use std::path::PathBuf;

use crate::state::{AppState, ConnectionMode};

fn parse_gui_args(args: &[String]) -> (bool, Option<PathBuf>) {
    let mut demo = false;
    let mut config_path = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--demo" => demo = true,
            "--config" | "--config-path" => {
                if let Some(val) = args.get(i + 1) {
                    config_path = Some(PathBuf::from(val));
                    i += 1;
                }
            }
            other => {
                if let Some(val) = other.strip_prefix("--config=") {
                    config_path = Some(PathBuf::from(val));
                } else if let Some(val) = other.strip_prefix("--config-path=") {
                    config_path = Some(PathBuf::from(val));
                }
            }
        }
        i += 1;
    }
    (demo, config_path)
}

fn init_state() -> AppState {
    let (demo, config_path) = parse_gui_args(rune::extra_args());
    AppState::new(demo, config_path)
}

fn setup(s: &mut AppState, waker: Waker) {
    s.waker = Some(waker.clone());
    s.bridge.set_waker(waker);
    if s.mode == ConnectionMode::Booting {
        s.bridge.boot();
    }
}

fn poll(s: &mut AppState, elapsed_secs: f64, tx: &mut Tx) -> bool {
    s.poll(elapsed_secs, tx)
}

fn on_key(s: &mut AppState, event: &KeyEvent, _: &mut Tx) -> bool {
    s.handle_key(event)
}

const MIN_WINDOW_SIZE: (f32, f32) = (1140.0, 640.0);

fn main() {
    let spec = AppSpec {
        // The toolbar's fixed-width controls (brand, 240px search, two segmented pickers,
        // library/refresh/theme/account buttons) need ~1118px; 920px clipped the right side.
        min_size: Some(MIN_WINDOW_SIZE),
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Impartus", (1280.0, 820.0), init_state, ui::view)
    };
    App::new(spec).media_keys().run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use impartus_core::client::ImpartusClient;
    use impartus_core::config::Config;
    use impartus_core::models::{Lecture, ParsedPlaylist};
    use impartus_core::secrets::SecretString;
    use impartus_core::selection::{Quality, View};
    use impartus_core::stream::{AudioStreamMode, PlaybackStream, StreamOptions};
    use rune::{Env, Key, Mods, Runtime};

    #[test]
    fn demo_studio_renders_headless_with_search_view_and_quality_controls() {
        let mut rt = Runtime::new(
            AppState::demo_catalog(),
            ui::view,
            (1280.0, 820.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let tree = rt.accessibility_tree();
        let dump = format!("{tree:?}");
        assert!(
            dump.contains("Systems Programming"),
            "missing sidebar course"
        );
        assert!(
            dump.contains("Distributed Databases"),
            "missing second course"
        );
        assert!(
            dump.contains("Camera view"),
            "missing view segmented control"
        );
        assert!(
            dump.contains("Stream quality"),
            "missing quality segmented control"
        );

        // Verify filtering, view switching, and keyboard shortcuts on state.
        {
            let st = &mut rt.state;
            assert_eq!(st.visible_lectures().len(), 3);
            st.search_input = rune::TextEdit::new("epoll");
            assert_eq!(st.visible_lectures().len(), 1);
            assert_eq!(st.visible_lectures()[0].ttid, 9002);
            st.search_input = rune::TextEdit::new("");

            st.select_course(1);
            assert_eq!(st.visible_lectures().len(), 2);

            let key_right_view = KeyEvent {
                key: Key::Text("2".into()),
                mods: Mods::default(),
            };
            assert!(st.handle_key(&key_right_view));
            assert_eq!(st.selected_view, View::Right);

            let key_both = KeyEvent {
                key: Key::Text("3".into()),
                mods: Mods::default(),
            };
            assert!(st.handle_key(&key_both));
            assert_eq!(st.selected_view, View::Both);
        }
        rt.frame(0.0);

        // The declared minimum window size must fit the whole toolbar, including the
        // wider Live "Account" label that replaces "Sign In".
        let mut live_st = AppState::demo_catalog();
        live_st.mode = ConnectionMode::Live;
        let mut live_rt = Runtime::new(live_st, ui::view, MIN_WINDOW_SIZE, Env::new(true, 1.0));
        live_rt.frame(0.0);
        let live_dump = format!("{:?}", live_rt.accessibility_tree());
        assert!(live_dump.contains("Account"), "missing Live account label");
        let (toolbar, _) = live_rt
            .presented("top-toolbar")
            .expect("toolbar must be laid out");
        let (account, _) = live_rt
            .presented("account-btn")
            .expect("account button must be laid out");
        assert!(account[2] > 0.0, "Live account button has no width");
        assert!(
            toolbar[0] + toolbar[2] <= MIN_WINDOW_SIZE.0 + 0.5,
            "toolbar {toolbar:?} exceeds minimum window width {:?}",
            MIN_WINDOW_SIZE.0
        );
        assert!(
            account[0] + account[2] <= toolbar[0] + toolbar[2] + 0.5,
            "Live account button {account:?} is clipped by toolbar {toolbar:?} at {MIN_WINDOW_SIZE:?}"
        );
    }

    #[test]
    fn session_rows_are_independently_selectable_and_search_filters_the_drawer() {
        let mut st = AppState::demo_catalog();
        let mut earlier = st.courses[0].clone();
        earlier.session_id = 2025;
        earlier.session_name = "Fall 2025".into();
        st.courses.push(earlier);
        let mut rt = Runtime::new(st, ui::view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click("course-101-2025");
        assert_eq!(rt.state.active_course().unwrap().session_id, 2025);
        assert!(rt.state.visible_lectures().is_empty());
        rt.click("course-101-2026");
        assert_eq!(rt.state.visible_lectures().len(), 3);
        rt.click("search-input");
        rt.paste("epoll");
        rt.frame(0.0);
        assert_eq!(rt.state.filtered_courses().len(), 1);
        assert_eq!(rt.state.visible_lectures()[0].ttid, 9002);
        for _ in 0..5 {
            rt.key(KeyEvent {
                key: Key::Backspace,
                mods: Mods::default(),
            });
        }
        rt.frame(0.0);
        assert_eq!(rt.state.filtered_courses().len(), 4);
        assert_eq!(rt.state.visible_lectures().len(), 3);
    }

    #[test]
    fn auth_modal_renders_headless_when_no_credentials() {
        let mut st = AppState::new(false, None);
        st.mode = ConnectionMode::NeedsAuth;
        st.show_auth_modal = true;
        let mut rt = Runtime::new(st, ui::view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let dump = format!("{:?}", rt.accessibility_tree());
        assert!(dump.contains("Impartus email or username"));
        assert!(dump.contains("Password"));
        assert!(dump.contains("Offline Demo"));
    }

    #[test]
    fn active_loopback_hls_stream_mounts_dual_view_players_and_scrub_slider() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
        use bytes::Bytes;
        use http::{Request, Response, StatusCode};
        use http_body_util::Full;
        use hyper::body::Incoming;
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use std::sync::Arc;
        use tokio::net::TcpListener;

        let rt_io = tokio::runtime::Runtime::new().unwrap();
        let (ready, srv_handle) = rt_io.block_on(async {
            const RAW_SEGMENT: &[u8] = include_bytes!("../fixtures/minimal_h264.ts");
            assert!(
                !RAW_SEGMENT.is_empty() && RAW_SEGMENT[0] == 0x47,
                "fixture must be a valid MPEG-TS segment"
            );

            let aes_key = [0x11u8; 16];
            let mut raw_key = vec![0x01, 0x02];
            raw_key.extend(aes_key.iter().rev().copied());
            let mut enc = vec![0u8; RAW_SEGMENT.len() + 32];
            let len = cbc::Encryptor::<aes::Aes128>::new_from_slices(&aes_key, &[0u8; 16])
                .unwrap()
                .encrypt_padded_b2b_mut::<Pkcs7>(RAW_SEGMENT, &mut enc)
                .unwrap()
                .len();
            enc.truncate(len);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let rk = Arc::new(raw_key);
            let seg = Arc::new(enc);
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let rk = Arc::clone(&rk);
                    let seg = Arc::clone(&seg);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let rk = Arc::clone(&rk);
                            let seg = Arc::clone(&seg);
                            async move {
                                let resp = match req.uri().path() {
                                    "/api/user/profile" => {
                                        Response::new(Full::new(Bytes::from_static(b"{}")))
                                    }
                                    "/key" => Response::new(Full::new(Bytes::from((*rk).clone()))),
                                    "/left0.ts" | "/right0.ts" => {
                                        Response::new(Full::new(Bytes::from((*seg).clone())))
                                    }
                                    _ => {
                                        let mut r =
                                            Response::new(Full::new(Bytes::from_static(b"404")));
                                        *r.status_mut() = StatusCode::NOT_FOUND;
                                        r
                                    }
                                };
                                Ok::<_, std::convert::Infallible>(resp)
                            }
                        });
                        let _ = http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            });

            let cfg = Config {
                base_url: format!("http://{addr}/api"),
                token: SecretString::from("tok_gui".to_string()),
                username: "u".into(),
                password: SecretString::from("p".to_string()),
                ..Default::default()
            };
            let client = ImpartusClient::from_config(&cfg).unwrap();
            assert!(client.try_cached_login(&cfg).await.unwrap());

            let playlist = ParsedPlaylist {
                key_url: Some(format!("http://{addr}/key")),
                title: "Dual Cam Lecture".into(),
                first_view_urls: vec![format!("http://{addr}/left0.ts")],
                second_view_urls: vec![format!("http://{addr}/right0.ts")],
                first_durations: vec![120.0],
                second_durations: vec![120.0],
                id: 555,
                institute_id: 1,
                subject_id: 101,
                session_id: 2026,
                seq_no: 1,
                has_multiple_views: true,
            };
            let handle = PlaybackStream::start(
                &client,
                playlist,
                StreamOptions {
                    views: View::Both,
                    quality: Quality::P720,
                    audio_mode: AudioStreamMode::Passthrough,
                    prefetch_ahead: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let ready = crate::backend::ReadyStream {
                request_id: 0,
                lecture: Lecture {
                    ttid: 555,
                    seq_no: 1,
                    topic: "Dual Cam Lecture".into(),
                    ..Lecture::default()
                },
                master_url: handle.master_url.clone(),
                left_url: handle.left_url.clone(),
                right_url: handle.right_url.clone(),
                has_left: handle.has_left,
                has_right: handle.has_right,
                duration_seconds: handle.duration_seconds,
                quality: Quality::P720,
                audio_mode: handle.audio_mode,
                resume_seconds: None,
                handle,
            };
            (ready, srv)
        });

        let mut st = AppState::demo_catalog();
        st.selected_view = View::Both;
        // Entering demo already invalidates any earlier request sequence; this stream is
        // the current request for the test.
        st.stream_request_seq = ready.request_id;
        st.mount_ready_stream(ready);
        assert!(st.active_stream.as_ref().unwrap().secondary.is_some());
        assert!(!st.active_stream.as_ref().unwrap().primary.muted());
        assert!(
            st.active_stream
                .as_ref()
                .unwrap()
                .secondary
                .as_ref()
                .unwrap()
                .muted()
        );

        let mut rt = Runtime::new(st, ui::view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let dump = format!("{:?}", rt.accessibility_tree());
        assert!(dump.contains("Playback position"), "missing scrub slider");
        assert!(dump.contains("Open in mpv"), "missing mpv fallback button");

        // Switching to Left drops the secondary player while keeping active_stream mounted.
        rt.state.set_view(View::Left);
        assert!(rt.state.active_stream.as_ref().unwrap().secondary.is_none());
        rt.frame(0.0);

        drop(rt);
        srv_handle.abort();
    }
}
