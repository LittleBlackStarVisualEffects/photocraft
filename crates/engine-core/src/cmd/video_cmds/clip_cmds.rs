//! A video layer's clip: where its footage sits on the timeline and which of its frames it
//! shows. Outside its clip the layer is empty.

use photocraft_doc::LayerId;
use serde_json::{Value, json};

use super::{clip_end, grow_duration, store, sync, video_target};
use crate::{EngineError, Result, Session};

fn bad(cmd: &str, msg: String) -> EngineError {
    EngineError::BadParams { cmd: cmd.into(), msg }
}

/// A footage-frame param: a whole number from 0.
fn footage_frame(cmd: &str, key: &str, v: &Value) -> Result<usize> {
    v.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| bad(cmd, format!("`{key}` must be a footage frame, a whole number from 0, got {v}")))
}

/// `layer.videoLayers.setClip`: move a clip (`start`, the timeline frame its footage frame 0
/// sits on, or `startNumber`, the same as a frame number) and trim it (`trimIn`, the first
/// footage frame shown; `trimOut`, the one it stops before, `null` for the footage's end).
pub(super) fn set_clip(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "layer.videoLayers.setClip";
    if !["start", "startNumber", "trimIn", "trimOut"].iter().any(|key| p.get(key).is_some()) {
        return Err(bad(CMD, "need `start`, `startNumber`, `trimIn` or `trimOut`".into()));
    }
    let max = i64::try_from(crate::timeline_cmds::MAX_DURATION).unwrap_or(i64::MAX);
    let start = match p.get("start").filter(|v| !v.is_null()) {
        Some(v) => Some(v.as_i64().filter(|start| (-max..=max).contains(start)).ok_or_else(|| bad(CMD, format!("`start` must be a timeline frame, a whole number from -{max} to {max}, got {v}")))?),
        None => None,
    };
    let start_number = crate::timeline_cmds::number_param(CMD, p, "startNumber")?;
    if start.is_some() && start_number.is_some() {
        return Err(bad(CMD, "give `start` (a timeline frame) or `startNumber` (a frame number), not both".into()));
    }
    let trim_in = p.get("trimIn").filter(|v| !v.is_null()).map(|v| footage_frame(CMD, "trimIn", v)).transpose()?;
    // `null` is a value here: show the footage to its end.
    let trim_out = match p.get("trimOut") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => Some(Some(footage_frame(CMD, "trimOut", v)?)),
    };
    let id = video_target(s, p)?;
    s.edit("Set Clip", |doc, _| {
        store(doc);
        let first_number = doc.timeline.as_ref().map(|t| t.start_number);
        let l = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?;
        let v = l.video.as_mut().ok_or(EngineError::NoLayer(id))?;
        let mut clip = (v.start, v.trim_in, v.trim_out);
        if let Some(start) = start {
            clip.0 = start;
        }
        if let Some(number) = start_number {
            let first = first_number.ok_or_else(|| bad(CMD, "`startNumber` needs a timeline; give `start`".into()))?;
            clip.0 = number.saturating_sub(first);
        }
        if let Some(trim_in) = trim_in {
            clip.1 = trim_in;
        }
        match trim_out {
            Some(trim_out) => clip.2 = trim_out,
            // A trim kept from longer footage (Replace Footage) ends where this footage does.
            None => clip.2 = clip.2.filter(|out| *out < v.len()),
        }
        // Showing the footage to its last frame is showing it to its end.
        clip.2 = clip.2.filter(|out| *out != v.len());
        let end = clip.2.unwrap_or(v.len());
        if clip.1 >= end || end > v.len() {
            return Err(bad(CMD, format!("the clip would show no frame: `trimIn` must be below `trimOut`, and `trimOut` at most the footage's {} frames", v.len())));
        }
        (v.start, v.trim_in, v.trim_out) = clip;
        let end = clip_end(v);
        if end > crate::timeline_cmds::MAX_DURATION {
            return Err(bad(CMD, format!("the clip would end on frame {end}; a timeline is limited to {} frames", crate::timeline_cmds::MAX_DURATION)));
        }
        if let Some(t) = &mut doc.timeline {
            grow_duration(t, end);
        }
        sync(doc);
        Ok(())
    })?;
    clip_json(s, id)
}

/// A clip as `setClip` answers: the timeline frames it covers (end exclusive) and its trims.
fn clip_json(s: &Session, id: LayerId) -> Result<Value> {
    let st = s.active().ok_or(EngineError::NoDocument)?;
    let v = st.doc.layer(id).and_then(|l| l.video.as_ref()).ok_or(EngineError::NoLayer(id))?;
    let (start, end) = v.span();
    Ok(json!({"layer": id.0, "start": start, "end": end, "trimIn": v.trim_in, "trimOut": v.trim_out}))
}

/// `layer.videoLayers.splitAtPlayhead`: cut a clip in two at the playhead. The layer keeps the
/// frames before the playhead; a new layer above it, with the same name and footage, shows the
/// rest.
pub(super) fn split_at_playhead(s: &mut Session, p: &Value) -> Result<Value> {
    let id = video_target(s, p)?;
    let split = s.edit("Split at Playhead", |doc, _| {
        store(doc);
        let timeline = doc.timeline.clone();
        let l = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?;
        let v = l.video.as_mut().ok_or(EngineError::NoLayer(id))?;
        let at = timeline.as_ref().and_then(|t| v.frame_at(t.current)).ok_or_else(|| EngineError::Other(super::OUTSIDE_CLIP.into()))?;
        if at == v.shown().start {
            return Err(EngineError::Other("the playhead is on the clip's first frame: there is nothing before it to split off".into()));
        }
        let end = v.trim_out;
        v.trim_out = Some(at);
        let mut rest = l.duplicate();
        rest.name.clone_from(&l.name);
        if let Some(v) = &mut rest.video {
            v.trim_in = at;
            v.trim_out = end;
        }
        let split = crate::layer_place::insert_new(doc, Some(id), rest, crate::layer_place::Place::Above);
        sync(doc);
        Ok(split)
    })?;
    Ok(json!({"layer": id.0, "split": split.0}))
}
