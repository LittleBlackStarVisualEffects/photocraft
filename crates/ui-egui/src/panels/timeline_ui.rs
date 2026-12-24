//! Window › Timeline: the panel that creates and drives the document timeline. The registry shows `body` in the
//! dock. All actions run the engine `timeline.*` commands, so the control channel drives it the same way.
//!
//! Playback is the panel's: [`play`], [`pause`] and [`toggle`] start and stop it for the transport buttons, the
//! `timeline.playPause` command and the control methods (`control/playback.rs`) alike, and the body's frame loop
//! ([`advance`]) moves the playhead while the panel is drawn.

use craft::behavior::IconId;
use craft::theme::variant::Tone;
use craft::timeline::PlaybackClock;
use craft::timeline::time::{FrameRate, Tick, TimeRange};
#[cfg(test)]
use craft::timeline::ui::TransportWords;
use craft::timeline::ui::{TransportBar, TransportButton};
use craft::ui::buttons::{Button, IconButton};
use craft::ui::contract::{Bind, Props as _, Show as _, ShowContainer as _, clicked};
use craft::ui::display::{Shade, Text};
use craft::ui::layout::RowAlign;
use craft::ui::layout_components::{Row, Stack};
use craft::ui::notices::{Notice, NoticeLayout};
use craft::ui::runtime::frame::request_repaint_after;
use craft::ui::style::TypeRole;
use craft::ui::value_drag::Slider;
use photocraft_doc::Timeline;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::PhotocraftApp;

/// The panel's id in the registry.
const PANEL: &str = "timeline";

/// The shell command that plays or pauses, as the transport's Play/Pause button does: a key bound to it and
/// `ui.menu.invoke` run it by this id.
pub(crate) const PLAY_PAUSE: &str = "timeline.playPause";

/// Timeline panel view state: the playback clock. Whether the panel is open is the workspace's.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TimelineUi {
    /// Drives playback; the playhead follows its position while it runs.
    #[serde(skip)]
    clock: PlaybackClock,
    /// The session's active-document generation when playback started: playback is that document's.
    #[serde(skip)]
    generation: u64,
    /// The frame playback last left the playhead on, and the rate it counted frames at. A playhead found elsewhere
    /// was moved by a command, and playback goes on from there.
    #[serde(skip)]
    shown: Option<(usize, FrameRate)>,
}

/// `PlaybackClock` has no equality; two states are equal when both play or both are stopped.
impl PartialEq for TimelineUi {
    fn eq(&self, other: &Self) -> bool {
        self.playing() == other.playing()
    }
}

impl TimelineUi {
    /// Whether playback runs.
    pub fn playing(&self) -> bool {
        self.clock.is_playing()
    }
}

/// The active document's timeline.
fn timeline(app: &PhotocraftApp) -> Option<&Timeline> {
    app.session.active().and_then(|d| d.doc.timeline.as_ref())
}

/// The work area as frames `first..end`: never empty and inside the timeline, whatever was stored.
fn work_area(tl: &Timeline) -> std::ops::Range<usize> {
    let end = tl.work_end.clamp(1, tl.duration.max(1));
    tl.work_start.min(end - 1)..end
}

/// The start of frame `frame` at `rate`.
fn tick_of(rate: FrameRate, frame: usize) -> Tick {
    rate.tick_of(i64::try_from(frame).unwrap_or(i64::MAX))
}

/// Whether the Timeline panel is open.
pub(crate) fn open(app: &PhotocraftApp) -> bool {
    crate::panel_docking::is_checked(app, PANEL)
}

/// Whether the active document has a timeline to play.
pub(crate) fn can_play(app: &PhotocraftApp) -> bool {
    timeline(app).is_some()
}

/// Whether the active document's timeline is playing. Playback is the document's it started in, and the panel's:
/// with another document active, once its timeline is deleted, or with the panel taken out of the workspace,
/// nothing plays, also before the next pass has stopped the clock.
pub(crate) fn playing(app: &PhotocraftApp) -> bool {
    let ui = &app.ui.timeline;
    ui.clock.is_playing() && ui.generation == app.session.active_generation() && can_play(app) && open(app)
}

/// What the playback commands and control methods reply: whether the panel is open, whether the active document's
/// timeline plays, and that timeline (`null` without a document or a timeline).
pub(crate) fn state(app: &PhotocraftApp) -> Value {
    let timeline = timeline(app).map(|tl| {
        json!({
            "current": tl.current,
            "duration": tl.duration,
            "fps": tl.fps,
            "loop": tl.loop_playback,
            "startNumber": tl.start_number,
            "time": tl.time(),
            "workEnd": tl.work_end,
            "workStart": tl.work_start,
        })
    });
    json!({ "open": open(app), "playing": playing(app), "timeline": timeline })
}

/// Starts playback of the active document's timeline and opens the Timeline panel, whose frame loop moves the
/// playhead. Playback stays in the work area: from a playhead outside it, it starts at the work area's first frame,
/// and so it does with Loop Playback off from the work area's last frame, where it would end at once (refused while
/// a job holds the playhead there, since moving it would throw the job's result away). Already playing, it plays on.
pub(crate) fn play(app: &mut PhotocraftApp) -> Result<(), String> {
    if app.session.active().is_none() {
        return Err(tl!("no document").into());
    }
    let Some(tl) = timeline(app).cloned() else {
        return Err(tl!("the document has no timeline (Create Video Timeline, or load footage)").into());
    };
    // Behind another tab, minimized or closed, the panel draws no frames and nothing would move.
    if !crate::panel_docking::is_front(app, PANEL) {
        crate::panel_docking::show_panel(app, PANEL, Some(true))?;
    }
    if playing(app) {
        return Ok(());
    }
    // A clock still running for another document would keep its own position.
    stop(app);
    let area = work_area(&tl);
    if !tl.loop_playback && tl.current.saturating_add(1) >= area.end {
        if let Some(why) = held(app) {
            return Err(why);
        }
        app.run("timeline.setFrame", json!({ "frame": area.start }))?;
    }
    let current = timeline(app).map_or(tl.current, |tl| tl.current);
    let from = if area.contains(&current) { current } else { area.start };
    let rate = FrameRate::from_f64(f64::from(tl.fps));
    let now = app.ctx().input(|i| i.time);
    let generation = app.session.active_generation();
    let ui = &mut app.ui.timeline;
    // With preroll the clock starts at the panel's next pass (`advance` steps it), not at the time of a request that
    // came in between two passes, so the first frame is shown for its whole length.
    ui.clock.play(now, tick_of(rate, from), 1.0, true);
    ui.generation = generation;
    ui.shown = Some((current, rate));
    app.ctx().request_repaint();
    Ok(())
}

/// Stops playback with the playhead at the frame the active document shows.
pub(crate) fn stop(app: &mut PhotocraftApp) {
    let at = timeline(app).map_or(Tick(0), |tl| tick_of(FrameRate::from_f64(f64::from(tl.fps)), tl.current));
    app.ui.timeline.clock.halt(at);
    app.ui.timeline.shown = None;
}

/// Stops playback where it is; with `rewind` the playhead then goes to the timeline's first frame.
pub(crate) fn pause(app: &mut PhotocraftApp, rewind: bool) -> Result<(), String> {
    stop(app);
    if rewind {
        app.run("timeline.setFrame", json!({ "frame": 0 }))?;
    }
    Ok(())
}

/// Play/Pause: pauses a playing timeline where it is, else plays.
pub(crate) fn toggle(app: &mut PhotocraftApp) -> Result<(), String> {
    if playing(app) { pause(app, false) } else { play(app) }
}

/// Runs [`PLAY_PAUSE`]; `None` for any other id. Replies as the control methods do ([`state`]).
pub(crate) fn command(app: &mut PhotocraftApp, id: &str) -> Option<Result<Value, String>> {
    (id == PLAY_PAUSE).then(|| toggle(app).map(|()| state(app)))
}

/// Why the active document's playhead stays where it is: a job at work on the frame shown (a filter) applies only to
/// the document it started from, and a moved playhead makes it another one. A save does not hold it.
fn held(app: &PhotocraftApp) -> Option<String> {
    app.session.active().and_then(|d| app.session.playhead_held(d.doc.id))
}

/// Playback's step of a window pass, whether or not the Timeline panel is drawn in it: behind another tab, in a
/// minimized group or with the panels hidden (Tab, a full-screen mode) the timeline plays on.
pub(crate) fn each_pass(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    advance(app, ctx, now);
}

/// The frame loop: while playback runs, the playhead follows the clock, which keeps wall-clock time (a pass
/// that comes late skips the frames it missed), and the next pass is asked for at the next frame boundary. Playback
/// stays in the work area: it loops there, or with Loop Playback off stops on its last frame. While a job holds the
/// playhead the clock waits on that frame with it, and playback goes on from there once the job is done.
fn advance(app: &mut PhotocraftApp, ctx: &egui::Context, now: f64) {
    if !app.ui.timeline.clock.is_playing() {
        return;
    }
    // Nothing plays without the timeline playback started on, and a stroke stays on the frame it began on.
    let tl = match timeline(app) {
        Some(tl) if playing(app) && crate::canvas::paint_tool::stroking(app).is_none() => tl.clone(),
        _ => return stop(app),
    };
    let rate = FrameRate::from_f64(f64::from(tl.fps));
    let area = work_area(&tl);
    let held = held(app).is_some();
    let ui = &mut app.ui.timeline;
    // A playhead that is not where playback left it was moved by a command (Go to Frame, a script): playback goes on
    // from there, or from the work area's first frame when that is outside it. A changed frame rate keeps the frame.
    // A held playhead keeps the clock on its frame, so the wait neither ends playback nor is caught up afterwards.
    if held || ui.shown != Some((tl.current, rate)) {
        let from = if area.contains(&tl.current) { tl.current } else { area.start };
        ui.clock.seek(now, tick_of(rate, from));
    }
    if tl.loop_playback {
        ui.clock.set_loop(Some(TimeRange::from_bounds(tick_of(rate, area.start), tick_of(rate, area.end))));
        ui.clock.set_stop_at(None);
    } else {
        ui.clock.set_loop(None);
        ui.clock.set_stop_at(Some(tick_of(rate, area.end - 1)));
    }
    // The step starts the clock at the first pass after Play, wraps it at the loop's end and stops it at the stop point.
    let _ = ui.clock.step(now, true);
    let mut at = ui.clock.position(now);
    let mut frame = usize::try_from(rate.frame_at(at)).unwrap_or(0);
    // The work area moved away from under the playhead.
    if !area.contains(&frame) {
        frame = area.start;
        at = tick_of(rate, frame);
        ui.clock.seek(now, at);
    }
    if ui.clock.is_playing() {
        request_repaint_after(ctx, tick_of(rate, frame.saturating_add(1)).saturating_sub(at).seconds());
    }
    if frame != tl.current && !held {
        // A refused move leaves the playhead where it is; the clock runs on, and the frames not shown are skipped.
        let _ = app.run("timeline.setFrame", json!({ "frame": frame }));
    }
    let left_on = timeline(app).map_or(frame, |tl| tl.current);
    app.ui.timeline.shown = Some((left_on, rate));
}

/// The transport row: Play/Pause, Stop, then the frame steps.
fn buttons() -> [TransportButton; 4] {
    [TransportButton::PlayStop, TransportButton::custom("stop", IconId::new("square"), "Stop"), TransportButton::StepBack, TransportButton::StepForward]
}

/// The `timeline` panel body.
pub(crate) fn body(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let now = ui.ctx().input(|i| i.time);
    if app.session.active().is_none() {
        stop(app);
        let _ = Notice::new(Tone::Neutral, tl!("Open a document to use the timeline.")).layout(NoticeLayout::Centred).show(ui);
        return;
    }
    advance(app, ui.ctx(), now);
    let tl = app.session.active().and_then(|d| d.doc.timeline.clone());
    let mut act: Option<(&'static str, Value)> = None;
    let Some(tl) = tl else {
        stop(app);
        Row::new().fill_width().align(RowAlign::Center).show(ui, |ui, _| {
            Stack::new().show(ui, |ui, _| {
                if clicked(&Button::new(tl!("Create Video Timeline")).show(ui)) {
                    act = Some(("timeline.create", json!({ "duration": 30, "fps": 30.0 })));
                }
                Text::new(tl!("30 frames @ 30 fps")).shade(Shade::Muted).show(ui);
            });
        });
        if let Some((cmd, p)) = act {
            let _ = app.run(cmd, p);
        }
        return;
    };

    let duration = tl.duration;
    let current = tl.current;
    let playing = playing(app);
    // What the transport asks of playback: the functions the control methods call run it after the row is drawn.
    let mut halt = false;
    let mut play_pause = false;
    let mut stop_button = false;
    let buttons = buttons();
    Row::new().fill_width().align(RowAlign::SpaceBetween).show(ui, |ui, _| {
        Row::new().show(ui, |ui, _| {
            let bar = TransportBar::new(tl!("Transport"), &buttons).playing(playing).editable(false).show(ui);
            match bar.pressed {
                Some(TransportButton::PlayStop) => play_pause = true,
                Some(TransportButton::Custom { id, .. }) if id == "stop" => stop_button = true,
                Some(TransportButton::StepBack) => {
                    halt = true;
                    act = Some(("timeline.previousFrame", json!({})));
                }
                Some(TransportButton::StepForward) => {
                    halt = true;
                    act = Some(("timeline.nextFrame", json!({})));
                }
                _ => {}
            }
            // Frame numbers, counted from the timeline's start number: the playhead's, then the last frame's.
            let shown = crate::i18n::fmt(
                crate::i18n::t("Frame {current} / {total}"),
                &[("current", &tl.number_of(current).to_string()), ("total", &tl.number_of(duration.saturating_sub(1)).to_string())],
            );
            Text::new(shown).role(TypeRole::Mono).show(ui);
            Text::new(format!("{:.2}s", tl.time())).role(TypeRole::Mono).shade(Shade::Muted).show(ui);
        });
        Row::new().show(ui, |ui, _| {
            if clicked(&IconButton::new(IconId::new("trash")).label(tl!("Delete Timeline")).tooltip(tl!("Delete Timeline")).show(ui)) {
                halt = true;
                act = Some(("timeline.delete", json!({})));
            }
            Text::new(format!("{:.0} fps", tl.fps)).shade(Shade::Muted).show(ui);
        });
    });

    // Scrubber: the playhead across the duration.
    if duration > 1 {
        let slid = Slider::new(Bind::given(current as f64), 0.0..=(duration - 1) as f64).step(1.0).label(tl!("Playhead")).show(ui);
        if slid.events.began() {
            halt = true;
        }
        if let Some(value) = slid.value().copied() {
            halt = true;
            act = Some(("timeline.setFrame", json!({ "frame": value.round() as u64 })));
        }
    }

    track_rows(app, ui, &tl);

    // A failed command is in the status bar (`PhotocraftApp::run`).
    if halt {
        stop(app);
    } else if play_pause {
        // Play refused while a job holds the playhead runs no command, so it says why itself.
        if let Err(why) = toggle(app) {
            app.ui.status = why;
            app.ui.status_error = true;
        }
    } else if stop_button {
        // The first Stop pauses; pressed while stopped, it rewinds.
        let _ = pause(app, !playing);
    }
    if let Some((cmd, p)) = act {
        let _ = app.run(cmd, p);
    }
}

/// Height of a track row, in points.
const TRACK_HEIGHT: f32 = 22.0;
/// Width of the track-name column, in points.
const TRACK_NAME_WIDTH: f32 = 120.0;

/// The tracks under the scrubber, top to bottom: a video track per layer (the Background has none) with its clip
/// across the timeline, then the audio track, which holds no clips. Read-only: the rows show `timeline.info`'s tracks.
/// A clip is described by the numbers of its first and last frame, counted from the timeline's start number.
fn track_rows(app: &PhotocraftApp, ui: &mut egui::Ui, tl: &Timeline) {
    let Some(doc) = app.session.active().map(|d| d.doc.clone()) else { return };
    let tokens = crate::theme::Tokens::get(ui.ctx());
    for track in photocraft_doc::layer_tracks(&doc) {
        let first = tl.number_of(track.clip_start);
        let last = tl.number_of(track.clip_start.saturating_add(track.clip_len.saturating_sub(1)));
        let described = crate::i18n::fmt(
            crate::i18n::t("{name}: clip from frame {first} to {last}"),
            &[("name", &track.name), ("first", &first.to_string()), ("last", &last.to_string())],
        );
        track_row(ui, &tokens, &track.name, &described, Some((track.clip_start, track.clip_len)), tl.duration, tl.current);
    }
    let audio = tl!("Audio Track");
    let described = crate::i18n::fmt(crate::i18n::t("{name}: no clips"), &[("name", audio)]);
    track_row(ui, &tokens, audio, &described, None, tl.duration, tl.current);
}

/// One track row: the name, then the lane with the clip (`start`, `len` in frames) and the playhead.
fn track_row(ui: &mut egui::Ui, t: &crate::theme::Tokens, name: &str, described: &str, clip: Option<(usize, usize)>, duration: usize, current: usize) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), TRACK_HEIGHT), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ListItem, true, described));
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter_at(rect);
    let split = (rect.left() + TRACK_NAME_WIDTH).min(rect.right());
    let name_rect = egui::Rect::from_min_max(rect.min, egui::pos2(split, rect.bottom()));
    let lane = egui::Rect::from_min_max(egui::pos2(split, rect.top() + 1.0), egui::pos2(rect.right(), rect.bottom() - 1.0));
    let galley = painter.layout_no_wrap(name.to_owned(), egui::TextStyle::Body.resolve(ui.style()), t.text);
    painter.with_clip_rect(name_rect.shrink2(egui::vec2(4.0, 0.0))).galley(
        egui::pos2(name_rect.left() + 4.0, rect.center().y - galley.size().y / 2.0),
        galley,
        t.text,
    );
    painter.rect_filled(lane, t.radius_sm, t.field);
    let frames = duration.max(1) as f32;
    let x_of = |frame: usize| lane.left() + lane.width() * (frame as f32 / frames).min(1.0);
    if let Some((start, len)) = clip {
        let clip_rect = egui::Rect::from_min_max(egui::pos2(x_of(start), lane.top() + 2.0), egui::pos2(x_of(start + len), lane.bottom() - 2.0));
        painter.rect_filled(clip_rect, t.radius_sm, t.accent_soft);
        painter.rect_stroke(clip_rect, t.radius_sm, egui::Stroke::new(1.0, t.accent_border), egui::StrokeKind::Inside);
    }
    let x = x_of(current) + lane.width() / frames / 2.0;
    painter.vline(x, lane.y_range(), egui::Stroke::new(1.0, t.accent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;
    use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable};

    fn frame(h: &Harness<'static, Box<PhotocraftApp>>) -> u64 {
        h.state().session.active().unwrap().doc.timeline.as_ref().unwrap().current as u64
    }

    /// Starts playback with the Play button, so the clock starts from the playhead's frame.
    fn play(h: &mut Harness<'static, Box<PhotocraftApp>>) {
        h.get_by_label(TransportWords::default().play_stop.as_str()).click();
        h.run_steps(2);
        assert!(h.state().ui.timeline.playing());
    }

    /// A document with a timeline of `duration` frames at `fps`, the work area `work` and Loop Playback as `looped`.
    fn timeline_app(duration: usize, fps: f64, work: std::ops::Range<usize>, looped: bool) -> Box<PhotocraftApp> {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 100, "height": 80})).unwrap();
        app.run("timeline.create", json!({"duration": duration, "fps": fps})).unwrap();
        app.run("timeline.setProps", json!({"workStart": work.start, "workEnd": work.end})).unwrap();
        edit_timeline(&mut app, |tl| tl.loop_playback = looped);
        app
    }

    /// Changes what no command of this tree sets yet (Loop Playback, the start number).
    fn edit_timeline(app: &mut PhotocraftApp, edit: impl FnOnce(&mut Timeline)) {
        let doc = std::sync::Arc::make_mut(app.session.active_mut().unwrap().doc_mut());
        edit(doc.timeline.as_mut().unwrap());
    }

    /// The panel body over `app`, each pass `dt` seconds after the one before.
    fn panel(app: Box<PhotocraftApp>, dt: f32) -> Harness<'static, Box<PhotocraftApp>> {
        let mut h =
            Harness::builder().with_context(app.ctx().clone()).with_size(vec2(1000.0, 700.0)).with_step_dt(dt).build_ui_state(|ui, app| body(app, ui), app);
        h.run_steps(2);
        h
    }

    /// The playhead's frame after each of `passes` passes.
    fn watch(h: &mut Harness<'static, Box<PhotocraftApp>>, passes: usize) -> Vec<u64> {
        (0..passes)
            .map(|_| {
                h.step();
                frame(h)
            })
            .collect()
    }

    /// Play started the clock with preroll and nothing stepped it, so the playhead never left its frame.
    #[test]
    fn playback_moves_the_playhead_forward() {
        // A tenth of a frame per pass.
        let mut h = panel(timeline_app(100, 10.0, 0..100, true), 0.01);
        play(&mut h);
        let before = frame(&h);
        let seen = watch(&mut h, 60);
        assert!(h.state().ui.timeline.playing());
        assert!(frame(&h) > before, "the playhead advanced: {seen:?}");
        assert!(seen.windows(2).all(|pair| pair[1] == pair[0] || pair[1] == pair[0] + 1), "one frame at a time while the passes keep up: {seen:?}");

        // Passes that come late skip frames instead of slowing playback down: three frames a pass here.
        let mut late = panel(timeline_app(100, 10.0, 0..100, true), 0.3);
        play(&mut late);
        let seen = watch(&mut late, 6);
        assert!(seen.windows(2).all(|pair| pair[1] > pair[0] + 1), "frames are skipped: {seen:?}");
    }

    /// The playhead moved under a running filter, and its result was thrown away as made from another document.
    #[test]
    fn a_job_on_the_document_finishes_while_the_timeline_plays() {
        use std::sync::atomic::Ordering;
        let mut h = panel(timeline_app(100, 10.0, 0..100, true), 0.05);
        play(&mut h);
        watch(&mut h, 6);
        let (gate, job) = held_job(&mut h);
        let before = frame(&h);
        let during = watch(&mut h, 12);
        assert!(during.iter().all(|at| *at == before), "the playhead waits for the job: {during:?}");
        assert!(h.state().ui.timeline.playing(), "and the timeline still plays");

        gate.store(true, Ordering::Relaxed);
        let applied = h.state_mut().session.wait_job(job);
        assert_eq!(applied.unwrap()["applied"], true, "the job's result applies");
        let after = watch(&mut h, 12);
        assert!(after.iter().any(|at| *at != before), "the playhead goes on after it: {after:?}");
    }

    /// A gated job on the active document, as a filter that takes a while; storing `true` in the gate lets it end.
    fn held_job(h: &mut Harness<'static, Box<PhotocraftApp>>) -> (std::sync::Arc<std::sync::atomic::AtomicBool>, photocraft_engine::jobs::JobId) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let gate = std::sync::Arc::new(AtomicBool::new(false));
        let open = std::sync::Arc::clone(&gate);
        let work = move |job: &photocraft_engine::jobs::JobCtx| {
            while !open.load(Ordering::Relaxed) {
                job.check()?;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok(())
        };
        let started = h.state_mut().session.start_job("filter.blur.gaussianBlur", json!({}), "Held Blur", true, work, |_, ()| Ok(json!({"applied": true}))).unwrap();
        let photocraft_engine::jobs::Started::Job(job) = started else { panic!("the job ran inline") };
        (gate, job)
    }

    /// The clock ran on while the playhead waited: without Loop Playback it reached the work area's end during the
    /// wait and playback was over, with the playhead still on the held frame.
    #[test]
    fn a_wait_for_a_job_longer_than_the_rest_of_the_work_area_does_not_end_playback() {
        let mut app = timeline_app(100, 10.0, 0..100, false);
        app.run("timeline.setFrame", json!({"frame": 90})).unwrap();
        // Half a frame per pass.
        let mut h = panel(app, 0.05);
        play(&mut h);
        watch(&mut h, 4);
        let (gate, job) = held_job(&mut h);
        let before = frame(&h);
        // Three times what was left of the work area.
        let during = watch(&mut h, 60);
        assert!(during.iter().all(|at| *at == before), "the playhead waits for the job: {during:?}");
        assert!(h.state().ui.timeline.playing(), "and the timeline still plays");
        gate.store(true, std::sync::atomic::Ordering::Relaxed);
        h.state_mut().session.wait_job(job).unwrap();
        let after = watch(&mut h, 40);
        assert!(after.windows(2).all(|pair| pair[1] == pair[0] || pair[1] == pair[0] + 1), "it goes on from the held frame, frame by frame: {after:?}");
        assert!(after[0] <= before + 1, "{after:?}");
        assert_eq!((frame(&h), h.state().ui.timeline.playing()), (99, false), "to the work area's last frame: {after:?}");

        // Play from that last frame would rewind the playhead: not under a job, whose result that throws away.
        let (gate, job) = held_job(&mut h);
        let refused = super::play(h.state_mut());
        assert!(refused.as_ref().is_err_and(|why| why.contains("Held Blur")), "{refused:?}");
        assert_eq!(frame(&h), 99);
        gate.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(h.state_mut().session.wait_job(job).unwrap()["applied"], true);
        super::play(h.state_mut()).unwrap();
        assert_eq!(frame(&h), 0);
    }

    /// The playhead moved only in the panel's body, so with the panel not drawn (the panels hidden with Tab, a
    /// full-screen mode, another tab in front) a playing timeline stood still and still said it played.
    #[test]
    fn playback_runs_in_passes_that_do_not_draw_the_panel() {
        let app = timeline_app(100, 10.0, 0..100, true);
        let mut h = Harness::builder()
            .with_context(app.ctx().clone())
            .with_size(vec2(1000.0, 700.0))
            .with_step_dt(0.05)
            .build_ui_state(|ui, app| each_pass(app, ui.ctx()), app);
        h.run_steps(2);
        super::play(h.state_mut()).unwrap();
        let before = frame(&h);
        let seen = watch(&mut h, 30);
        assert!(state(h.state())["playing"].as_bool().unwrap());
        assert!(frame(&h) > before, "the playhead advanced: {seen:?}");
    }

    #[test]
    fn playback_loops_in_the_work_area_or_stops_on_its_last_frame() {
        let work = 5..9;
        for looped in [true, false] {
            let mut app = timeline_app(20, 10.0, work.clone(), looped);
            app.run("timeline.setFrame", json!({"frame": 6})).unwrap();
            // Half a frame per pass, for five times the work area's length.
            let mut h = panel(app, 0.05);
            play(&mut h);
            let seen = watch(&mut h, 40);
            assert!(seen.iter().all(|at| (5..9).contains(at)), "loop {looped}: playback stays in the work area: {seen:?}");
            let playing = h.state().ui.timeline.playing();
            if looped {
                assert!(playing, "a looping timeline plays on");
                assert!(seen.windows(2).filter(|pair| pair[1] < pair[0]).count() > 1, "it starts the work area over, more than once: {seen:?}");
                assert!(seen.windows(2).all(|pair| pair[1] >= pair[0] || (pair[0] == 8 && pair[1] == 5)), "from its last frame to its first: {seen:?}");
            } else {
                assert!(!playing, "without Loop Playback it stops");
                assert!(seen.windows(2).all(|pair| pair[1] >= pair[0]), "and never starts over: {seen:?}");
                assert_eq!(frame(&h), 8, "on the work area's last frame: {seen:?}");
                assert!(!state(h.state())["playing"].as_bool().unwrap(), "which the state says");
            }
        }
    }

    #[test]
    fn play_starts_in_the_work_area() {
        let work = 5..9;
        // (playhead, Loop Playback, where playback starts)
        for (at, looped, starts) in [(1, true, 5), (15, true, 5), (1, false, 5), (15, false, 5), (8, false, 5), (7, false, 7), (8, true, 8)] {
            let mut app = timeline_app(20, 10.0, work.clone(), looped);
            app.run("timeline.setFrame", json!({"frame": at})).unwrap();
            // A hundredth of a frame per pass: playback is still on the frame it started on.
            let mut h = panel(app, 0.001);
            play(&mut h);
            assert_eq!(frame(&h), starts, "from frame {at}, loop {looped}");
        }
    }

    #[test]
    fn pause_keeps_the_playhead_and_rewind_takes_it_to_the_first_frame() {
        let mut h = panel(timeline_app(40, 10.0, 4..30, true), 0.05);
        h.state_mut().run("timeline.setFrame", json!({"frame": 10})).unwrap();
        assert!(toggle(h.state_mut()).is_ok());
        watch(&mut h, 12);
        assert!(playing(h.state()));
        let reached = frame(&h);
        assert!(reached > 10);

        // Play/Pause pauses where playback is, and time passing moves nothing.
        assert!(toggle(h.state_mut()).is_ok());
        assert!(!playing(h.state()));
        watch(&mut h, 12);
        assert_eq!(frame(&h), reached);

        // A pause with rewind goes to the timeline's first frame, before the work area.
        assert!(super::play(h.state_mut()).is_ok());
        watch(&mut h, 4);
        assert!(pause(h.state_mut(), true).is_ok());
        watch(&mut h, 4);
        assert!(!playing(h.state()));
        assert_eq!(frame(&h), 0);
    }

    /// Go to Frame, a script or a frame step from outside the panel moves the playhead while it plays.
    #[test]
    fn playback_goes_on_from_where_a_command_puts_the_playhead() {
        let mut h = panel(timeline_app(100, 10.0, 0..60, true), 0.05);
        play(&mut h);
        watch(&mut h, 6);
        h.state_mut().run("timeline.setFrame", json!({"frame": 40})).unwrap();
        let seen = watch(&mut h, 10);
        assert!(h.state().ui.timeline.playing());
        assert!(seen.iter().all(|at| *at >= 40) && frame(&h) > 40, "it plays on from frame 40: {seen:?}");

        // Outside the work area, playback goes back to the work area's first frame.
        h.state_mut().run("timeline.setFrame", json!({"frame": 80})).unwrap();
        let seen = watch(&mut h, 4);
        assert!(seen.iter().all(|at| *at < 60), "{seen:?}");
        assert!(h.state().ui.timeline.playing());
    }

    #[test]
    fn playback_is_the_document_s_it_started_in() {
        let mut h = panel(timeline_app(100, 10.0, 0..100, true), 0.05);
        play(&mut h);
        watch(&mut h, 4);
        let reached = frame(&h);
        h.state_mut().run("file.new", json!({"width": 10, "height": 10})).unwrap();
        assert!(!playing(h.state()), "nothing plays in the new document, before the panel's next pass too");
        h.state_mut().run("document.activate", json!({"document": 0})).unwrap();
        assert!(!playing(h.state()), "nor back in the first one");
        watch(&mut h, 6);
        assert!(!h.state().ui.timeline.playing(), "the panel stopped the clock");
        assert_eq!(frame(&h), reached, "and the playhead stayed");

        // A deleted timeline plays nothing either.
        play(&mut h);
        h.state_mut().run("timeline.delete", json!({})).unwrap();
        assert!(!playing(h.state()));
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing());
    }

    /// The readout and the clips name frames by number, counted from the timeline's start number.
    #[test]
    fn frames_are_numbered_from_the_start_number() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 400, "height": 300, "background": "white"})).unwrap();
        app.run("layer.new.layer", json!({"name": "Top"})).unwrap();
        app.run("timeline.create", json!({"duration": 12, "fps": 24.0})).unwrap();
        app.run("timeline.setFrame", json!({"frame": 3})).unwrap();
        edit_timeline(&mut app, |tl| tl.start_number = 1001);
        let h = panel(app, 0.001);
        let rows: Vec<String> = h.query_all_by_role(egui::accesskit::Role::ListItem).filter_map(|n| n.accesskit_node().label()).collect();
        let top = rows.iter().find(|row| row.starts_with("Top:")).unwrap_or_else(|| panic!("no Top row: {rows:?}"));
        assert!(top.contains("1001") && top.contains("1012"), "{top}");
        assert!(h.query_all_by_label_contains("1004").next().is_some(), "the playhead's number is shown");
    }

    #[test]
    fn stop_step_and_scrub_pause_playback_and_second_stop_rewinds() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 100, "height": 80})).unwrap();
        app.run("timeline.create", json!({"duration": 10, "fps": 30.0})).unwrap();
        let mut h =
            Harness::builder().with_context(app.ctx().clone()).with_size(vec2(1000.0, 700.0)).with_step_dt(0.001).build_ui_state(|ui, app| body(app, ui), app);
        h.run_steps(2);

        // The Play button starts playback.
        play(&mut h);

        // The first Stop pauses; a second one rewinds to frame 0.
        h.get_by_label("Stop").click();
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing(), "first Stop pauses playback");
        h.state_mut().run("timeline.setFrame", json!({"frame": 5})).unwrap();
        h.run_steps(1);
        assert_eq!(frame(&h), 5, "a stopped clock leaves the playhead alone");
        h.get_by_label("Stop").click();
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing());
        assert_eq!(frame(&h), 0);

        // The frame steps pause playback.
        let words = TransportWords::default();
        play(&mut h);
        h.get_by_label(words.step_forward.as_str()).click();
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing(), "Next frame pauses playback");
        assert_eq!(frame(&h), 1);
        play(&mut h);
        h.get_by_label(words.step_back.as_str()).click();
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing(), "Previous frame pauses playback");
        assert_eq!(frame(&h), 0);

        // Scrubbing the playhead pauses playback and moves the frame.
        play(&mut h);
        let slider = h.get_by_role(egui::accesskit::Role::Slider).rect();
        let target = egui::pos2(slider.right() - 8.0, slider.center().y);
        h.event(egui::Event::PointerMoved(target));
        h.event(egui::Event::PointerButton { pos: target, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE });
        h.step();
        h.event(egui::Event::PointerButton { pos: target, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE });
        h.run_steps(2);
        assert!(!h.state().ui.timeline.playing(), "scrubbing pauses playback");
        assert!(frame(&h) > 0);
    }

    /// #18171: the panel lists a track per layer and the audio track, never one for the Background; Layer from
    /// Background adds the converted layer's track below the others.
    #[test]
    fn tracks_list_the_layers_without_the_background() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 400, "height": 300, "background": "white"})).unwrap();
        app.run("layer.new.layer", json!({"name": "Top"})).unwrap();
        app.run("timeline.create", json!({})).unwrap();
        let mut h = Harness::builder().with_context(app.ctx().clone()).with_size(vec2(1000.0, 700.0)).build_ui_state(|ui, app| body(app, ui), app);
        h.run_steps(2);
        let rows = |h: &Harness<'static, Box<PhotocraftApp>>| -> Vec<String> {
            h.query_all_by_role(egui::accesskit::Role::ListItem).filter_map(|n| n.accesskit_node().label()).collect()
        };
        let before = rows(&h);
        assert!(before.iter().any(|l| l.starts_with("Top:")) && before.iter().any(|l| l.starts_with("Audio Track:")), "{before:?}");
        assert!(!before.iter().any(|l| l.starts_with("Background")), "no track for the Background: {before:?}");
        h.state_mut().run("layer.new.layerFromBackground", json!({})).unwrap();
        h.run_steps(2);
        let after = rows(&h);
        let at = |name: &str| after.iter().position(|l| l.starts_with(name)).unwrap_or_else(|| panic!("no {name} row: {after:?}"));
        assert!(at("Top:") < at("Layer 0:") && at("Layer 0:") < at("Audio Track:"), "{after:?}");
    }
}
