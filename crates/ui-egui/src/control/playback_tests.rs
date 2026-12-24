//! The playback methods as a control client sees them. That the playhead moves while a timeline plays is tested with
//! the panel, in `panels/timeline_ui.rs`.

use super::super::handle;
use super::*;

fn call(app: &mut PhotocraftApp, method: &str, params: Value) -> Value {
    let ctx = app.ctx().clone();
    let (req, _rx) = ControlRequest::new(method, params);
    match handle(app, &ctx, &req) {
        Reply::Done(v) => v,
        _ => panic!("{method}: expected an immediate reply"),
    }
}

/// An engine command as `engine.execute` runs it.
fn execute(app: &mut PhotocraftApp, command: &str, params: Value) -> Value {
    call(app, "engine.execute", json!({"command": command, "params": params}))
}

/// The window with no document, the Timeline panel closed.
fn app() -> Box<PhotocraftApp> {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    crate::panel_docking::show_panel(&mut app, "timeline", Some(false)).unwrap();
    app
}

/// A document with a timeline of 24 frames whose work area is frames 4..10, the playhead on `frame`.
fn app_with_timeline(frame: usize) -> Box<PhotocraftApp> {
    let mut app = app();
    app.run("file.new", json!({"width": 64, "height": 48})).unwrap();
    app.run("timeline.create", json!({"duration": 24, "fps": 12.0})).unwrap();
    app.run("timeline.setProps", json!({"workStart": 4, "workEnd": 10})).unwrap();
    app.run("timeline.setFrame", json!({"frame": frame})).unwrap();
    app
}

fn state(app: &mut PhotocraftApp) -> Value {
    let reply = call(app, "timeline.state", json!({}));
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

#[test]
fn state_answers_without_a_timeline_and_reads_the_document_s_one() {
    let mut app = app();
    let empty = state(&mut app);
    assert_eq!(empty, json!({"open": false, "playing": false, "timeline": null}), "no document");
    app.run("file.new", json!({"width": 64, "height": 48})).unwrap();
    assert_eq!(state(&mut app), empty, "a document without a timeline");

    let mut app = app_with_timeline(6);
    // Loop Playback and the start number, which no command of this tree sets yet.
    let doc = std::sync::Arc::make_mut(app.session.active_mut().unwrap().doc_mut());
    let timeline = doc.timeline.as_mut().unwrap();
    timeline.loop_playback = !timeline.loop_playback;
    timeline.start_number = 1001;
    let looped = timeline.loop_playback;
    let read = state(&mut app);
    assert_eq!(
        read["timeline"],
        json!({"current": 6, "duration": 24, "fps": 12.0, "loop": looped, "startNumber": 1001, "time": 0.5, "workEnd": 10, "workStart": 4}),
        "{read}"
    );
}

#[test]
fn play_needs_a_timeline_and_opens_the_panel() {
    let mut app = app();
    let no_document = call(&mut app, "timeline.play", json!({}));
    assert_eq!(no_document["ok"], false, "{no_document}");
    app.run("file.new", json!({"width": 64, "height": 48})).unwrap();
    let no_timeline = call(&mut app, "timeline.play", json!({}));
    assert_eq!(no_timeline["ok"], false, "{no_timeline}");
    assert_ne!(no_timeline["error"], no_document["error"], "each refusal names what is missing");
    assert_eq!(state(&mut app), json!({"open": false, "playing": false, "timeline": null}), "a refused play opens and starts nothing");

    app.run("timeline.create", json!({"duration": 24, "fps": 12.0})).unwrap();
    let played = call(&mut app, "timeline.play", json!({}));
    assert_eq!(played["ok"], true, "{played}");
    assert_eq!(played["result"]["open"], true, "the panel that moves the playhead is open: {played}");
    assert_eq!(played["result"]["playing"], true, "{played}");
    assert_eq!(played["result"], state(&mut app), "the reply is the state");
    let inspect = call(&mut app, "ui.inspect", json!({}));
    assert_eq!(inspect["result"]["timeline"], json!({"open": true, "playing": true}), "ui.inspect says so too");

    // Play while it plays goes on playing; Stop leaves the panel open.
    let again = call(&mut app, "timeline.play", json!({}));
    assert_eq!(again["result"]["playing"], true, "{again}");
    let stopped = call(&mut app, "timeline.stop", json!({}));
    assert_eq!(stopped["result"]["playing"], false, "{stopped}");
    assert_eq!(stopped["result"]["open"], true, "{stopped}");
    let inspect = call(&mut app, "ui.inspect", json!({}));
    assert_eq!(inspect["result"]["timeline"], json!({"open": true, "playing": false}));
}

#[test]
fn stop_keeps_the_playhead_unless_asked_to_rewind() {
    let mut app = app_with_timeline(6);
    call(&mut app, "timeline.play", json!({}));
    let stopped = call(&mut app, "timeline.stop", json!({}));
    assert_eq!(stopped["result"]["playing"], false, "{stopped}");
    assert_eq!(stopped["result"]["timeline"]["current"], 6, "{stopped}");

    // A `rewind` that is no yes or no is refused before anything stops.
    call(&mut app, "timeline.play", json!({}));
    for bad in [json!("yes"), json!(1)] {
        let refused = call(&mut app, "timeline.stop", json!({"rewind": bad}));
        assert_eq!(refused["ok"], false, "{bad}: {refused}");
        assert!(refused["error"].as_str().unwrap().contains("rewind"), "{refused}");
    }
    assert_eq!(state(&mut app)["playing"], true);

    // Rewind goes to the timeline's first frame, which is before this work area.
    let rewound = call(&mut app, "timeline.stop", json!({"rewind": true}));
    assert_eq!(rewound["result"]["playing"], false, "{rewound}");
    assert_eq!(rewound["result"]["timeline"]["current"], 0, "{rewound}");

    // Stopped already, Stop is no error, and a null `rewind` asks for none.
    app.run("timeline.setFrame", json!({"frame": 7})).unwrap();
    let idle = call(&mut app, "timeline.stop", json!({"rewind": null}));
    assert_eq!(idle["ok"], true, "{idle}");
    assert_eq!(idle["result"]["timeline"]["current"], 7, "{idle}");
}

#[test]
fn stop_without_a_timeline_fails_only_to_rewind() {
    let mut app = app();
    for document in [false, true] {
        if document {
            app.run("file.new", json!({"width": 64, "height": 48})).unwrap();
        }
        let stopped = call(&mut app, "timeline.stop", json!({}));
        assert_eq!(stopped["ok"], true, "document {document}: {stopped}");
        assert_eq!(stopped["result"], state(&mut app), "document {document}");
        let rewound = call(&mut app, "timeline.stop", json!({"rewind": true}));
        assert_eq!(rewound["ok"], false, "document {document}: there is no first frame to go to: {rewound}");
    }
}

#[test]
fn engine_timeline_replies_say_whether_the_timeline_plays() {
    let mut app = app_with_timeline(6);
    let moved = execute(&mut app, "timeline.setFrame", json!({"frame": 5}));
    assert_eq!(moved["result"]["timeline"]["playing"], false, "{moved}");
    call(&mut app, "timeline.play", json!({}));
    let info = execute(&mut app, "timeline.info", json!({}));
    assert_eq!(info["result"]["timeline"]["playing"], true, "{info}");
    assert_eq!(info["result"]["timeline"]["current"], 5, "beside what the engine replied: {info}");

    // A reply that holds no timeline is the engine's own.
    let deleted = execute(&mut app, "timeline.delete", json!({}));
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert!(deleted["result"]["timeline"].is_null(), "{deleted}");
    assert_eq!(state(&mut app)["playing"], false, "and a deleted timeline does not play");
}

#[test]
fn play_pause_is_a_command_and_the_methods_also_work_behind_a_dialog() {
    let mut app = app_with_timeline(6);
    let toggle = json!({"id": "timeline.playPause"});
    let started = call(&mut app, "ui.menu.invoke", toggle.clone());
    assert_eq!(started["result"]["playing"], true, "{started}");
    assert_eq!(started["result"], state(&mut app), "the command replies the state");
    let paused = call(&mut app, "ui.menu.invoke", toggle.clone());
    assert_eq!(paused["result"]["playing"], false, "{paused}");
    assert_eq!(paused["result"]["timeline"]["current"], 6, "{paused}");

    // A modal dialog refuses commands. The methods are no commands: a script can start and stop behind it.
    let opened = call(&mut app, "ui.menu.invoke", json!({"id": "image.imageSize"}));
    assert_eq!(opened["ok"], true, "{opened}");
    let refused = call(&mut app, "ui.menu.invoke", toggle);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(state(&mut app)["playing"], false, "the refused command started nothing");
    let played = call(&mut app, "timeline.play", json!({}));
    assert_eq!(played["result"]["playing"], true, "{played}");
    let stopped = call(&mut app, "timeline.stop", json!({}));
    assert_eq!(stopped["result"]["playing"], false, "{stopped}");
}

/// `timeline.play` is a method: sent as an engine command it is refused, and nothing plays.
#[test]
fn the_methods_are_not_engine_commands() {
    let mut app = app_with_timeline(6);
    for method in ["timeline.play", "timeline.stop", "timeline.state"] {
        let refused = execute(&mut app, method, json!({}));
        assert_eq!(refused["ok"], false, "{method}: {refused}");
    }
    assert_eq!(state(&mut app)["playing"], false);
}
