//! Progress and logs: human text on stderr, or JSON lines on stdout
//! (`{"event": ..., "t": seconds since start, ...}`), one object per line.

use crate::{Event, Mode};
use serde_json::{Map, Value, json};
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Log format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable lines on stderr; progress redrawn in place on a terminal.
    Text,
    /// JSON lines on stdout.
    Json,
}

/// Turns driver [`Event`]s and other messages into log lines. `Sync`; progress
/// lines are throttled to one per `interval` (the last one always prints).
pub struct Reporter {
    format: LogFormat,
    start: Instant,
    interval: Duration,
    last: Mutex<Option<Instant>>,
    tty: bool,
}

impl Reporter {
    /// A reporter printing progress at most twice a second.
    pub fn new(format: LogFormat) -> Reporter {
        Reporter { format, start: Instant::now(), interval: Duration::from_millis(500), last: Mutex::new(None), tty: std::io::stderr().is_terminal() }
    }

    /// Seconds since the reporter was made.
    pub fn elapsed(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Log a driver event.
    pub fn event(&self, e: &Event) {
        match e {
            Event::Start { mode, frames, segments } => {
                let mode = match mode {
                    Mode::SegmentParallel => "segment-parallel",
                    Mode::FrameParallel => "frame-parallel",
                };
                self.info("start", json!({"mode": mode, "frames": frames, "segments": segments}));
            }
            Event::Progress { done, total } => {
                let now = Instant::now();
                {
                    let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
                    if done < total && last.is_some_and(|l| now - l < self.interval) {
                        return;
                    }
                    *last = Some(now);
                }
                let t = self.elapsed();
                let fps = *done as f64 / t.max(1e-9);
                let eta = (*total - *done) as f64 / fps.max(1e-9);
                match self.format {
                    LogFormat::Json => self.json("progress", json!({"done": done, "total": total, "fps": round2(fps), "eta": round2(eta)})),
                    LogFormat::Text => {
                        let pct = 100.0 * *done as f64 / (*total).max(1) as f64;
                        let line = format!("frame {done}/{total} ({pct:.0}%) {fps:.1} fps, eta {eta:.0} s");
                        let mut err = std::io::stderr().lock();
                        if self.tty {
                            let _ = write!(err, "\r\x1b[2K{line}");
                            if done == total {
                                let _ = writeln!(err);
                            }
                        } else {
                            let _ = writeln!(err, "{line}");
                        }
                    }
                }
            }
            Event::Audio { seconds, took } => self.info("audio", json!({"seconds": round2(*seconds), "took": round2(*took)})),
            Event::Mux => self.info("mux", json!({})),
        }
    }

    /// Log a named event with fields (an object).
    pub fn info(&self, name: &str, fields: Value) {
        match self.format {
            LogFormat::Json => self.json(name, fields),
            LogFormat::Text => {
                let mut line = name.to_string();
                if let Value::Object(m) = &fields {
                    for (k, v) in m {
                        let v = match v {
                            Value::String(s) => s.clone(),
                            v => v.to_string(),
                        };
                        line.push_str(&format!(" {k}={v}"));
                    }
                }
                eprintln!("{line}");
            }
        }
    }

    /// Log an error (always printed; JSON gets `{"event":"error","message":...}`).
    pub fn error(&self, msg: &str) {
        match self.format {
            LogFormat::Json => self.json("error", json!({"message": msg})),
            LogFormat::Text => eprintln!("error: {msg}"),
        }
    }

    fn json(&self, name: &str, fields: Value) {
        let mut m = Map::new();
        m.insert("event".into(), name.into());
        m.insert("t".into(), round2(self.elapsed()).into());
        if let Value::Object(f) = fields {
            m.extend(f);
        }
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", Value::Object(m));
        let _ = out.flush();
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
