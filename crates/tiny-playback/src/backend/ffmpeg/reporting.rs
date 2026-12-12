use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

use crate::{
    backend::{BackendEvent, BackendEventKind},
    render_host::PlaybackSessionId,
};

use super::clock::{max_optional_seconds, optional_buffered_value_changed};

/// How often the presented position is reported even when it did not change.
///
/// The stream is frame paced while the picture moves; this is only the heartbeat
/// a consumer needs while a held picture keeps reporting the same position.
///
/// The combined buffer reports gate on the buffered value changing instead: the
/// buffered timeline moves once per demuxed packet, so a heartbeat on top of it
/// would only repeat the same value at the display's expense.
pub(super) const POSITION_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);

/// Smallest position change that is worth a report of its own, in seconds.
///
/// A presented frame is 16 ms apart on a 60 fps title: anything smaller than this
/// is the same position reported twice, not a move.
pub(super) const REPOSITION_EPSILON_SECONDS: f64 = 1.0e-4;

#[derive(Default)]
pub(super) struct PositionReporter {
    last_report: Option<Instant>,
    last_position: Option<f64>,
}

impl PositionReporter {
    /// Report the presented position.
    ///
    /// A frame that was presented is exactly the position the picture is at, so
    /// this reports at most once per frame and never less often than the
    /// heartbeat: the heartbeat is the floor, not the resolution. Gating on it
    /// alone reported a quarter of the presented frames on a 60 fps title, which
    /// left the consumers of this position guessing in between.
    pub(super) fn report(
        &mut self,
        pts_nsecs: u64,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        let position = pts_nsecs as f64 / 1_000_000_000.0;
        let changed = !self
            .last_position
            .is_some_and(|last| (last - position).abs() < REPOSITION_EPSILON_SECONDS);
        // Both a changed position and a due heartbeat report, so the stream is
        // frame paced while it moves and still ticks while the picture holds.
        let due = !self
            .last_report
            .is_some_and(|last| last.elapsed() < POSITION_HEARTBEAT_INTERVAL);
        if !changed && !due {
            return;
        }

        self.last_report = Some(Instant::now());
        self.last_position = Some(position);
        let _ = event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::PositionChanged(position),
        ));
    }
}

pub(super) struct BufferedReporter {
    last_report: Option<Instant>,
    last_buffered_until: Option<f64>,
    video_buffered_until: Option<f64>,
    audio_buffered_until: Option<f64>,
    needs_audio: bool,
    emit_events: bool,
}

impl BufferedReporter {
    pub(super) fn disable_audio(&mut self) {
        self.needs_audio = false;
        self.audio_buffered_until = None;
        self.last_report = None;
    }

    pub(super) fn new_with_events(needs_audio: bool, emit_events: bool) -> Self {
        Self {
            last_report: None,
            last_buffered_until: None,
            video_buffered_until: None,
            audio_buffered_until: None,
            needs_audio,
            emit_events,
        }
    }

    pub(super) fn reset_to(
        &mut self,
        position_seconds: f64,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        let position_seconds = position_seconds.max(0.0);
        self.last_report = None;
        self.last_buffered_until = None;
        self.video_buffered_until = Some(position_seconds);
        self.audio_buffered_until = self.needs_audio.then_some(position_seconds);
        self.report_value(Some(position_seconds), session_id, event_tx);
        self.last_report = None;
    }

    pub(super) fn report_video_timeline_nsecs(
        &mut self,
        timeline_nsecs: u64,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        self.video_buffered_until = Some(max_optional_seconds(
            self.video_buffered_until,
            timeline_nsecs,
        ));
        self.report_combined(session_id, event_tx);
    }

    pub(super) fn report_audio_timeline_nsecs(
        &mut self,
        timeline_nsecs: u64,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        self.audio_buffered_until = Some(max_optional_seconds(
            self.audio_buffered_until,
            timeline_nsecs,
        ));
        self.report_combined(session_id, event_tx);
    }

    pub(super) fn report_combined(
        &mut self,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        // The value gate below already drops a repeat, so there is no heartbeat
        // here: the buffered timeline moves once per demuxed packet, and a
        // repeat would only cost the display a frame.
        let Some(buffered_until) = self.buffered_until() else {
            return;
        };
        let buffered_until = self
            .last_buffered_until
            .map(|last| last.max(buffered_until))
            .unwrap_or(buffered_until);
        self.report_value(Some(buffered_until), session_id, event_tx);
    }

    pub(super) fn buffered_until(&self) -> Option<f64> {
        if self.needs_audio {
            self.video_buffered_until
                .zip(self.audio_buffered_until)
                .map(|(video, audio)| video.min(audio))
        } else {
            self.video_buffered_until
        }
    }

    pub(super) fn report_value(
        &mut self,
        buffered_until: Option<f64>,
        session_id: PlaybackSessionId,
        event_tx: &Sender<BackendEvent>,
    ) {
        if !optional_buffered_value_changed(self.last_buffered_until, buffered_until) {
            return;
        }

        self.last_report = Some(Instant::now());
        self.last_buffered_until = buffered_until;
        if self.emit_events {
            let _ = event_tx.send(BackendEvent::new(
                session_id,
                BackendEventKind::BufferedChanged(buffered_until),
            ));
        }
    }
}
