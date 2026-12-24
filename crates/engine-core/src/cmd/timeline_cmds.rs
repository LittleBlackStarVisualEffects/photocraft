//! Window › Timeline: create and drive the document timeline (playhead over N frames at a frame
//! rate). Navigation doesn't add history steps and leaves a saved document saved: the playhead is
//! view state. Video layers (Layer › Video Layers) read `current` to show the frame their clip
//! puts there. Frames are numbered from `startNumber`, as the files of a plate are. Headless and
//! scriptable so agents can render frame ranges.

use std::sync::Arc;

use photocraft_doc::{Document, Layer, Timeline};
use serde_json::{Value, json};

use crate::commands::CommandSpec;
use crate::{EngineError, Result, Session};

/// Longest timeline, in frames: every frame becomes a surface in a new video layer and a file in
/// Render Video, so `duration` is capped well before it can exhaust memory or overflow (#1009).
pub(crate) const MAX_DURATION: usize = 1_000_000;
/// Highest frame rate; larger values only come from mistakes and become `inf` as `f32` (#1009).
const MAX_FPS: f32 = 1000.0;

fn has_doc(s: &Session) -> std::result::Result<(), String> {
    s.active().map(|_| ()).ok_or_else(|| "no document".into())
}

fn has_timeline(s: &Session) -> std::result::Result<(), String> {
    match s.active() {
        Some(d) if d.doc.timeline.is_some() => Ok(()),
        Some(_) => Err("no timeline (create one first)".into()),
        None => Err("no document".into()),
    }
}

/// What a timeline change is to the document.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The playhead moved. A saved document stays saved.
    Playhead,
    /// A setting changed (rate, length, work area, numbering, looping): the document is modified.
    Setting,
}

/// Change the document timeline without a history step (navigation / settings).
fn with_timeline(s: &mut Session, change: Change, f: impl FnOnce(&mut Timeline)) -> Result<Value> {
    let st = s.active_mut().ok_or(EngineError::NoDocument)?;
    let before = Arc::clone(&st.doc);
    let generation = photocraft_raster::spill::read_error_generation();
    let mut doc = (*st.doc).clone();
    crate::video_cmds::store(&mut doc);
    if let Some(t) = &mut doc.timeline {
        f(t);
        t.clamp();
    }
    crate::video_cmds::sync(&mut doc);
    // Storing and syncing video frames bypasses edit_with: apply the same scratch guard.
    photocraft_raster::spill::check_since(generation).and_then(|()| doc.scratch_health()).map_err(EngineError::Other)?;
    *st.doc_mut() = Arc::new(doc);
    match change {
        Change::Playhead => {
            st.bump_playhead_revision();
            s.playhead_moved(before.id, &before);
        }
        Change::Setting => st.bump_revision(false),
    }
    reply(s)
}

fn bad(cmd: &str, msg: String) -> EngineError {
    EngineError::BadParams { cmd: cmd.into(), msg }
}

/// A param that is given: present and not `null`.
fn given<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    p.get(key).filter(|v| !v.is_null())
}

/// The optional `duration` param, rejected unless it's a whole number in `1..=MAX_DURATION`.
/// Before #1009 any `u64` was kept and stepping panicked on it.
fn duration_param(cmd: &str, p: &Value) -> Result<Option<usize>> {
    let Some(v) = given(p, "duration") else { return Ok(None) };
    v.as_u64()
        .and_then(|d| usize::try_from(d).ok())
        .filter(|d| (1..=MAX_DURATION).contains(d))
        .map(Some)
        .ok_or_else(|| bad(cmd, format!("`duration` must be a whole number of frames from 1 to {MAX_DURATION}, got {v}")))
}

/// The optional `fps` param, rejected unless it's a finite number in `(0, MAX_FPS]` (#1009).
pub(crate) fn fps_param(cmd: &str, p: &Value) -> Result<Option<f32>> {
    let Some(v) = given(p, "fps") else { return Ok(None) };
    v.as_f64()
        .filter(|f| f.is_finite() && *f > 0.0 && *f <= f64::from(MAX_FPS))
        .map(|f| Some(f as f32))
        .ok_or_else(|| bad(cmd, format!("`fps` must be a number above 0 and at most {MAX_FPS}, got {v}")))
}

/// An optional frame-number param (`startNumber`, `number`): a whole number no further from 0
/// than [`Timeline::MAX_START_NUMBER`].
pub(crate) fn number_param(cmd: &str, p: &Value, key: &str) -> Result<Option<i64>> {
    let Some(v) = given(p, key) else { return Ok(None) };
    let max = Timeline::MAX_START_NUMBER;
    v.as_i64().filter(|n| (-max..=max).contains(n)).map(Some).ok_or_else(|| bad(cmd, format!("`{key}` must be a whole number from -{max} to {max}, got {v}")))
}

/// An optional timeline-frame param (`frame`, `workStart`, `workEnd`): a whole number from 0.
/// One past the timeline's end is not an error; the timeline keeps it inside.
fn frame_param(cmd: &str, p: &Value, key: &str) -> Result<Option<usize>> {
    let Some(v) = given(p, key) else { return Ok(None) };
    v.as_u64().map(|f| Some(usize::try_from(f).unwrap_or(usize::MAX))).ok_or_else(|| bad(cmd, format!("`{key}` must be a whole number of frames from 0, got {v}")))
}

/// A place on the timeline as a command names it.
#[derive(Clone, Copy)]
enum Place {
    /// A timeline frame, from 0.
    Frame(usize),
    /// A frame number, counted from the timeline's start number.
    Number(i64),
}

impl Place {
    /// The `frame` or `number` param; `None` when neither is given.
    fn param(cmd: &str, p: &Value) -> Result<Option<Place>> {
        match (frame_param(cmd, p, "frame")?, number_param(cmd, p, "number")?) {
            (Some(_), Some(_)) => Err(bad(cmd, "give `frame` (a timeline frame from 0) or `number` (a frame number), not both".into())),
            (Some(frame), None) => Ok(Some(Place::Frame(frame))),
            (None, Some(number)) => Ok(Some(Place::Number(number))),
            (None, None) => Ok(None),
        }
    }

    fn frame(self, t: &Timeline) -> usize {
        match self {
            Place::Frame(frame) => frame.min(t.duration.saturating_sub(1)),
            Place::Number(number) => t.frame_of(number),
        }
    }
}

/// The length and rate a new timeline takes from the document's video layers: long enough for
/// every clip, at the rate of the topmost video layer.
fn footage_defaults(doc: &Document) -> (Option<usize>, Option<f32>) {
    fn rec(layers: &[Layer], len: &mut Option<usize>, fps: &mut Option<f32>) {
        for l in layers.iter().rev() {
            if let Some(v) = &l.video {
                *len = Some(len.unwrap_or(0).max(crate::video_cmds::clip_end(v)));
                fps.get_or_insert(v.fps);
            }
            if let Some(children) = l.children() {
                rec(children, len, fps);
            }
        }
    }
    let (mut len, mut fps) = (None, None);
    rec(&doc.layers, &mut len, &mut fps);
    (len.filter(|n| (1..=MAX_DURATION).contains(n)), fps)
}

fn create(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "timeline.create";
    let duration = duration_param(CMD, p)?;
    let fps = fps_param(CMD, p)?;
    let start_number = number_param(CMD, p, "startNumber")?.unwrap_or(0);
    s.edit("Create Video Timeline", |doc, _| {
        crate::video_cmds::store(doc);
        let (footage_len, footage_fps) = footage_defaults(doc);
        let mut t = Timeline::new(duration.or(footage_len).unwrap_or(30), fps.or(footage_fps).unwrap_or(30.0));
        t.start_number = start_number;
        doc.timeline = Some(t);
        crate::video_cmds::sync(doc);
        Ok(())
    })?;
    reply(s)
}

fn delete(s: &mut Session) -> Result<Value> {
    s.edit("Delete Timeline", |doc, _| {
        crate::video_cmds::store(doc);
        doc.timeline = None;
        crate::video_cmds::sync(doc);
        Ok(())
    })?;
    reply(s)
}

fn set_frame(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "timeline.setFrame";
    let place = Place::param(CMD, p)?
        .ok_or_else(|| bad(CMD, "need `frame` (a timeline frame from 0) or `number` (a frame number, counted from `startNumber`)".into()))?;
    with_timeline(s, Change::Playhead, |t| t.current = place.frame(t))
}

fn step(s: &mut Session, delta: i64) -> Result<Value> {
    with_timeline(s, Change::Playhead, |t| t.step(delta))
}

fn first_frame(s: &mut Session) -> Result<Value> {
    with_timeline(s, Change::Playhead, |t| t.current = 0)
}

fn last_frame(s: &mut Session) -> Result<Value> {
    with_timeline(s, Change::Playhead, |t| t.current = t.duration.saturating_sub(1))
}

/// Start the work area on a frame (the playhead's when none is named). It keeps its end unless
/// that would leave it empty.
fn set_work_start(s: &mut Session, p: &Value) -> Result<Value> {
    let place = Place::param("timeline.setWorkAreaStart", p)?;
    with_timeline(s, Change::Setting, |t| {
        t.work_start = place.map_or(t.current, |place| place.frame(t));
        t.work_end = t.work_end.max(t.work_start.saturating_add(1));
    })
}

/// End the work area on a frame (the playhead's when none is named), which stays inside it. It
/// keeps its start unless that would leave it empty.
fn set_work_end(s: &mut Session, p: &Value) -> Result<Value> {
    let place = Place::param("timeline.setWorkAreaEnd", p)?;
    with_timeline(s, Change::Setting, |t| {
        let last = place.map_or(t.current, |place| place.frame(t));
        t.work_end = last.saturating_add(1);
        t.work_start = t.work_start.min(last);
    })
}

fn reset_work_area(s: &mut Session) -> Result<Value> {
    with_timeline(s, Change::Setting, |t| {
        t.work_start = 0;
        t.work_end = t.duration;
    })
}

fn toggle_loop(s: &mut Session) -> Result<Value> {
    with_timeline(s, Change::Setting, |t| t.loop_playback = !t.loop_playback)
}

fn set_props(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "timeline.setProps";
    let fps = fps_param(CMD, p)?;
    let duration = duration_param(CMD, p)?;
    let work_start = frame_param(CMD, p, "workStart")?;
    let work_end = frame_param(CMD, p, "workEnd")?;
    let start_number = number_param(CMD, p, "startNumber")?;
    let loop_playback = match given(p, "loop") {
        Some(v) => Some(v.as_bool().ok_or_else(|| bad(CMD, format!("`loop` must be true or false, got {v}")))?),
        None => None,
    };
    with_timeline(s, Change::Setting, |t| {
        if let Some(fps) = fps {
            t.fps = fps;
        }
        if let Some(d) = duration {
            // A work area that reached the old end follows the new one, as in
            // `video_cmds::grow_duration` (#4170); a shrink is left to `Timeline::clamp`.
            if t.work_end >= t.duration {
                t.work_end = d;
            }
            t.duration = d;
        }
        if let Some(ws) = work_start {
            t.work_start = ws;
        }
        if let Some(we) = work_end {
            t.work_end = we;
        }
        if let Some(n) = start_number {
            t.start_number = n;
        }
        if let Some(on) = loop_playback {
            t.loop_playback = on;
        }
    })
}

/// The timeline as every reply describes it. `playing` is the engine's own answer, which has no
/// playback; the app's control channel reports its Timeline panel's instead.
pub(crate) fn timeline_json(t: &Timeline) -> Value {
    json!({
        "fps": t.fps,
        "duration": t.duration,
        "current": t.current,
        "workStart": t.work_start,
        "workEnd": t.work_end,
        "time": t.time(),
        "startNumber": t.start_number,
        "loop": t.loop_playback,
        "playing": false,
    })
}

/// What a command that changed the timeline answers: the timeline without its tracks.
fn reply(s: &Session) -> Result<Value> {
    let st = s.active().ok_or(EngineError::NoDocument)?;
    Ok(json!({"timeline": st.doc.timeline.as_ref().map(timeline_json)}))
}

fn info(s: &Session) -> Result<Value> {
    let st = s.active().ok_or(EngineError::NoDocument)?;
    Ok(match &st.doc.timeline {
        Some(t) => {
            let mut timeline = timeline_json(t);
            timeline["tracks"] = Value::from(tracks(&st.doc, t));
            json!({"timeline": timeline})
        }
        None => json!({"timeline": null}),
    })
}

/// The timeline's tracks top to bottom, as the panel lists them: a video track per layer (the
/// Background left out), then the empty audio track. A video layer's track says where its clip
/// is: `start` and `end` are the timeline frames it covers after trimming (end exclusive, and
/// either may be outside the timeline), `altered` the timeline frames whose footage was painted
/// on. `clip` is the older description, kept for clients that read it: a clip from frame 0 as
/// long as the footage, cut at the timeline's end.
fn tracks(doc: &Document, t: &Timeline) -> Vec<Value> {
    let video = photocraft_doc::layer_tracks(doc).into_iter().map(|track| {
        let layer = doc.layer(track.layer);
        let Some((l, v)) = layer.and_then(|l| l.video.as_ref().map(|v| (l, v))) else {
            return json!({"kind": "video", "name": track.name, "layer": track.layer.0, "clip": {"start": 0, "length": t.duration}});
        };
        let (start, end) = v.span();
        let altered: Vec<usize> = crate::video_cmds::altered_frames(l, Some(t)).into_iter().filter_map(|frame| v.timeline_frame(frame)).collect();
        json!({
            "kind": "video",
            "name": track.name,
            "layer": track.layer.0,
            "layerId": track.layer.0,
            "visible": l.visible,
            "frames": v.len(),
            "start": start,
            "end": end,
            "trimIn": v.trim_in,
            "trimOut": v.trim_out,
            "altered": altered,
            "clip": {"start": 0, "length": v.len().min(t.duration)},
        })
    });
    video.chain([json!({"kind": "audio", "name": AUDIO_TRACK, "layer": null, "clip": null})]).collect()
}

/// The name of the timeline's audio track, which holds no clips.
const AUDIO_TRACK: &str = "Audio Track";

macro_rules! spec {
    ($id:expr, $label:expr, $params:expr, $en:expr, $run:expr) => {
        CommandSpec { id: $id, label: $label, menu: &[], shortcut: None, params: $params, enabled: $en, journal: false, run: $run }
    };
}

/// `{frame?, number?}`: a place on the timeline, the playhead's when neither is given.
const PLACE_OR_PLAYHEAD: &str = r#"{"frame":int? (a timeline frame from 0; default: the playhead's),"number":int? (a frame number, counted from startNumber)} → {timeline}"#;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        spec!(
            "timeline.create",
            "Create Video Timeline",
            r#"{"duration":int? (frames, 1 to 1000000; default: as long as the video layers' clips, else 30),"fps":number? (above 0, at most 1000; default: the top video layer's rate, else 30),"startNumber":int? (the number of frame 0; default 0)} → {timeline}"#,
            has_doc,
            |s, p| create(s, p)
        ),
        spec!("timeline.delete", "Delete Timeline", "{} → {timeline:null}", has_timeline, |s, _| delete(s)),
        spec!(
            "timeline.setFrame",
            "Go to Frame",
            r#"{"frame":int? (a timeline frame from 0),"number":int? (a frame number, counted from startNumber; give one of the two)} → {timeline}"#,
            has_timeline,
            |s, p| set_frame(s, p)
        ),
        spec!("timeline.nextFrame", "Next Frame", "{} → {timeline}", has_timeline, |s, _| step(s, 1)),
        spec!("timeline.previousFrame", "Previous Frame", "{} → {timeline}", has_timeline, |s, _| step(s, -1)),
        spec!("timeline.firstFrame", "Go to First Frame", "{} → {timeline}", has_timeline, |s, _| first_frame(s)),
        spec!("timeline.lastFrame", "Go to Last Frame", "{} → {timeline}", has_timeline, |s, _| last_frame(s)),
        spec!("timeline.back10Frames", "Go Back 10 Frames", "{} → {timeline}", has_timeline, |s, _| step(s, -10)),
        spec!("timeline.forward10Frames", "Go Forward 10 Frames", "{} → {timeline}", has_timeline, |s, _| step(s, 10)),
        spec!("timeline.setWorkAreaStart", "Set Start of Work Area", PLACE_OR_PLAYHEAD, has_timeline, |s, p| set_work_start(s, p)),
        spec!("timeline.setWorkAreaEnd", "Set End of Work Area", PLACE_OR_PLAYHEAD, has_timeline, |s, p| set_work_end(s, p)),
        spec!("timeline.resetWorkArea", "Reset Work Area", "{} → {timeline}", has_timeline, |s, _| reset_work_area(s)),
        spec!("timeline.toggleLoop", "Loop Playback", "{} → {timeline}", has_timeline, |s, _| toggle_loop(s)),
        spec!(
            "timeline.setProps",
            "Timeline Settings",
            r#"{"fps":number? (above 0, at most 1000),"duration":int? (frames, 1 to 1000000),"workStart":int? (a timeline frame from 0),"workEnd":int? (the timeline frame the work area stops before),"startNumber":int? (the number of frame 0),"loop":bool? (Loop Playback)} → {timeline}"#,
            has_timeline,
            |s, p| set_props(s, p)
        ),
        spec!(
            "timeline.info",
            "Timeline Info",
            "{} → {timeline:{fps, duration, current, workStart, workEnd, time, startNumber, loop, playing, tracks:[{kind, name, layer, clip:{start, length}}; a video layer's also has layerId, visible, frames, start, end, trimIn, trimOut, altered]}}",
            has_doc,
            |s, _| info(s)
        ),
    ]
}

#[cfg(test)]
#[path = "timeline_layer_tracks_tests.rs"]
mod layer_tracks_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_navigate_delete() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 16, "height": 16})).unwrap();
        assert_eq!(s.execute("timeline.info", json!({})).unwrap()["timeline"], Value::Null);
        let r = s.execute("timeline.create", json!({"duration": 24, "fps": 24.0})).unwrap();
        assert_eq!(r["timeline"]["duration"], 24);
        assert_eq!(r["timeline"]["current"], 0);
        // Navigate.
        s.execute("timeline.setFrame", json!({"frame": 10})).unwrap();
        s.execute("timeline.nextFrame", json!({})).unwrap();
        assert_eq!(s.execute("timeline.info", json!({})).unwrap()["timeline"]["current"], 11);
        s.execute("timeline.previousFrame", json!({})).unwrap();
        assert_eq!(s.execute("timeline.info", json!({})).unwrap()["timeline"]["current"], 10);
        // Clamp beyond the end.
        let r = s.execute("timeline.setFrame", json!({"frame": 999})).unwrap();
        assert_eq!(r["timeline"]["current"], 23);
        // Props.
        s.execute("timeline.setProps", json!({"fps": 30.0})).unwrap();
        assert_eq!(s.execute("timeline.info", json!({})).unwrap()["timeline"]["fps"], 30.0);
        // Delete.
        s.execute("timeline.delete", json!({})).unwrap();
        assert_eq!(s.execute("timeline.info", json!({})).unwrap()["timeline"], Value::Null);
    }

    /// The document's timeline, revision and history depth, to show a rejected command changed nothing.
    fn snapshot(s: &Session) -> (Option<Timeline>, u64, usize) {
        let st = s.active().unwrap();
        (st.doc.timeline.clone(), st.revision, st.history.past_len())
    }

    fn current(s: &mut Session) -> Value {
        s.execute("timeline.info", json!({})).unwrap()["timeline"]["current"].clone()
    }

    /// #1009: `timeline.create` kept any `duration` (even `u64::MAX`) and `fps`, and stepping then
    /// panicked in `i64::clamp`. Bad values are now rejected before anything changes.
    #[test]
    fn create_rejects_out_of_range_params() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        s.execute("timeline.create", json!({"duration": 24, "fps": 24.0})).unwrap();
        s.execute("timeline.setFrame", json!({"frame": 5})).unwrap();
        let before = snapshot(&s);
        let too_long = MAX_DURATION as u64 + 1;
        for p in [
            json!({"duration": 0}),
            json!({"duration": u64::MAX}),
            json!({"duration": i64::MAX as u64 + 1}),
            json!({"duration": too_long}),
            json!({"duration": -1}),
            json!({"duration": 2.5}),
            json!({"duration": "24"}),
            json!({"fps": 0.0}),
            json!({"fps": -24.0}),
            json!({"fps": MAX_FPS as f64 + 1.0}),
            json!({"fps": 1e300}),
            json!({"fps": "fast"}),
        ] {
            let e = s.execute("timeline.create", p.clone()).expect_err(&format!("{p} must be rejected"));
            assert!(matches!(e, EngineError::BadParams { .. }), "{p}: {e}");
            assert_eq!(snapshot(&s), before, "{p}: nothing changes");
        }
        // The issue's repro: stepping still works on the surviving timeline.
        s.execute("timeline.nextFrame", json!({})).unwrap();
        assert_eq!(current(&mut s), 6);
        s.execute("timeline.previousFrame", json!({})).unwrap();
        assert_eq!(current(&mut s), 5);
        // Control: the largest accepted values still create a timeline that steps at both ends.
        let r = s.execute("timeline.create", json!({"duration": MAX_DURATION, "fps": MAX_FPS as f64})).unwrap();
        assert_eq!(r["timeline"]["duration"], MAX_DURATION);
        s.execute("timeline.previousFrame", json!({})).unwrap();
        assert_eq!(current(&mut s), 0);
        s.execute("timeline.setFrame", json!({"frame": MAX_DURATION})).unwrap();
        s.execute("timeline.nextFrame", json!({})).unwrap();
        assert_eq!(current(&mut s), MAX_DURATION - 1);
        // Control: `null` means "use the default", as before.
        let r = s.execute("timeline.create", json!({"duration": null, "fps": null})).unwrap();
        assert_eq!((r["timeline"]["duration"].as_u64(), r["timeline"]["fps"].as_f64()), (Some(30), Some(30.0)));
    }

    /// #1009: `timeline.setProps` could store the same out-of-range `duration` and `fps`.
    #[test]
    fn set_props_rejects_out_of_range_params() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        s.execute("timeline.create", json!({"duration": 24, "fps": 24.0})).unwrap();
        let before = snapshot(&s);
        for p in [json!({"duration": 0}), json!({"duration": u64::MAX}), json!({"fps": 0.0}), json!({"fps": -1.0}), json!({"fps": 30.0, "duration": 0})] {
            let e = s.execute("timeline.setProps", p.clone()).expect_err(&format!("{p} must be rejected"));
            assert!(matches!(e, EngineError::BadParams { .. }), "{p}: {e}");
            assert_eq!(snapshot(&s), before, "{p}: nothing changes");
        }
        s.execute("timeline.nextFrame", json!({})).unwrap();
        assert_eq!(current(&mut s), 1);
    }

    /// A longer `duration` moves a work area that reached the old end to the new end, like
    /// `video_cmds::grow_duration` (#4170); a narrowed one and an explicit `workEnd` stay put.
    #[test]
    fn set_props_longer_duration_moves_full_work_area() {
        let work = |r: &Value| (r["timeline"]["workStart"].as_u64(), r["timeline"]["workEnd"].as_u64());
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        s.execute("timeline.create", json!({"duration": 30})).unwrap();
        let r = s.execute("timeline.setProps", json!({"duration": 60})).unwrap();
        assert_eq!(work(&r), (Some(0), Some(60)), "the full work area follows the new end");
        let r = s.execute("timeline.setProps", json!({"duration": 90, "workEnd": 45})).unwrap();
        assert_eq!(work(&r), (Some(0), Some(45)), "an explicit workEnd wins");
        s.execute("timeline.setProps", json!({"workStart": 2, "workEnd": 10})).unwrap();
        let r = s.execute("timeline.setProps", json!({"duration": 120})).unwrap();
        assert_eq!(work(&r), (Some(2), Some(10)), "a narrowed work area stays put");
    }

    /// #1009: a timeline stored with `duration` 0 or `u64::MAX` (an old or hand-edited file) steps
    /// without panicking and lands on a valid frame.
    #[test]
    fn step_is_safe_on_any_stored_timeline() {
        for duration in [0, 1, usize::MAX] {
            for current in [0, usize::MAX] {
                for (cmd, delta) in [("timeline.nextFrame", 1i64), ("timeline.previousFrame", -1)] {
                    let mut s = crate::session();
                    s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
                    let st = s.active_mut().unwrap();
                    let mut doc = (*st.doc).clone();
                    doc.timeline = Some(Timeline { fps: f32::NAN, duration, current, work_start: usize::MAX, work_end: 0, ..Timeline::new(1, 30.0) });
                    *st.doc_mut() = Arc::new(doc);
                    let r = s.execute(cmd, json!({})).unwrap_or_else(|e| panic!("{cmd} d={duration} c={current}: {e}"));
                    let t = &r["timeline"];
                    let d = t["duration"].as_u64().unwrap();
                    let c = t["current"].as_u64().unwrap();
                    assert!(d >= 1 && c < d, "{cmd} d={duration} c={current}: {t}");
                    if duration == usize::MAX && current == 0 {
                        assert_eq!(c, if delta > 0 { 1 } else { 0 });
                    }
                }
            }
        }
    }

    #[test]
    fn navigation_without_timeline_errors() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        assert!(s.execute("timeline.setFrame", json!({"frame": 1})).is_err());
    }

    fn saved_session() -> Session {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        s.execute("timeline.create", json!({"duration": 12, "fps": 24})).unwrap();
        let st = s.active_mut().unwrap();
        st.saved_revision = st.revision;
        s
    }

    /// The playhead is where the artist looks, not part of the work: scrubbing a saved document must not ask to
    /// save it again, while a changed setting must.
    #[test]
    fn moving_the_playhead_keeps_a_saved_document_saved_and_a_setting_does_not() {
        let mut s = saved_session();
        let steps = s.active().unwrap().history.past_len();
        for (id, params) in [("timeline.setFrame", json!({"frame": 5})), ("timeline.nextFrame", json!({})), ("timeline.lastFrame", json!({}))] {
            s.execute(id, params).unwrap();
            assert!(!s.active().unwrap().is_dirty(), "{id}");
        }
        assert_eq!(s.active().unwrap().history.past_len(), steps, "no history step either");
        s.execute("timeline.setProps", json!({"startNumber": 1001})).unwrap();
        assert!(s.active().unwrap().is_dirty());
        // In a document with unsaved work a playhead move doesn't mark it saved.
        s.execute("timeline.setFrame", json!({"frame": 2})).unwrap();
        assert!(s.active().unwrap().is_dirty());
    }

    /// Saving a long plate takes a while, and the artist scrubs or plays meanwhile: the save's result was thrown
    /// away as made from another document, and the document stayed unsaved though its file was written.
    #[test]
    fn a_playhead_move_leaves_a_running_save_alone_and_a_changed_setting_does_not() {
        for (id, params, saves) in [("timeline.setFrame", json!({"frame": 5}), true), ("timeline.setProps", json!({"startNumber": 1001}), false)] {
            let mut s = saved_session();
            s.execute("timeline.setProps", json!({"fps": 25})).unwrap();
            let written = s.active().unwrap().revision;
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let started = s.start_job("file.save", json!({}), "Saving", true, move |_| gate.recv().map_err(|_| EngineError::Cancelled), |_, ()| Ok(json!(null)));
            let crate::jobs::Started::Job(job) = started.unwrap() else { panic!("the save ran inline") };
            s.execute(id, params).unwrap();
            // A second move, and one back: every document in between is the one that was written.
            s.execute("timeline.nextFrame", json!({})).unwrap();
            release.send(()).unwrap();
            assert_eq!(s.wait_job(job).is_ok(), saves, "{id}");
            s.active_mut().unwrap().mark_saved_at(written);
            assert_eq!(!s.active().unwrap().is_dirty(), saves, "{id}: only the playhead moved since the save started");
        }
        // Another job's result goes onto the frame it started on, so the playhead does not move under it.
        let mut s = saved_session();
        let doc = s.active().unwrap().doc.id;
        assert!(s.playhead_held(doc).is_none());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let started =
            s.start_job("filter.blur.gaussianBlur", json!({}), "Blur", true, move |_| gate.recv().map_err(|_| EngineError::Cancelled), |_, ()| Ok(json!(null)));
        let crate::jobs::Started::Job(job) = started.unwrap() else { panic!("the filter ran inline") };
        assert!(s.playhead_held(doc).is_some());
        release.send(()).unwrap();
        s.wait_job(job).unwrap();
        assert!(s.playhead_held(doc).is_none());
    }

    #[test]
    fn frame_numbers_count_from_the_start_number() {
        let mut s = saved_session();
        s.execute("timeline.setProps", json!({"startNumber": 1001})).unwrap();
        assert_eq!(s.execute("timeline.setFrame", json!({"number": 1004})).unwrap()["timeline"]["current"], 3);
        assert_eq!(s.execute("timeline.setFrame", json!({"number": 5})).unwrap()["timeline"]["current"], 0, "a number before the timeline lands on its first frame");
        assert!(s.execute("timeline.setFrame", json!({"frame": 1, "number": 1002})).is_err(), "one or the other");
        // The work area's end is the frame after the playhead's: the playhead's own frame is inside it.
        s.execute("timeline.setFrame", json!({"frame": 7})).unwrap();
        let t = s.execute("timeline.setWorkAreaEnd", json!({})).unwrap()["timeline"].clone();
        assert_eq!((t["workStart"].as_u64(), t["workEnd"].as_u64()), (Some(0), Some(8)), "{t}");
    }

    #[test]
    fn creating_and_deleting_a_timeline_are_history_steps() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8})).unwrap();
        s.execute("timeline.create", json!({"duration": 12, "fps": 24, "startNumber": 1001})).unwrap();
        s.execute("timeline.delete", json!({})).unwrap();
        assert!(s.active().unwrap().doc.timeline.is_none());
        assert!(s.undo());
        assert_eq!(s.active().unwrap().doc.timeline.as_ref().map(|t| (t.duration, t.start_number)), Some((12, 1001)));
        assert!(s.undo());
        assert!(s.active().unwrap().doc.timeline.is_none());
    }
}
