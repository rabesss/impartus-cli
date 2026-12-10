use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Result};

/// Canonical camera-view selection matching `internal/selection/selection.go`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    Left,
    Right,
    Both,
}

impl View {
    pub fn as_str(self) -> &'static str {
        match self {
            View::Left => "left",
            View::Right => "right",
            View::Both => "both",
        }
    }

    pub fn includes(self, output: View) -> bool {
        self == View::Both || self == output
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for View {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" | "first" => Ok(View::Left),
            "right" | "second" => Ok(View::Right),
            "both" => Ok(View::Both),
            other => Err(Error::InvalidSelection(format!(
                "unsupported views {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Quality {
    #[serde(rename = "144")]
    P144,
    #[serde(rename = "450")]
    P450,
    #[serde(rename = "720")]
    P720,
}

impl Quality {
    pub fn as_str(self) -> &'static str {
        match self {
            Quality::P144 => "144",
            Quality::P450 => "450",
            Quality::P720 => "720",
        }
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Quality {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "144" => Ok(Quality::P144),
            "450" => Ok(Quality::P450),
            "720" => Ok(Quality::P720),
            other => Err(Error::InvalidSelection(format!(
                "unsupported quality {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Mp3,
    M4a,
    Aac,
    Opus,
}

impl AudioFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::M4a => "m4a",
            AudioFormat::Aac => "aac",
            AudioFormat::Opus => "opus",
        }
    }
}

impl fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AudioFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mp3" => Ok(AudioFormat::Mp3),
            "m4a" => Ok(AudioFormat::M4a),
            "aac" => Ok(AudioFormat::Aac),
            "opus" => Ok(AudioFormat::Opus),
            other => Err(Error::InvalidSelection(format!(
                "unsupported audioFormat {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_view_aliases_and_case_insensitivity() {
        assert_eq!("first".parse::<View>().unwrap(), View::Left);
        assert_eq!("SECOND".parse::<View>().unwrap(), View::Right);
        assert_eq!(" Both ".parse::<View>().unwrap(), View::Both);
        assert!("invalid".parse::<View>().is_err());
    }

    #[test]
    fn view_includes_matrix() {
        assert!(View::Both.includes(View::Left));
        assert!(View::Both.includes(View::Right));
        assert!(View::Left.includes(View::Left));
        assert!(!View::Left.includes(View::Right));
        assert!(!View::Right.includes(View::Left));
    }

    #[test]
    fn parses_quality_and_audio_format() {
        assert_eq!("144".parse::<Quality>().unwrap(), Quality::P144);
        assert_eq!("450".parse::<Quality>().unwrap(), Quality::P450);
        assert_eq!("720".parse::<Quality>().unwrap(), Quality::P720);
        assert!("1080".parse::<Quality>().is_err());

        assert_eq!("MP3".parse::<AudioFormat>().unwrap(), AudioFormat::Mp3);
        assert_eq!("opus".parse::<AudioFormat>().unwrap(), AudioFormat::Opus);
        assert!("flac".parse::<AudioFormat>().is_err());
    }
}
