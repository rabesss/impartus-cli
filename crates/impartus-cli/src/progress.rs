use impartus_core::Config;
use impartus_core::client::ImpartusClient;
use impartus_core::config::{ProgressConfig, parse_go_duration};
use impartus_core::downloader::{
    DownloadEvent, DownloadLectureOptions, DownloadLectureResult, download_lecture,
};
use impartus_core::models::Lecture;
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(super) async fn download(
    client: &ImpartusClient,
    cfg: &Config,
    lecture: &Lecture,
    human: bool,
) -> impartus_core::Result<DownloadLectureResult> {
    let mut opts = DownloadLectureOptions {
        producer: super::default_producer(),
        ..Default::default()
    };
    let settings = &cfg.progress_tracking;
    if !human || !settings.enabled {
        return download_lecture(client, cfg, lecture, opts).await;
    }
    let interval = parse_go_duration(&settings.update_interval)?;
    let (tx, mut rx) = mpsc::channel(32);
    opts.events = Some(tx);
    // Dropping the download future must also drop its renderer, even mid-lecture.
    let render = async {
        let mut progress = Progress::default();
        while let Some(event) = rx.recv().await {
            if let Some(line) = progress.update(event, Instant::now(), settings, interval) {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
    };
    let (result, ()) = tokio::join!(download_lecture(client, cfg, lecture, opts), render);
    result
}

#[derive(Default)]
struct Progress {
    total: usize,
    done: usize,
    fetched: usize,
    last: Option<Instant>,
    samples: VecDeque<(Instant, usize)>,
}

impl Progress {
    fn update(
        &mut self,
        event: DownloadEvent,
        now: Instant,
        settings: &ProgressConfig,
        interval: Duration,
    ) -> Option<String> {
        let ttid = match event {
            DownloadEvent::LectureStarted { ttid, total_chunks } => {
                self.total = total_chunks;
                self.samples.push_back((now, 0));
                ttid
            }
            DownloadEvent::ChunkCompleted { ttid, resumed, .. } => {
                // Per-view counters restart at one. Each event represents one finished chunk.
                self.done += 1;
                self.fetched += usize::from(!resumed);
                if self.done != self.total
                    && self.last.is_some_and(|t| now.duration_since(t) < interval)
                {
                    return None;
                }
                if self.samples.len() == settings.speed_window_size {
                    self.samples.pop_front();
                }
                self.samples.push_back((now, self.fetched));
                ttid
            }
            DownloadEvent::MuxingStarted { ttid } => {
                self.samples.clear();
                return Some(format!("Lecture {ttid}: muxing"));
            }
            _ => return None,
        };
        self.last = Some(now);
        let mut line = format!("Lecture {ttid}: {}/{} chunks", self.done, self.total);
        if let Some(&(start, count)) = self.samples.front() {
            let elapsed = now.duration_since(start);
            if self.fetched > count && elapsed >= interval {
                let rate = (self.fetched - count) as f64 / elapsed.as_secs_f64();
                if settings.show_speed {
                    line.push_str(&format!(" | {rate:.2} chunks/s"));
                }
                if settings.show_eta && self.done < self.total {
                    let remaining = (self.total - self.done) as f64 / rate;
                    line.push_str(&format!(" | chunk ETA {:.0}s", remaining.ceil()));
                }
            }
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_views_without_counting_resumed_chunks_as_downloads() {
        let mut p = Progress::default();
        let start = Instant::now();
        let cfg = ProgressConfig {
            show_speed: true,
            show_eta: true,
            speed_window_size: 3,
            ..Default::default()
        };
        let mut step = |ms, event| {
            p.update(
                event,
                start + Duration::from_millis(ms),
                &cfg,
                Duration::from_secs(1),
            )
        };
        let chunk = |completed, resumed| DownloadEvent::ChunkCompleted {
            ttid: 7,
            completed,
            total: 2,
            bytes: 50,
            resumed,
        };
        step(
            0,
            DownloadEvent::LectureStarted {
                ttid: 7,
                total_chunks: 4,
            },
        );
        assert!(step(10, chunk(1, true)).is_none());
        assert_eq!(
            step(1000, chunk(2, false)).unwrap(),
            "Lecture 7: 2/4 chunks | 1.00 chunks/s | chunk ETA 2s"
        );
        step(1200, DownloadEvent::MuxingStarted { ttid: 7 });
        assert_eq!(step(5000, chunk(1, true)).unwrap(), "Lecture 7: 3/4 chunks");
        assert_eq!(
            step(5010, chunk(2, false)).unwrap(),
            "Lecture 7: 4/4 chunks"
        );
    }
}
