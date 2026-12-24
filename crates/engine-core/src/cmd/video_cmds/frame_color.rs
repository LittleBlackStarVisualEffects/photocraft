//! Scene-linear footage in the document's colours.
//!
//! An EXR frame holds scene-linear light, and its import says so: a 32-bit float document with
//! a linear profile. Most documents show display-encoded colour. Narrowed to such a document as
//! raw numbers, an 18 % grey lands near black, and the plate would export darker than it came
//! in. So a frame decoded as 32-bit float is converted from its profile into the document's
//! before it is narrowed to the document's depth, as a layer copied from another document is.
//! A document in the frame's own profile takes the numbers as they are, values above 1.0
//! included. Frames at 8 or 16 bits are taken as they are, as before.

use std::sync::Arc;

use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_doc::Document;
use photocraft_raster::Surface;

use crate::color_cmds::ColorExt;
use crate::{EngineError, Result, Session};

/// What decoded frames become: surfaces in the document's pixel format and, with a session's
/// colour settings, its profile.
pub(super) struct FrameTarget {
    pub(super) fmt: PixelFormat,
    color: Option<Color>,
}

/// The document's side of a conversion, read once for a whole import.
struct Color {
    mode: ColorMode,
    icc: Option<Arc<Vec<u8>>>,
    profile: Arc<craft_cms::Profile>,
    intent: craft_cms::Intent,
    bpc: bool,
}

impl FrameTarget {
    /// Frames for the active document.
    pub(super) fn of(s: &Session) -> Result<Self> {
        let doc = &s.active().ok_or(EngineError::NoDocument)?.doc;
        let color = s.color();
        // The modes a profile describes. An Indexed, Bitmap, Duotone or Multichannel document
        // takes the numbers, as it takes any other frame.
        let managed = matches!(doc.mode, ColorMode::Rgb | ColorMode::Grayscale | ColorMode::Cmyk | ColorMode::Lab);
        let color = managed.then(|| Color {
            mode: doc.mode,
            icc: doc.icc_profile.clone(),
            profile: color.document_profile(doc),
            intent: color.settings.intent(),
            bpc: color.settings.bpc,
        });
        Ok(Self { fmt: doc.pixel_format(), color })
    }

    /// Frames in `fmt` with their numbers kept, whatever colour they describe.
    #[cfg(test)]
    pub(super) fn unmanaged(fmt: PixelFormat) -> Self {
        Self { fmt, color: None }
    }

    /// `frame`, a decoded footage file, ready to flatten for the target: a scene-linear one in
    /// the document's profile.
    pub(super) fn convert(&self, frame: &mut Document) -> Result<()> {
        if let Some(color) = &self.color
            && frame.depth == SampleType::F32
            && (frame.mode, &frame.icc_profile) != (color.mode, &color.icc)
        {
            crate::color_cmds::convert_document(frame, &color.profile, color.intent, color.bpc)?;
        }
        Ok(())
    }

    /// `frame` flattened as a surface of the target.
    pub(super) fn surface(&self, mut frame: Document) -> Result<Surface> {
        self.convert(&mut frame)?;
        Ok(crate::file_cmds::flattened(&frame, self.fmt))
    }

    /// [`Self::surface`] for a frame that came from a file, whose canvas may be too large to flatten.
    pub(super) fn surface_checked(&self, mut frame: Document, cmd: &str) -> Result<Surface> {
        self.convert(&mut frame)?;
        crate::file_cmds::flattened_checked(&frame, self.fmt, cmd)
    }
}
