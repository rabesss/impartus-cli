//! Native Rune + `rune-kit` desktop streaming interface for Impartus.

#![forbid(unsafe_code)]

use impartus_core::models::Lecture;
use impartus_core::selection::{Quality, View};
use impartus_core::stream::AudioStreamMode;
use rune::{Color, Cx, El, PlayerState, ScrollSpec, SurfaceFit, col, el, row, text, text_input};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Divider, Kit, SegmentedControl,
    Slider, root as kit_root,
};

use crate::state::{ActiveStream, AppState, ConnectionMode, format_timecode};

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let k = rune_theme_opencode::kit(dark);
    let [top, right, bottom, left] = cx.safe_area();

    let body = row()
        .key("workspace-split")
        .w_full()
        .grow(1.0)
        .shrink()
        .child(sidebar(s, k))
        .child(Divider::vertical().build(k))
        .child(main_stage(s, k));

    let mut root = col()
        .key("impartus-root")
        .w_full()
        .h_full()
        .pt(top)
        .pr(right)
        .pb(bottom)
        .pl(left)
        .fill(k.c.page)
        .child(top_toolbar(s, k, dark))
        .child(Divider::horizontal().build(k));

    if let Some(err) = &s.error_banner {
        root = root.child(banner_bar(
            "error-banner",
            err,
            k.c.danger.bg,
            k.c.danger.fg,
            k.c.danger.border,
            k,
            true,
        ));
    } else if let Some(msg) = &s.status_banner {
        root = root.child(banner_bar(
            "status-banner",
            msg,
            k.c.info.bg,
            k.c.info.fg,
            k.c.info.border,
            k,
            false,
        ));
    }

    root = root.child(body);

    let mut overlays = Vec::new();
    push_auth_dialog(s, k, dark, &mut overlays);
    kit_root(root, overlays)
}

fn top_toolbar(s: &AppState, k: &Kit, dark: bool) -> El {
    let (mode_label, mode_variant) = match s.mode {
        ConnectionMode::Live => ("Live", BadgeVariant::Success),
        ConnectionMode::Demo => ("Demo", BadgeVariant::Accent),
        ConnectionMode::Authenticating | ConnectionMode::Booting => {
            ("Connecting", BadgeVariant::Subtle)
        }
        ConnectionMode::NeedsAuth => ("Sign in", BadgeVariant::Warning),
    };

    let brand_dot = el()
        .key("brand-mark")
        .size(10.0, 10.0)
        .radius(5.0)
        .fill(rune_theme_opencode::brand(dark));

    let brand = row()
        .gap(8.0)
        .items_center()
        .child(brand_dot)
        .child(text("Impartus").font(k.ty.body_medium).color(k.c.text_base))
        .child(Badge::new(mode_label).variant(mode_variant).build(k));

    let search = text_input(&s.search_input, k.ty.ui_compact)
        .key("search-input")
        .label("Search courses and lectures")
        .placeholder("Filter courses or lectures…", k.c.text_faint)
        .color(k.c.text_base)
        .w(240.0)
        .h(30.0)
        .px(10.0)
        .py(6.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .on_edit(|st: &mut AppState| &mut st.search_input);

    let view_idx = match s.selected_view {
        View::Left => 0,
        View::Right => 1,
        View::Both => 2,
    };
    let view_picker = SegmentedControl::new(&["Left", "Right", "Both"], Some(view_idx))
        .label("Camera view")
        .fit()
        .on_pick(|st: &mut AppState, idx, _| {
            let next = match idx {
                0 => View::Left,
                1 => View::Right,
                _ => View::Both,
            };
            st.set_view(next);
        })
        .build(k)
        .key("view-segmented");

    let qual_idx = match s.selected_quality {
        Quality::P720 => 0,
        Quality::P450 => 1,
        Quality::P144 => 2,
    };
    let quality_picker = SegmentedControl::new(&["720p", "450p", "144p"], Some(qual_idx))
        .label("Stream quality")
        .fit()
        .on_pick(|st: &mut AppState, idx, _| {
            let next = match idx {
                0 => Quality::P720,
                1 => Quality::P450,
                _ => Quality::P144,
            };
            st.set_quality(next);
        })
        .build(k)
        .key("quality-segmented");

    let lib_btn = Button::new(if s.library_only {
        "Library Only"
    } else {
        "All Lectures"
    })
    .variant(if s.library_only {
        ButtonVariant::Contrast
    } else {
        ButtonVariant::Neutral
    })
    .control_size(ControlSize::Regular)
    .pressed(s.library_only)
    .on_press(|st: &mut AppState| st.library_only = !st.library_only)
    .build(k)
    .key("library-filter-btn");

    let refresh_btn = Button::new("Refresh")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .disabled(s.mode != ConnectionMode::Live)
        .on_press(|st: &mut AppState| st.refresh_catalog())
        .build(k)
        .key("refresh-btn");

    let theme_btn = Button::new(if dark { "Light" } else { "Dark" })
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .on_press(move |st: &mut AppState| st.toggle_theme(dark))
        .build(k)
        .key("theme-btn");

    let account_btn = Button::new(if s.mode == ConnectionMode::Live {
        "Account"
    } else {
        "Sign In"
    })
    .variant(if s.mode == ConnectionMode::Live {
        ButtonVariant::Neutral
    } else {
        ButtonVariant::Contrast
    })
    .control_size(ControlSize::Regular)
    .on_press(|st: &mut AppState| st.show_auth_modal = true)
    .build(k)
    .key("account-btn");

    row()
        .key("top-toolbar")
        .w_full()
        .h(52.0)
        .px(16.0)
        .gap(12.0)
        .items_center()
        .fill(k.c.bg_base)
        .child(brand)
        .child(search)
        .child(el().grow(1.0))
        .child(view_picker)
        .child(quality_picker)
        .child(lib_btn)
        .child(refresh_btn)
        .child(theme_btn)
        .child(account_btn)
}

fn banner_bar(
    key: &'static str,
    msg: &str,
    bg: Color,
    fg: Color,
    border: Color,
    k: &Kit,
    is_error: bool,
) -> El {
    let dismiss = Button::new("Dismiss")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(move |st: &mut AppState| {
            if is_error {
                st.error_banner = None;
            } else {
                st.status_banner = None;
            }
        })
        .build(k)
        .key(format!("{key}-dismiss"));

    row()
        .key(key)
        .w_full()
        .px(16.0)
        .py(6.0)
        .gap(10.0)
        .items_center()
        .fill(bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], border)
        .child(text(msg).font(k.ty.small_medium).color(fg).grow(1.0))
        .child(dismiss)
}

fn sidebar(s: &AppState, k: &Kit) -> El {
    let filtered = s.filtered_courses();

    let header = row()
        .w_full()
        .px(14.0)
        .py(10.0)
        .items_center()
        .child(
            text("COURSES")
                .font(k.ty.small_medium)
                .color(k.c.text_faint)
                .grow(1.0),
        )
        .child(
            Badge::new(format!("{}", filtered.len()))
                .variant(BadgeVariant::Subtle)
                .mono()
                .build(k),
        );

    let mut list = col()
        .key("course-list")
        .w_full()
        .grow(1.0)
        .shrink()
        .px(8.0)
        .py(6.0)
        .gap(4.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });

    if filtered.is_empty() {
        let empty_msg = match s.mode {
            ConnectionMode::Booting | ConnectionMode::Authenticating => "Loading courses…",
            ConnectionMode::NeedsAuth => "Sign in to browse courses",
            _ => "No matching courses",
        };
        list = list.child(
            el().w_full()
                .px(10.0)
                .py(18.0)
                .child(text(empty_msg).font(k.ty.small).color(k.c.text_muted)),
        );
    } else {
        for (idx, course) in filtered {
            let selected = idx == s.selected_course;
            let key = format!("course-{}-{}", course.subject_id, course.session_id);
            let count_str = format!("{}", course.video_count);
            let row_card = el()
                .key(&key)
                .role("button")
                .label(&course.subject_name)
                .focusable(true)
                .w_full()
                .px(10.0)
                .py(9.0)
                .radius(k.radius.md)
                .fill(if selected {
                    k.c.layer_03
                } else {
                    Color::TRANSPARENT
                })
                .border(
                    1.0,
                    if selected {
                        k.c.border_base
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .on_press(move |st: &mut AppState| st.select_course(idx))
                .child(
                    col()
                        .w_full()
                        .gap(3.0)
                        .child(
                            row()
                                .w_full()
                                .gap(6.0)
                                .items_center()
                                .child(
                                    text(&course.subject_name)
                                        .font(if selected { k.ty.ui_medium } else { k.ty.ui })
                                        .color(k.c.text_base)
                                        .grow(1.0),
                                )
                                .child(
                                    Badge::new(count_str)
                                        .variant(if selected {
                                            BadgeVariant::Accent
                                        } else {
                                            BadgeVariant::Subtle
                                        })
                                        .mono()
                                        .build(k),
                                ),
                        )
                        .child(
                            text(format!(
                                "{} · {}",
                                course.professor_name, course.session_name
                            ))
                            .font(k.ty.small)
                            .color(k.c.text_muted),
                        ),
                );
            list = list.child(row_card);
        }
    }

    let mut footer = col()
        .key("sidebar-footer")
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(6.0)
        .fill(k.c.bg_deep)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(
            row()
                .w_full()
                .items_center()
                .child(
                    text("Local Library")
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted)
                        .grow(1.0),
                )
                .child(
                    Badge::new(format!("{} saved", s.library_manifests.len()))
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .build(k),
                ),
        );

    if let Some(dl) = &s.active_download {
        let detail = if dl.total > 0 {
            format!("{}: {}/{} ({})", dl.stage, dl.completed, dl.total, dl.topic)
        } else {
            format!("{}: {}", dl.stage, dl.topic)
        };
        footer = footer.child(text(detail).font(k.ty.small).color(k.c.text_accent));
    }

    col()
        .key("sidebar")
        .w(280.0)
        .h_full()
        .fill(k.c.bg_base)
        .child(header)
        .child(Divider::horizontal().build(k))
        .child(list)
        .child(footer)
}

fn main_stage(s: &AppState, k: &Kit) -> El {
    col()
        .key("main-stage")
        .grow(1.0)
        .shrink()
        .h_full()
        .child(player_section(s, k))
        .child(Divider::horizontal().build(k))
        .child(lecture_drawer(s, k))
}

fn player_section(s: &AppState, k: &Kit) -> El {
    let height = if s.active_stream.is_some() {
        430.0
    } else {
        300.0
    };
    let mut stage = col()
        .key("player-section")
        .w_full()
        .h(height)
        .px(16.0)
        .py(12.0)
        .gap(10.0)
        .fill(k.c.bg_deep);

    if let Some(active) = &s.active_stream {
        stage = stage
            .child(video_canvas(s, active, k))
            .child(transport_bar(s, active, k));
    } else {
        stage = stage.child(empty_stage(s, k));
    }

    stage
}

fn video_canvas(s: &AppState, active: &ActiveStream, k: &Kit) -> El {
    let status_text = match active.primary.state() {
        PlayerState::Loading => Some("Buffering encrypted HLS stream…".to_string()),
        PlayerState::Ended => Some("Lecture finished · Press Space to replay".to_string()),
        PlayerState::Failed(err) => Some(format!(
            "Embedded decoder error: {err} · Use Open in mpv for direct playback"
        )),
        _ => None,
    };

    let surface_row = if let Some(sec) = &active.secondary {
        row()
            .key("dual-video-grid")
            .w_full()
            .grow(1.0)
            .shrink()
            .gap(8.0)
            .child(
                el().key("video-left")
                    .grow(1.0)
                    .h_full()
                    .radius(k.radius.lg)
                    .fill(k.c.black)
                    .video(&active.primary, SurfaceFit::Fit)
                    .on_press(|st: &mut AppState| st.toggle_play_pause()),
            )
            .child(
                el().key("video-right")
                    .grow(1.0)
                    .h_full()
                    .radius(k.radius.lg)
                    .fill(k.c.black)
                    .video(sec, SurfaceFit::Fit)
                    .on_press(|st: &mut AppState| st.toggle_play_pause()),
            )
    } else {
        row()
            .key("single-video-stage")
            .w_full()
            .grow(1.0)
            .shrink()
            .child(
                el().key("video-primary")
                    .w_full()
                    .h_full()
                    .radius(k.radius.lg)
                    .fill(k.c.black)
                    .video(&active.primary, SurfaceFit::Fit)
                    .on_press(|st: &mut AppState| st.toggle_play_pause()),
            )
    };

    let audio_badge = match active.audio_mode {
        AudioStreamMode::TranscodeMp3 => Badge::new("MP3 compat")
            .variant(BadgeVariant::Subtle)
            .mono()
            .build(k),
        _ => Badge::new("Direct HLS")
            .variant(BadgeVariant::Subtle)
            .mono()
            .build(k),
    };

    let header = row()
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            Badge::new(format!("LEC {:03}", active.lecture.seq_no))
                .variant(BadgeVariant::Accent)
                .mono()
                .build(k),
        )
        .child(
            text(&active.lecture.topic)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .grow(1.0),
        )
        .child(
            Badge::new(format!(
                "{}p · {}",
                active.quality.as_str(),
                s.selected_view.as_str()
            ))
            .variant(BadgeVariant::Neutral)
            .mono()
            .build(k),
        )
        .child(audio_badge);

    let mut container = col()
        .key("video-stage")
        .w_full()
        .grow(1.0)
        .shrink()
        .gap(6.0)
        .child(header)
        .child(surface_row);

    if let Some(status) = status_text {
        container = container.child(
            el().w_full()
                .px(10.0)
                .py(6.0)
                .radius(k.radius.md)
                .fill(k.c.warning.bg)
                .border(1.0, k.c.warning.border)
                .child(text(status).font(k.ty.small_medium).color(k.c.warning.fg)),
        );
    }

    container
}

fn transport_bar(s: &AppState, active: &ActiveStream, k: &Kit) -> El {
    let playing = active.primary.is_playing();
    let dur = active.duration().max(1.0);
    let shown = s
        .scrub_target
        .unwrap_or_else(|| active.current_time())
        .clamp(0.0, dur);
    let time_label = format!("{} / {}", format_timecode(shown), format_timecode(dur));

    let scrub = Slider::new("playback-scrub", shown as f32)
        .range(0.0..=dur as f32)
        .step(0.25)
        .keyboard_step(5.0)
        .label("Playback position")
        .hide_label()
        .value_text(time_label.clone())
        .fill()
        .on_change(|st: &mut AppState, val, done| {
            st.seek_to(f64::from(val), !done);
        })
        .build(k);

    let play_btn = Button::new(if playing { "Pause" } else { "Play" })
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Regular)
        .shortcut("Space")
        .on_press(|st: &mut AppState| st.toggle_play_pause())
        .build(k)
        .key("play-pause-btn");

    let back_btn = Button::new("-10s")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.seek_relative(-10.0))
        .build(k)
        .key("seek-back-btn");

    let fwd_btn = Button::new("+10s")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.seek_relative(10.0))
        .build(k)
        .key("seek-fwd-btn");

    let rate_btn = Button::new(format!("{:.2}x", s.playback_rate()))
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.cycle_rate())
        .build(k)
        .key("rate-btn");

    let mute_btn = Button::new(if s.muted { "Unmute" } else { "Mute" })
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.toggle_mute())
        .build(k)
        .key("mute-btn");

    let vol_slider = Slider::new(
        "volume-slider",
        if s.muted { 0.0 } else { s.volume * 100.0 },
    )
    .range(0.0..=100.0)
    .step(1.0)
    .keyboard_step(5.0)
    .label("Volume")
    .hide_label()
    .width(86.0)
    .on_change(|st: &mut AppState, val, _| {
        st.set_volume(val / 100.0);
    })
    .build(k);

    let mpv_btn = Button::new("Open in mpv")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.open_active_in_mpv())
        .build(k)
        .key("open-mpv-btn");

    let active_lec = active.lecture.clone();
    let dl_btn = Button::new("Download")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .disabled(s.active_download.is_some() || s.mode != ConnectionMode::Live)
        .on_press(move |st: &mut AppState| st.start_download(active_lec.clone()))
        .build(k)
        .key("download-active-btn");

    col()
        .key("transport-bar")
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .items_center()
                .child(el().grow(1.0).child(scrub))
                .child(text(time_label).font(k.ty.mono).color(k.c.text_muted)),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(play_btn)
                .child(back_btn)
                .child(fwd_btn)
                .child(rate_btn)
                .child(mute_btn)
                .child(vol_slider)
                .child(el().grow(1.0))
                .child(dl_btn)
                .child(mpv_btn),
        )
}

fn empty_stage(s: &AppState, k: &Kit) -> El {
    let heading = if let Some(topic) = &s.loading_stream_topic {
        format!("Preparing {topic}…")
    } else if let Some(course) = s.active_course() {
        format!("{} — {}", course.subject_name, course.session_name)
    } else {
        "Stream Impartus Lectures Natively".to_string()
    };

    let subtitle = if s.loading_stream_topic.is_some() {
        "Fetching encrypted HLS manifest & initializing loopback decrypting proxy…".to_string()
    } else if s.mode == ConnectionMode::Demo {
        "Explore the native Rune streaming studio in offline demo mode, or sign in to stream live lectures without downloading.".to_string()
    } else if s.active_course().is_some() {
        "Select any lecture below to start instant encrypted HLS streaming, switch left/right/dual views live, or save to your local library.".to_string()
    } else {
        "Connect your Impartus account to browse enrolled courses and stream lectures instantly."
            .to_string()
    };

    let mut actions = row().gap(8.0).items_center();
    if let Some(first_lec) = s.visible_lectures().first().copied().cloned() {
        let lec_label = format!("Stream Lec {:03}", first_lec.seq_no);
        actions = actions.child(
            Button::new(lec_label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Large)
                .on_press(move |st: &mut AppState| st.start_lecture(first_lec.clone()))
                .build(k)
                .key("stream-latest-btn"),
        );
    }
    if s.mode != ConnectionMode::Live {
        actions = actions.child(
            Button::new("Sign In")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press(|st: &mut AppState| st.show_auth_modal = true)
                .build(k)
                .key("stage-signin-btn"),
        );
    }

    col()
        .key("empty-stage")
        .w_full()
        .grow(1.0)
        .center()
        .gap(12.0)
        .px(32.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(text(heading).font(k.ty.body_medium).color(k.c.text_base))
        .child(text(subtitle).font(k.ty.ui).color(k.c.text_muted))
        .child(actions)
        .child(
            text("Shortcuts: Space play/pause · ←/→ ±10s · 1/2/3 view · ] speed · m mute")
                .font(k.ty.small)
                .color(k.c.text_faint),
        )
}

fn lecture_drawer(s: &AppState, k: &Kit) -> El {
    let lectures = s.visible_lectures();
    let course_title = s
        .active_course()
        .map(|c| format!("{} · {}", c.subject_name, c.professor_name))
        .unwrap_or_else(|| "Lectures".into());

    let header = row()
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(10.0)
        .items_center()
        .fill(k.c.bg_base)
        .child(
            text(course_title)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .grow(1.0),
        )
        .child(
            Badge::new(format!("{} lectures", lectures.len()))
                .variant(BadgeVariant::Subtle)
                .mono()
                .build(k),
        );

    let mut list = col()
        .key("lecture-list")
        .w_full()
        .grow(1.0)
        .shrink()
        .px(14.0)
        .pt(10.0)
        .pb(14.0)
        .gap(8.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });

    if lectures.is_empty() {
        let loading = s
            .active_course()
            .is_some_and(|c| s.loading_lectures_for == Some((c.subject_id, c.session_id)));
        let msg = if loading {
            "Loading lectures…"
        } else if !s.search_input.text.trim().is_empty() {
            let matches = s.filtered_courses();
            if !matches.is_empty() && !matches.iter().any(|(index, _)| *index == s.selected_course)
            {
                "Select a matching course to see its lectures"
            } else {
                "No matching lectures"
            }
        } else if s.library_only {
            "No downloaded lectures in this course yet"
        } else {
            "No lectures to display"
        };
        list = list.child(
            el().px(12.0)
                .py(16.0)
                .child(text(msg).font(k.ty.ui).color(k.c.text_muted)),
        );
    } else {
        for lec in lectures {
            list = list.child(lecture_row(s, lec, k));
        }
    }

    col()
        .key("lecture-drawer")
        .w_full()
        .grow(1.0)
        .shrink()
        .fill(k.c.page)
        .child(header)
        .child(Divider::horizontal().build(k))
        .child(list)
}

fn lecture_row(s: &AppState, lec: &Lecture, k: &Kit) -> El {
    let is_active = s
        .active_stream
        .as_ref()
        .map(|a| a.lecture.ttid == lec.ttid)
        .unwrap_or(false);
    let is_downloaded = s.manifests_by_ttid.contains_key(&lec.ttid);
    let progress = s.progress_by_ttid.get(&lec.ttid);

    let meta_dur = if lec.actual_duration > 0 {
        format_timecode(lec.actual_duration as f64)
    } else {
        "—".into()
    };
    let meta = format!("{} · {}", lec.start_time, meta_dur);

    let lec_for_play = lec.clone();
    let lec_for_dl = lec.clone();

    let is_downloading = s
        .active_download
        .as_ref()
        .is_some_and(|d| d.ttid == lec.ttid);
    let mut badges = row().gap(6.0).items_center();
    if is_active && let Some(active) = &s.active_stream {
        let (lbl, var) = match active.primary.state() {
            PlayerState::Loading => ("Loading", BadgeVariant::Subtle),
            PlayerState::Failed(_) => ("Decoder Err", BadgeVariant::Warning),
            PlayerState::Ended => ("Ended", BadgeVariant::Subtle),
            _ if active.primary.is_playing() => ("Playing", BadgeVariant::Accent),
            _ => ("Paused", BadgeVariant::Neutral),
        };
        badges = badges.child(Badge::new(lbl).variant(var).build(k));
    }
    if is_downloading {
        badges = badges.child(
            Badge::new("Downloading…")
                .variant(BadgeVariant::Accent)
                .build(k),
        );
    }
    if is_downloaded {
        badges = badges.child(Badge::new("Local").variant(BadgeVariant::Success).build(k));
    }
    if lec.no_audio == 1 {
        badges = badges.child(
            Badge::new("No Audio")
                .variant(BadgeVariant::Warning)
                .build(k),
        );
    }
    if let Some(p) = progress {
        if p.completed {
            badges = badges.child(Badge::new("Watched").variant(BadgeVariant::Subtle).build(k));
        } else if p.position_seconds > 5.0 {
            badges = badges.child(
                Badge::new(format!("Resume {}", format_timecode(p.position_seconds)))
                    .variant(BadgeVariant::Neutral)
                    .mono()
                    .build(k),
            );
        }
    }

    let dl_btn = Button::new(if is_downloaded { "Saved" } else { "Download" })
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .disabled(s.active_download.is_some() || s.mode != ConnectionMode::Live)
        .on_press(move |st: &mut AppState| st.start_download(lec_for_dl.clone()))
        .build(k)
        .key(format!("dl-{}", lec.ttid));

    row()
        .key(format!("lecture-{}", lec.ttid))
        .role("button")
        .label(format!("Stream lecture {}: {}", lec.seq_no, lec.topic))
        .focusable(true)
        .w_full()
        .px(12.0)
        .py(9.0)
        .gap(12.0)
        .items_center()
        .radius(k.radius.md)
        .fill(if is_active { k.c.layer_02 } else { k.c.bg_base })
        .border(
            1.0,
            if is_active {
                k.c.border_active
            } else {
                k.c.border_muted
            },
        )
        .on_press(move |st: &mut AppState| st.start_lecture(lec_for_play.clone()))
        .child(
            Badge::new(format!("#{:02}", lec.seq_no))
                .variant(if is_active {
                    BadgeVariant::Accent
                } else {
                    BadgeVariant::Subtle
                })
                .mono()
                .build(k),
        )
        .child(
            col()
                .grow(1.0)
                .gap(2.0)
                .child(
                    text(&lec.topic)
                        .font(if is_active { k.ty.ui_medium } else { k.ty.ui })
                        .color(k.c.text_base),
                )
                .child(text(meta).font(k.ty.small).color(k.c.text_muted)),
        )
        .child(badges)
        .child(dl_btn)
}

fn push_auth_dialog(s: &AppState, k: &Kit, dark: bool, overlays: &mut Vec<El>) {
    if !s.show_auth_modal {
        return;
    }
    // Explicit opaque fills: the opencode theme's layer tokens are translucent, which let the
    // page behind the modal ghost through the dialog card.
    let card_fill = if dark {
        Color::p3(0.071, 0.078, 0.102)
    } else {
        Color::WHITE
    };
    let field_fill = if dark {
        Color::p3(0.106, 0.118, 0.149)
    } else {
        Color::p3(0.961, 0.965, 0.973)
    };
    let scrim_fill = Color::BLACK.alpha(if dark { 0.7 } else { 0.52 });

    let user_field = text_input(&s.username_input, k.ty.ui)
        .key("auth-username")
        .label("Impartus email or username")
        .placeholder("student@university.edu", k.c.text_faint)
        .color(k.c.text_base)
        .w_full()
        .h(36.0)
        .px(10.0)
        .py(8.0)
        .radius(k.radius.md)
        .fill(field_fill)
        .border(1.0, k.c.border_base)
        .on_edit(|st: &mut AppState| &mut st.username_input)
        .on_submit(|st: &mut AppState, _| st.submit_sign_in());

    let pass_field = text_input(&s.password_input, k.ty.ui)
        .key("auth-password")
        .label("Password")
        .placeholder("Password", k.c.text_faint)
        .color(k.c.text_base)
        .secure()
        .w_full()
        .h(36.0)
        .px(10.0)
        .py(8.0)
        .radius(k.radius.md)
        .fill(field_fill)
        .border(1.0, k.c.border_base)
        .on_edit(|st: &mut AppState| &mut st.password_input)
        .on_submit(|st: &mut AppState, _| st.submit_sign_in());

    let url_field = text_input(&s.base_url_input, k.ty.mono)
        .key("auth-base-url")
        .label("Impartus API Base URL")
        .placeholder("https://a.impartus.com/api", k.c.text_faint)
        .color(k.c.text_base)
        .w_full()
        .h(34.0)
        .px(10.0)
        .py(7.0)
        .radius(k.radius.md)
        .fill(field_fill)
        .border(1.0, k.c.border_muted)
        .on_edit(|st: &mut AppState| &mut st.base_url_input);

    let remember_btn = Button::new(if s.remember_config {
        "Save config (0600): On"
    } else {
        "Save config (0600): Off"
    })
    .variant(ButtonVariant::Ghost)
    .control_size(ControlSize::Small)
    .pressed(s.remember_config)
    .on_press(|st: &mut AppState| st.remember_config = !st.remember_config)
    .build(k)
    .key("auth-remember-btn");

    let sign_in_btn = Button::new(if s.auth_in_flight {
        "Signing in…"
    } else {
        "Sign In"
    })
    .variant(ButtonVariant::Contrast)
    .control_size(ControlSize::Regular)
    .disabled(s.auth_in_flight)
    .on_press(|st: &mut AppState| st.submit_sign_in())
    .build(k)
    .key("auth-submit-btn");

    let demo_btn = Button::new("Offline Demo")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.enter_demo_mode())
        .build(k)
        .key("auth-demo-btn");

    let close_btn = Button::new("Close")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .on_press(|st: &mut AppState| st.close_auth_modal())
        .build(k)
        .key("auth-close-btn");

    let mut card = col()
        .key("auth-card")
        .w(460.0)
        .padding(22.0)
        .gap(12.0)
        .radius(k.radius.lg)
        .fill(card_fill)
        .border(1.0, k.c.border_strong)
        .child(
            row()
                .w_full()
                .items_center()
                .child(
                    text("Sign in to Impartus")
                        .font(k.ty.body_medium)
                        .color(k.c.text_base),
                )
                .child(el().grow(1.0))
                .child(close_btn),
        )
        .child(
            text("Streams lectures directly through an encrypted loopback HLS proxy without downloading them.")
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
        .child(
            text("Email / Username")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(user_field)
        .child(
            text("Password")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(pass_field)
        .child(
            text("API Base URL")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(url_field)
        .child(row().w_full().child(remember_btn));

    if let Some(err) = &s.auth_error {
        card = card.child(
            el().w_full()
                .px(10.0)
                .py(8.0)
                .radius(k.radius.md)
                .fill(k.c.danger.bg)
                .border(1.0, k.c.danger.border)
                .child(text(err).font(k.ty.small).color(k.c.danger.fg)),
        );
    }

    card = card.child(
        row()
            .w_full()
            .gap(8.0)
            .items_center()
            .child(demo_btn)
            .child(el().grow(1.0))
            .child(sign_in_btn),
    );

    overlays.push(
        el().key("auth-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(scrim_fill)
            .child(card),
    );
}
