//! Timeline playback over the control channel: the `timeline.state`, `timeline.play` and `timeline.stop {rewind?}`
//! methods, the `timeline` entry of `ui.inspect`, and the `playing` flag the engine's `timeline.*` replies carry.
//! Playback itself is the Timeline panel's (`panels/timeline_ui.rs`): the methods call the functions its transport
//! buttons call, so the two cannot differ.

use super::params::{err, ok};
use super::{ControlRequest, PhotocraftApp, Reply, Value, json};
use crate::timeline_ui;

/// The playback methods. Each replies the panel's state, `{open, playing, timeline}`; `timeline.state` only reads it,
/// with or without a document.
pub(super) fn methods(app: &mut PhotocraftApp, _ctx: &egui::Context, req: &ControlRequest) -> Option<Reply> {
    let done = match req.method.as_str() {
        "timeline.state" => Ok(()),
        "timeline.play" => timeline_ui::play(app),
        "timeline.stop" => rewind_param(&req.params).and_then(|rewind| timeline_ui::pause(app, rewind)),
        _ => return None,
    };
    Some(match done {
        Ok(()) => ok(timeline_ui::state(app)),
        Err(error) => err(error),
    })
}

/// `timeline.stop`'s `rewind`: false when absent or null.
fn rewind_param(p: &Value) -> Result<bool, String> {
    match p.get("rewind") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(rewind)) => Ok(*rewind),
        Some(_) => Err("`rewind` must be true or false".into()),
    }
}

/// `ui.inspect`'s `timeline`: whether the panel is open and whether the active document's timeline plays.
pub(super) fn inspect(app: &PhotocraftApp) -> Value {
    json!({"open": timeline_ui::open(app), "playing": timeline_ui::playing(app)})
}

/// The reply of engine command `id` as `engine.execute` sends it: the `timeline` object of a `timeline.*` command
/// also says whether that timeline is `playing`, which the window knows and the engine does not.
pub(super) fn with_playing(app: &PhotocraftApp, id: &str, mut result: Value) -> Value {
    if id.starts_with("timeline.")
        && let Some(timeline) = result.get_mut("timeline").and_then(Value::as_object_mut)
    {
        timeline.insert("playing".into(), json!(timeline_ui::playing(app)));
    }
    result
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
