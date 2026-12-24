//! Clips on a numbered timeline: where loaded footage lands, what a layer shows outside its clip,
//! and what Replace Footage keeps.

use photocraft_doc::{LayerContent, LayerId};
use photocraft_engine::Session;
use serde_json::{Value, json};

fn session() -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 16, "height": 12})).unwrap();
    s
}

/// A folder for one test's frames, removed with the returned guard.
fn tmpdir() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    (dir, path)
}

/// Writes `count` red frames `<dir>/<stem><number>.png`, numbered from `first`, and returns their paths in order.
fn sequence(dir: &str, stem: &str, first: i64, count: i64) -> Vec<String> {
    let bytes = {
        let mut s = Session::new();
        s.execute("file.new", json!({"width": 16, "height": 12, "background": "#ff0000"})).unwrap();
        photocraft_io::export(&s.active().unwrap().doc, "png", &photocraft_io::ExportOptions::default()).unwrap().bytes
    };
    (first..first + count)
        .map(|number| {
            let path = format!("{dir}/{stem}{number:04}.png");
            std::fs::write(&path, &bytes).unwrap();
            path
        })
        .collect()
}

fn load(s: &mut Session, files: &[String], extra: Value) -> LayerId {
    let mut params = json!({"files": files});
    for (key, value) in extra.as_object().into_iter().flatten() {
        params[key] = value.clone();
    }
    LayerId(s.execute("layer.videoLayers.newVideoLayerFromFile", params).unwrap()["layer"].as_u64().unwrap())
}

fn timeline(s: &mut Session) -> Value {
    s.execute("timeline.info", json!({})).unwrap()["timeline"].clone()
}

fn track(s: &mut Session, id: LayerId) -> Value {
    timeline(s)["tracks"].as_array().unwrap().iter().find(|t| t["layerId"] == id.0).cloned().expect("the video layer has a track")
}

fn shows_pixels(s: &Session, id: LayerId) -> bool {
    match &s.active().unwrap().doc.layer(id).unwrap().content {
        LayerContent::Raster(surface) => !surface.content_bounds().is_empty(),
        _ => panic!("a video layer is raster"),
    }
}

/// Frames drawn on a blank video layer count from 0; a plate loaded beside them starts where they
/// do instead of renumbering them.
#[test]
fn a_numbered_sequence_beside_drawn_frames_starts_with_them_and_leaves_the_numbering() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    s.execute("layer.videoLayers.newBlankVideoLayer", json!({})).unwrap();
    let before = timeline(&mut s)["startNumber"].clone();
    let plate = load(&mut s, &sequence(&dir, "plate.", 1001, 4), json!({}));
    let t = timeline(&mut s);
    assert_eq!(t["startNumber"], before, "{t}");
    assert_eq!(track(&mut s, plate)["start"], 0);
    assert_eq!(t["duration"], 4);

    // Nothing numbers this timeline, so later plates start with it too, whatever their numbers:
    // lined up by number they landed a thousand frames after the first one.
    let again = load(&mut s, &sequence(&dir, "again.", 1001, 4), json!({}));
    let late = load(&mut s, &sequence(&dir, "late.", 1003, 2), json!({}));
    assert_eq!((track(&mut s, again)["start"].as_i64(), track(&mut s, late)["start"].as_i64()), (Some(0), Some(0)));
    let t = timeline(&mut s);
    assert_eq!((t["startNumber"].clone(), t["duration"].as_u64()), (before, Some(4)), "{t}");
}

/// Showing footage to its last frame is showing it to its end, and a trim left from a longer
/// version ends where the footage now does: the clip can still be moved.
#[test]
fn a_trim_to_the_footage_s_end_is_no_trim_and_outlives_shorter_footage() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "v1.", 1001, 6), json!({}));
    let r = s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "trimIn": 1, "trimOut": 6})).unwrap();
    assert!(r["trimOut"].is_null(), "{r}");

    s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "trimOut": 5})).unwrap();
    s.execute("layer.videoLayers.replaceFootage", json!({"layer": id.0, "files": sequence(&dir, "v2.", 1001, 4)})).unwrap();
    let moved = s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "start": 2})).unwrap();
    assert_eq!((moved["start"].as_i64(), moved["end"].as_i64()), (Some(3), Some(6)), "frames 1 to 3 of four, from timeline frame 3: {moved}");
    assert!(moved["trimOut"].is_null(), "{moved}");
}

#[test]
fn the_first_numbered_sequence_numbers_the_timeline_and_later_ones_line_up_with_it() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let plate = load(&mut s, &sequence(&dir, "plate.", 1001, 4), json!({}));
    let t = timeline(&mut s);
    assert_eq!((t["startNumber"].as_i64(), t["duration"].as_u64()), (Some(1001), Some(4)), "{t}");
    assert_eq!(track(&mut s, plate)["start"], 0);

    // A later sequence sits where its numbers say, and one past the end lengthens the timeline.
    let late = load(&mut s, &sequence(&dir, "late.", 1003, 4), json!({}));
    let (start, end) = (track(&mut s, late)["start"].as_i64().unwrap(), track(&mut s, late)["end"].as_i64().unwrap());
    assert_eq!((start, end), (2, 6));
    assert_eq!(timeline(&mut s)["duration"], 6);

    // `startFrame` is a frame number that overrules the files'.
    let placed = load(&mut s, &sequence(&dir, "placed.", 1, 2), json!({"startFrame": 1002}));
    assert_eq!(track(&mut s, placed)["start"], 1);
}

#[test]
fn footage_numbered_before_the_timeline_lengthens_it_at_the_front() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let plate = load(&mut s, &sequence(&dir, "plate.", 1001, 3), json!({}));
    s.execute("timeline.setFrame", json!({"number": 1002})).unwrap();
    let early = load(&mut s, &sequence(&dir, "early.", 999, 2), json!({}));
    let t = timeline(&mut s);
    assert_eq!(t["startNumber"], 999, "{t}");
    assert_eq!(track(&mut s, early)["start"], 0);
    assert_eq!(track(&mut s, plate)["start"], 2, "the clip already there stays on its frame numbers");
    let t = s.active().unwrap().doc.timeline.clone().unwrap();
    assert_eq!(t.number_of(t.current), 1002, "the playhead stays on its frame number");
}

#[test]
fn outside_its_clip_a_video_layer_is_empty_and_takes_no_paint() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "plate.", 1, 3), json!({}));
    s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "start": 2})).unwrap();
    assert_eq!(timeline(&mut s)["duration"], 5, "the timeline grows to the moved clip's end");
    s.execute("timeline.setFrame", json!({"frame": 0})).unwrap();
    assert!(!shows_pixels(&s, id), "before the clip the layer shows nothing");
    let refused = s.execute("edit.fill", json!({"color": "#00ff00"})).unwrap_err().to_string();
    assert!(refused.contains("outside the video layer's clip"), "{refused}");
    assert!(!shows_pixels(&s, id));

    // On the clip the same fill lands on the frame under the playhead, and only there.
    s.execute("timeline.setFrame", json!({"frame": 3})).unwrap();
    assert!(shows_pixels(&s, id));
    s.execute("edit.fill", json!({"color": "#00ff00"})).unwrap();
    assert_eq!(track(&mut s, id)["altered"], json!([3]), "altered frames are timeline frames");
}

#[test]
fn paint_is_refused_while_show_altered_video_is_off() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "plate.", 1, 2), json!({}));
    s.execute("edit.fill", json!({"color": "#00ff00"})).unwrap();
    s.execute("layer.videoLayers.showAlteredVideo", json!({})).unwrap();
    let before = track(&mut s, id);
    let refused = s.execute("edit.fill", json!({"color": "#0000ff"})).unwrap_err().to_string();
    assert!(refused.contains("Show Altered Video"), "{refused}");
    assert_eq!(track(&mut s, id), before);
}

#[test]
fn a_trimmed_clip_shows_only_its_frames_and_a_split_keeps_every_frame_where_it_was() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "plate.", 1, 6), json!({}));
    let r = s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "trimIn": 1, "trimOut": 5})).unwrap();
    assert_eq!((r["start"].as_i64(), r["end"].as_i64()), (Some(1), Some(5)), "trimming moves no frame: {r}");
    s.execute("timeline.setFrame", json!({"frame": 0})).unwrap();
    assert!(!shows_pixels(&s, id), "a trimmed-off frame is not shown");
    assert!(s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "trimIn": 5, "trimOut": 5})).is_err(), "a clip shows at least one frame");

    s.execute("timeline.setFrame", json!({"frame": 3})).unwrap();
    let r = s.execute("layer.videoLayers.splitAtPlayhead", json!({"layer": id.0})).unwrap();
    let rest = LayerId(r["split"].as_u64().unwrap());
    let (head, tail) = (track(&mut s, id), track(&mut s, rest));
    assert_eq!((head["start"].as_i64(), head["end"].as_i64()), (Some(1), Some(3)));
    assert_eq!((tail["start"].as_i64(), tail["end"].as_i64()), (Some(3), Some(5)));
    assert!(shows_pixels(&s, rest) && !shows_pixels(&s, id), "at the cut the second half shows");
    // One history step: undo joins them again.
    assert!(s.undo());
    assert!(s.active().unwrap().doc.layer(rest).is_none());
    assert_eq!(track(&mut s, id)["end"], 5);
}

#[test]
fn replace_footage_keeps_the_paint_and_the_clip() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "v1.", 1001, 4), json!({}));
    s.execute("layer.videoLayers.setClip", json!({"layer": id.0, "start": 2})).unwrap();
    for frame in [3, 5] {
        s.execute("timeline.setFrame", json!({"frame": frame})).unwrap();
        s.execute("edit.fill", json!({"color": "#00ff00"})).unwrap();
    }
    assert_eq!(track(&mut s, id)["altered"], json!([3, 5]));

    // A shorter version: the paint on a frame it still has stays, the paint past its end is reported.
    let shorter = sequence(&dir, "v2.", 1001, 3);
    let r = s.execute("layer.videoLayers.replaceFootage", json!({"layer": id.0, "files": shorter})).unwrap();
    assert_eq!((r["layer"].as_u64(), r["frames"].as_u64()), (Some(id.0), Some(3)), "{r}");
    assert_eq!((&r["alteredKept"], &r["alteredDropped"]), (&json!([1]), &json!([3])), "footage frames from 0: {r}");
    let t = track(&mut s, id);
    assert_eq!((t["start"].as_i64(), &t["altered"]), (Some(2), &json!([3])), "{t}");
    assert_eq!(timeline(&mut s)["startNumber"], 1001, "replacing footage renumbers nothing");

    // One history step, and `keepAltered: false` starts clean.
    assert!(s.undo());
    assert_eq!(track(&mut s, id)["altered"], json!([3, 5]));
    let r = s.execute("layer.videoLayers.replaceFootage", json!({"layer": id.0, "files": shorter, "keepAltered": false})).unwrap();
    assert_eq!((&r["alteredKept"], &r["alteredDropped"]), (&json!([]), &json!([1, 3])), "{r}");
    assert_eq!(track(&mut s, id)["altered"], json!([]));
}

/// A file's layer from a document saved before the footage was kept beside the frames: nothing says which pixels
/// were painted, and taking every frame for paint laid the whole old plate over the new one.
#[test]
fn replace_footage_on_a_layer_saved_without_its_footage_shows_the_new_plate() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    let id = load(&mut s, &sequence(&dir, "v1.", 1001, 4), json!({}));
    let doc = std::sync::Arc::make_mut(s.active_mut().unwrap().doc_mut());
    doc.layer_mut(id).unwrap().video.as_mut().unwrap().original_frames = None;

    let r = s.execute("layer.videoLayers.replaceFootage", json!({"layer": id.0, "files": sequence(&dir, "v2.", 1001, 4)})).unwrap();
    assert_eq!((&r["alteredKept"], &r["alteredDropped"]), (&json!([]), &json!([])), "{r}");
    assert!(r["warnings"].as_array().is_some_and(|w| w.iter().any(|w| w.as_str().is_some_and(|w| w.contains("paint")))), "{r}");
    assert_eq!(track(&mut s, id)["altered"], json!([]), "the layer shows the new footage");
}

#[test]
fn an_import_over_its_memory_limit_is_refused_before_it_changes_anything() {
    let (_keep, dir) = tmpdir();
    let mut s = session();
    // Every frame is kept as whole tiles: eight of them need more than one MiB.
    let files = sequence(&dir, "plate.", 1, 8);
    let refused = s.execute("layer.videoLayers.newVideoLayerFromFile", json!({"files": files, "memoryLimitMB": 1})).unwrap_err().to_string();
    assert!(refused.contains("MiB") && refused.contains("8 frames"), "{refused}");
    assert!(s.active().unwrap().doc.timeline.is_none(), "nothing was added");
    assert!(s.execute("layer.videoLayers.newVideoLayerFromFile", json!({"files": files, "memoryLimitMB": 0})).is_err(), "0 is not a limit");
    load(&mut s, &files, json!({"memoryLimitMB": 64}));
}

#[test]
fn centred_and_fitted_footage_lands_inside_the_canvas() {
    let (_keep, dir) = tmpdir();
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 64, "height": 48})).unwrap();
    let files = sequence(&dir, "plate.", 1, 1);
    let bounds = |s: &Session, id: LayerId| match &s.active().unwrap().doc.layer(id).unwrap().content {
        LayerContent::Raster(surface) => surface.content_bounds(),
        _ => panic!("a video layer is raster"),
    };
    let corner = load(&mut s, &files, json!({}));
    let centred = load(&mut s, &files, json!({"center": true}));
    let fitted = load(&mut s, &files, json!({"fit": true, "center": true}));
    let (corner, centred, fitted) = (bounds(&s, corner), bounds(&s, centred), bounds(&s, fitted));
    assert_eq!((corner.x0, corner.y0), (0, 0));
    assert_eq!((centred.x0 + centred.x1, centred.y0 + centred.y1), (64, 48), "the same margin on both sides");
    assert_eq!(centred.width(), corner.width());
    assert!(fitted.width() > corner.width() && fitted.x0 >= 0 && fitted.x1 <= 64 && fitted.y1 <= 48, "{fitted:?}");
}

/// A plate is scene-linear EXR, a comp document usually display-encoded. The frame has to look
/// in the document as the plate looks opened on its own, not land as its raw numbers (near black).
#[test]
fn a_scene_linear_exr_frame_keeps_its_look_in_a_display_document() {
    let (_keep, dir) = tmpdir();
    // The plate: a 32-bit linear document of one grey, and what it looks like as an 8-bit image.
    let mut plate = Session::new();
    plate.execute("file.new", json!({"width": 16, "height": 12, "depth": 32, "background": "#808080"})).unwrap();
    let export = |format: &str| photocraft_io::export(&plate.active().unwrap().doc, format, &photocraft_io::ExportOptions::default()).unwrap().bytes;
    let exr = format!("{dir}/plate.0001.exr");
    std::fs::write(&exr, export("exr")).unwrap();
    let look = photocraft_io::import("look.png", &export("png")).unwrap().document;
    let look = photocraft_compose::flatten_to_surface(&look, photocraft_color::PixelFormat::RGBA8, None).pixel(4, 4)[0];
    let stored = match &photocraft_io::import("plate.exr", &std::fs::read(&exr).unwrap()).unwrap().document.layers[0].content {
        LayerContent::Raster(surface) => surface.pixel(4, 4)[0],
        _ => panic!("an EXR opens as pixels"),
    };
    assert!(look - stored > 0.2, "the plate's numbers ({stored}) are far darker than its look ({look})");

    let shown = |s: &Session, id: LayerId| match &s.active().unwrap().doc.layer(id).unwrap().content {
        LayerContent::Raster(surface) => surface.pixel(4, 4)[0],
        _ => panic!("a video layer is raster"),
    };
    let mut s = session();
    let id = load(&mut s, std::slice::from_ref(&exr), json!({}));
    assert!((shown(&s, id) - look).abs() < 0.01, "an 8-bit document shows {} for a plate that looks {look}", shown(&s, id));

    // A document in the plate's own colour space takes its numbers as they are.
    let mut linear = Session::new();
    linear.execute("file.new", json!({"width": 16, "height": 12, "depth": 32, "profile": "linear-srgb"})).unwrap();
    let id = load(&mut linear, &[exr], json!({}));
    assert!((shown(&linear, id) - stored).abs() < 0.001, "{} vs {stored}", shown(&linear, id));
}
