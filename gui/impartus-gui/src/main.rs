//! Native desktop GUI for Impartus built with `anomalyco/rune` directly on top
//! of `impartus-core` models and selection types.

#![forbid(unsafe_code)]

use impartus_core::models::{Course, Lecture};
use impartus_core::selection::{Quality, View};
use rune::tok::{self, type_};
use rune::{AppSpec, Cx, El, col, el, row, text};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct AppState {
    pub courses: Vec<Course>,
    pub lectures_by_scope: HashMap<(i64, i64), Vec<Lecture>>,
    pub selected_course: usize,
    pub selected_view: View,
    pub selected_quality: Quality,
}

impl AppState {
    pub fn from_data(
        courses: Vec<Course>,
        lectures_by_scope: HashMap<(i64, i64), Vec<Lecture>>,
    ) -> Self {
        Self {
            courses,
            lectures_by_scope,
            selected_course: 0,
            selected_view: View::Both,
            selected_quality: Quality::P720,
        }
    }

    pub fn mock_catalog() -> Self {
        let courses = vec![
            Course {
                institute: "Demo Institute".into(),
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
                video_count: 2,
                flipped_lectures_count: 0,
            },
            Course {
                institute: "Demo Institute".into(),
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
                video_count: 1,
                flipped_lectures_count: 0,
            },
        ];

        let mut lectures_by_scope = HashMap::new();
        lectures_by_scope.insert(
            (101, 2026),
            vec![
                Lecture {
                    ttid: 9001,
                    seq_no: 1,
                    topic: "Memory Safety & Ownership".into(),
                    start_time: "2026-08-03 09:00:00".into(),
                    subject_id: 101,
                    session_id: 2026,
                    ..Lecture::default()
                },
                Lecture {
                    ttid: 9002,
                    seq_no: 2,
                    topic: "Async I/O & Epoll".into(),
                    start_time: "2026-08-05 09:00:00".into(),
                    subject_id: 101,
                    session_id: 2026,
                    ..Lecture::default()
                },
            ],
        );
        lectures_by_scope.insert(
            (202, 2026),
            vec![Lecture {
                ttid: 9101,
                seq_no: 1,
                topic: "WAL & Crash Recovery".into(),
                start_time: "2026-08-04 11:00:00".into(),
                subject_id: 202,
                session_id: 2026,
                ..Lecture::default()
            }],
        );

        Self::from_data(courses, lectures_by_scope)
    }

    pub fn cycle_view(&mut self) {
        self.selected_view = match self.selected_view {
            View::Both => View::Left,
            View::Left => View::Right,
            View::Right => View::Both,
        };
    }

    pub fn active_course(&self) -> Option<&Course> {
        self.courses.get(self.selected_course)
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::mock_catalog()
    }
}

pub fn view(s: &AppState, _: &mut Cx<AppState>) -> El {
    let t = tok::theme(true);

    let view_label = format!("View: {}", s.selected_view.as_str());
    let view_toggle = el()
        .key("view-toggle")
        .role("button")
        .label(&view_label)
        .focusable(true)
        .size(140.0, 32.0)
        .radius(6.0)
        .fill(tok::accent(0, true))
        .on_press(|st: &mut AppState| st.cycle_view())
        .child(text(&view_label).font(type_::BODY).color(t.text));

    let header = row()
        .w_full()
        .gap(16.0)
        .child(text("Impartus").font(type_::TITLE).color(t.text))
        .child(
            text(&format!("Quality: {}", s.selected_quality.as_str()))
                .font(type_::BODY)
                .color(t.text),
        )
        .child(view_toggle);

    let mut sidebar = col().key("course-list").gap(8.0);
    for (idx, course) in s.courses.iter().enumerate() {
        let is_selected = idx == s.selected_course;
        let key = format!("course-{}-{}", course.subject_id, course.session_id);
        let label = format!("{} ({})", course.subject_name, course.session_name);
        let title = format!("{} ({} lectures)", course.subject_name, course.video_count);
        let subtitle = format!("{} · {}", course.session_name, course.professor_name);
        let card = el()
            .key(&key)
            .role("button")
            .label(&label)
            .focusable(true)
            .size(280.0, 52.0)
            .radius(8.0)
            .fill(if is_selected {
                tok::accent(0, true)
            } else {
                t.control_off
            })
            .on_press(move |st: &mut AppState| st.selected_course = idx)
            .child(
                col()
                    .gap(2.0)
                    .child(text(&title).font(type_::BODY).color(t.text))
                    .child(text(&subtitle).font(type_::BODY).color(t.text)),
            );
        sidebar = sidebar.child(card);
    }

    let mut lecture_pane = col().key("lecture-list").gap(8.0);
    if let Some(course) = s.active_course() {
        lecture_pane = lecture_pane.child(
            text(&format!(
                "{} — {}",
                course.subject_name, course.session_name
            ))
            .font(type_::TITLE)
            .color(t.text),
        );
        let scope = (course.subject_id, course.session_id);
        if let Some(lectures) = s.lectures_by_scope.get(&scope) {
            for lec in lectures {
                let key = format!("lecture-{}", lec.ttid);
                let line = format!("#{} {}", lec.seq_no, lec.topic);
                let row_el = el()
                    .key(&key)
                    .size(560.0, 44.0)
                    .radius(6.0)
                    .fill(t.control_off)
                    .child(
                        col()
                            .gap(2.0)
                            .child(text(&line).font(type_::BODY).color(t.text))
                            .child(text(&lec.start_time).font(type_::BODY).color(t.text)),
                    );
                lecture_pane = lecture_pane.child(row_el);
            }
        }
    }

    let body = row().w_full().gap(20.0).child(sidebar).child(lecture_pane);

    col()
        .w_full()
        .h_full()
        .gap(16.0)
        .fill(t.bg)
        .child(header)
        .child(body)
}

fn main() {
    rune::run(AppSpec::<AppState>::new(
        "Impartus",
        (960.0, 640.0),
        AppState::default,
        view,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn renders_course_list_and_switches_selected_course_on_click() {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(AppState::mock_catalog(), view, (960.0, 640.0), env);
        rt.frame(0.0);

        assert!(rt.find("course-101-2026").is_some());
        assert!(rt.find("course-202-2026").is_some());
        assert!(rt.find("lecture-9001").is_some());
        assert!(rt.find("lecture-9002").is_some());
        assert!(rt.find("lecture-9101").is_none());

        let (x, y) = rt.find("course-202-2026").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.selected_course, 1);
        assert!(rt.find("lecture-9101").is_some());
        assert!(rt.find("lecture-9001").is_none());
    }

    #[test]
    fn switches_between_sessions_of_the_same_subject() {
        let mut state = AppState::mock_catalog();
        state.courses.push(Course {
            session_id: 2027,
            session_name: "Spring 2027".into(),
            video_count: 1,
            ..state.courses[0].clone()
        });
        state.lectures_by_scope.insert(
            (101, 2027),
            vec![Lecture {
                subject_id: 101,
                session_id: 2027,
                ttid: 9201,
                ..Lecture::default()
            }],
        );
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(state, view, (960.0, 640.0), env);
        rt.frame(0.0);

        for session in [2027, 2026] {
            let (x, y) = rt.find(&format!("course-101-{session}")).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);

            assert_eq!(rt.state.active_course().unwrap().session_id, session);
            assert_eq!(rt.find("lecture-9001").is_some(), session == 2026);
            assert_eq!(rt.find("lecture-9002").is_some(), session == 2026);
            assert_eq!(rt.find("lecture-9201").is_some(), session == 2027);
        }
    }

    #[test]
    fn cycles_impartus_core_view_selection_on_toggle_press() {
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(AppState::mock_catalog(), view, (960.0, 640.0), env);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_view, View::Both);

        let (x, y) = rt.find("view-toggle").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_view, View::Left);

        let (x, y) = rt.find("view-toggle").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_view, View::Right);
    }
}
