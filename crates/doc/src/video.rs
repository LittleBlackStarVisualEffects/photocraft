//! Window › Timeline. A document-level playhead over a fixed number of frames at a frame rate.
//! Video layers (Layer › Video Layers) show their content for the current frame; this type is the
//! shared clock. Frame-animation and video-timeline modes both reduce to "which frame is current".

use serde::{Deserialize, Serialize};

use photocraft_raster::Surface;

use crate::{Document, Layer, LayerId};

/// Where a video layer's footage came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, craft_ui_macros::PlainData)]
pub enum VideoSource {
    /// Created blank (Layer › Video Layers › New Blank Video Layer).
    Blank,
    /// Loaded from a file or image sequence.
    File { path: String },
}

/// A video layer's frame stack (Layer › Video Layers). The layer's displayed content surface is a
/// cache of `frames[timeline.current]`, which the engine keeps in sync as the playhead moves.
///
/// Frames are full raster surfaces held in memory and saved in native documents. The
/// optional original footage is kept separately from painted frames for comparison/restore.
#[derive(Clone, Debug, craft_ui_macros::PlainData)]
pub struct VideoData {
    pub frames: Vec<Surface>,
    /// Immutable original footage of a file-backed sequence. COW surfaces share unchanged
    /// pixel tiles with edited frames; blank video layers have no original source.
    pub original_frames: Option<Vec<Surface>>,
    pub source: VideoSource,
    pub fps: f32,
    /// Show the altered (painted) frames rather than the original footage.
    pub show_altered: bool,
    /// The timeline frame footage frame 0 sits on. Negative when the clip begins before the
    /// timeline does.
    pub start: i64,
    /// The first footage frame the clip shows.
    pub trim_in: usize,
    /// The footage frame the clip stops before; `None` shows the footage to its end.
    pub trim_out: Option<usize>,
}

impl VideoData {
    /// The furthest from the timeline's frame 0 a clip starts, either way: a timeline's greatest
    /// length.
    pub const MAX_START: i64 = 1_000_000;

    pub fn new(frames: Vec<Surface>, fps: f32) -> Self {
        VideoData { frames, original_frames: None, source: VideoSource::Blank, fps, show_altered: true, start: 0, trim_in: 0, trim_out: None }
    }
    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The footage frames the clip shows, `trim_in..end`, inside the footage whatever was stored.
    pub fn shown(&self) -> std::ops::Range<usize> {
        let end = self.trim_out.map_or(self.len(), |out| out.min(self.len()));
        self.trim_in.min(end)..end
    }

    /// The timeline frames the clip covers, end exclusive. The start may be negative.
    pub fn span(&self) -> (i64, i64) {
        let shown = self.shown();
        (self.start.saturating_add(to_i64(shown.start)), self.start.saturating_add(to_i64(shown.end)))
    }

    /// The footage frame shown at timeline frame `at`; `None` outside the clip, where the layer
    /// is empty.
    pub fn frame_at(&self, at: usize) -> Option<usize> {
        let frame = usize::try_from(to_i64(at).checked_sub(self.start)?).ok()?;
        self.shown().contains(&frame).then_some(frame)
    }

    /// The footage frame a document shows for this layer: the one under the playhead, or without
    /// a timeline the first one the clip shows.
    pub fn frame_shown(&self, timeline: Option<&Timeline>) -> Option<usize> {
        match timeline {
            Some(t) => self.frame_at(t.current),
            None => Some(self.shown().start).filter(|i| *i < self.len()),
        }
    }

    /// The timeline frame footage frame `frame` sits on, when it is on the timeline at all.
    pub fn timeline_frame(&self, frame: usize) -> Option<usize> {
        usize::try_from(self.start.checked_add(to_i64(frame))?).ok()
    }
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

// Surfaces aren't `PartialEq` (and pixel comparison would be pointless here), so compare the stack
// by shape, not contents — enough for change detection.
impl PartialEq for VideoData {
    fn eq(&self, o: &Self) -> bool {
        self.frames.len() == o.frames.len()
            && self.original_frames.as_ref().map(Vec::len) == o.original_frames.as_ref().map(Vec::len)
            && self.source == o.source
            && self.fps == o.fps
            && self.show_altered == o.show_altered
            && self.start == o.start
            && self.trim_in == o.trim_in
            && self.trim_out == o.trim_out
    }
}

/// The document timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, craft_ui_macros::PlainData)]
pub struct Timeline {
    /// Frames per second.
    pub fps: f32,
    /// Total number of frames (>= 1).
    pub duration: usize,
    /// The playhead (0-based frame index).
    pub current: usize,
    /// Work-area start frame (inclusive).
    #[serde(default)]
    pub work_start: usize,
    /// Work-area end frame (exclusive).
    pub work_end: usize,
    /// The number shown for frame 0: frame `n` is numbered `start_number + n`, as the files of a
    /// plate are (1001 for most). Files saved before it open with 0.
    #[serde(default)]
    pub start_number: i64,
    /// Loop Playback: play the work area again when it ends, instead of stopping on its last frame.
    #[serde(default = "yes")]
    pub loop_playback: bool,
}

fn yes() -> bool {
    true
}

impl Timeline {
    /// The largest start number, either way from 0.
    pub const MAX_START_NUMBER: i64 = 1_000_000_000;

    pub fn new(duration: usize, fps: f32) -> Self {
        let d = duration.max(1);
        Timeline { fps: valid_fps(fps), duration: d, current: 0, work_start: 0, work_end: d, start_number: 0, loop_playback: true }
    }

    /// The number of frame `frame`.
    pub fn number_of(&self, frame: usize) -> i64 {
        self.start_number.saturating_add(i64::try_from(frame).unwrap_or(i64::MAX))
    }

    /// The frame numbered `number`, on the first or last frame when the number is outside the
    /// timeline.
    pub fn frame_of(&self, number: i64) -> usize {
        let last = self.duration.saturating_sub(1);
        usize::try_from(number.saturating_sub(self.start_number)).map_or(0, |frame| frame.min(last))
    }

    /// Make room for `frames` more frames before frame 0: the start number drops by as many, and
    /// the playhead and the work area keep their frame numbers. A work area over the whole
    /// timeline still covers all of it.
    pub fn grow_front(&mut self, frames: usize) {
        let whole = self.work_start == 0 && self.work_end >= self.duration;
        self.duration = self.duration.saturating_add(frames);
        self.current = self.current.saturating_add(frames);
        self.start_number = self.start_number.saturating_sub(i64::try_from(frames).unwrap_or(i64::MAX));
        if whole {
            self.work_end = self.duration;
        } else {
            self.work_start = self.work_start.saturating_add(frames);
            self.work_end = self.work_end.saturating_add(frames);
        }
    }

    /// Keep every index inside `0..duration` and the work area non-empty.
    pub fn clamp(&mut self) {
        self.duration = self.duration.max(1);
        self.fps = valid_fps(self.fps);
        self.current = self.current.min(self.duration - 1);
        self.work_start = self.work_start.min(self.duration - 1);
        self.work_end = self.work_end.clamp(self.work_start + 1, self.duration);
        self.start_number = self.start_number.clamp(-Self::MAX_START_NUMBER, Self::MAX_START_NUMBER);
    }

    /// Move the playhead `delta` frames, stopping at the first and last frame. Saturating, so it's
    /// safe on any stored timeline, even one loaded with `duration` 0 or `usize::MAX` (#1009).
    pub fn step(&mut self, delta: i64) {
        let n = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
        let moved = if delta < 0 { self.current.saturating_sub(n) } else { self.current.saturating_add(n) };
        self.current = moved.min(self.duration.saturating_sub(1));
    }

    /// Playhead time in seconds.
    pub fn time(&self) -> f32 {
        self.current as f32 / self.fps.max(1e-3)
    }
}

/// One video track of the timeline: a layer and the part of its clip that is on the timeline, in
/// frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoTrack {
    pub layer: LayerId,
    /// The layer's name, which the track shows.
    pub name: String,
    /// First timeline frame the clip covers.
    pub clip_start: usize,
    /// Frames of the timeline the clip covers; 0 when all of it lies before or after the timeline.
    pub clip_len: usize,
}

/// The video tracks of `doc`'s timeline, top of the stack first: one per layer except the
/// Background, each with one clip. A video layer's clip is where its footage was placed and as long
/// as the footage it shows, cut at the timeline's ends; any other layer's spans the whole timeline.
/// Empty without a timeline.
///
/// The list is read from the layer stack rather than kept beside it, so every layer change, Undo
/// included, updates the tracks in the same step: Layer from Background adds one, Background from
/// Layer removes one. Groups get no track of their own; their layers do.
pub fn layer_tracks(doc: &Document) -> Vec<VideoTrack> {
    fn rec(layers: &[Layer], duration: usize, background: Option<LayerId>, out: &mut Vec<VideoTrack>) {
        for l in layers.iter().rev() {
            if let Some(children) = l.children() {
                rec(children, duration, background, out);
            } else if Some(l.id) != background {
                let (clip_start, clip_end) = l.video.as_ref().map_or((0, duration), |v| {
                    let (start, end) = v.span();
                    let inside = |frame: i64| usize::try_from(frame).map_or(0, |frame| frame.min(duration));
                    (inside(start), inside(end))
                });
                out.push(VideoTrack { layer: l.id, name: l.name.clone(), clip_start, clip_len: clip_end.saturating_sub(clip_start) });
            }
        }
    }
    let mut out = Vec::new();
    if let Some(t) = &doc.timeline {
        rec(&doc.layers, t.duration.max(1), doc.background().map(|b| b.id), &mut out);
    }
    out
}

/// Whether `doc` has a video layer, at any depth. Only the native format keeps the frames of one.
pub fn has_video_layers(doc: &Document) -> bool {
    fn any(layers: &[Layer]) -> bool {
        layers.iter().any(|l| l.video.is_some() || l.children().is_some_and(any))
    }
    any(&doc.layers)
}

/// The frame number the timeline counts from, when that is not 0. A PSD keeps a timeline's rate,
/// length, playhead and work area, but has no place for the numbering. That numbering is the
/// plates': without a video layer nothing lines up with it, so its loss stops no save.
pub fn timeline_numbering(doc: &Document) -> Option<i64> {
    doc.timeline.as_ref().map(|t| t.start_number).filter(|n| *n != 0)
}

/// A usable frame rate: positive and finite, else the 30 fps default.
fn valid_fps(fps: f32) -> f32 {
    if fps.is_finite() && fps > 0.0 { fps } else { 30.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_clamp() {
        let t = Timeline::new(0, 0.0);
        assert_eq!(t.duration, 1);
        assert_eq!(t.fps, 30.0);
        let mut t = Timeline::new(24, 24.0);
        t.current = 100;
        t.work_end = 999;
        t.clamp();
        assert_eq!(t.current, 23);
        assert_eq!(t.work_end, 24);
        assert!((t.time() - 23.0 / 24.0).abs() < 1e-6);
    }

    /// #1009: stepping never panics or leaves the timeline, whatever was stored.
    #[test]
    fn step_saturates_at_both_ends() {
        let mut t = Timeline::new(3, 24.0);
        t.step(-1);
        assert_eq!(t.current, 0);
        t.step(1);
        t.step(i64::MAX);
        assert_eq!(t.current, 2);
        t.step(i64::MIN);
        assert_eq!(t.current, 0);
        for duration in [0, usize::MAX] {
            let mut t = Timeline { fps: f32::INFINITY, duration, current: usize::MAX, work_start: 0, work_end: 0, ..Timeline::new(1, 30.0) };
            t.step(1);
            assert_eq!(t.current, duration.saturating_sub(1));
            t.clamp();
            assert_eq!(t.fps, 30.0);
            assert!(t.current < t.duration);
        }
    }

    #[test]
    fn round_trips() {
        let t = Timeline::new(48, 25.0);
        let j = serde_json::to_string(&t).unwrap();
        assert_eq!(serde_json::from_str::<Timeline>(&j).unwrap(), t);
    }

    /// A timeline saved before frame numbering and Loop Playback opens counting from 0 and looping, as it played then.
    #[test]
    fn a_timeline_saved_without_numbering_counts_from_zero_and_loops() {
        let old: Timeline = serde_json::from_str(r#"{"fps":24.0,"duration":8,"current":2,"work_end":8}"#).unwrap();
        assert_eq!((old.start_number, old.loop_playback, old.number_of(old.current)), (0, true, 2));
    }

    /// The frames a clip shows, from both sides: every timeline frame inside the span names a footage frame the clip
    /// shows, and that footage frame sits back on the same timeline frame.
    #[test]
    fn a_clip_maps_timeline_frames_to_the_footage_frames_it_shows_and_back() {
        let mut clip = VideoData::new(vec![Surface::new(photocraft_color::PixelFormat::RGBA8); 6], 24.0);
        (clip.start, clip.trim_in, clip.trim_out) = (-2, 1, Some(5));
        let (start, end) = clip.span();
        assert_eq!((start, end), (-1, 3), "footage frames 1..5 from two frames before the timeline");
        for at in 0..8usize {
            let inside = i64::try_from(at).is_ok_and(|at| (start..end).contains(&at));
            let frame = clip.frame_at(at);
            assert_eq!(frame.is_some(), inside, "timeline frame {at}");
            if let Some(frame) = frame {
                assert!(clip.shown().contains(&frame));
                assert_eq!(clip.timeline_frame(frame), Some(at));
            }
        }
        // A trim past the footage (a file edited by hand, shorter footage) shows what there is.
        clip.trim_out = Some(99);
        assert_eq!(clip.shown(), 1..6);
    }

    /// Growing at the front renumbers the first frame and moves the playhead and the work area with their frames.
    #[test]
    fn growing_at_the_front_keeps_every_frame_on_its_number() {
        let mut t = Timeline::new(8, 24.0);
        (t.start_number, t.current, t.work_start, t.work_end) = (1001, 3, 2, 6);
        let numbers = |t: &Timeline| (t.number_of(t.current), t.number_of(t.work_start), t.number_of(t.work_end));
        let before = numbers(&t);
        t.grow_front(2);
        assert_eq!((t.start_number, t.duration), (999, 10));
        assert_eq!(numbers(&t), before);
        assert_eq!(t.frame_of(1001), 2);
    }
}
