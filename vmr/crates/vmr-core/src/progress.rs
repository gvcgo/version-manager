//! Terminal progress abstraction shared by network/installer code and the TUI.
//!
//! Outside the TUI, progress bars use `indicatif` on stderr as before. When the TUI calls
//! [`install_sink`], progress is routed through [`ProgressEvent`] messages instead so the TUI
//! can draw spinners and byte progress bars itself without writing over the alternate screen.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};

static SINK: LazyLock<Mutex<Option<Sender<ProgressEvent>>>> = LazyLock::new(|| Mutex::new(None));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Progress updates sent from worker threads to the TUI.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Start {
        id: u64,
        label: String,
        total: Option<u64>,
    },
    Update {
        id: u64,
        pos: u64,
        total: Option<u64>,
    },
    Message {
        id: u64,
        label: String,
    },
    Finish {
        id: u64,
    },
}

/// Installs the TUI progress sink; dropping the guard removes it (restoring the normal
/// stderr progress bars).
pub struct SinkGuard;

impl Drop for SinkGuard {
    fn drop(&mut self) {
        if let Ok(mut sink) = SINK.lock() {
            *sink = None;
        }
    }
}

/// Routes progress events to `sender` until the returned guard is dropped. Only one sink is
/// active at a time; installing another replaces the previous sender.
pub fn install_sink(sender: Sender<ProgressEvent>) -> SinkGuard {
    if let Ok(mut sink) = SINK.lock() {
        *sink = Some(sender);
    }
    SinkGuard
}

/// Whether the TUI progress sink is currently installed.
pub fn sink_active() -> bool {
    SINK.lock().map(|sink| sink.is_some()).unwrap_or(false)
}

fn emit(event: ProgressEvent) {
    let Ok(sink) = SINK.lock() else {
        return;
    };
    if let Some(sender) = sink.as_ref() {
        let _ = sender.send(event);
    }
}

#[derive(Clone)]
pub struct Progress {
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    Indicatif(ProgressBar),
    Bridge(Arc<Mutex<BridgeState>>),
}

struct BridgeState {
    id: u64,
    total: Option<u64>,
    pos: u64,
    finished: bool,
}

const SPINNER_TICK_MS: u64 = 100;

fn spinner_bar(message: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template("{spinner:.green} {msg}").expect("valid progress template"),
    );
    pb.set_message(message.to_string());
    pb.enable_steady_tick(Duration::from_millis(SPINNER_TICK_MS));
    pb
}

fn byte_bar(total: u64, message: &str) -> ProgressBar {
    let pb = ProgressBar::new(total);
    let style = ProgressStyle::with_template(
        "{spinner:.green} {msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
    )
    .expect("valid progress template")
    .progress_chars("=>-");
    pb.set_style(style);
    pb.set_message(message.to_string());
    pb.enable_steady_tick(Duration::from_millis(SPINNER_TICK_MS));
    pb
}

impl Progress {
    /// Spinner for an operation without a known total (network requests, parsing, ...).
    pub fn spinner(label: impl Into<String>) -> Self {
        let label = label.into();
        if sink_active() {
            return Self::bridge(label, None);
        }
        Self {
            inner: Inner::Indicatif(spinner_bar(&label)),
        }
    }

    /// Progress bar for byte-oriented work; `total` may be unknown initially.
    pub fn bar(total: Option<u64>, label: impl Into<String>) -> Self {
        let label = label.into();
        if sink_active() {
            return Self::bridge(label, total);
        }
        Self {
            inner: Inner::Indicatif(byte_bar(total.unwrap_or(0), &label)),
        }
    }

    fn bridge(label: String, total: Option<u64>) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        emit(ProgressEvent::Start { id, label, total });
        Self {
            inner: Inner::Bridge(Arc::new(Mutex::new(BridgeState {
                id,
                total,
                pos: 0,
                finished: false,
            }))),
        }
    }

    pub fn set_message(&self, label: impl Into<String>) {
        let label = label.into();
        match &self.inner {
            Inner::Indicatif(pb) => pb.set_message(label),
            Inner::Bridge(state) => {
                if let Ok(state) = state.lock() {
                    if !state.finished {
                        emit(ProgressEvent::Message {
                            id: state.id,
                            label,
                        });
                    }
                }
            }
        }
    }

    pub fn set_length(&self, total: u64) {
        match &self.inner {
            Inner::Indicatif(pb) => pb.set_length(total),
            Inner::Bridge(state) => {
                if let Ok(mut state) = state.lock() {
                    if state.finished {
                        return;
                    }
                    state.total = Some(total);
                    emit(ProgressEvent::Update {
                        id: state.id,
                        pos: state.pos,
                        total: state.total,
                    });
                }
            }
        }
    }

    pub fn set_position(&self, pos: u64) {
        match &self.inner {
            Inner::Indicatif(pb) => pb.set_position(pos),
            Inner::Bridge(state) => {
                if let Ok(mut state) = state.lock() {
                    if state.finished {
                        return;
                    }
                    state.pos = pos;
                    emit(ProgressEvent::Update {
                        id: state.id,
                        pos: state.pos,
                        total: state.total,
                    });
                }
            }
        }
    }

    pub fn inc(&self, delta: u64) {
        match &self.inner {
            Inner::Indicatif(pb) => pb.inc(delta),
            Inner::Bridge(state) => {
                if let Ok(mut state) = state.lock() {
                    if state.finished {
                        return;
                    }
                    state.pos = state.pos.saturating_add(delta);
                    emit(ProgressEvent::Update {
                        id: state.id,
                        pos: state.pos,
                        total: state.total,
                    });
                }
            }
        }
    }

    pub fn finish_and_clear(&self) {
        match &self.inner {
            Inner::Indicatif(pb) => pb.finish_and_clear(),
            Inner::Bridge(state) => finish_bridge(state),
        }
    }

    pub fn abandon(&self) {
        match &self.inner {
            Inner::Indicatif(pb) => pb.abandon(),
            Inner::Bridge(state) => finish_bridge(state),
        }
    }
}

fn finish_bridge(state: &Mutex<BridgeState>) {
    if let Ok(mut state) = state.lock() {
        if !state.finished {
            state.finished = true;
            emit(ProgressEvent::Finish { id: state.id });
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Inner::Bridge(state) = &self.inner {
            finish_bridge(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_reports_start_update_and_single_finish() {
        let (tx, rx) = std::sync::mpsc::channel();
        let guard = install_sink(tx);
        let bar = Progress::bar(Some(100), "downloading x");
        bar.inc(25);
        bar.set_length(200);
        bar.finish_and_clear();
        drop(bar);
        let events: Vec<ProgressEvent> = rx.try_iter().collect();
        assert!(matches!(
            events.first(),
            Some(ProgressEvent::Start {
                label,
                total: Some(100),
                ..
            }) if label == "downloading x"
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::Update {
                pos: 25,
                total: Some(100),
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::Update {
                pos: 25,
                total: Some(200),
                ..
            }
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProgressEvent::Finish { .. }))
                .count(),
            1
        );
        drop(guard);
        assert!(!sink_active());
    }
}
