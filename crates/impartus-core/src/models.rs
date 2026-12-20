use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::secrets::SecretString;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub token: SecretString,
    #[serde(default)]
    pub user_type: i32,
    #[serde(default)]
    pub success: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Course {
    #[serde(default)]
    pub institute: String,
    #[serde(default)]
    pub subject_name: String,
    #[serde(default)]
    pub session_name: String,
    #[serde(default)]
    pub professor_name: String,
    #[serde(default)]
    pub department: String,
    #[serde(default, rename = "coverpic")]
    pub cover_pic: String,
    #[serde(default)]
    pub session_id: i64,
    #[serde(default)]
    pub professor_id: i64,
    #[serde(default)]
    pub department_id: i64,
    #[serde(default)]
    pub institute_id: i64,
    #[serde(default)]
    pub subject_id: i64,
    #[serde(default)]
    pub video_count: i64,
    #[serde(default)]
    pub flipped_lectures_count: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lecture {
    #[serde(default, deserialize_with = "deserialize_nullable_description")]
    pub subject_description: String,
    #[serde(default)]
    pub session_name: String,
    #[serde(default)]
    pub classroom_name: String,
    #[serde(default)]
    pub file_path2: String,
    #[serde(default)]
    pub file_path: String,
    #[serde(default)]
    pub end_time: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub start_time: String,
    #[serde(default, rename = "coverpic")]
    pub cover_pic: String,
    #[serde(default)]
    pub subject_code: String,
    #[serde(default)]
    pub professor_image_url: String,
    #[serde(default)]
    pub professor_name: String,
    #[serde(default)]
    pub institute: String,
    #[serde(default)]
    pub subject_name: String,
    #[serde(default)]
    pub department: String,
    #[serde(default)]
    pub video_id: i64,
    #[serde(default)]
    pub tap_n_toggle: i64,
    #[serde(default)]
    pub trending: i64,
    #[serde(default)]
    pub seq_no: i64,
    #[serde(default)]
    pub department_id: i64,
    #[serde(default)]
    pub professor_id: i64,
    #[serde(default)]
    pub institute_id: i64,
    #[serde(default)]
    pub ttid: i64,
    #[serde(default, rename = "selfenroll")]
    pub self_enroll: i64,
    #[serde(default)]
    pub subject_id: i64,
    #[serde(default)]
    pub actual_duration: i64,
    #[serde(default)]
    pub classroom_id: i64,
    #[serde(default, rename = "type")]
    pub lecture_type: i64,
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub slide_count: i64,
    #[serde(default, rename = "noaudio")]
    pub no_audio: i64,
    #[serde(default)]
    pub views: i64,
    #[serde(default)]
    pub document_count: i64,
    #[serde(default)]
    pub lesson_plan_available: i64,
    #[serde(default)]
    pub session_id: i64,
    #[serde(default)]
    pub last_position: i64,
}

// The live API sends null when a description is absent. Keep the normalized
// empty-string representation used by Go and the CLI's JSON consumers.
fn deserialize_nullable_description<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Option::<String>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub quality: String,
    pub url: String,
}

impl std::fmt::Debug for StreamInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamInfo")
            .field("quality", &self.quality)
            .field("url", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, PartialEq)]
pub struct ParsedPlaylist {
    pub key_url: Option<String>,
    pub title: String,
    pub first_view_urls: Vec<String>,
    pub second_view_urls: Vec<String>,
    pub first_durations: Vec<f64>,
    pub second_durations: Vec<f64>,
    pub id: i64,
    pub institute_id: i64,
    pub subject_id: i64,
    pub session_id: i64,
    pub seq_no: i64,
    pub has_multiple_views: bool,
}

impl std::fmt::Debug for ParsedPlaylist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedPlaylist")
            .field("key_url", &self.key_url.as_ref().map(|_| "[REDACTED]"))
            .field("title", &self.title)
            .field("first_view_segments", &self.first_view_urls.len())
            .field("second_view_segments", &self.second_view_urls.len())
            .field("id", &self.id)
            .field("institute_id", &self.institute_id)
            .field("subject_id", &self.subject_id)
            .field("session_id", &self.session_id)
            .field("seq_no", &self.seq_no)
            .field("has_multiple_views", &self.has_multiple_views)
            .finish()
    }
}

/// 1-based inclusive range selection in chronological order (matching Go `Lectures.SelectForDownload`).
pub fn select_for_download(
    lectures: &[Lecture],
    start: Option<usize>,
    end: Option<usize>,
    skip_no_audio: bool,
) -> Result<(Vec<Lecture>, usize)> {
    if lectures.is_empty() {
        return Err(Error::InvalidSelection("no lectures found".into()));
    }
    let reversed: Vec<Lecture> = lectures.iter().rev().cloned().collect();
    let s = start.unwrap_or(1);
    let e = end.unwrap_or(reversed.len());
    if s < 1 || e > reversed.len() || s > e {
        return Err(Error::InvalidSelection(format!(
            "invalid lecture range: start={s} end={e} (available 1-{})",
            reversed.len()
        )));
    }
    let mut selected = reversed[(s - 1)..e].to_vec();
    let mut filtered = 0;
    if skip_no_audio {
        let before = selected.len();
        selected.retain(|l| l.no_audio != 1);
        filtered = before - selected.len();
    }
    if selected.is_empty() {
        return Err(Error::NoLecturesAfterFiltering(
            "all lectures have noaudio=1 in the selected range".into(),
        ));
    }
    Ok((selected, filtered))
}

/// Exact TTID selection scoped to `(subject_id, session_id)` matching Go `SelectForDownloadTTIDInScope`.
pub fn select_for_download_ttid_in_scope(
    lectures: &[Lecture],
    ttid: i64,
    subject_id: i64,
    session_id: i64,
    skip_no_audio: bool,
) -> Result<Lecture> {
    if subject_id <= 0 || session_id <= 0 || ttid <= 0 {
        return Err(Error::InvalidSelection(
            "subject, session, and ttid must be positive".into(),
        ));
    }
    let matches: Vec<&Lecture> = lectures
        .iter()
        .filter(|l| {
            l.ttid == ttid
                && (l.subject_id == 0 || l.subject_id == subject_id)
                && (l.session_id == 0 || l.session_id == session_id)
        })
        .collect();

    match matches.as_slice() {
        [] => Err(Error::InvalidSelection(format!(
            "no lecture found for ttid {ttid} in subject {subject_id} session {session_id}"
        ))),
        [one] => {
            if skip_no_audio && one.no_audio == 1 {
                return Err(Error::NoLecturesAfterFiltering(format!(
                    "selected lecture ttid {ttid} has noaudio=1"
                )));
            }
            Ok((*one).clone())
        }
        _ => Err(Error::InvalidSelection(format!(
            "multiple lectures found for ttid {ttid} in subject {subject_id} session {session_id}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lec(ttid: i64, no_audio: i64, subject_id: i64, session_id: i64) -> Lecture {
        Lecture {
            ttid,
            no_audio,
            subject_id,
            session_id,
            ..Default::default()
        }
    }

    #[test]
    fn select_for_download_reverses_and_filters_no_audio() {
        // Upstream returns newest-first: [3, 2, 1] -> chronological [1, 2, 3]
        let list = vec![lec(30, 0, 1, 2), lec(20, 1, 1, 2), lec(10, 0, 1, 2)];
        let (sel, filtered) = select_for_download(&list, Some(1), Some(2), true).unwrap();
        assert_eq!(filtered, 1);
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].ttid, 10);
    }

    #[test]
    fn select_ttid_in_scope_handles_zero_scope_and_duplicates() {
        let list = vec![lec(100, 0, 0, 0), lec(200, 0, 9, 9)];
        let found = select_for_download_ttid_in_scope(&list, 100, 1, 2, false).unwrap();
        assert_eq!(found.ttid, 100);
        assert!(select_for_download_ttid_in_scope(&list, 200, 1, 2, false).is_err());

        let dup = vec![lec(100, 0, 1, 2), lec(100, 0, 0, 0)];
        assert!(select_for_download_ttid_in_scope(&dup, 100, 1, 2, false).is_err());
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn playlist_debug_hides_key_and_segment_urls() {
        let playlist = ParsedPlaylist {
            key_url: Some("https://a.impartus.com/key?token=tok_secret".into()),
            title: "t".into(),
            first_view_urls: vec!["https://cdn.example.com/s?token=tok_secret".into()],
            second_view_urls: vec![],
            first_durations: vec![1.0],
            second_durations: vec![],
            id: 1,
            institute_id: 1,
            subject_id: 1,
            session_id: 1,
            seq_no: 1,
            has_multiple_views: false,
        };
        assert!(!format!("{playlist:?}").contains("tok_secret"));
    }

    #[test]
    fn stream_info_debug_hides_the_signed_url() {
        let info = StreamInfo {
            quality: "720".into(),
            url: "https://cdn.example/index.m3u8?token=tok_secret".into(),
        };
        let shown = format!("{info:?}");
        assert!(shown.contains("720"));
        assert!(!shown.contains("tok_secret") && !shown.contains("cdn.example"));
    }
}
