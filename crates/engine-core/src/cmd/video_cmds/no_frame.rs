//! Edits no frame would keep.
//!
//! A video layer's pixels are the frame under the playhead: the next playhead move writes them
//! back to that frame and loads another. With the playhead outside the layer's clip there is no
//! such frame, and with Show Altered Video off the layer shows the untouched footage instead of
//! the painted frames. Paint put there would vanish at the next playhead move, so the commands
//! that change a layer's pixels are refused, as painting on a hidden layer is.

use serde_json::Value;

use super::OUTSIDE_CLIP;
use crate::Session;
use crate::channel_cmds::{Target, target_of};

pub(crate) const ALTERED_HIDDEN: &str = "Could not complete your request because Show Altered Video is off for the video layer.";

/// The commands beside the painting tools that change the target layer's pixels in place.
const FILLS: &[&str] = &[
    "edit.fill",
    "edit.fillForeground",
    "edit.fillBackground",
    "edit.fillForegroundPreserve",
    "edit.fillBackgroundPreserve",
    "edit.fillHistory",
    "edit.stroke",
    "edit.clear",
    "edit.cut",
    "edit.deleteAndFillSelection",
    "paint.patternStamp",
    "paint.contentAwareMove",
    "paint.remove",
];

/// Why command `id` with `params` must not run: it would change the pixels of a video layer that
/// shows no frame to keep them.
pub(crate) fn refusal(s: &Session, id: &str, params: &Value) -> Option<&'static str> {
    if !(crate::hidden_target::paints(id) || FILLS.contains(&id)) {
        return None;
    }
    // An Outline Fill on a new layer paints that layer, not the video layer.
    if id == "paint.outlineFill" && params.get("newLayer").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let params = crate::channel_cmds::inject_target(s, id, params.clone());
    if target_of(&params) != Target::Pixels {
        return None;
    }
    let st = s.active()?;
    let video = st.doc.layer(crate::commands::layer_param(s, &params).ok()?)?.video.as_ref()?;
    if video.frame_shown(st.doc.timeline.as_ref()).is_none() {
        Some(OUTSIDE_CLIP)
    } else if !video.show_altered && video.original_frames.is_some() {
        Some(ALTERED_HIDDEN)
    } else {
        None
    }
}
