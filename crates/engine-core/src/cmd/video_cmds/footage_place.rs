//! Where loaded footage goes: on the canvas (centred, or scaled to fit it) and on the timeline
//! (where the number of its first file says), and how paint moves onto replaced footage.

use photocraft_algo::resample::{Resample, resize_surface};
use photocraft_doc::{Document, Layer, Timeline, VideoData};
use photocraft_geom::{Rect, Size, TILE_SIZE};
use photocraft_raster::Surface;
use serde_json::Value;

use crate::{EngineError, Result};

fn bad(cmd: &str, msg: String) -> EngineError {
    EngineError::BadParams { cmd: cmd.into(), msg }
}

fn flag(cmd: &str, p: &Value, key: &str, default: bool) -> Result<bool> {
    match p.get(key).filter(|v| !v.is_null()) {
        Some(v) => v.as_bool().ok_or_else(|| bad(cmd, format!("`{key}` must be true or false, got {v}"))),
        None => Ok(default),
    }
}

/// Where a footage command's params put the frames on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OnCanvas {
    /// Centre the frames on the canvas; otherwise their top-left corner is the canvas's (the
    /// commands' default; the control channel's `app.newVideoLayer` centres unless told not to).
    center: bool,
    /// First scale the frames, keeping their shape, to the largest size that fits the canvas.
    fit: bool,
}

impl OnCanvas {
    pub(super) fn params(cmd: &str, p: &Value) -> Result<Self> {
        Ok(OnCanvas { center: flag(cmd, p, "center", false)?, fit: flag(cmd, p, "fit", false)? })
    }

    /// Place `frames`, each `size` pixels from the origin, on a canvas of `canvas` pixels. Every
    /// frame gets the same scale and the same move, so they stay registered with each other.
    pub(super) fn place(self, frames: &mut [Surface], size: (u32, u32), canvas: Size) {
        let (mut w, mut h) = (f64::from(size.0), f64::from(size.1));
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let (cw, ch) = (f64::from(canvas.width), f64::from(canvas.height));
        if self.fit {
            let scale = (cw / w).min(ch / h);
            if scale > 0.0 && (scale - 1.0).abs() > 1e-9 {
                for f in frames.iter_mut() {
                    *f = resize_surface(f, scale, scale, Resample::Bicubic);
                }
                (w, h) = (w * scale, h * scale);
            }
        }
        if self.center {
            let (dx, dy) = (((cw - w) / 2.0).floor() as i32, ((ch - h) / 2.0).floor() as i32);
            if (dx, dy) != (0, 0) {
                for f in frames.iter_mut() {
                    *f = crate::layer_multi_cmds::shift_surface(f, dx, dy);
                }
            }
        }
    }
}

/// The `startFrame` param: the frame number the footage's first frame gets, instead of the one
/// its file name ends in.
pub(super) fn start_frame(cmd: &str, p: &Value) -> Result<Option<i64>> {
    crate::timeline_cmds::number_param(cmd, p, "startFrame")
}

/// Refuse a `colorspace` this build cannot honour: footage is read as its file tags it.
pub(super) fn colorspace(cmd: &str, p: &Value) -> Result<()> {
    match p.get("colorspace").filter(|v| !v.is_null()) {
        None => Ok(()),
        Some(Value::String(name)) if name.eq_ignore_ascii_case("auto") => Ok(()),
        Some(v) => Err(bad(cmd, format!("`colorspace` {v} is not supported: this build reads footage in the colour space its files state (leave `colorspace` out, or give \"auto\")"))),
    }
}

fn shift_clips(layers: &mut [Layer], frames: i64) {
    for l in layers {
        if let Some(v) = &mut l.video {
            v.start = v.start.saturating_add(frames);
        }
        if let Some(children) = l.children_mut() {
            shift_clips(children, frames);
        }
    }
}

/// Put the clip of a new video layer on `doc`'s timeline, before the layer is added: `number` is
/// the frame number of its first frame, `None` for footage that has none (it starts with the
/// timeline). On a timeline that counts from 0, footage numbers the timeline when it is the
/// first video layer, and otherwise starts with the timeline, beside the clips that are there
/// (drawn animation, plates loaded beside it): nothing says which number their frame 0 has. On a
/// numbered timeline footage lines up with its numbers, and footage numbered before the
/// timeline's first frame makes room in front, where every other clip, the playhead and the work
/// area keep their frame numbers. The timeline grows to hold the clip and takes `fps` when the
/// caller named one; a document without a timeline gets one as long as the clip, at the layer's
/// rate.
pub(super) fn on_timeline(doc: &mut Document, v: &mut VideoData, number: Option<i64>, fps: Option<f32>) -> Result<()> {
    let max = crate::timeline_cmds::MAX_DURATION;
    let too_long = |frames: u64| EngineError::Other(format!("placing the footage where its frame number says would make the timeline {frames} frames long; a timeline is limited to {max} frames (name another `startFrame`)"));
    let with_clips = photocraft_doc::video::has_video_layers(doc);
    let Some(t) = &mut doc.timeline else {
        let mut t = Timeline::new(v.len(), v.fps);
        t.start_number = number.unwrap_or(0);
        doc.timeline = Some(t);
        return Ok(());
    };
    let mut front = 0usize;
    match number {
        None => {}
        // The clips of an unnumbered timeline start on its frame 0, and so does this one.
        Some(_) if t.start_number == 0 && with_clips => {}
        // Nothing has numbered this timeline yet.
        Some(number) if t.start_number == 0 => t.start_number = number,
        Some(number) => {
            let offset = number.saturating_sub(t.start_number);
            if offset < 0 {
                front = usize::try_from(offset.unsigned_abs()).ok().filter(|grow| grow.saturating_add(t.duration) <= max).ok_or_else(|| too_long(offset.unsigned_abs().saturating_add(t.duration as u64)))?;
            } else {
                v.start = offset;
            }
        }
    }
    let end = super::clip_end(v);
    if end.saturating_add(front) > max {
        return Err(too_long(end.saturating_add(front) as u64));
    }
    if let Some(fps) = fps {
        t.fps = fps;
    }
    if front > 0 {
        t.grow_front(front);
        shift_clips(&mut doc.layers, i64::try_from(front).unwrap_or(i64::MAX));
    }
    if let Some(t) = &mut doc.timeline {
        super::grow_duration(t, end);
    }
    Ok(())
}

/// `footage` with what was painted over `before` to make `painted`: every pixel of `painted` that
/// differs from `before` replaces the footage's pixel there. Compares tiles first, so frames that
/// share their unpainted tiles cost only the painted ones.
pub(super) fn carry_paint(painted: &Surface, before: &Surface, footage: &Surface) -> Surface {
    let mut out = footage.clone();
    let area = painted.changed_rect(before).unwrap_or_else(|| painted.tile_bounds().union(&before.tile_bounds()));
    if area.is_empty() {
        return out;
    }
    let n = painted.channels();
    let (mut y, step) = (area.y0, TILE_SIZE);
    while y < area.y1 {
        let mut x = area.x0;
        while x < area.x1 {
            let r = Rect::new(x, y, (x + step).min(area.x1), (y + step).min(area.y1));
            let (new, old) = (painted.read_region(r), before.read_region(r));
            if new != old {
                let mut merged = out.read_region(r);
                for ((merged, new), old) in merged.chunks_exact_mut(n).zip(new.chunks_exact(n)).zip(old.chunks_exact(n)) {
                    if new != old {
                        merged.copy_from_slice(new);
                    }
                }
                out.write_region(r, &merged);
            }
            x += step;
        }
        y += step;
    }
    out
}
