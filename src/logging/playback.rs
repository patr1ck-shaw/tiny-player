//! File output keeps what explains the picture, not what describes the plumbing.
//!
//! A logged playback used to write every DEBUG line any playback module emitted.
//! Ninety percent of it was libavformat chatter - which demuxer was probed, which
//! packet was dropped - and it pushed the player's own warnings out of the file's
//! byte budget, so the log a user copied back to explain an empty picture was
//! mostly the part that says nothing about the picture.
//!
//! The rule now: WARN and ERROR from any playback module, INFO from the player's
//! own modules, and DEBUG only from the danmaku overlay, whose warnings are the
//! reason the file exists.
use std::fmt;

use super::{Arc, PlaybackFileLog, PlaybackLogMakeWriter};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::{
    Layer,
    fmt::{
        FormatFields, MakeWriter,
        format::{DefaultFields, Writer},
        time::FormatTime,
        writer::EitherWriter,
    },
    layer::Context,
};

/// What this file keeps from one module's event.
///
/// Ordered from quietest to fullest: a module listed as `Warnings` keeps WARN
/// and ERROR, `Info` also keeps INFO, and `Detail` keeps DEBUG as well. Listing
/// the level rather than filtering only by target is what lets the decoder be
/// silenced without silencing the player.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Warnings,
    Info,
    Detail,
}

/// Every module this file knows, with the level it is allowed to reach.
///
/// `tiny_playback::backend` and its children are the decoder. They are the loud
/// ones: at DEBUG they wrote tens of megabytes per episode and nothing any bug
/// report ever needed. Their WARN and ERROR still land, so a failing decode is
/// still explained.
const KEPT: [(&str, Kept); 8] = [
    ("tiny_playback::backend", Kept::Warnings),
    ("tiny_playback::render_host", Kept::Info),
    ("tiny_playback::video_presenter", Kept::Info),
    ("tiny_playback::libplacebo", Kept::Info),
    ("tiny_playback::dovi", Kept::Info),
    ("tiny_player::player", Kept::Detail),
    // The danmaku overlay reports why a loaded track paints nothing through a
    // target of its own. It was left out of this list once, so every "the layer
    // is empty" warning was filtered out of the file and a user copying the log
    // back got a file that could only say the picture was fine.
    ("tiny_player::danmaku", Kept::Detail),
    // The bare module name matches too, whatever prefix the tracing target
    // ended up with: a warning that exists to explain an empty layer must never
    // be filtered out of the file that exists to explain it.
    ("danmaku", Kept::Detail),
];

pub(super) fn is_playback_log_event(metadata: &Metadata<'_>) -> bool {
    if metadata.level() > &Level::DEBUG || !metadata.is_event() {
        return false;
    }
    let kept = KEPT
        .iter()
        .find(|(prefix, _)| matches_target(metadata.target(), prefix))
        .map(|(_, kept)| *kept);
    match kept {
        // A target this file does not know stays out, at every level: it is
        // not part of a playback.
        None => false,
        Some(kept) => level_allowed(*metadata.level(), kept),
    }
}

fn matches_target(target: &str, prefix: &str) -> bool {
    target == prefix
        || target
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.starts_with("::"))
}

/// Whether a level at or below DEBUG survives this module's allowance.
fn level_allowed(level: Level, kept: Kept) -> bool {
    match kept {
        Kept::Warnings => level <= Level::WARN,
        Kept::Info => level <= Level::INFO,
        Kept::Detail => true,
    }
}

pub(super) struct PlaybackFileLayer(pub(super) Arc<PlaybackFileLog>);

impl<S: Subscriber> Layer<S> for PlaybackFileLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        // Capture ownership before formatting. A concurrent playback reset
        // must also discard an event whose field formatter has not returned.
        let make_writer = PlaybackLogMakeWriter(Arc::clone(&self.0));
        if let EitherWriter::A(mut event_writer) = make_writer.make_writer()
            && format_playback_event(Writer::new(&mut event_writer), event).is_err()
        {
            event_writer.buffer.clear();
            eprintln!("failed to format playback debug event");
        }
    }
}

fn format_playback_event(mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
    tracing_subscriber::fmt::time::SystemTime.format_time(&mut writer)?;
    let metadata = event.metadata();
    write!(
        writer,
        " {} {}:{} ",
        metadata.level(),
        metadata.target(),
        metadata.line().unwrap_or(0)
    )?;
    // Keep playback event fields intact without importing context from
    // unrelated parent spans (for example, application HTTP requests).
    DefaultFields::new().format_fields(writer.by_ref(), event)?;
    writeln!(writer)
}
