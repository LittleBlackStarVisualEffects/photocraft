//! Layer › Video Layers (and Rasterize › Video). A video layer holds a stack of frames; the
//! layer's displayed raster content is the frame at the timeline playhead, kept in sync by [`sync`]
//! after any edit or navigation. Paint, fills and filters edit that displayed content, so [`store`]
//! writes it back into the playhead's frame before anything re-syncs. Headless and scriptable. Frame persistence in `.pcraft` is a
//! follow-up; a saved document keeps the current frame as the layer's content.

use photocraft_doc::{Document, Layer, LayerContent, Timeline, VideoData};
use photocraft_raster::Surface;
use serde_json::{Value, json};

use crate::commands::CommandSpec;
use crate::{EngineError, Result, Session};

mod budget;
mod clip_cmds;
mod footage_place;
mod frame_color;
mod no_frame;

pub(crate) use no_frame::refusal as no_frame_refusal;
pub use budget::{ENV as FOOTAGE_LIMIT_ENV, FootageBudget, MAX_MB as FOOTAGE_LIMIT_MAX_MB, Source as FootageBudgetSource, footage_budget};

/// Maximum dense RGBA staging pixels in one animated GIF frame. A GIF also keeps the
/// quantised frame and palette while rendering, so the document canvas limit is not enough.
const MAX_GIF_FRAME_PIXELS: u64 = 64 << 20;
/// Largest total an animated GIF render keeps staged before encoding: one index byte per pixel plus
/// a 768-byte palette for every frame, 2 GiB.
/// The per-frame cap alone lets `frames × pixels` reach terabytes (a 4000 × 4000 canvas over a
/// 1,000,000-frame timeline). 1920 × 1080 holds about 2,145 frames and 4096 × 2160 about 242.
/// This bounds the staged frames only (indices and palettes). It does not bound the encoder's output
/// buffer (LZW data, roughly 1.3-1.5 times the raw size, growing by doubling) or the per-frame
/// transients (RGBA f32, 16 bytes per pixel), so it is not a bound on peak memory.
const MAX_GIF_STAGED_BYTES: u64 = 2 << 30;
/// The GIF format stores each side as 16 bits.
const MAX_GIF_SIDE: u64 = 65_535;

/// Reject a GIF render whose canvas or frames-times-canvas staging would be unreasonable, before any
/// frame is rendered. All sums are checked in `u64`.
fn check_gif_budget(w: u64, h: u64, frames: u64) -> std::result::Result<(), String> {
    if w > MAX_GIF_SIDE || h > MAX_GIF_SIDE {
        return Err(format!("{w} × {h} is too large to render as an animated GIF (the GIF format allows {MAX_GIF_SIDE} pixels per side)"));
    }
    let pixels = w.checked_mul(h).filter(|p| *p <= MAX_GIF_FRAME_PIXELS);
    let Some(pixels) = pixels else {
        return Err(format!("{w} × {h} is too large to render as an animated GIF (limit {MAX_GIF_FRAME_PIXELS} pixels per frame)"));
    };
    let per_frame = pixels + 768;
    if frames.checked_mul(per_frame).is_none_or(|total| total > MAX_GIF_STAGED_BYTES) {
        return Err(format!(
            "{frames} frames of {w} × {h} are too large to render as an animated GIF (limit {} MiB staged in total); shorten the timeline or reduce the canvas",
            MAX_GIF_STAGED_BYTES >> 20
        ));
    }
    Ok(())
}

/// What a pixel edit is refused with while the playhead is outside the target video layer's clip,
/// where the layer shows nothing to edit.
pub(crate) const OUTSIDE_CLIP: &str = "Could not complete your request because the playhead is outside the video layer's clip.";

/// Set every video layer's displayed content to its frame at the playhead: the frame its clip puts
/// there, or nothing where the clip does not reach.
pub fn sync(doc: &mut Document) {
    let timeline = doc.timeline.clone();
    sync_layers(&mut doc.layers, timeline.as_ref());
}

fn sync_layers(layers: &mut [Layer], timeline: Option<&Timeline>) {
    for l in layers.iter_mut() {
        if let (Some(v), LayerContent::Raster(s)) = (&l.video, &mut l.content) {
            let visible = if v.show_altered { &v.frames } else { v.original_frames.as_ref().unwrap_or(&v.frames) };
            match v.frame_shown(timeline).and_then(|at| visible.get(at)) {
                Some(frame) => *s = frame.clone(),
                None => *s = Surface::new(s.format()),
            }
        }
        if let Some(ch) = l.children_mut() {
            sync_layers(ch, timeline);
        }
    }
}

/// Keep edits made to every video layer's displayed content (paint, fills, filters) by writing it
/// back into its frame at the playhead. Call before moving the playhead or re-syncing.
pub fn store(doc: &mut Document) {
    let timeline = doc.timeline.clone();
    store_layers(&mut doc.layers, timeline.as_ref());
}

fn store_layers(layers: &mut [Layer], timeline: Option<&Timeline>) {
    for l in layers.iter_mut() {
        if let (Some(v), LayerContent::Raster(s)) = (&mut l.video, &l.content) {
            // When showing the original, the layer's displayed surface is a preview,
            // not an edit to write over the altered frame (#3060). Outside the clip the
            // surface is no frame's content.
            if (v.show_altered || v.original_frames.is_none())
                && let Some(at) = v.frame_shown(timeline)
                && let Some(f) = v.frames.get_mut(at)
            {
                *f = s.clone();
            }
        }
        if let Some(ch) = l.children_mut() {
            store_layers(ch, timeline);
        }
    }
}

/// The footage frames of video layer `l` that were painted on: those that differ from the
/// footage or, on a layer that has none, those that hold anything. The frame under the playhead
/// is read from the layer's content, which holds the paint until the playhead moves.
pub(crate) fn altered_frames(l: &Layer, timeline: Option<&Timeline>) -> Vec<usize> {
    let Some(v) = &l.video else { return Vec::new() };
    let shown = match &l.content {
        LayerContent::Raster(s) if v.show_altered || v.original_frames.is_none() => v.frame_shown(timeline).map(|at| (at, s)),
        _ => None,
    };
    let painted = |(i, stored): (usize, &Surface)| {
        let frame = match shown {
            Some((at, s)) if at == i => s,
            _ => stored,
        };
        match &v.original_frames {
            Some(footage) => footage.get(i) != Some(frame),
            None => !frame.content_bounds().is_empty(),
        }
    };
    v.frames.iter().enumerate().filter(|&frame| painted(frame)).map(|(i, _)| i).collect()
}

/// The active layer, if it's a video layer.
fn active_video(s: &Session) -> std::result::Result<(), String> {
    let st = s.active().ok_or("no document")?;
    match st.active_layer.and_then(|id| st.doc.layer(id)) {
        Some(l) if l.video.is_some() => Ok(()),
        _ => Err("select a video layer".into()),
    }
}

fn has_doc(s: &Session) -> std::result::Result<(), String> {
    s.active().map(|_| ()).ok_or_else(|| "no document".into())
}

/// A command that names its video layer (`layer`) or takes the active one needs the document to
/// have one.
fn has_video(s: &Session) -> std::result::Result<(), String> {
    match s.active() {
        Some(d) if photocraft_doc::video::has_video_layers(&d.doc) => Ok(()),
        Some(_) => Err("the document has no video layer".into()),
        None => Err("no document".into()),
    }
}

/// Render Video needs a layer other than the Background, in any mode and depth (#18258).
fn render_video_enabled(s: &Session) -> std::result::Result<(), String> {
    let d = s.active().ok_or("no document")?;
    if d.doc.layers.iter().any(|l| !d.doc.is_background(l.id)) { Ok(()) } else { Err(crate::layer_menu_cmds::GLOBAL_LIGHT_BACKGROUND_ONLY.into()) }
}

/// Grow the timeline to at least `frames` frames (never shrink it). Only a work area that reached
/// the old end follows the new end; a narrowed one stays where the user put it (#4170).
pub(crate) fn grow_duration(t: &mut Timeline, frames: usize) {
    let old = t.duration;
    t.duration = t.duration.max(frames.max(1));
    if t.work_end >= old {
        t.work_end = t.duration;
    }
    t.clamp();
}

/// The timeline frame the clip of `v` stops before: how long a timeline must be to hold it.
pub(crate) fn clip_end(v: &VideoData) -> usize {
    usize::try_from(v.span().1).unwrap_or(0)
}

/// The footage frame under the playhead, for a command that edits that frame.
fn at_playhead(at: Option<usize>) -> Result<usize> {
    at.ok_or_else(|| EngineError::Other(OUTSIDE_CLIP.into()))
}

/// Edit the active video layer's [`VideoData`], then re-sync the displayed frame. `f` also gets
/// the footage frame under the playhead, `None` while the playhead is outside the clip.
fn edit_video(s: &mut Session, label: &str, f: impl FnOnce(&mut VideoData, Option<usize>) -> Result<()>) -> Result<Value> {
    let count = s.edit(label, |doc, active| {
        store(doc);
        let timeline = doc.timeline.clone();
        let id = active.ok_or(EngineError::NoDocument)?;
        let l = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?;
        let v = l.video.as_mut().ok_or_else(|| EngineError::BadParams { cmd: label.into(), msg: "the active layer is not a video layer".into() })?;
        f(v, v.frame_shown(timeline.as_ref()))?;
        let n = v.frames.len();
        let end = clip_end(v);
        if let Some(t) = &mut doc.timeline {
            grow_duration(t, end);
        }
        sync(doc);
        Ok(n)
    })?;
    Ok(json!({"frames": count}))
}

fn blank_of(fmt: photocraft_color::PixelFormat) -> Surface {
    Surface::new(fmt)
}

/// A footage frame was added at `at`: a trimmed clip still ends on the footage frame it ended on.
fn frame_added(v: &mut VideoData, at: usize) {
    if let Some(out) = &mut v.trim_out
        && *out >= at
    {
        *out = out.saturating_add(1);
    }
}

/// Both the altered and original footage stacks must have room for an added frame.
fn check_frame_growth(frames: usize, original_frames: Option<usize>) -> Result<()> {
    let limit = crate::timeline_cmds::MAX_DURATION;
    if frames.max(original_frames.unwrap_or(0)) >= limit {
        return Err(EngineError::Other(format!("a video layer is limited to {limit} frames")));
    }
    Ok(())
}

fn new_blank(s: &mut Session, _p: &Value) -> Result<Value> {
    let id = s.edit("Add Blank Video Layer", |doc, active| {
        store(doc);
        let fmt = doc.pixel_format();
        if doc.timeline.is_none() {
            doc.timeline = Some(Timeline::new(1, 30.0));
        }
        let fps = doc.timeline.as_ref().map_or(30.0, |t| t.fps);
        let n = doc.timeline.as_ref().map_or(1, |t| t.duration).max(1);
        // A loaded timeline's duration bypasses the validation of timeline.create / setProps.
        if n > crate::timeline_cmds::MAX_DURATION {
            return Err(EngineError::Other(format!("the timeline is {n} frames; a video layer is limited to {} frames", crate::timeline_cmds::MAX_DURATION)));
        }
        let frames: Vec<Surface> = (0..n).map(|_| Surface::new(fmt)).collect();
        let name = doc.next_layer_name("Video Layer");
        let mut l = Layer::raster(name, fmt);
        l.video = Some(VideoData::new(frames, fps));
        let id = crate::layer_place::insert_new(doc, *active, l, crate::layer_place::Place::AutoEditable);
        *active = Some(id);
        sync(doc);
        Ok(id)
    })?;
    Ok(json!({"layer": id.0}))
}

fn insert_blank(s: &mut Session, _p: &Value) -> Result<Value> {
    let fmt = s.active().ok_or(EngineError::NoDocument)?.doc.pixel_format();
    edit_video(s, "Insert Blank Frame", move |v, cur| {
        let cur = at_playhead(cur)?;
        check_frame_growth(v.frames.len(), v.original_frames.as_ref().map(Vec::len))?;
        let at = cur.saturating_add(1).min(v.frames.len());
        v.frames.insert(at, blank_of(fmt));
        if let Some(original) = &mut v.original_frames {
            // The stacks stay aligned, but never index past a shorter one.
            original.insert(at.min(original.len()), blank_of(fmt));
        }
        frame_added(v, at);
        Ok(())
    })
}

fn duplicate_frame(s: &mut Session, _p: &Value) -> Result<Value> {
    edit_video(s, "Duplicate Frame", |v, cur| {
        let cur = at_playhead(cur)?;
        if let Some(f) = v.frames.get(cur) {
            check_frame_growth(v.frames.len(), v.original_frames.as_ref().map(Vec::len))?;
            let f = f.clone();
            if let Some(original) = &mut v.original_frames {
                let orig = original.get(cur).cloned().unwrap_or_else(|| blank_of(f.format()));
                original.insert((cur + 1).min(original.len()), orig);
            }
            v.frames.insert(cur + 1, f);
            frame_added(v, cur + 1);
        }
        Ok(())
    })
}

fn delete_frame(s: &mut Session, _p: &Value) -> Result<Value> {
    edit_video(s, "Delete Frame", |v, cur| {
        let cur = at_playhead(cur)?;
        if v.frames.len() > 1 && cur < v.frames.len() {
            v.frames.remove(cur);
            if let Some(original) = &mut v.original_frames
                && cur < original.len()
            {
                original.remove(cur);
            }
            // A trimmed clip still ends on the footage frame it ended on.
            if let Some(out) = &mut v.trim_out
                && *out > cur
            {
                *out -= 1;
            }
        }
        Ok(())
    })
}

fn restore_frame(s: &mut Session, _p: &Value) -> Result<Value> {
    let fmt = s.active().ok_or(EngineError::NoDocument)?.doc.pixel_format();
    edit_video(s, "Restore Frame", move |v, cur| {
        let cur = at_playhead(cur)?;
        let original = v.original_frames.as_ref().and_then(|frames| frames.get(cur)).cloned();
        if let Some(f) = v.frames.get_mut(cur) {
            *f = original.unwrap_or_else(|| blank_of(fmt));
        }
        Ok(())
    })
}

fn restore_all(s: &mut Session, _p: &Value) -> Result<Value> {
    let fmt = s.active().ok_or(EngineError::NoDocument)?.doc.pixel_format();
    edit_video(s, "Restore All Frames", move |v, _| {
        for (i, f) in v.frames.iter_mut().enumerate() {
            *f = v.original_frames.as_ref().and_then(|frames| frames.get(i)).cloned().unwrap_or_else(|| blank_of(fmt));
        }
        Ok(())
    })
}

fn show_altered(s: &mut Session, _p: &Value) -> Result<Value> {
    edit_video(s, "Show Altered Video", |v, _| {
        v.show_altered = !v.show_altered;
        Ok(())
    })
}

/// Rasterize: drop the frame stack, keeping the current frame as a normal pixel layer.
fn rasterize(s: &mut Session, _p: &Value) -> Result<Value> {
    s.edit("Rasterize Video", |doc, active| {
        let id = active.ok_or(EngineError::NoDocument)?;
        let l = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?;
        // The content already shows the current frame (kept in sync); just drop the stack.
        l.video = None;
        Ok(())
    })?;
    Ok(json!({"rasterized": true}))
}

// ------------------------------------------------------------------ file-based footage

/// Frames loaded from a file or an image sequence.
struct Footage {
    frames: Vec<Surface>,
    /// The frame rate the footage itself implies (a single animated GIF's or WebP's delays); `None` for
    /// stills and sequences, which carry none.
    fps: Option<f32>,
    /// Decoder warnings that survived salvaging, e.g. a GIF or WebP truncated mid-animation
    /// (#11113): the frames are real but incomplete, and the caller must disclose that.
    warnings: Vec<String>,
    /// The frame number the first file's name ends in, for a sequence of files: where the
    /// footage goes on a numbered timeline. `None` for one file, or a name that ends in no number.
    number: Option<i64>,
    /// The first frame's size in pixels, as its file states it.
    size: (u32, u32),
}

/// The frame rate for a GIF's frame delays (milliseconds): that of the most common delay, the
/// first one seen on a tie. GIF has a delay per frame but the timeline one rate. Delays under
/// 20 ms, which includes the 0 and 10 ms many encoders write, are shown at 100 ms, as browsers
/// do, since they would otherwise play at an unintended 50-100 fps.
fn fps_from_delays(delays: &[u32]) -> Option<f32> {
    let clean = |d: u32| if d < 20 { 100 } else { d };
    // Count delays with a map keyed on the cleaned delay, recording first-seen order
    // separately. A linear scan per frame (iter_mut().find) was O(n^2) for a GIF with many
    // distinct delays. order[] preserves the tie-break: the earliest-seen delay wins.
    let mut counts: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    let mut order: Vec<u32> = Vec::new();
    for d in delays.iter().copied().map(clean) {
        let n = counts.entry(d).or_insert_with(|| {
            order.push(d);
            0
        });
        *n += 1;
    }
    let best = order.iter().fold(None::<(u32, usize)>, |best, &d| {
        let n = counts[&d];
        match best {
            Some((_, bn)) if bn >= n => best,
            _ => Some((d, n)),
        }
    });
    best.map(|(d, _)| 1000.0 / d as f32)
}

/// `photocraft_io::import_gif_frames` / `import_webp_frames`.
type ImportFrames = fn(
    &str,
    &[u8],
    &mut dyn FnMut(photocraft_doc::Document, u32) -> std::result::Result<(), photocraft_io::IoError>,
) -> std::result::Result<photocraft_io::FramesImport, photocraft_io::IoError>;

/// Frame storage one footage import may keep (whole tiles, all frames together): the footage
/// limit of `budget`, or a test scope's lowered cap so a regression can reach the refusal without
/// keeping gibibytes of frames.
fn footage_byte_limit(budget: &FootageBudget) -> u64 {
    #[cfg(test)]
    if let Some(limit) = limits::max_footage_bytes() {
        return limit;
    }
    budget.bytes()
}

/// The footage limit of a command that takes no `memoryLimitMB`.
fn session_footage_limit(s: &Session) -> u64 {
    footage_byte_limit(&footage_budget(&s.prefs().performance))
}

/// The frame number a footage file's name ends in: the digits its stem ends with (`plate.1001`,
/// `shot_1003`, `1004`), negative after a minus sign that follows no letter or digit
/// (`plate.-0005`, but `shot-1005` is 1005). `None` for a name that ends in no number or in one
/// no timeline could start at.
fn file_number(path: &std::path::Path) -> Option<i64> {
    let stem = path.file_stem()?.to_str()?;
    let head = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let number: i64 = stem[head.len()..].parse().ok()?;
    let negative = head.strip_suffix('-').is_some_and(|before| !before.ends_with(char::is_alphanumeric));
    Some(if negative { -number } else { number }).filter(|n| n.unsigned_abs() <= Timeline::MAX_START_NUMBER.unsigned_abs())
}

/// Import options for footage files. A test scope may lower the PSD/layered-TIFF memory limit,
/// which the user's preferences do not expose, to reach an admission refusal on a small file.
fn footage_import_options(s: &Session) -> photocraft_io::ImportOptions {
    #[cfg(test)]
    if let Some(limit) = limits::psd_max_pixel_bytes() {
        return photocraft_io::ImportOptions { psd_max_pixel_bytes: limit, ..crate::jobs::import_options(s.prefs()) };
    }
    crate::jobs::import_options(s.prefs())
}

/// Per-thread test overrides for the footage import limits. A scope restores the previous values
/// on drop, and the thread-local keeps parallel tests from lowering each other's limits.
#[cfg(test)]
mod limits {
    use std::cell::Cell;

    #[derive(Clone, Copy, Default)]
    struct Overrides {
        psd_max_pixel_bytes: Option<u64>,
        max_footage_bytes: Option<u64>,
    }

    thread_local! {
        static CURRENT: Cell<Overrides> = const { Cell::new(Overrides { psd_max_pixel_bytes: None, max_footage_bytes: None }) };
    }

    /// Restores the previous overrides when dropped.
    pub(crate) struct Scoped(Overrides);

    impl Scoped {
        /// Lowers the PSD/layered-TIFF memory admission limit for the current thread.
        pub(crate) fn psd_max_pixel_bytes(limit: u64) -> Self {
            Self::set(Overrides { psd_max_pixel_bytes: Some(limit), ..Default::default() })
        }

        /// Lowers the retained footage-frame limit for the current thread.
        pub(crate) fn max_footage_bytes(limit: u64) -> Self {
            Self::set(Overrides { max_footage_bytes: Some(limit), ..Default::default() })
        }

        fn set(next: Overrides) -> Self {
            Self(CURRENT.with(|current| current.replace(next)))
        }
    }

    impl Drop for Scoped {
        fn drop(&mut self) {
            CURRENT.with(|current| current.set(self.0));
        }
    }

    pub(super) fn psd_max_pixel_bytes() -> Option<u64> {
        CURRENT.with(|current| current.get().psd_max_pixel_bytes)
    }

    pub(super) fn max_footage_bytes() -> Option<u64> {
        CURRENT.with(|current| current.get().max_footage_bytes)
    }
}

/// The engine error for a failed page of a multi-page TIFF. A memory refusal keeps its typed form,
/// so the UI, control channel and agents still get the required and limit fields they need to
/// offer approval or explain the hard limit; any other failure keeps the page's text.
fn tiff_page_error(display: &std::path::Path, name: &str, page: usize, error: photocraft_io::IoError) -> EngineError {
    match error {
        photocraft_io::IoError::PsdApprovalRequired { .. } | photocraft_io::IoError::PsdImportBudget { .. } => crate::error::io_open_error(name, error),
        error => EngineError::Other(format!("`{}` page {}: {error}", display.display(), page + 1)),
    }
}

/// Load frames from `path`: a single image (1 frame, or every frame of an animated GIF or WebP), or a
/// directory of images (sorted = an image sequence). Each becomes a full raster frame in the
/// document's format.
fn load_frames(path: &str, target: &frame_color::FrameTarget, opts: &photocraft_io::ImportOptions, limit: u64) -> Result<Footage> {
    let p = std::path::Path::new(path);
    let is_img = |f: &std::path::Path| {
        matches!(
            f.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
            Some("png" | "jpg" | "jpeg" | "tif" | "tiff" | "webp" | "bmp" | "gif" | "tga" | "exr" | "pcraft" | "psd")
        )
    };
    let files: Vec<std::path::PathBuf> = if p.is_dir() {
        let mut v: Vec<_> = std::fs::read_dir(p)
            .map_err(|e| EngineError::Other(format!("read dir `{path}`: {e}")))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|f| is_img(f))
            .collect();
        v.sort();
        v
    } else {
        vec![p.to_path_buf()]
    };
    if files.is_empty() {
        return Err(EngineError::Other(format!("no images in `{path}`")));
    }
    decode_frames(&files, &mut read_footage_file, target, opts, limit)
}

/// Reads one footage file's bytes, by the path it was listed under, refusing more than the limit.
/// The path is not a string: a folder's file names need not be UTF-8.
type ReadFootage<'a> = dyn FnMut(&std::path::Path, u64) -> std::result::Result<Vec<u8>, String> + 'a;

/// The [`ReadFootage`] that reads the filesystem.
fn read_footage_file(path: &std::path::Path, max: u64) -> std::result::Result<Vec<u8>, String> {
    crate::allocation::read_file_within(path, max).map_err(|e| e.to_string())
}

/// Decode `files`, in order, into footage frames in the document's format: one frame per still,
/// every frame of an animated GIF or WebP and every page of a multi-page TIFF. Each file is read
/// through `read` only when its turn comes, so no more than one file's bytes are held at once.
/// The frames kept may take `max_footage_bytes` in all; a sequence whose first frame says it
/// will take more is refused there, before the rest is read.
fn decode_frames(
    files: &[std::path::PathBuf],
    read: &mut ReadFootage<'_>,
    target: &frame_color::FrameTarget,
    opts: &photocraft_io::ImportOptions,
    max_footage_bytes: u64,
) -> Result<Footage> {
    if files.is_empty() {
        return Err(EngineError::Other("no footage files".into()));
    }
    let mut frames: Vec<Surface> = Vec::with_capacity(files.len());
    let mut delays = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    // Each frame stores whole tiles however little it draws, so count the tiles kept so far.
    let mut kept_bytes = 0u64;
    let mut size = None;
    // What this machine can take, measured before the frames start to fill it.
    let room = budget::room();
    let mut keep = |frames: &mut Vec<Surface>, surface: Surface| -> std::result::Result<(), String> {
        // A frame of fully transparent pixels stores no tiles, so the count needs its own limit.
        if frames.len() >= crate::timeline_cmds::MAX_DURATION {
            return Err(format!("the footage has more than {} frames", crate::timeline_cmds::MAX_DURATION));
        }
        let tile = u64::from(photocraft_geom::TILE_SIZE.unsigned_abs()).pow(2) * surface.format().bytes_per_pixel() as u64;
        kept_bytes = kept_bytes.saturating_add(tile.saturating_mul(surface.tile_count() as u64));
        if kept_bytes > max_footage_bytes {
            return Err(format!("the footage needs more than {} MiB of frames ({})", max_footage_bytes >> 20, budget::raise_hint()));
        }
        // Frames that take less than the first one promised (or more) are counted as they come.
        if let Some(room) = room.filter(|room| kept_bytes > *room) {
            return Err(format!(
                "the footage needs more than the {} MiB the free memory and the scratch disk held ({})",
                room >> 20,
                budget::room_hint()
            ));
        }
        frames.push(surface);
        Ok(())
    };
    for f in files {
        let bytes = read(f, max_footage_bytes).map_err(|e| EngineError::Other(format!("read `{}`: {e}", f.display())))?;
        let name = f.to_string_lossy();
        // A GIF (a still one is its only frame) or an animated WebP brings every frame.
        let animation = match photocraft_formats::detect(&name, &bytes) {
            Some(photocraft_formats::Format::Gif) => Some(photocraft_io::import_gif_frames as ImportFrames),
            Some(photocraft_formats::Format::WebP) if photocraft_codecs::webp_is_animated(&bytes) => Some(photocraft_io::import_webp_frames as ImportFrames),
            _ => None,
        };
        if let Some(import) = animation {
            let mut over = None;
            let done = import(&name, &bytes, &mut |doc, delay_ms| {
                size.get_or_insert((doc.size.width, doc.size.height));
                if let Err(msg) = keep(&mut frames, crate::file_cmds::flattened(&doc, target.fmt)) {
                    over = Some(msg);
                    return Err(photocraft_io::IoError::Cancelled);
                }
                delays.push(delay_ms);
                Ok(())
            });
            if let Some(msg) = over {
                return Err(EngineError::Other(format!("`{}`: {msg}", f.display())));
            }
            let done = done.map_err(|e| EngineError::Other(format!("`{}`: {e}", f.display())))?;
            // A file that decoded with salvage (a truncation warning, #11113) must still be
            // disclosed even though the frames themselves came through.
            for w in done.warnings {
                let w = format!("`{}`: {w}", f.display());
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
            continue;
        }
        // A multi-page TIFF: every full-resolution page of the main chain, in order, as the
        // GIF's frames are (#6379). Thumbnails, reduced-resolution copies and masks are left out.
        if photocraft_formats::detect(&name, &bytes) == Some(photocraft_formats::Format::Tiff) {
            let (pages, complete) = tiff_pages(&bytes);
            if pages.len() > 1 {
                // A damaged or looping page chain, or one past the 10,000-directory limit, lists
                // only its first pages: refuse it rather than silently import part of the file.
                if !complete {
                    return Err(EngineError::Other(format!(
                        "`{}`: only the first {} pages could be read (its page list is damaged or too long), so not every page would be imported",
                        f.display(),
                        pages.len()
                    )));
                }
                for page in pages {
                    // Same admission policy, caller limit and import settings as any other TIFF
                    // page import: a multi-page TIFF is not a way around the memory budget.
                    let doc = photocraft_io::import_tiff_page_with_options(&name, &bytes, Some(page), opts, &photocraft_raster::Interrupt::NONE)
                        .map_err(|e| tiff_page_error(f, &name, page, e))?
                        .document;
                    size.get_or_insert((doc.size.width, doc.size.height));
                    // The page is flattened before admission of the next one, so the retained
                    // frames of every page count against the footage limit, as GIF and WebP
                    // frames do.
                    keep(&mut frames, target.surface(doc)?).map_err(|msg| EngineError::Other(format!("`{}`: {msg}", f.display())))?;
                }
                continue;
            }
        }
        let mut doc = crate::file_cmds::import_with_options(&name, &bytes, opts)?;
        // A Targa's alpha opens as a channel (as in Photoshop); a frame's alpha is transparency.
        if f.extension().is_some_and(|e| e.eq_ignore_ascii_case("tga")) {
            photocraft_io::tga_alpha_channel_to_transparency(&mut doc);
        }
        size.get_or_insert((doc.size.width, doc.size.height));
        keep(&mut frames, target.surface_checked(doc, "layer.videoLayers.newVideoLayerFromFile")?)
            .map_err(|msg| EngineError::Other(format!("`{}`: {msg}", f.display())))?;
        // A sequence's frames are alike, so the first one says what all of them will take:
        // refuse a plate that cannot fit before decoding the rest of it.
        if let ([first], true) = (frames.as_slice(), files.len() > 1) {
            let tile = u64::from(photocraft_geom::TILE_SIZE.unsigned_abs()).pow(2) * first.format().bytes_per_pixel() as u64;
            let need = tile.saturating_mul(first.tile_count() as u64).saturating_mul(files.len() as u64);
            if need > max_footage_bytes {
                return Err(EngineError::Other(format!(
                    "`{}`: {} frames need {} MiB, the limit is {} MiB ({})",
                    f.display(),
                    files.len(),
                    need.div_ceil(1 << 20),
                    max_footage_bytes >> 20,
                    budget::raise_hint()
                )));
            }
            // Nor one that fits the limit but not this machine now: frames that find no room in
            // memory go to the scratch disk, and past both the import would fail half done.
            if let Some(room) = room.filter(|room| need > *room) {
                return Err(EngineError::Other(format!(
                    "`{}`: {} frames need {} MiB, and the free memory and the scratch disk hold {} MiB now ({})",
                    f.display(),
                    files.len(),
                    need.div_ceil(1 << 20),
                    room >> 20,
                    budget::room_hint()
                )));
            }
        }
    }
    // Only a lone GIF or WebP says how fast it plays; a sequence mixing files has no single rate.
    let fps = if files.len() == 1 { fps_from_delays(&delays) } else { None };
    let number = if files.len() > 1 { files.first().and_then(|first| file_number(first)) } else { None };
    Ok(Footage { frames, fps, warnings, number, size: size.unwrap_or((0, 0)) })
}

fn new_from_file(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "layer.videoLayers.newVideoLayerFromFile";
    // Checked before any file is read: a bad option should not cost a whole sequence's decode.
    let fps = crate::timeline_cmds::fps_param(CMD, p)?;
    let on_canvas = footage_place::OnCanvas::params(CMD, p)?;
    let start_frame = footage_place::start_frame(CMD, p)?;
    let name = match p.get("name").filter(|v| !v.is_null()) {
        Some(v) => Some(v.as_str().filter(|name| !name.is_empty()).ok_or_else(|| EngineError::BadParams { cmd: CMD.into(), msg: "`name` must be a layer name".into() })?.to_string()),
        None => None,
    };
    let Loaded { source, stem, footage } = footage_from_params(s, CMD, p)?;
    let Footage { mut frames, fps: footage_fps, warnings, number, size } = footage;
    let st = s.active().ok_or(EngineError::NoDocument)?;
    let (fmt, canvas) = (st.doc.pixel_format(), st.doc.size);
    on_canvas.place(&mut frames, size, canvas);
    // An explicit `fps` wins, then the rate the footage implies, then 30.
    let layer_fps = fps.or(footage_fps).unwrap_or(30.0);
    let n = frames.len();
    let id = s.edit("New Video Layer from File", |doc, active| {
        store(doc);
        let mut v = VideoData::new(frames, layer_fps);
        v.original_frames = Some(v.frames.clone());
        v.source = photocraft_doc::VideoSource::File { path: source.clone() };
        footage_place::on_timeline(doc, &mut v, start_frame.or(number), fps)?;
        let mut l = Layer::raster(doc.next_layer_name(name.as_deref().unwrap_or(&stem)), fmt);
        // The first frame is the layer's content before it is placed: an active artboard takes
        // the layer only when its content is on the board, as `frames_to_layers` does.
        if let (Some(first), LayerContent::Raster(surf)) = (v.frames.first(), &mut l.content) {
            *surf = first.clone();
        }
        l.video = Some(v);
        let id = crate::layer_place::insert_new(doc, *active, l, crate::layer_place::Place::AutoEditable);
        *active = Some(id);
        sync(doc);
        Ok(id)
    })?;
    Ok(json!({"layer": id.0, "frames": n, "warnings": warnings}))
}

/// Footage a command loaded, and how the layer records it.
struct Loaded {
    /// The source path the layer records: the file, or the folder of a sequence.
    source: String,
    /// What a new layer is named after when the caller names none: the file's or folder's name
    /// for `path`, the first file's for `files`.
    stem: String,
    footage: Footage,
}

/// The footage a command's params name: `path` (a file, or a folder whose images are the frames
/// in name order) read from the filesystem, or `files` (the frames in order). `files` is read
/// through the session's footage reader when one is installed ([`Session::set_footage_reader`],
/// the automation read capability); without one it is read from the filesystem, which a session
/// with an authorization gate refuses: there the gate lets `files` through only because this
/// reader, not the filesystem, serves it. The import keeps at most the footage limit
/// (`memoryLimitMB`, else the session's).
fn footage_from_params(s: &mut Session, cmd: &str, p: &Value) -> Result<Loaded> {
    let bad = |msg: &str| EngineError::BadParams { cmd: cmd.into(), msg: msg.into() };
    footage_place::colorspace(cmd, p)?;
    let target = frame_color::FrameTarget::of(s)?;
    let opts = footage_import_options(s);
    let limit = footage_byte_limit(&budget::budget_for(cmd, p, &s.prefs().performance)?);
    let stem_of = |path: &str| std::path::Path::new(path).file_stem().and_then(|stem| stem.to_str()).unwrap_or("Video").to_string();
    match (p.get("path"), p.get("files")) {
        (Some(_), Some(_)) => Err(bad("give `path` or `files`, not both")),
        (Some(path), None) => {
            let path = path.as_str().ok_or_else(|| bad("`path` must be a string"))?.to_string();
            let footage = load_frames(&path, &target, &opts, limit)?;
            Ok(Loaded { stem: stem_of(&path), source: path, footage })
        }
        (None, Some(files)) => {
            let files = files
                .as_array()
                .ok_or_else(|| bad("`files` must be an array of paths"))?
                .iter()
                .map(|f| f.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| bad("`files` must be an array of paths"))?;
            let Some(first) = files.first() else {
                return Err(bad("`files` is empty"));
            };
            let paths: Vec<std::path::PathBuf> = files.iter().map(std::path::PathBuf::from).collect();
            let footage = match s.footage_read.as_mut() {
                Some(read) => {
                    let mut read = |path: &std::path::Path, max: u64| {
                        // Always UTF-8: `paths` was made from the request's strings.
                        let name = path.to_str().ok_or("the path is not valid UTF-8")?;
                        let (_, bytes) = read(name)?;
                        if bytes.len() as u64 > max {
                            return Err(format!("file is larger than {max} bytes"));
                        }
                        Ok(bytes)
                    };
                    decode_frames(&paths, &mut read, &target, &opts, limit)?
                }
                None if crate::jobs::authorization_installed() => {
                    return Err(bad(
                        "`files` is read through the automation read capability; use the `app.newVideoLayer` / `app.replaceFootage` control methods",
                    ));
                }
                None => decode_frames(&paths, &mut read_footage_file, &target, &opts, limit)?,
            };
            Ok(Loaded { source: footage_source(&files), stem: stem_of(first), footage })
        }
        (None, None) => Err(bad("need `path` or `files`")),
    }
}

/// The footage path a video layer records for `files`: the file itself, or the folder of a
/// sequence. Reload Frame reads that folder back, every image in it, as for footage loaded from
/// a folder; the native format stores one path, so a list of files can't be recorded as such.
fn footage_source(files: &[String]) -> String {
    match files {
        [one] => one.clone(),
        [first, ..] => std::path::Path::new(first).parent().map_or_else(|| first.clone(), |dir| dir.to_string_lossy().into_owned()),
        [] => String::new(),
    }
}

/// Replace Footage: give a video layer (`layer`, else the active one) new footage. It keeps its
/// place in the stack and on the timeline, and its trims. What was painted on each frame goes
/// onto the new footage's same frame unless `keepAltered` is false.
fn replace_footage(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "layer.videoLayers.replaceFootage";
    let bad = |msg: String| EngineError::BadParams { cmd: CMD.into(), msg };
    let fps = crate::timeline_cmds::fps_param(CMD, p)?;
    let on_canvas = footage_place::OnCanvas::params(CMD, p)?;
    let keep_altered = match p.get("keepAltered").filter(|v| !v.is_null()) {
        Some(v) => v.as_bool().ok_or_else(|| bad(format!("`keepAltered` must be true or false, got {v}")))?,
        None => true,
    };
    let id = video_target(s, p)?;
    let Loaded { source, footage, .. } = footage_from_params(s, CMD, p)?;
    let Footage { mut frames, mut warnings, size, .. } = footage;
    on_canvas.place(&mut frames, size, s.active().ok_or(EngineError::NoDocument)?.doc.size);
    let n = frames.len();
    let (kept, dropped, unknown) = s.edit("Replace Footage", move |doc, _| {
        store(doc);
        let fmt = doc.pixel_format();
        let l = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?;
        let v = l.video.as_mut().ok_or(EngineError::NoLayer(id))?;
        // What was painted: the frames that differ from their footage (on a blank video layer,
        // from an empty frame). A file's layer saved before its footage was kept beside the
        // frames has nothing to tell paint from plate by, so none is carried over.
        let blank = blank_of(fmt);
        let unknown = v.original_frames.is_none() && matches!(v.source, photocraft_doc::VideoSource::File { .. });
        let (mut kept, mut dropped) = (Vec::new(), Vec::new());
        let mut altered = frames.clone();
        for (i, painted) in v.frames.iter().enumerate() {
            let before = match &v.original_frames {
                Some(footage) => footage.get(i),
                None if unknown => Some(painted),
                None => Some(&blank),
            };
            if before == Some(painted) {
                continue;
            }
            match altered.get_mut(i).filter(|_| keep_altered) {
                Some(frame) => {
                    *frame = footage_place::carry_paint(painted, before.unwrap_or(&blank), frame);
                    kept.push(i);
                }
                None => dropped.push(i),
            }
        }
        v.original_frames = Some(frames);
        v.frames = altered;
        v.source = photocraft_doc::VideoSource::File { path: source };
        if let Some(fps) = fps {
            v.fps = fps;
        }
        let end = clip_end(v);
        if let Some(t) = &mut doc.timeline {
            if let Some(fps) = fps {
                t.fps = fps;
            }
            grow_duration(t, end);
        }
        sync(doc);
        Ok((kept, dropped, unknown))
    })?;
    if unknown && keep_altered {
        warnings.push("the layer was saved without its footage, so paint on it could not be told from the plate and was not kept".into());
    }
    Ok(json!({"layer": id.0, "frames": n, "alteredKept": kept, "alteredDropped": dropped, "warnings": warnings}))
}

/// The video layer a command acts on: its `layer` param, else the active layer.
fn video_target(s: &Session, p: &Value) -> Result<photocraft_doc::LayerId> {
    let st = s.active().ok_or(EngineError::NoDocument)?;
    let id = crate::commands::explicit_layer(s, p)?.or(st.active_layer).ok_or_else(|| EngineError::Other("select a video layer".into()))?;
    match st.doc.layer(id) {
        Some(l) if l.video.is_some() => Ok(id),
        Some(l) => Err(EngineError::Other(format!("layer \"{}\" is not a video layer", l.name))),
        None => Err(EngineError::NoLayer(id)),
    }
}

fn interpret_footage(s: &mut Session, p: &Value) -> Result<Value> {
    let fps = crate::timeline_cmds::fps_param("layer.videoLayers.interpretFootage", p)?;
    edit_video(s, "Interpret Footage", move |v, _| {
        if let Some(f) = fps {
            v.fps = f;
        }
        Ok(())
    })
}

/// Layer › Video Layers › Reload Frame: re-read the frame at the playhead from the layer's file
/// source, after the footage changed on disk. As in Photoshop, only that frame is reloaded: its
/// footage becomes the file's frame, and so does the frame shown unless it was painted on (only
/// Restore Frame and Restore All Frames discard paint). On a layer saved before footage frames
/// were stored, the frame shown stays, as it may be painted. Every other frame keeps its footage and
/// its edits. A file that no longer reaches the frame is an error and changes nothing.
fn reload_frame(s: &mut Session, _p: &Value) -> Result<Value> {
    let (src, fmt) = {
        let st = s.active().ok_or(EngineError::NoDocument)?;
        let id = st.active_layer.ok_or(EngineError::NoDocument)?;
        let v = st
            .doc
            .layer(id)
            .and_then(|l| l.video.as_ref())
            .ok_or_else(|| EngineError::BadParams { cmd: "layer.videoLayers.reloadFrame".into(), msg: "not a video layer".into() })?;
        (v.source.clone(), st.doc.pixel_format())
    };
    let photocraft_doc::VideoSource::File { path } = src else {
        return Err(EngineError::BadParams { cmd: "layer.videoLayers.reloadFrame".into(), msg: "this layer has no file source to reload".into() });
    };
    // The footage path is stored in the document.
    let file = crate::doc_path::resolve(&path).map_err(|why| crate::doc_path::refusal("the footage", &path, why))?;
    let target = frame_color::FrameTarget::of(s)?;
    let Footage { mut frames, warnings, .. } = load_frames(&file.to_string_lossy(), &target, &footage_import_options(s), session_footage_limit(s))?;
    let mut out = edit_video(s, "Reload Frame", move |v, cur| {
        // The frame the layer shows at the playhead, as `sync` picks it.
        let at = at_playhead(cur)?;
        if at >= frames.len() {
            return Err(EngineError::BadParams {
                cmd: "layer.videoLayers.reloadFrame".into(),
                msg: format!("the footage now has {} frames, so it has no frame {} to reload", frames.len(), at + 1),
            });
        }
        // A layer saved before footage frames were stored has no footage stack, and what it shows
        // may be painted. Its footage is the file's frames, not its painted ones, so Restore Frame
        // can still discard paint on the other frames. Nothing says what its frame at the
        // playhead was before, so that one may be painted: it stays as shown, and Restore Frame
        // brings the new footage.
        let legacy = v.original_frames.is_none();
        let n = v.frames.len();
        let original = v.original_frames.get_or_insert_with(|| (0..n).map(|i| frames.get(i).cloned().unwrap_or_else(|| blank_of(fmt))).collect());
        let fresh = frames.swap_remove(at);
        // Paint on the frame stays: the shown frame follows the file only while it is still the
        // footage. Restore Frame and Show Altered Video off then show the new file frame.
        let unpainted = !legacy && original.get(at).is_none_or(|footage| v.frames.get(at) == Some(footage));
        if let Some(footage) = original.get_mut(at) {
            *footage = fresh.clone();
        }
        if unpainted && let Some(shown) = v.frames.get_mut(at) {
            *shown = fresh;
        }
        Ok(())
    })?;
    if !warnings.is_empty() {
        out["warnings"] = Value::from(warnings);
    }
    Ok(out)
}

/// The pages of a TIFF that are pages of the document: full-resolution directories of the main
/// chain (not SubIFDs, thumbnails or masks), by index into [`photocraft_codecs::tiff_info`]'s
/// pages, and whether the walk listed every directory. Empty when the file can't be listed.
fn tiff_pages(bytes: &[u8]) -> (Vec<usize>, bool) {
    let Ok(info) = photocraft_codecs::tiff_info(bytes) else { return (Vec::new(), true) };
    let pages = info.pages.iter().enumerate().filter(|(_, p)| p.parent.is_none() && p.kind == photocraft_codecs::TiffPageKind::Page).map(|(i, _)| i).collect();
    (pages, info.complete)
}

/// Import › Video Frames to Layers: load frames from a file/sequence and add each as its own layer.
fn frames_to_layers(s: &mut Session, p: &Value) -> Result<Value> {
    let path = p
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| EngineError::BadParams { cmd: "file.import.videoFramesToLayers".into(), msg: "need `path`".into() })?
        .to_string();
    let target = frame_color::FrameTarget::of(s)?;
    let fmt = target.fmt;
    let Footage { frames, warnings, .. } = load_frames(&path, &target, &footage_import_options(s), session_footage_limit(s))?;
    let n = frames.len();
    s.edit("Video Frames to Layers", |doc, active| {
        let mut above = *active;
        let mut place = crate::layer_place::Place::AutoEditable;
        for (i, f) in frames.into_iter().enumerate() {
            let mut l = Layer::raster(format!("Frame {}", i + 1), fmt);
            if let LayerContent::Raster(surf) = &mut l.content {
                *surf = f;
            }
            above = Some(crate::layer_place::insert_new(doc, above, l, place));
            place = crate::layer_place::Place::AboveNew;
        }
        *active = above;
        Ok(())
    })?;
    Ok(json!({"layers": n, "warnings": warnings}))
}

/// The document's name without its extension, as a file name: a native document keeps whatever
/// name its file declares, parent-directory components included, and the frames are written
/// beside the chosen folder, not wherever the name leads.
fn safe_stem(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = leaf.rsplit_once('.').map_or(leaf, |(a, _)| a).trim();
    if stem.is_empty() || stem.chars().all(|c| c == '.') { "video".to_string() } else { stem.to_string() }
}

/// Export › Render Video: composite the whole document at each timeline frame and write an image
/// sequence (`{dir}/{stem}_NNNN.{format}`). Clean-room; no proprietary codec.
fn render_video(s: &mut Session, p: &Value) -> Result<Value> {
    let dir = p.get("dir").and_then(Value::as_str).ok_or_else(|| EngineError::BadParams { cmd: "file.export.renderVideo".into(), msg: "need `dir`".into() })?;
    std::fs::create_dir_all(dir).map_err(|e| EngineError::Other(format!("mkdir `{dir}`: {e}")))?;
    render_video_with(s, p, |name, bytes| crate::file_cmds::write_file(&format!("{dir}/{name}"), bytes), |_, _| true)
}

/// Render through a caller-owned writer. The writer receives one filename, never an ambient
/// directory. Returning false from progress stops at a frame boundary; the caller owns cleanup.
pub fn render_video_with(
    s: &Session,
    p: &Value,
    mut write: impl FnMut(&str, &[u8]) -> Result<()>,
    mut progress: impl FnMut(usize, usize) -> bool,
) -> Result<Value> {
    let dir = p.get("dir").and_then(Value::as_str).unwrap_or("");
    let format = p.get("format").and_then(Value::as_str).unwrap_or("png");
    let alpha = render_alpha(p)?;
    let st = s.active().ok_or(EngineError::NoDocument)?;
    let mut base = (*st.doc).clone();
    store(&mut base);
    let duration = base.timeline.as_ref().map_or(1, |t| t.duration).max(1);
    // Loaded timelines bypass the duration validation used by timeline.create/setProps.
    if duration > crate::timeline_cmds::MAX_DURATION {
        return Err(EngineError::Other(format!("the timeline is {duration} frames; Render Video is limited to {} frames", crate::timeline_cmds::MAX_DURATION)));
    }
    let range = render_range(p, base.timeline.as_ref())?;
    // Every rendered frame, in order; `frames` counts them.
    let frames = range.end() - range.start() + 1;
    // Only the GIF delay reads the rate (frames come from the duration); rates under 1 fps are
    // valid timelines, so only an unusable loaded rate falls back to 30.
    let fps = base.timeline.as_ref().map(|t| t.fps).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(30.0);
    let stem = safe_stem(&base.name);
    let fmt = base.pixel_format();
    let bounds = base.bounds();
    let (w, h) = (bounds.width() as usize, bounds.height() as usize);

    let cancelled = || EngineError::Other("render cancelled".into());
    if !progress(0, frames) {
        return Err(cancelled());
    }

    // The format is resolved as the encoder resolves it, so ".gif" and "GIF" are GIF and ".png"
    // and "PNG" are PNG too.
    let ext = format.rsplit(['.', '/', '\\']).next().unwrap_or(format);
    let codec = photocraft_formats::from_extension(ext).and_then(photocraft_formats::Format::raster_codec);

    // Animated GIF: one file, every frame quantised to its own palette.
    if codec == Some(photocraft_codecs::Format::Gif) {
        // Each frame is staged as f32 RGBA and every encoded frame is kept until the file is written;
        // reject over-budget sizes before an infallible allocation can abort the process.
        check_gif_budget(w as u64, h as u64, frames as u64).map_err(EngineError::Other)?;
        let delay = (100.0 / fps).round().clamp(1.0, 65535.0) as u16;
        let mut gframes = Vec::with_capacity(frames);
        for (i, f) in range.clone().enumerate() {
            let mut doc = base.clone();
            if let Some(t) = &mut doc.timeline {
                t.current = f;
            }
            sync(&mut doc);
            // The frames never reach the export pipeline's scratch check: refuse the placeholder
            // pixels of a failed read before they are encoded as real ones.
            let guard = crate::artboard_cmds::ScratchGuard::new(&doc)?;
            let surf = crate::file_cmds::flattened(&doc, fmt);
            let mut px = vec![[0.0f32; 4]; w * h];
            surf.read_rgba_into(bounds, &mut px);
            guard.check()?;
            gframes.push(gif_frame(px, w, delay)?);
            // The final report follows encoding/writing, so total means the output exists.
            if !progress((i + 1).min(frames.saturating_sub(1)), frames) {
                return Err(cancelled());
            }
        }
        let gif = photocraft_codecs::web::encode_gif_animated(w as u32, h as u32, &gframes, true).map_err(|e| EngineError::Other(e.to_string()))?;
        let name = format!("{stem}.gif");
        write(&name, &gif)?;
        if !progress(frames, frames) {
            return Err(cancelled());
        }
        let path = format!("{dir}/{name}");
        return Ok(json!({"frames": frames, "file": path}));
    }

    // Image sequence.
    // PSD / PSB frames would embed the files linked smart objects name: not for a restricted session.
    let opts = photocraft_io::ExportOptions { read_linked_files: s.authorize.is_none(), ..Default::default() };
    // Only a PNG sequence can hold the alpha the option chooses; other formats ignore it.
    let alpha = (codec == Some(photocraft_codecs::Format::Png)).then_some(alpha);
    let mut files = Vec::new();
    for (i, f) in range.enumerate() {
        let mut doc = base.clone();
        if let Some(t) = &mut doc.timeline {
            t.current = f;
        }
        sync(&mut doc);
        if let Some(alpha) = alpha {
            // The frame is flattened here, before the export pipeline's scratch check, which then
            // sees only the matted copy: refuse placeholder pixels from a failed read ourselves.
            let guard = crate::artboard_cmds::ScratchGuard::new(&doc)?;
            let matted = matted_frame(&doc, alpha)?;
            guard.check()?;
            doc = matted;
        }
        // Files are numbered from the first rendered frame, whatever frame the range starts at.
        let path = format!("{stem}_{i:04}.{format}");
        let bytes = photocraft_io::export(&doc, format, &opts).map(|r| r.bytes).map_err(|e| EngineError::Other(format!("render frame {f}: {e}")))?;
        write(&path, &bytes)?;
        files.push(path);
        if !progress(i + 1, frames) {
            return Err(cancelled());
        }
    }
    Ok(json!({"frames": files.len(), "dir": dir}))
}

/// The timeline frames Render Video writes, first to last, from its `range` param: `"all"` (or no
/// `range`) for every frame, `"workArea"` for the timeline's work area, or `{"start": N, "end": M}`
/// for frames N to M, both included. A document without a timeline has one frame, 0.
fn render_range(p: &Value, timeline: Option<&Timeline>) -> Result<std::ops::RangeInclusive<usize>> {
    let bad = |msg: String| EngineError::BadParams { cmd: "file.export.renderVideo".into(), msg };
    let last = timeline.map_or(1, |t| t.duration).max(1) - 1;
    match p.get("range") {
        None | Some(Value::Null) => Ok(0..=last),
        Some(Value::String(s)) if s == "all" => Ok(0..=last),
        Some(Value::String(s)) if s == "workArea" => {
            let mut t = timeline.cloned().ok_or_else(|| bad("`workArea` needs a timeline: the document has one frame".into()))?;
            // A loaded work area may be out of step with the duration.
            t.clamp();
            Ok(t.work_start..=t.work_end - 1)
        }
        Some(Value::Object(o)) => {
            if let Some(key) = o.keys().find(|k| !matches!(k.as_str(), "start" | "end")) {
                return Err(bad(format!("`range` takes `start` and `end`, not `{key}`")));
            }
            let frame = |key: &str| -> Result<usize> {
                o.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= last)
                    .ok_or_else(|| bad(format!("`{key}`: An integer between 0 and {last} is required.")))
            };
            let (start, end) = (frame("start")?, frame("end")?);
            if end < start {
                return Err(bad("The range of frames is incorrect.".into()));
            }
            Ok(start..=end)
        }
        Some(v) => Err(bad(format!("`range` must be \"all\", \"workArea\" or {{\"start\": N, \"end\": M}}, not {v}"))),
    }
}

/// Render Video's Alpha Channel choice for a sequence frame (#14163).
#[derive(Clone, Copy, Debug, PartialEq)]
enum RenderAlpha {
    /// No alpha in the file: the colours are composited over black, so transparent areas are black.
    None,
    /// The alpha is kept and fully transparent pixels take this colour: white for Straight, the
    /// matte for the premultiplied choices. Partly transparent pixels keep their colour and alpha
    /// (the issue measured only fully transparent ones).
    Kept([f32; 3]),
}

/// `alpha` and `matte` of `file.export.renderVideo`; a wrong type or name is an error.
fn render_alpha(p: &Value) -> Result<RenderAlpha> {
    let bad = |msg: &str| EngineError::BadParams { cmd: "file.export.renderVideo".into(), msg: msg.into() };
    let matte = match p.get("matte") {
        None | Some(Value::Null) => [0.0; 3],
        // `parse_hex` also reads "rrggbb" and "#rrggbbaa"; the matte is "#rrggbb" only.
        Some(Value::String(c)) => crate::commands::parse_hex(c)
            .filter(|_| c.len() == 7 && c.starts_with('#'))
            .map(|c| [c[0], c[1], c[2]])
            .ok_or_else(|| bad("`matte` must be \"#rrggbb\" or [r, g, b] in 0..1"))?,
        Some(Value::Array(a)) if a.len() == 3 => {
            let mut c = [0.0; 3];
            for (slot, v) in c.iter_mut().zip(a) {
                *slot = v.as_f64().filter(|x| (0.0..=1.0).contains(x)).ok_or_else(|| bad("`matte` as an array must hold 3 numbers in 0..1"))? as f32;
            }
            c
        }
        Some(_) => return Err(bad("`matte` must be \"#rrggbb\" or [r, g, b] in 0..1")),
    };
    match p.get("alpha") {
        None | Some(Value::Null) => Ok(RenderAlpha::None),
        Some(Value::String(a)) => match a.as_str() {
            "none" => Ok(RenderAlpha::None),
            "straight" | "premultipliedWhite" => Ok(RenderAlpha::Kept([1.0; 3])),
            "premultipliedBlack" => Ok(RenderAlpha::Kept([0.0; 3])),
            "premultipliedColor" => Ok(RenderAlpha::Kept(matte)),
            _ => Err(bad("`alpha` must be \"none\", \"straight\", \"premultipliedBlack\", \"premultipliedWhite\" or \"premultipliedColor\"")),
        },
        Some(_) => Err(bad("`alpha` must be a string")),
    }
}

/// `doc` as one layer holding its composite with `alpha` applied, at the document's own depth.
/// A frame left fully opaque is written without alpha, as any opaque export is.
fn matted_frame(doc: &Document, alpha: RenderAlpha) -> Result<Document> {
    let fmt = doc.pixel_format();
    let bounds = doc.bounds();
    let mut surf = crate::file_cmds::flattened_checked(doc, fmt, "file.export.renderVideo")?;
    let n = fmt.channels();
    let color = fmt.mode.color_channels();
    let paint = |rgb: [f32; 3]| photocraft_raster::from_rgba(&fmt, [rgb[0], rgb[1], rgb[2], 1.0]);
    let black = paint([0.0; 3]);
    let clear = paint(if let RenderAlpha::Kept(c) = alpha { c } else { [0.0; 3] });
    let mut band = Vec::new();
    // A band of tile rows at a time, so no frame-sized float buffer is held.
    for y in (bounds.y0..bounds.y1).step_by(photocraft_geom::TILE_SIZE as usize) {
        let rows = photocraft_geom::Rect::new(bounds.x0, y, bounds.x1, (y + photocraft_geom::TILE_SIZE).min(bounds.y1));
        surf.read_region_into(rows, &mut band);
        for px in band.chunks_exact_mut(n) {
            let a = px[color].clamp(0.0, 1.0);
            match alpha {
                RenderAlpha::None => {
                    for (c, k) in px[..color].iter_mut().zip(&black) {
                        *c = *c * a + k * (1.0 - a);
                    }
                    px[color] = 1.0;
                }
                RenderAlpha::Kept(_) if a <= 0.0 => px[..color].copy_from_slice(&clear[..color]),
                RenderAlpha::Kept(_) => {}
            }
        }
        surf.write_region(rows, &band);
    }
    let mut out = doc.clone();
    out.layers = vec![Layer::new("Layer 0", LayerContent::Raster(surf))].into();
    Ok(out)
}

/// One animated GIF frame from straight RGBA pixels, as Save for Web's GIF does (#3061): pixels
/// under 50 % opacity get the frame's transparent index, the rest are drawn opaque, and the
/// palette is built from the visible pixels with one entry kept for transparency.
fn gif_frame(mut px: Vec<[f32; 4]>, w: usize, delay_cs: u16) -> Result<photocraft_codecs::web::GifFrame> {
    use photocraft_algo::quantize::{self, Dither, Forced, PaletteKind};
    let transparent = px.iter().any(|p| p[3] < 0.5);
    let visible: Vec<[f32; 4]> = px.iter().filter(|p| p[3] >= 0.5).map(|p| [p[0], p[1], p[2], 1.0]).collect();
    // A fully transparent frame still needs a palette.
    let src = if visible.is_empty() { &px } else { &visible };
    let mut pal = quantize::build_palette(src, PaletteKind::Adaptive, if transparent { 255 } else { 256 }, Forced::None).map_err(EngineError::Other)?;
    let t = transparent.then(|| {
        pal.truncate(255);
        pal.push(pal.first().copied().unwrap_or([0, 0, 0]));
        pal.len() - 1
    });
    let indices = quantize::quantize(&mut px, w, &pal, Dither::None, 1.0, t);
    Ok(photocraft_codecs::web::GifFrame { indices, palette: pal, transparent: t.map(|i| i as u8), delay_cs })
}

macro_rules! spec {
    ($id:expr, $label:expr, $menu:expr, $en:expr, $run:expr) => {
        CommandSpec { id: $id, label: $label, menu: $menu, shortcut: None, params: "{} → {}", enabled: $en, journal: true, run: $run }
    };
}

pub fn specs() -> Vec<CommandSpec> {
    let vl = &["Layer", "Video Layers"] as &[&str];
    vec![
        spec!("layer.videoLayers.newBlankVideoLayer", "New Blank Video Layer", vl, has_doc, |s, p| new_blank(s, p)),
        spec!("layer.videoLayers.insertBlankFrame", "Insert Blank Frame", vl, active_video, |s, p| insert_blank(s, p)),
        spec!("layer.videoLayers.duplicateFrame", "Duplicate Frame", vl, active_video, |s, p| duplicate_frame(s, p)),
        spec!("layer.videoLayers.deleteFrame", "Delete Frame", vl, active_video, |s, p| delete_frame(s, p)),
        spec!("layer.videoLayers.restoreFrame", "Restore Frame", vl, active_video, |s, p| restore_frame(s, p)),
        spec!("layer.videoLayers.restoreAllFrames", "Restore All Frames", vl, active_video, |s, p| restore_all(s, p)),
        spec!("layer.videoLayers.showAlteredVideo", "Show Altered Video", vl, active_video, |s, p| show_altered(s, p)),
        spec!("layer.videoLayers.rasterize", "Rasterize", vl, active_video, |s, p| rasterize(s, p)),
        spec!("layer.rasterize.video", "Video", &["Layer", "Rasterize"], active_video, |s, p| rasterize(s, p)),
        CommandSpec {
            params: r#"{"path":file? (a media file or a folder of frames),"files":[path]? (the frames in order; give one of the two),"fps":number? (default: the footage's, else 30; also the rate of a timeline the document has),"name":str? (the layer's name; default: the file's),"center":bool=false (centre the frames on the canvas),"fit":bool=false (scale them to fit the canvas),"startFrame":int? (the frame number of the first frame; default: the one its file name ends in),"memoryLimitMB":int? (the footage limit of this import, 1 to 102400),"colorspace":str? (only "auto")} → {layer, frames, warnings}"#,
            ..spec!("layer.videoLayers.newVideoLayerFromFile", "New Video Layer from File…", vl, has_doc, |s, p| new_from_file(s, p))
        },
        CommandSpec {
            params: r#"{"path":file? (a media file or a folder of frames),"files":[path]? (the frames in order; give one of the two),"layer":id? (default: the active layer),"keepAltered":bool=true (what was painted on each frame goes onto the new footage's same frame),"fps":number? (also the timeline's rate),"center":bool=false (centre the frames on the canvas),"fit":bool=false (scale them to fit the canvas),"memoryLimitMB":int? (the footage limit of this import, 1 to 102400),"colorspace":str? (only "auto")} → {layer, frames, alteredKept, alteredDropped, warnings}"#,
            ..spec!("layer.videoLayers.replaceFootage", "Replace Footage…", vl, has_video, |s, p| replace_footage(s, p))
        },
        CommandSpec {
            params: r#"{"layer":id? (default: the active layer),"start":int? (the timeline frame footage frame 0 sits on; may be negative),"startNumber":int? (the same as a frame number),"trimIn":int? (the first footage frame shown),"trimOut":int? (the footage frame the clip stops before; null: the footage's end)} → {layer, start, end, trimIn, trimOut} (the timeline frames the clip covers, end exclusive)"#,
            ..spec!("layer.videoLayers.setClip", "Set Clip", &[], has_video, |s, p| clip_cmds::set_clip(s, p))
        },
        CommandSpec {
            params: r#"{"layer":id? (default: the active layer)} → {layer, split} (the new layer, which shows the frames from the playhead on)"#,
            ..spec!("layer.videoLayers.splitAtPlayhead", "Split at Playhead", &[], has_video, |s, p| clip_cmds::split_at_playhead(s, p))
        },
        CommandSpec {
            params: r#"{"fps":number? (omitted or null keeps the current frame rate)} → {frames}"#,
            ..spec!("layer.videoLayers.interpretFootage", "Interpret Footage…", vl, active_video, |s, p| interpret_footage(s, p))
        },
        spec!("layer.videoLayers.reloadFrame", "Reload Frame", vl, active_video, |s, p| reload_frame(s, p)),
        CommandSpec {
            params: r#"{"path":str (media file or image sequence folder)} → {layers,warnings}"#,
            ..spec!("file.import.videoFramesToLayers", "Video Frames to Layers…", &["File", "Import"], has_doc, |s, p| frames_to_layers(s, p))
        },
        CommandSpec {
            params: r##"{"dir":folder,"format":"png|jpg|psd|tiff|…|gif"="png","alpha":"none|straight|premultipliedBlack|premultipliedWhite|premultipliedColor"="none" (png sequences only; none writes no alpha, transparent areas black),"matte":color=#000000 (premultipliedColor),"range":"all|workArea"="all" (or an object with start and end frames, both included)} → {frames, dir}|{frames, file}"##,
            ..spec!("file.export.renderVideo", "Render Video…", &["File", "Export"], render_video_enabled, |s, p| render_video(s, p))
        },
    ]
}

#[cfg(test)]
mod render_video_range_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "video_cmds/render_video_alpha_tests.rs"]
mod render_video_alpha_tests;

#[cfg(test)]
#[path = "video_cmds/render_video_enabled_tests.rs"]
mod render_video_enabled_tests;
