//! The footage methods a pipeline loads plates with, and what a save keeps of them.

use super::*;
use std::cell::RefCell;
use std::rc::Rc;

fn call(app: &mut PhotocraftApp, ctx: &egui::Context, method: &str, params: Value) -> Value {
    let (req, _rx) = ControlRequest::new(method, params);
    match handle(app, ctx, &req) {
        Reply::Done(v) => v,
        _ => panic!("{method}: expected an immediate reply"),
    }
}

/// An app whose read capability serves a 16 × 12 red frame for every path under `plates/`, and whose
/// saves are listed in the returned log.
fn app_with_plates() -> (Box<PhotocraftApp>, Rc<RefCell<Vec<String>>>) {
    let png = {
        let mut s = photocraft_engine::Session::new();
        s.execute("file.new", json!({"width": 16, "height": 12, "background": "#ff0000"})).unwrap();
        photocraft_io::export(&s.active().unwrap().doc, "png", &photocraft_io::ExportOptions::default()).unwrap().bytes
    };
    let written: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = written.clone();
    let services = crate::Services {
        automation_read: Some(Box::new(move |path: &str| {
            if path.starts_with("plates/") {
                Ok(crate::AutomationReadResult { name: path.to_string(), bytes: png.clone(), save_path: None })
            } else {
                Err(photocraft_engine::EngineError::Automation {
                    code: photocraft_engine::error::AutomationErrorCode::FileNotFound,
                    message: format!("outside the read root: {path}"),
                })
            }
        })),
        export: Some(Box::new(|_, _, _| Ok((b"out".to_vec(), Vec::new())))),
        automation_write: Some(Box::new(move |path: &str, _: &[u8]| {
            log.borrow_mut().push(path.to_string());
            Ok(())
        })),
        ..Default::default()
    };
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), services);
    app.run("file.new", json!({"width": 64, "height": 48})).unwrap();
    (app, written)
}

fn plates(first: u32, count: u32) -> Vec<String> {
    (first..first + count).map(|n| format!("plates/shot.{n:04}.png")).collect()
}

fn left_edge(app: &PhotocraftApp, layer: u64) -> i32 {
    match &app.session.active().unwrap().doc.layer(photocraft_doc::LayerId(layer)).unwrap().content {
        photocraft_doc::LayerContent::Raster(surface) => surface.content_bounds().x0,
        _ => panic!("a video layer is raster"),
    }
}

/// A pipeline sends `paths`, names the layer and expects the plate in the middle of a larger canvas.
#[test]
fn new_video_layer_takes_paths_names_the_layer_and_centres_the_plate() {
    let (mut app, _) = app_with_plates();
    let ctx = app.ctx().clone();
    let r = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3), "name": "plate_main", "fps": 24}));
    assert_eq!(r["result"]["frames"], 3, "{r}");
    let centred = r["result"]["layer"].as_u64().unwrap();
    let doc = &app.session.active().unwrap().doc;
    assert!(doc.layer(photocraft_doc::LayerId(centred)).unwrap().name.starts_with("plate_main"));
    assert_eq!(doc.timeline.as_ref().map(|t| (t.start_number, t.duration, t.fps)), Some((1001, 3, 24.0)));

    let r = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3), "center": false}));
    let corner = r["result"]["layer"].as_u64().unwrap();
    assert!(left_edge(&app, centred) > left_edge(&app, corner), "centred unless the caller says otherwise");
    for bad in [json!({"paths": []}), json!({"paths": "plates/a.png"}), json!({"paths": plates(1, 1), "files": plates(1, 1)}), json!({"paths": plates(1, 1), "fit": "yes"})] {
        let r = call(&mut app, &ctx, "app.newVideoLayer", bad.clone());
        assert!(r["error"].is_string(), "{bad} is refused: {r}");
    }
}

/// A client replaces a layer's footage by layer id while another layer is active.
#[test]
fn replace_footage_takes_the_layer_it_is_told() {
    let (mut app, _) = app_with_plates();
    let ctx = app.ctx().clone();
    let first = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3)}))["result"]["layer"].as_u64().unwrap();
    let second = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3)}))["result"]["layer"].as_u64().unwrap();
    assert_eq!(app.session.active().unwrap().active_layer.map(|id| id.0), Some(second));
    let r = call(&mut app, &ctx, "app.replaceFootage", json!({"layer": first, "paths": plates(1001, 2), "keepAltered": true}));
    assert_eq!((r["result"]["layer"].as_u64(), r["result"]["frames"].as_u64()), (Some(first), Some(2)), "{r}");
    let frames = |layer: u64| app.session.active().unwrap().doc.layer(photocraft_doc::LayerId(layer)).unwrap().video.as_ref().unwrap().len();
    assert_eq!((frames(first), frames(second)), (2, 3));
}

/// A client asks what one import may keep before it sends a plate, and reads the refusal by its unit.
#[test]
fn the_footage_budget_is_the_limit_an_import_meets() {
    let (mut app, _) = app_with_plates();
    let ctx = app.ctx().clone();
    let budget = call(&mut app, &ctx, "app.footageBudget", json!({}))["result"].clone();
    let (limit, max) = (budget["limitMB"].as_u64().unwrap(), budget["maxMB"].as_u64().unwrap());
    assert!(limit >= 1 && limit <= max, "{budget}");
    assert!(budget["source"].is_string() && budget["env"].is_string(), "{budget}");
    let r = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1, 8), "memoryLimitMB": 1}));
    assert!(r["error"].as_str().is_some_and(|e| e.contains("MiB")), "{r}");
    assert!(app.session.active().unwrap().doc.timeline.is_none(), "a refused import adds nothing");

    // Answered behind a dialog too: a client sizes its request before it knows the window is busy.
    assert_eq!(call(&mut app, &ctx, "ui.menu.invoke", json!({"id": "image.imageSize"}))["ok"], true);
    assert_eq!(call(&mut app, &ctx, "app.footageBudget", json!({}))["result"]["limitMB"], limit);
}

/// A PSD keeps one image per layer. Saving a shot's workfile as PSD would drop the plate and every painted
/// frame, so it is refused unless the caller accepts that, and is then a copy: the document stays unsaved.
#[test]
fn a_psd_save_of_video_layers_needs_allow_flatten_and_is_then_a_copy() {
    let (mut app, written) = app_with_plates();
    let ctx = app.ctx().clone();
    call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3)}));
    for path in ["shot.psd", "shot.psb"] {
        let r = call(&mut app, &ctx, "app.save", json!({"path": path}));
        assert!(r["error"].as_str().is_some_and(|e| e.contains("allowFlatten") && e.contains(".pcraft")), "{r}");
    }
    assert!(written.borrow().is_empty(), "a refused save writes nothing");

    let r = call(&mut app, &ctx, "app.save", json!({"path": "shot.psd", "allowFlatten": true}));
    assert_eq!(r["result"]["path"], "shot.psd", "{r}");
    let state = app.session.active().unwrap();
    assert!(state.is_dirty() && state.path.is_none(), "the flattened copy is not the document's file");

    // The native format keeps every frame: that save is the document's.
    let r = call(&mut app, &ctx, "app.save", json!({"path": "shot.pcraft"}));
    assert_eq!(r["result"]["path"], "shot.pcraft", "{r}");
    assert!(!app.session.active().unwrap().is_dirty());
    assert_eq!(*written.borrow(), ["shot.psd", "shot.pcraft"]);
    assert!(call(&mut app, &ctx, "app.save", json!({"path": "again.psd", "allowFlatten": "yes"}))["error"].is_string());
}

/// A workfile that is a PSD gets a plate, and the pipeline saves it as it saves any workfile, without a path. The
/// reply has to say what is in the way (clients look for `allowFlatten`), not that a path is missing. A timeline
/// alone is the PSD's to keep, so that workfile still saves, also once a plate that numbered it is gone again (the
/// export then warns that the file counts from 0).
#[test]
fn a_psd_workfile_with_video_layers_is_refused_by_name_also_without_a_path() {
    let (mut app, written) = app_with_plates();
    let ctx = app.ctx().clone();
    let saved = call(&mut app, &ctx, "app.save", json!({"path": "work.psd"}));
    assert_eq!(saved["result"]["path"], "work.psd", "a document without a timeline is a PSD's to keep: {saved}");
    assert_eq!(app.session.active().unwrap().path.as_deref(), Some("work.psd"));
    assert_eq!(call(&mut app, &ctx, "app.save", json!({}))["ok"], true, "and saves back without a path");

    app.run("timeline.create", json!({"duration": 12, "fps": 24})).unwrap();
    assert!(app.session.active().unwrap().is_dirty());
    let r = call(&mut app, &ctx, "app.save", json!({}));
    assert_eq!(r["result"]["path"], "work.psd", "a timeline alone loses nothing in a PSD: {r}");
    assert!(!app.session.active().unwrap().is_dirty(), "and the save is the document's");
    let plate = call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3)}));
    let refused = call(&mut app, &ctx, "app.save", json!({}));
    assert!(refused["error"].as_str().is_some_and(|e| e.contains("allowFlatten")), "{refused}");
    app.run("layer.delete", json!({"layer": plate["result"]["layer"]})).unwrap();
    assert_eq!(app.session.active().unwrap().doc.timeline.as_ref().map(|t| t.start_number), Some(1001), "the plate's numbering is left");
    let r = call(&mut app, &ctx, "app.save", json!({}));
    assert_eq!(r["result"]["path"], "work.psd", "{r}");
    assert!(!app.session.active().unwrap().is_dirty());
    let before = written.borrow().len();
    call(&mut app, &ctx, "app.newVideoLayer", json!({"paths": plates(1001, 3)}));
    let r = call(&mut app, &ctx, "app.save", json!({}));
    assert!(r["error"].as_str().is_some_and(|e| e.contains("allowFlatten") && e.contains("work.psd")), "{r}");
    assert_eq!(written.borrow().len(), before, "a refused save writes nothing");
    // A flattened copy needs somewhere to go: it never replaces the workfile.
    let r = call(&mut app, &ctx, "app.save", json!({"allowFlatten": true}));
    assert!(r["error"].as_str().is_some_and(|e| e.contains("path")), "{r}");
    assert_eq!(written.borrow().len(), before);
}
