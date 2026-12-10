//! Application state, streaming session control, dual-view synchronization, and keyboard handling.

#![forbid(unsafe_code)]

use impartus_core::artifact::Manifest;
use impartus_core::client::ImpartusClient;
use impartus_core::config::Config;
use impartus_core::models::{Course, Lecture};
use impartus_core::selection::{Quality, View};
use impartus_core::stream::{AudioStreamMode, PlaybackStream, StreamProgressEntry};
use rune::{Key, KeyEvent, MediaKey, MediaSource, Player, PlayerState, TextEdit, Tx, Waker};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use crate::backend::{BackendBridge, BackendEvent, ReadyStream, index_manifests_by_ttid};

pub const PLAYBACK_RATES: &[f32] = &[0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    Booting,
    NeedsAuth,
    Authenticating,
    Live,
    Demo,
}

#[derive(Debug, Clone)]
pub struct DownloadStatus {
    pub ttid: i64,
    pub topic: String,
    pub completed: usize,
    pub total: usize,
    pub stage: String,
}

/// Live streaming session bound to an active loopback `PlaybackStream` and Rune `Player`(s).
pub struct ActiveStream {
    pub lecture: Lecture,
    pub master_url: String,
    pub left_url: Option<String>,
    pub right_url: Option<String>,
    pub has_left: bool,
    pub has_right: bool,
    pub duration_hint: f64,
    pub quality: Quality,
    pub audio_mode: AudioStreamMode,
    pub primary: Player,
    pub secondary: Option<Player>,
    pub pending_resume: Option<f64>,
    pub last_saved_pos: f64,
    pub last_saved_wall: f64,
    pub completed_saved: bool,
    pub stream_handle: Option<PlaybackStream>,
}

impl ActiveStream {
    pub fn duration(&self) -> f64 {
        self.primary
            .duration()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(self.duration_hint)
    }

    pub fn current_time(&self) -> f64 {
        let t = self.primary.time();
        if t.is_finite() && t >= 0.0 { t } else { 0.0 }
    }
}

pub struct AppState {
    pub bridge: BackendBridge,
    pub rx: mpsc::Receiver<BackendEvent>,
    pub waker: Option<Waker>,

    pub mode: ConnectionMode,
    pub config: Option<Config>,
    pub client: Option<ImpartusClient>,
    pub config_path: Option<PathBuf>,

    pub dark_override: Option<bool>,

    pub show_auth_modal: bool,
    pub base_url_input: TextEdit,
    pub username_input: TextEdit,
    pub password_input: TextEdit,
    pub remember_config: bool,
    pub auth_error: Option<String>,

    pub courses: Vec<Course>,
    pub lectures_by_subject: HashMap<i64, Vec<Lecture>>,
    pub selected_course: usize,
    pub search_input: TextEdit,
    pub library_only: bool,
    pub loading_lectures_for: Option<i64>,

    pub library_manifests: Vec<Manifest>,
    pub manifests_by_ttid: HashMap<i64, Vec<Manifest>>,
    pub progress_by_ttid: BTreeMap<i64, StreamProgressEntry>,

    pub selected_view: View,
    pub selected_quality: Quality,
    pub muted: bool,
    pub volume: f32,
    pub rate_index: usize,
    pub scrub_target: Option<f64>,
    pub stream_request_seq: u64,
    pub loading_stream_topic: Option<String>,
    pub active_stream: Option<ActiveStream>,

    pub active_download: Option<DownloadStatus>,
    pub status_banner: Option<String>,
    pub error_banner: Option<String>,

    pub last_poll_time: f64,
    pub last_poll_seeking: bool,
    pub last_poll_playing: bool,
}

impl AppState {
    pub fn new(demo_mode: bool, config_override: Option<PathBuf>) -> Self {
        let (bridge, rx) = BackendBridge::new(config_override);
        let mut s = Self {
            bridge,
            rx,
            waker: None,
            mode: if demo_mode {
                ConnectionMode::Demo
            } else {
                ConnectionMode::Booting
            },
            config: None,
            client: None,
            config_path: None,
            dark_override: None,
            show_auth_modal: false,
            base_url_input: TextEdit::new("https://a.impartus.com/api"),
            username_input: TextEdit::new(""),
            password_input: TextEdit::new(""),
            remember_config: true,
            auth_error: None,
            courses: Vec::new(),
            lectures_by_subject: HashMap::new(),
            selected_course: 0,
            search_input: TextEdit::new(""),
            library_only: false,
            loading_lectures_for: None,
            library_manifests: Vec::new(),
            manifests_by_ttid: HashMap::new(),
            progress_by_ttid: BTreeMap::new(),
            selected_view: View::Left,
            selected_quality: Quality::P720,
            muted: false,
            volume: 0.9,
            rate_index: 1,
            scrub_target: None,
            stream_request_seq: 0,
            loading_stream_topic: None,
            active_stream: None,
            active_download: None,
            status_banner: None,
            error_banner: None,
            last_poll_time: -1.0,
            last_poll_seeking: false,
            last_poll_playing: false,
        };
        if demo_mode {
            s.enter_demo_mode();
        }
        s
    }

    #[cfg(test)]
    pub fn demo_catalog() -> Self {
        Self::new(true, None)
    }

    pub fn enter_demo_mode(&mut self) {
        self.mode = ConnectionMode::Demo;
        self.show_auth_modal = false;
        self.auth_error = None;
        self.error_banner = None;
        self.status_banner =
            Some("Demo mode — click Sign In to stream live Impartus lectures".into());

        self.courses = vec![
            Course {
                institute: "Demo University".into(),
                subject_name: "Systems Programming".into(),
                session_name: "Fall 2026".into(),
                professor_name: "Dr. Rao".into(),
                department: "CSE".into(),
                cover_pic: String::new(),
                session_id: 2026,
                professor_id: 1,
                department_id: 10,
                institute_id: 1,
                subject_id: 101,
                video_count: 3,
                flipped_lectures_count: 0,
            },
            Course {
                institute: "Demo University".into(),
                subject_name: "Distributed Databases".into(),
                session_name: "Fall 2026".into(),
                professor_name: "Prof. Nair".into(),
                department: "CSE".into(),
                cover_pic: String::new(),
                session_id: 2026,
                professor_id: 2,
                department_id: 10,
                institute_id: 1,
                subject_id: 202,
                video_count: 2,
                flipped_lectures_count: 0,
            },
            Course {
                institute: "Demo University".into(),
                subject_name: "Computer Networks".into(),
                session_name: "Fall 2026".into(),
                professor_name: "Dr. Iyer".into(),
                department: "ECE".into(),
                cover_pic: String::new(),
                session_id: 2026,
                professor_id: 3,
                department_id: 11,
                institute_id: 1,
                subject_id: 303,
                video_count: 1,
                flipped_lectures_count: 0,
            },
        ];

        self.lectures_by_subject.clear();
        self.lectures_by_subject.insert(
            101,
            vec![
                Lecture {
                    ttid: 9003,
                    seq_no: 3,
                    topic: "Lock-Free Ring Buffers & Memory Ordering".into(),
                    start_time: "2026-08-07 09:00:00".into(),
                    actual_duration: 3120,
                    professor_name: "Dr. Rao".into(),
                    subject_id: 101,
                    session_id: 2026,
                    institute_id: 1,
                    ..Lecture::default()
                },
                Lecture {
                    ttid: 9002,
                    seq_no: 2,
                    topic: "Async I/O, epoll & io_uring".into(),
                    start_time: "2026-08-05 09:00:00".into(),
                    actual_duration: 2940,
                    professor_name: "Dr. Rao".into(),
                    subject_id: 101,
                    session_id: 2026,
                    institute_id: 1,
                    ..Lecture::default()
                },
                Lecture {
                    ttid: 9001,
                    seq_no: 1,
                    topic: "Memory Safety, Lifetimes & Zero-Copy Buffers".into(),
                    start_time: "2026-08-03 09:00:00".into(),
                    actual_duration: 2880,
                    professor_name: "Dr. Rao".into(),
                    subject_id: 101,
                    session_id: 2026,
                    institute_id: 1,
                    ..Lecture::default()
                },
            ],
        );
        self.lectures_by_subject.insert(
            202,
            vec![
                Lecture {
                    ttid: 9102,
                    seq_no: 2,
                    topic: "Raft Consensus & Log Compaction".into(),
                    start_time: "2026-08-06 11:00:00".into(),
                    actual_duration: 3300,
                    professor_name: "Prof. Nair".into(),
                    subject_id: 202,
                    session_id: 2026,
                    institute_id: 1,
                    ..Lecture::default()
                },
                Lecture {
                    ttid: 9101,
                    seq_no: 1,
                    topic: "Write-Ahead Logging & ARIES Crash Recovery".into(),
                    start_time: "2026-08-04 11:00:00".into(),
                    actual_duration: 3000,
                    professor_name: "Prof. Nair".into(),
                    subject_id: 202,
                    session_id: 2026,
                    institute_id: 1,
                    no_audio: 1,
                    ..Lecture::default()
                },
            ],
        );
        self.lectures_by_subject.insert(
            303,
            vec![Lecture {
                ttid: 9201,
                seq_no: 1,
                topic: "QUIC Transport & HTTP/3 Framing".into(),
                start_time: "2026-08-04 14:00:00".into(),
                actual_duration: 2700,
                professor_name: "Dr. Iyer".into(),
                subject_id: 303,
                session_id: 2026,
                institute_id: 1,
                ..Lecture::default()
            }],
        );
        self.selected_course = 0;
    }

    pub fn playback_rate(&self) -> f32 {
        PLAYBACK_RATES.get(self.rate_index).copied().unwrap_or(1.0)
    }

    pub fn is_dark(&self, system_dark: bool) -> bool {
        self.dark_override.unwrap_or(system_dark)
    }

    pub fn toggle_theme(&mut self, system_dark: bool) {
        self.dark_override = Some(!self.is_dark(system_dark));
    }

    pub fn filtered_courses(&self) -> Vec<(usize, &Course)> {
        let q = self.search_input.text.trim().to_ascii_lowercase();
        self.courses
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                if q.is_empty() {
                    return true;
                }
                if c.subject_name.to_ascii_lowercase().contains(&q)
                    || c.professor_name.to_ascii_lowercase().contains(&q)
                    || c.session_name.to_ascii_lowercase().contains(&q)
                {
                    return true;
                }
                self.lectures_by_subject
                    .get(&c.subject_id)
                    .map(|lecs| {
                        lecs.iter()
                            .any(|l| l.topic.to_ascii_lowercase().contains(&q))
                    })
                    .unwrap_or(false)
            })
            .collect()
    }

    pub fn active_course(&self) -> Option<&Course> {
        self.courses.get(self.selected_course)
    }

    pub fn visible_lectures(&self) -> Vec<&Lecture> {
        let Some(course) = self.active_course() else {
            return Vec::new();
        };
        let Some(all) = self.lectures_by_subject.get(&course.subject_id) else {
            return Vec::new();
        };
        let q = self.search_input.text.trim().to_ascii_lowercase();
        let course_matches = !q.is_empty()
            && (course.subject_name.to_ascii_lowercase().contains(&q)
                || course.professor_name.to_ascii_lowercase().contains(&q));
        all.iter()
            .filter(|l| {
                if self.library_only && !self.manifests_by_ttid.contains_key(&l.ttid) {
                    return false;
                }
                if q.is_empty() || course_matches {
                    return true;
                }
                l.topic.to_ascii_lowercase().contains(&q)
                    || l.professor_name.to_ascii_lowercase().contains(&q)
                    || format!("#{}", l.seq_no).contains(&q)
            })
            .collect()
    }

    pub fn select_course(&mut self, index: usize) {
        if index >= self.courses.len() {
            return;
        }
        self.selected_course = index;
        let course = self.courses[index].clone();
        if self.mode == ConnectionMode::Live
            && !self.lectures_by_subject.contains_key(&course.subject_id)
            && let Some(client) = self.client.clone()
        {
            self.loading_lectures_for = Some(course.subject_id);
            self.bridge
                .fetch_lectures(client, course.subject_id, course.session_id);
        }
    }

    pub fn refresh_catalog(&mut self) {
        if let (Some(client), Some(cfg)) = (self.client.clone(), self.config.clone()) {
            self.status_banner = Some("Refreshing courses…".into());
            self.lectures_by_subject.clear();
            self.bridge.refresh_courses(client, cfg);
        }
    }

    pub fn submit_sign_in(&mut self) {
        let user = self.username_input.text.trim().to_string();
        let pass = self.password_input.text.clone();
        if user.is_empty() || pass.trim().is_empty() {
            self.auth_error = Some("Enter both email/username and password".into());
            return;
        }
        self.mode = ConnectionMode::Authenticating;
        self.auth_error = None;
        self.error_banner = None;
        self.bridge.sign_in(
            self.base_url_input.text.clone(),
            user,
            pass,
            self.remember_config,
        );
    }

    pub fn start_lecture(&mut self, lecture: Lecture) {
        self.save_active_progress(false);
        self.error_banner = None;
        self.scrub_target = None;

        if let Some(local_path) = self.find_local_file_for_lecture(lecture.ttid, self.selected_view)
        {
            self.mount_local_file(lecture, local_path);
            return;
        }

        if self.mode != ConnectionMode::Live {
            self.status_banner = Some(format!(
                "Demo lecture #{} selected — sign in to stream live HLS from Impartus",
                lecture.seq_no
            ));
            return;
        }
        let Some(client) = self.client.clone() else {
            self.show_auth_modal = true;
            return;
        };

        self.stream_request_seq = self.stream_request_seq.wrapping_add(1);
        let req_id = self.stream_request_seq;
        let resume = self
            .progress_by_ttid
            .get(&lecture.ttid)
            .filter(|p| !p.completed && p.position_seconds > 5.0)
            .map(|p| p.position_seconds);
        self.loading_stream_topic = Some(format!("Lec {:03}: {}", lecture.seq_no, lecture.topic));
        self.status_banner = Some(format!(
            "Starting {}p stream for Lec {:03}…",
            self.selected_quality.as_str(),
            lecture.seq_no
        ));
        self.bridge.start_stream(
            req_id,
            client,
            lecture,
            self.selected_view,
            self.selected_quality,
            resume,
        );
    }

    fn find_local_file_for_lecture(&self, ttid: i64, view: View) -> Option<PathBuf> {
        let manifests = self.manifests_by_ttid.get(&ttid)?;
        let preferred_view = view.as_str();
        for m in manifests {
            if let Some(f) = m.files.iter().find(|f| f.view == preferred_view) {
                let p = PathBuf::from(&f.path);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        for m in manifests {
            if let Some(f) = m.files.first() {
                let p = PathBuf::from(&f.path);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }

    fn mount_local_file(&mut self, lecture: Lecture, path: PathBuf) {
        self.teardown_active_stream();
        let player = Player::file(path.clone());
        self.configure_player(&player, self.muted, self.volume, self.playback_rate());
        player.play();
        let resume = self
            .progress_by_ttid
            .get(&lecture.ttid)
            .filter(|p| !p.completed && p.position_seconds > 5.0)
            .map(|p| p.position_seconds);
        self.loading_stream_topic = None;
        self.status_banner = Some(format!(
            "Playing local library file: {}",
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        self.active_stream = Some(ActiveStream {
            duration_hint: lecture.actual_duration as f64,
            lecture,
            master_url: path.to_string_lossy().into_owned(),
            left_url: None,
            right_url: None,
            has_left: true,
            has_right: false,
            quality: self.selected_quality,
            audio_mode: AudioStreamMode::Passthrough,
            primary: player,
            secondary: None,
            pending_resume: resume,
            last_saved_pos: 0.0,
            last_saved_wall: 0.0,
            completed_saved: false,
            stream_handle: None,
        });
    }

    pub fn mount_ready_stream(&mut self, ready: ReadyStream) {
        if ready.request_id != self.stream_request_seq {
            self.bridge.shutdown_stream(ready.handle);
            return;
        }
        self.teardown_active_stream();
        let (primary, secondary) = self.build_players_for_view(
            self.selected_view,
            &ready.master_url,
            ready.left_url.as_deref(),
            ready.right_url.as_deref(),
            ready.has_left,
            ready.has_right,
        );
        primary.play();
        if let Some(sec) = &secondary {
            sec.play();
        }
        let audio_note = match ready.audio_mode {
            AudioStreamMode::TranscodeMp3 => " · MP3 audio compat",
            _ => "",
        };
        self.loading_stream_topic = None;
        self.status_banner = Some(format!(
            "Streaming Lec {:03} ({}p · {}{audio_note})",
            ready.lecture.seq_no,
            ready.quality.as_str(),
            self.selected_view.as_str()
        ));
        self.active_stream = Some(ActiveStream {
            lecture: ready.lecture,
            master_url: ready.master_url,
            left_url: ready.left_url,
            right_url: ready.right_url,
            has_left: ready.has_left,
            has_right: ready.has_right,
            duration_hint: ready.duration_seconds,
            quality: ready.quality,
            audio_mode: ready.audio_mode,
            primary,
            secondary,
            pending_resume: ready.resume_seconds,
            last_saved_pos: 0.0,
            last_saved_wall: 0.0,
            completed_saved: false,
            stream_handle: Some(ready.handle),
        });
    }

    fn build_players_for_view(
        &self,
        view: View,
        master_url: &str,
        left_url: Option<&str>,
        right_url: Option<&str>,
        has_left: bool,
        has_right: bool,
    ) -> (Player, Option<Player>) {
        let make = |url: &str, muted: bool, vol: f32| {
            let p = Player::new(MediaSource::Url(url.to_string()));
            self.configure_player(&p, muted, vol, self.playback_rate());
            p
        };
        match view {
            View::Left => {
                let url = left_url.unwrap_or(master_url);
                (make(url, self.muted, self.volume), None)
            }
            View::Right => {
                let url = right_url.or(left_url).unwrap_or(master_url);
                (make(url, self.muted, self.volume), None)
            }
            View::Both if has_left && has_right => {
                let l_url = left_url.unwrap_or(master_url);
                let r_url = right_url.unwrap_or(master_url);
                let left = make(l_url, self.muted, self.volume);
                let right = make(r_url, true, 0.0);
                (left, Some(right))
            }
            View::Both => {
                let url = left_url.or(right_url).unwrap_or(master_url);
                (make(url, self.muted, self.volume), None)
            }
        }
    }

    fn configure_player(&self, player: &Player, muted: bool, volume: f32, rate: f32) {
        if let Some(waker) = &self.waker {
            player.set_waker(waker.clone());
        }
        // Explicitly set mute + volume after init so Linux GStreamer playbin3 starts audible.
        player.set_muted(muted);
        player.set_volume(volume.clamp(0.0, 1.0));
        player.set_rate(rate);
    }

    pub fn set_view(&mut self, view: View) {
        if self.selected_view == view {
            return;
        }
        self.selected_view = view;
        let Some((pos, was_playing, master_url, left_url, right_url, has_left, has_right)) =
            self.active_stream.as_ref().and_then(|active| {
                active.stream_handle.as_ref()?;
                Some((
                    active.current_time(),
                    active.primary.is_playing(),
                    active.master_url.clone(),
                    active.left_url.clone(),
                    active.right_url.clone(),
                    active.has_left,
                    active.has_right,
                ))
            })
        else {
            return;
        };

        let (primary, secondary) = self.build_players_for_view(
            view,
            &master_url,
            left_url.as_deref(),
            right_url.as_deref(),
            has_left,
            has_right,
        );
        if was_playing {
            primary.play();
            if let Some(sec) = &secondary {
                sec.play();
            }
        }
        if let Some(active) = self.active_stream.as_mut() {
            active.primary = primary;
            active.secondary = secondary;
            active.pending_resume = (pos > 1.0).then_some(pos);
        }
        self.status_banner = Some(format!("Switched view to {}", view.as_str()));
    }

    pub fn set_quality(&mut self, quality: Quality) {
        if self.selected_quality == quality {
            return;
        }
        self.selected_quality = quality;
        if let Some(active) = &self.active_stream
            && active.stream_handle.is_some()
        {
            let lec = active.lecture.clone();
            let pos = active.current_time();
            if let Some(client) = self.client.clone() {
                self.stream_request_seq = self.stream_request_seq.wrapping_add(1);
                let req_id = self.stream_request_seq;
                self.loading_stream_topic = Some(format!("Switching to {}p…", quality.as_str()));
                self.bridge.start_stream(
                    req_id,
                    client,
                    lec,
                    self.selected_view,
                    quality,
                    (pos > 1.0).then_some(pos),
                );
            }
        }
    }

    pub fn toggle_play_pause(&mut self) {
        let Some(active) = self.active_stream.as_mut() else {
            return;
        };
        if active.primary.is_playing() {
            active.primary.pause();
            if let Some(sec) = &active.secondary {
                sec.pause();
            }
            self.save_active_progress(false);
        } else {
            active.primary.play();
            if let Some(sec) = &active.secondary {
                sec.seek(active.current_time());
                sec.play();
            }
        }
    }

    pub fn seek_to(&mut self, target_seconds: f64, fast: bool) {
        let Some(active) = self.active_stream.as_mut() else {
            return;
        };
        let dur = active.duration();
        let clamped = if dur > 0.0 {
            target_seconds.clamp(0.0, dur)
        } else {
            target_seconds.max(0.0)
        };
        if fast {
            self.scrub_target = Some(clamped);
            active.primary.seek_fast(clamped);
            if let Some(sec) = &active.secondary {
                sec.seek_fast(clamped);
            }
        } else {
            self.scrub_target = None;
            active.primary.seek(clamped);
            if let Some(sec) = &active.secondary {
                sec.seek(clamped);
            }
        }
    }

    pub fn seek_relative(&mut self, delta: f64) {
        let current = self
            .active_stream
            .as_ref()
            .map(ActiveStream::current_time)
            .unwrap_or(0.0);
        self.seek_to(current + delta, false);
    }

    pub fn step_frame(&mut self, delta: i32) {
        if let Some(active) = &self.active_stream {
            active.primary.step(delta);
            if let Some(sec) = &active.secondary {
                sec.step(delta);
            }
        }
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(active) = &self.active_stream {
            active.primary.set_muted(self.muted);
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if self.volume > 0.0 && self.muted {
            self.muted = false;
        }
        if let Some(active) = &self.active_stream {
            active.primary.set_muted(self.muted);
            active.primary.set_volume(self.volume);
        }
    }

    pub fn cycle_rate(&mut self) {
        self.rate_index = (self.rate_index + 1) % PLAYBACK_RATES.len();
        let rate = self.playback_rate();
        if let Some(active) = &self.active_stream {
            active.primary.set_rate(rate);
            if let Some(sec) = &active.secondary {
                sec.set_rate(rate);
            }
        }
    }

    pub fn open_active_in_mpv(&mut self) {
        let Some(active) = &self.active_stream else {
            return;
        };
        let url = active.master_url.clone();
        let pos = active.current_time();
        active.primary.pause();
        if let Some(sec) = &active.secondary {
            sec.pause();
        }
        self.bridge.launch_external_mpv(url, pos);
    }

    pub fn start_download(&mut self, lecture: Lecture) {
        if self.active_download.is_some() {
            self.status_banner = Some("A download is already running in the background".into());
            return;
        }
        let (Some(client), Some(cfg)) = (self.client.clone(), self.config.clone()) else {
            self.status_banner = Some("Sign in to download lectures locally".into());
            return;
        };
        self.active_download = Some(DownloadStatus {
            ttid: lecture.ttid,
            topic: lecture.topic.clone(),
            completed: 0,
            total: 0,
            stage: "Starting".into(),
        });
        self.bridge.download_lecture_bg(
            client,
            cfg,
            lecture,
            self.selected_view,
            self.selected_quality,
        );
    }

    pub fn save_active_progress(&mut self, completed: bool) {
        let Some(active) = self.active_stream.as_mut() else {
            return;
        };
        let pos = active.current_time();
        let dur = active.duration();
        if pos < 1.0 && !completed {
            return;
        }
        active.last_saved_pos = pos;
        self.bridge.save_progress(
            active.lecture.ttid,
            pos,
            dur,
            completed,
            self.selected_view,
            active.quality,
        );
    }

    fn teardown_active_stream(&mut self) {
        if let Some(mut old) = self.active_stream.take() {
            old.primary.pause();
            if let Some(sec) = &old.secondary {
                sec.pause();
            }
            let handle = old.stream_handle.take();
            // Drop players first so GStreamer workers stop before the loopback proxy closes.
            drop(old);
            if let Some(handle) = handle {
                self.bridge.shutdown_stream(handle);
            }
        }
    }

    pub fn poll(&mut self, elapsed_secs: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            self.apply_backend_event(ev);
        }

        let mut need_save_completed = false;
        let mut need_periodic_save = false;

        if let Some(active) = self.active_stream.as_mut() {
            if let Some(handle) = active.stream_handle.as_mut()
                && let Some(fail) = handle.try_recv_failure()
            {
                self.error_banner = Some(fail.to_string());
                changed = true;
            }

            let st = active.primary.state();
            let playing = active.primary.is_playing();
            let seeking = active.primary.is_seeking();
            let time = active.current_time();

            if let Some(target) = active.pending_resume
                && matches!(st, PlayerState::Ready | PlayerState::Playing)
            {
                let dur = active.duration();
                if dur <= 0.0 || target < dur * 0.95 {
                    active.primary.seek(target);
                    if let Some(sec) = &active.secondary {
                        sec.seek(target);
                    }
                }
                active.pending_resume = None;
                changed = true;
            }

            if let Some(sec) = &active.secondary
                && playing
                && matches!(sec.state(), PlayerState::Ready | PlayerState::Playing)
            {
                let drift = (sec.time() - time).abs();
                if drift > 0.45 && !sec.is_seeking() {
                    sec.seek(time);
                }
            }

            if matches!(st, PlayerState::Ended) {
                if !active.completed_saved {
                    active.completed_saved = true;
                    need_save_completed = true;
                }
            } else {
                if playing {
                    active.completed_saved = false;
                }
                if playing
                    && (time - active.last_saved_pos).abs() >= 5.0
                    && (elapsed_secs - active.last_saved_wall).abs() >= 5.0
                {
                    active.last_saved_wall = elapsed_secs;
                    need_periodic_save = true;
                }
            }

            if playing || seeking || matches!(st, PlayerState::Loading) {
                tx.wake_after(Duration::from_millis(100));
            }

            if (time - self.last_poll_time).abs() > 0.05
                || seeking != self.last_poll_seeking
                || playing != self.last_poll_playing
            {
                changed = true;
            }
            self.last_poll_time = time;
            self.last_poll_seeking = seeking;
            self.last_poll_playing = playing;
        }

        if need_save_completed {
            self.save_active_progress(true);
        } else if need_periodic_save {
            self.save_active_progress(false);
        }

        changed
    }

    fn apply_backend_event(&mut self, ev: BackendEvent) {
        match ev {
            BackendEvent::BootReady {
                config_path,
                base_url,
                username,
                has_credentials,
                progress,
                library_manifests,
            } => {
                self.config_path = Some(config_path);
                if !base_url.is_empty() {
                    self.base_url_input = TextEdit::new(&base_url);
                }
                if !username.is_empty() {
                    self.username_input = TextEdit::new(&username);
                }
                self.progress_by_ttid = progress;
                self.manifests_by_ttid = index_manifests_by_ttid(&library_manifests);
                self.library_manifests = library_manifests;
                if self.mode == ConnectionMode::Booting {
                    if has_credentials {
                        self.mode = ConnectionMode::Authenticating;
                        self.status_banner = Some("Signing in with saved credentials…".into());
                    } else {
                        self.mode = ConnectionMode::NeedsAuth;
                        self.show_auth_modal = true;
                    }
                }
            }
            BackendEvent::Authenticated {
                config,
                client,
                courses,
            } => {
                self.mode = ConnectionMode::Live;
                self.show_auth_modal = false;
                self.auth_error = None;
                self.error_banner = None;
                self.status_banner = Some(format!("Connected · {} courses", courses.len()));
                self.config = Some(*config);
                self.client = Some(client.clone());
                self.courses = courses;
                self.selected_course = 0;
                if let Some(first) = self.courses.first() {
                    self.loading_lectures_for = Some(first.subject_id);
                    self.bridge
                        .fetch_lectures(client, first.subject_id, first.session_id);
                }
            }
            BackendEvent::AuthFailed(err) => {
                self.mode = ConnectionMode::NeedsAuth;
                self.show_auth_modal = true;
                self.auth_error = Some(err);
                self.status_banner = None;
            }
            BackendEvent::LecturesLoaded {
                subject_id,
                lectures,
                ..
            } => {
                if self.loading_lectures_for == Some(subject_id) {
                    self.loading_lectures_for = None;
                }
                self.lectures_by_subject.insert(subject_id, lectures);
            }
            BackendEvent::LecturesFailed { subject_id, error } => {
                if self.loading_lectures_for == Some(subject_id) {
                    self.loading_lectures_for = None;
                }
                self.error_banner = Some(format!("Failed to load lectures: {error}"));
            }
            BackendEvent::StreamReady(ready) => {
                self.mount_ready_stream(*ready);
            }
            BackendEvent::StreamFailed { request_id, error } => {
                if request_id == self.stream_request_seq {
                    self.loading_stream_topic = None;
                    self.error_banner = Some(format!("Stream error: {error}"));
                }
            }
            BackendEvent::LibraryRefreshed(manifests) => {
                self.manifests_by_ttid = index_manifests_by_ttid(&manifests);
                self.library_manifests = manifests;
            }
            BackendEvent::DownloadProgress {
                ttid,
                topic,
                completed,
                total,
                stage,
            } => {
                self.active_download = Some(DownloadStatus {
                    ttid,
                    topic,
                    completed,
                    total,
                    stage,
                });
            }
            BackendEvent::DownloadCompleted {
                ttid,
                manifest,
                library_warning,
            } => {
                if self
                    .active_download
                    .as_ref()
                    .is_some_and(|d| d.ttid == ttid)
                {
                    self.active_download = None;
                }
                let msg = match library_warning {
                    Some(w) => format!("Downloaded {} ({w})", manifest.lecture.topic),
                    None => format!("Downloaded {} to local library", manifest.lecture.topic),
                };
                self.status_banner = Some(msg);
            }
            BackendEvent::DownloadFailed { ttid, error } => {
                if self
                    .active_download
                    .as_ref()
                    .is_some_and(|d| d.ttid == ttid)
                {
                    self.active_download = None;
                }
                self.error_banner = Some(format!("Download failed: {error}"));
            }
            BackendEvent::ExternalMpvStatus(msg) => {
                self.status_banner = Some(msg);
            }
            BackendEvent::ProgressSaved(entry) => {
                self.progress_by_ttid.insert(entry.ttid, entry);
            }
        }
    }

    pub fn handle_key(&mut self, event: &KeyEvent) -> bool {
        if self.show_auth_modal {
            if matches!(event.key, Key::Escape) {
                self.show_auth_modal = false;
                return true;
            }
            return false;
        }
        match &event.key {
            Key::Text(t) if t == " " => self.toggle_play_pause(),
            Key::Media(MediaKey::PlayPause) => self.toggle_play_pause(),
            Key::Media(MediaKey::Play) => {
                if let Some(a) = &self.active_stream {
                    a.primary.play();
                    if let Some(s) = &a.secondary {
                        s.play();
                    }
                }
            }
            Key::Media(MediaKey::Pause) => {
                if let Some(a) = &self.active_stream {
                    a.primary.pause();
                    if let Some(s) = &a.secondary {
                        s.pause();
                    }
                }
            }
            Key::Media(MediaKey::Next | MediaKey::FastForward) | Key::Right => {
                self.seek_relative(10.0)
            }
            Key::Media(MediaKey::Previous | MediaKey::Rewind) | Key::Left => {
                self.seek_relative(-10.0)
            }
            Key::Text(t) if t == "m" || t == "M" => self.toggle_mute(),
            Key::Text(t) if t == "1" => self.set_view(View::Left),
            Key::Text(t) if t == "2" => self.set_view(View::Right),
            Key::Text(t) if t == "3" => self.set_view(View::Both),
            Key::Text(t) if t == "," => self.step_frame(-1),
            Key::Text(t) if t == "." => self.step_frame(1),
            Key::Text(t) if t == "]" => self.cycle_rate(),
            _ => return false,
        }
        true
    }
}

pub fn format_timecode(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "00:00".into();
    }
    let total = secs.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}
