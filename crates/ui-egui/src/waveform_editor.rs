//! Full-screen destructive Waveform Editor view with studio toolbar, overview minimap,
//! sample-level zoom, per-channel targeting, paste-mix, time-stretch, stereo/channel repair
//! tools, and isolated standalone playback preview.

use crate::icons;
use crate::theme::{Tokens, bold, mono, regular, rgb};
use crate::widgets::{icon_button, inset, key, key_fill, named_text_field, shade};
use crate::SoundApp;
use egui::{Align2, Color32, CornerRadius, Key, Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2};
use serde_json::json;
use soundcraft_dsp::waveform_ops;
use soundcraft_model::{ChannelFormat, Clip, ClipId, FileFormat, Session, Source, SourceAudio, SourceId, TrackId, TrackKind};
use std::path::PathBuf;
use std::sync::Arc;

/// Sentinel track identifier used to arm `soundcraft_playback::record::Recorder` for direct
/// Waveform Editor recording without creating any Multitrack track.
pub(crate) const WAVEFORM_REC_TRACK: TrackId = TrackId(u64::MAX);

/// Active standalone Waveform Editor microphone recording pass.
#[derive(Debug, Clone)]
pub struct WaveformRecording {
    pub source_id: SourceId,
    pub insert_at: usize,
    pub replace_end: Option<usize>,
    pub was_empty: bool,
    pub channels: usize,
    pub target_rate: u32,
    pub input_rate: u32,
    pub started_at: f64,
    pub take_path: PathBuf,
}

/// Per-frame snapshot of live recording progress for drawing the growing red waveform and LED meter.
struct LiveRecSnap {
    insert_at: usize,
    live_frames: usize,
    block_frames: f64,
    elapsed_secs: f64,
    peak: f32,
    blocks: soundcraft_playback::record::LiveTake,
}

#[derive(Clone, Copy)]
struct WaveView {
    start: f64,
    end: f64,
    v_zoom: f32,
}

const MINIMAP_H: f32 = 46.0;
const RULER_H: f32 = 24.0;
const CH_GUTTER_W: f32 = 62.0;
const LEFT_RAIL_W: f32 = 264.0;
const TOP_BAR_H: f32 = 58.0;
const LOWER_BAR_H: f32 = 22.0;
const STATUS_BAR_H: f32 = 22.0;

/// Drag mode on the overview minimap.
#[derive(Debug, Clone, Copy, PartialEq)]
enum MinimapDrag {
    Pan { anchor_x: f32, orig_start: f64, orig_end: f64 },
    LeftEdge,
    RightEdge,
}

/// Drag mode on the main waveform canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaveDrag {
    Select { anchor: usize },
    LeftEdge,
    RightEdge,
}

/// Interactive state for the Waveform Editor view (ephemeral UI state; edited audio lives in
/// `engine.session().pool` with full Undo/Redo support).
#[derive(Debug, Clone)]
pub struct WaveformEditorState {
    pub source_id: Option<SourceId>,
    pub clip_id: Option<ClipId>,
    /// Visible sample range `[view_start, view_end)` in frames.
    pub view_start: f64,
    pub view_end: f64,
    /// Vertical amplitude zoom factor (`1.0` = full scale `-1..+1`).
    pub v_zoom: f32,
    /// Playhead / insertion cursor in frames.
    pub cursor: usize,
    /// Selected frame range `(start, end)` with `start < end`.
    pub selection: Option<(usize, usize)>,
    /// Per-channel edit/playback enable flags (`true` = active, `false` = locked/muted in preview).
    pub enabled_channels: Vec<bool>,
    pub loop_selection: bool,
    pub snap_zero_crossing: bool,
    /// Tool parameter state.
    pub gain_db: f32,
    pub norm_target_db: f32,
    pub norm_per_channel: bool,
    pub fade_shape: String,
    pub paste_mix_existing_db: f32,
    pub paste_mix_clip_db: f32,
    pub paste_mix_invert: bool,
    pub stretch_ratio: f32,
    pub pitch_semitones: f32,
    pub delay_channel: usize,
    pub delay_ms: f32,
    pub mid_db: f32,
    pub side_db: f32,
    pub selected_plugin: String,
    /// Floating HUD gain value staged while dragging.
    pub hud_gain_db: f32,
    /// Channel count (`1` = Mono, `2` = Stereo) for newly created empty audio files.
    pub new_wave_channels: usize,
    /// Search filter for the left-hand Files & Clips browser.
    pub clips_filter: String,
    /// Height in points of the Files & Clips pane above the destructive tools inspector.
    pub clips_pane_height: f32,
    /// Active pointer drags.
    minimap_drag: Option<MinimapDrag>,
    wave_drag: Option<WaveDrag>,
}

impl Default for WaveformEditorState {
    fn default() -> Self {
        Self {
            source_id: None,
            clip_id: None,
            view_start: 0.0,
            view_end: 48_000.0,
            v_zoom: 1.0,
            cursor: 0,
            selection: None,
            enabled_channels: Vec::new(),
            loop_selection: false,
            snap_zero_crossing: false,
            gain_db: 0.0,
            norm_target_db: -1.0,
            norm_per_channel: false,
            fade_shape: "linear".into(),
            paste_mix_existing_db: 0.0,
            paste_mix_clip_db: 0.0,
            paste_mix_invert: false,
            stretch_ratio: 1.0,
            pitch_semitones: 0.0,
            delay_channel: 1,
            delay_ms: 0.0,
            mid_db: 0.0,
            side_db: 0.0,
            selected_plugin: "eq_7band".into(),
            hud_gain_db: 0.0,
            new_wave_channels: 1,
            clips_filter: String::new(),
            clips_pane_height: 248.0,
            minimap_drag: None,
            wave_drag: None,
        }
    }
}

impl WaveformEditorState {
    /// Open `source` (optionally linked to `clip`) and reset viewport/channel mask to fit it.
    pub fn open(&mut self, source: SourceId, clip: Option<ClipId>, engine: &soundcraft_engine::Engine) {
        self.source_id = Some(source);
        self.clip_id = clip;
        let frames = engine.session().pool.get(source).map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));
        let channels = engine.session().pool.get(source).map_or(2, |a| a.buffer.channels.len().max(1));
        self.view_start = 0.0;
        self.view_end = (frames.max(1)) as f64;
        self.v_zoom = 1.0;
        self.enabled_channels = vec![true; channels];
        self.delay_channel = usize::from(channels > 1);
        self.hud_gain_db = 0.0;
        self.selection = None;
        self.cursor = clip.and_then(|cid| engine.session().find_clip(cid)).map(|(_, c)| (c.source_offset().max(0) as usize).min(frames)).unwrap_or(0);
    }

    /// Ensure state stays valid after session edits, undo, or source reloads.
    pub(crate) fn sync_with_source(&mut self, frames: usize, channels: usize) {
        if self.enabled_channels.len() != channels {
            self.enabled_channels = vec![true; channels];
        }
        if self.delay_channel >= channels {
            self.delay_channel = 0;
        }
        let max_f = frames.max(1) as f64;
        if self.view_end <= self.view_start || self.view_start.is_nan() || self.view_end.is_nan() {
            self.view_start = 0.0;
            self.view_end = max_f;
        } else {
            let span = (self.view_end - self.view_start).clamp(16.0_f64.min(max_f), max_f);
            self.view_start = self.view_start.clamp(0.0, (max_f - span).max(0.0));
            self.view_end = (self.view_start + span).min(max_f);
        }
        self.cursor = self.cursor.min(frames);
        if let Some((a, b)) = self.selection {
            let a = a.min(frames);
            let b = b.min(frames);
            self.selection = (a < b).then_some((a, b));
        }
    }

    /// Active selection `[start, end)` or full file `[0, frames)` if nothing is selected.
    fn active_range(&self, frames: usize) -> (usize, usize) {
        self.selection.map_or((0, frames), |(a, b)| (a.min(frames), b.min(frames)))
    }

    /// Zoom horizontally around normalized pivot `t` (`0.0..=1.0`).
    fn zoom_horizontal(&mut self, factor: f64, pivot_t: f64, total_frames: usize) {
        let max_f = total_frames.max(1) as f64;
        let span = (self.view_end - self.view_start).max(1.0);
        let pivot = self.view_start + span * pivot_t.clamp(0.0, 1.0);
        let new_span = (span * factor).clamp(16.0_f64.min(max_f), max_f);
        let new_start = (pivot - new_span * pivot_t.clamp(0.0, 1.0)).clamp(0.0, (max_f - new_span).max(0.0));
        self.view_start = new_start;
        self.view_end = (new_start + new_span).min(max_f);
    }

    pub(crate) fn zoom_full(&mut self, total_frames: usize) {
        self.view_start = 0.0;
        self.view_end = total_frames.max(1) as f64;
    }

    fn zoom_selection(&mut self, total_frames: usize) {
        if let Some((a, b)) = self.selection {
            let pad = ((b - a) as f64 * 0.08).max(8.0);
            let max_f = total_frames.max(1) as f64;
            self.view_start = (a as f64 - pad).max(0.0);
            self.view_end = (b as f64 + pad).min(max_f);
        }
    }
}

/// Active waveform source if still present in the session pool.
pub(crate) fn active_source(app: &SoundApp) -> Option<SourceId> {
    app.waveform.source_id.filter(|&sid| app.engine.session().pool.get(sid).is_some())
}

/// Whether `File > Save Audio File` should be enabled for the active waveform source.
pub(crate) fn can_save_active(app: &SoundApp) -> bool {
    let Some(sid) = active_source(app) else { return false };
    app.engine.session().source(sid).is_some_and(|src| src.unsaved || src.path.trim().is_empty())
}

/// Whether `File > Revert Audio File` should be enabled for the active waveform source.
pub(crate) fn can_revert_active(app: &SoundApp) -> bool {
    let Some(sid) = active_source(app) else { return false };
    app.engine.session().source(sid).is_some_and(|src| src.unsaved && !src.path.trim().is_empty())
}

/// Dynamic File menu label naming the open audio file when one is loaded.
pub(crate) fn file_menu_label(app: &SoundApp, base: &str) -> String {
    let base = crate::localization::text(base);
    let Some(sid) = active_source(app) else {
        return base.to_owned();
    };
    let Some(src) = app.engine.session().source(sid) else {
        return base.to_owned();
    };
    let mut name = src.name.clone();
    soundcraft_model::truncate_chars(&mut name, 28);
    format!("{base} — {name}")
}

/// Create a new empty in-memory audio file (without adding any track) and open it in the
/// Waveform Editor ready for recording or pasting.
pub(crate) fn trigger_new_wave(app: &mut SoundApp) {
    if app.waveform_recording.is_some() {
        app.stop_waveform_recording();
    }
    if app.waveform_playing {
        app.stop_waveform_preview();
    }
    let ch = app.waveform.new_wave_channels.clamp(1, 2);
    match app.run("wave.new", json!({"channels": ch})) {
        Ok(val) => {
            if let Some(sid) = val.get("source").and_then(serde_json::Value::as_u64) {
                app.open_waveform_source(SourceId(sid), None);
            }
        }
        Err(err) => {
            app.ui.status = err;
        }
    }
}

/// Open an audio file from disk, import it into the session, and open it in the Waveform Editor.
pub(crate) fn trigger_open_audio(app: &mut SoundApp) {
    if let Some(pick) = &app.services.pick_open {
        if let Some(chosen) = pick("file.import_audio", craft_audio::DECODE_EXTENSIONS) {
            match crate::dialogs::unicode(&chosen) {
                Ok(p) => {
                    let at = app.engine.session().edit.selection.start;
                    crate::import::start(app, json!({"path": p, "at": at, "open_in_waveform": true}));
                }
                Err(e) => app.ui.status = crate::localization::error_text(&e.to_string()),
            }
        }
    } else {
        app.dialogs.open = Some(crate::dialogs::Dialog::PathPrompt {
            cmd: "wave.open_audio".into(),
            title: "Open Audio File".into(),
            path: String::new(),
            key: "path".into(),
        });
    }
}

/// Save the open audio source back to its WAV path on disk, or fall back to Save As if unlinked.
pub(crate) fn trigger_save(app: &mut SoundApp, sid: SourceId) {
    let has_path = app.engine.session().source(sid).is_some_and(|s| !s.path.trim().is_empty());
    if has_path {
        run_wave_cmd(app, "wave.save", json!({"source": sid.0}));
    } else {
        trigger_save_as(app, sid);
    }
}

/// Prompt for a destination WAV path, write the edited audio, and link the source.
pub(crate) fn trigger_save_as(app: &mut SoundApp, sid: SourceId) {
    let default_path = app.engine.session().source(sid).map_or_else(
        || PathBuf::from("Edited.wav"),
        |src| {
            let base_name = if src.name.ends_with(".wav") { src.name.clone() } else { format!("{}.wav", src.name) };
            match &app.engine.session().folder {
                Some(dir) => dir.join("Audio Files").join(base_name),
                None => PathBuf::from(base_name),
            }
        },
    );
    if let Some(pick) = &app.services.pick_save {
        if let Some(chosen) = pick("wave.save_as", &default_path) {
            let mut params = json!({"source": sid.0, "path": chosen.to_string_lossy()});
            if let Some(cid) = app.waveform.clip_id {
                params["clip"] = json!(cid.0);
            }
            run_wave_cmd(app, "wave.save_as", params);
        }
    } else {
        app.dialogs.open = Some(crate::dialogs::Dialog::PathPrompt {
            cmd: "wave.save_as".into(),
            title: "Save Audio File As".into(),
            path: default_path.to_string_lossy().into_owned(),
            key: "path".into(),
        });
    }
}

/// Reload the open audio source from its saved WAV file on disk (undoable).
pub(crate) fn trigger_revert(app: &mut SoundApp, sid: SourceId) {
    run_wave_cmd(app, "wave.revert", json!({"source": sid.0}));
}

/// Build an isolated 1-track preview `Session` containing only the open waveform source, with any
/// disabled channels muted so auditioning matches the enabled `L`/`R` toggles.
pub(crate) fn build_preview_session(base: &Session, source_id: SourceId, enabled_channels: &[bool]) -> Option<Arc<Session>> {
    let audio = base.pool.get(source_id)?;
    let frames = waveform_ops::frame_len(&audio.buffer.channels);
    if frames == 0 {
        return None;
    }
    let channels: Vec<Vec<f32>> = audio
        .buffer
        .channels
        .iter()
        .enumerate()
        .map(|(i, ch)| if enabled_channels.get(i).copied().unwrap_or(true) { ch.clone() } else { vec![0.0_f32; ch.len()] })
        .collect();
    let ch_count = channels.len();
    let mut s = Session { sample_rate: base.sample_rate, ..Session::default() };
    let sid = SourceId(s.alloc());
    let sr = audio.buffer.sample_rate;
    let preview_audio = Arc::new(SourceAudio::new(craft_audio::AudioBuffer { sample_rate: sr, channels }));
    s.sources.push(Source {
        id: sid,
        name: "Waveform Preview".into(),
        path: String::new(),
        channels: ch_count as u16,
        frames: frames as u64,
        sample_rate: sr,
        format: FileFormat::Wav,
        time_reference: 0,
        unsaved: false,
    });
    s.pool.insert(sid, preview_audio);
    let fmt = if ch_count <= 1 { ChannelFormat::Mono } else { ChannelFormat::Stereo };
    let tid = s.add_track(TrackKind::Audio, fmt, Some("Preview"));
    let cid = ClipId(s.alloc());
    soundcraft_engine::edit::place_clip(&mut s, tid, Clip::audio(cid, "Preview", sid, 0, 0, frames as i64));
    Some(Arc::new(s))
}

/// Ensure a valid audio source is selected when entering Waveform mode.
pub(crate) fn ensure_open_source(app: &mut SoundApp) {
    if active_source(app).is_some() {
        return;
    }
    let s = app.engine.session();
    let from_clip = s.edit.selected_clips.iter().find_map(|&cid| {
        let (_, clip) = s.find_clip(cid)?;
        let sid = clip.source()?;
        s.pool.get(sid)?;
        Some((sid, Some(cid)))
    });
    let chosen = from_clip
        .or_else(|| s.edit.selected_sources.iter().find(|&&sid| s.pool.get(sid).is_some()).map(|&sid| (sid, None)))
        .or_else(|| s.sources.iter().find(|src| s.pool.get(src.id).is_some()).map(|src| (src.id, None)));
    if let Some((sid, cid)) = chosen {
        app.waveform.open(sid, cid, &app.engine);
    } else {
        app.waveform.source_id = None;
        app.waveform.clip_id = None;
    }
}

#[derive(Clone, Copy)]
struct CanvasCoords {
    rect: Rect,
    view_start: f64,
    span: f64,
    frames: usize,
}

impl CanvasCoords {
    fn x_of(self, f: f64) -> f32 {
        self.rect.min.x + (((f - self.view_start) / self.span) as f32) * self.rect.width()
    }

    fn f_of(self, x: f32) -> usize {
        let frac = ((x - self.rect.min.x) / self.rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
        (self.view_start + frac * self.span).round().max(0.0) as usize
    }
}

/// Capture a per-frame snapshot of live Waveform Editor recording progress (if recording into `sid`).
fn sample_live_recording(app: &SoundApp, sid: SourceId) -> Option<LiveRecSnap> {
    let rec = app.waveform_recording.as_ref().filter(|r| r.source_id == sid)?;
    let block_frames = soundcraft_playback::record::LIVE_BLOCK as f64 * f64::from(rec.target_rate.max(1)) / f64::from(rec.input_rate.max(1));
    let blocks = app.recorder.as_ref().and_then(|r| r.live_take(WAVEFORM_REC_TRACK).map(|g| g.clone())).unwrap_or_default();
    let block_count = blocks.first().map_or(0, Vec::len);
    let live_frames = (block_count as f64 * block_frames).round() as usize;
    let peak = blocks.iter().filter_map(|ch| ch.last()).fold(0.0_f32, |acc, &(lo, hi)| acc.max(lo.abs()).max(hi.abs())).clamp(0.0, 1.0);
    let elapsed_secs = if live_frames > 0 { live_frames as f64 / f64::from(rec.target_rate.max(1)) } else { (app.uptime - rec.started_at).max(0.0) };
    Some(LiveRecSnap { insert_at: rec.insert_at, live_frames, block_frames, elapsed_secs, peak, blocks })
}

/// Draw the full-screen Waveform Editor window.
pub fn show(app: &mut SoundApp, ui: &mut Ui) {
    let t = Tokens::current();
    ensure_open_source(app);
    handle_shortcuts(app, ui.ctx());

    let sid = active_source(app);
    let audio = sid.and_then(|id| app.engine.session().pool.get(id).cloned());
    let frames = audio.as_ref().map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));
    let channels = audio.as_ref().map_or(app.waveform.new_wave_channels.max(1), |a| a.buffer.channels.len().max(1));
    let sample_rate = audio.as_ref().map_or_else(|| app.engine.session().sample_rate.hz().max(1), |a| a.buffer.sample_rate.max(1));

    let live_rec = sid.and_then(|id| sample_live_recording(app, id));
    let display_frames = match &live_rec {
        Some(lr) => frames.max(lr.insert_at.saturating_add(lr.live_frames)).max((sample_rate as usize) * 2),
        None => frames,
    };

    if sid.is_some() {
        app.waveform.sync_with_source(display_frames, channels);
        if let Some(lr) = &live_rec {
            let rec_head = (lr.insert_at + lr.live_frames) as f64;
            let min_window = f64::from(sample_rate) * 2.0;
            if app.waveform.view_end < rec_head || (frames == 0 && app.waveform.view_end < min_window) {
                let next_end = (rec_head * 1.12).max(min_window).min(display_frames.max(1) as f64);
                app.waveform.view_end = next_end.max(app.waveform.view_start + 16.0);
            }
        }
    }

    // Bottom chrome matches the Edit (Tracks) window so the Tracks / Waveform switcher stays
    // anchored in the exact same bottom-right position.
    egui::Panel::bottom("waveform_status").exact_size(STATUS_BAR_H).frame(egui::Frame::NONE.fill(t.toolbar_bg)).show(ui, |ui| status_bar(app, ui));
    egui::Panel::bottom("waveform_lower_tabs")
        .exact_size(LOWER_BAR_H)
        .frame(egui::Frame::NONE.fill(t.panel_bg2))
        .show(ui, |ui| lower_tab_bar(app, ui));

    egui::Panel::top("waveform_toolbar")
        .exact_size(TOP_BAR_H)
        .frame(egui::Frame::NONE.fill(t.toolbar_bg))
        .show(ui, |ui| studio_toolbar(app, ui, sid, frames, sample_rate, live_rec.as_ref()));

    egui::Panel::left("waveform_tool_rail")
        .exact_size(LEFT_RAIL_W)
        .frame(egui::Frame::NONE.fill(t.panel_bg))
        .show(ui, |ui| left_rail(app, ui, sid, frames, channels, sample_rate));

    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.window_bg)).show(ui, |ui| {
        if let (Some(id), Some(buf)) = (sid, audio.as_ref()) {
            let ctx =
                WorkspaceAudio { sid: id, audio: buf, display_frames, actual_frames: frames, channels, sample_rate, live_rec: live_rec.as_ref() };
            waveform_workspace(app, ui, &ctx);
        } else {
            empty_state(app, ui);
        }
    });
}

fn empty_state(app: &mut SoundApp, ui: &mut Ui) {
    let t = Tokens::current();
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(64.0);
            let (icon_rect, _) = ui.allocate_exact_size(vec2(54.0, 54.0), Sense::hover());
            ui.painter().rect(icon_rect, CornerRadius::same(10), t.toolbar_group, Stroke::new(1.0, t.group_border), StrokeKind::Inside);
            icons::draw(ui.painter(), icon_rect.shrink(10.0), "wave", t.meter_green);
            ui.add_space(12.0);
            ui.label(egui::RichText::new(crate::localization::text("No audio file open")).font(bold(16.0)).color(t.text));
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(crate::localization::text(
                    "Create a new wave, record directly from your microphone, or pick any clip from the list on the left.",
                ))
                .font(regular(12.0))
                .color(t.text_dim),
            );
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                let row_w = 122.0 + 8.0 + 128.0 + 8.0 + 140.0;
                ui.add_space((ui.available_width() - row_w).max(0.0) * 0.5);
                if studio_button(ui, "plus", "New Wave", true, true, vec2(122.0, 28.0)).clicked() {
                    trigger_new_wave(app);
                }
                ui.add_space(8.0);
                if studio_button(ui, "record", "Record Now", true, false, vec2(128.0, 28.0)).clicked() {
                    app.start_waveform_recording();
                }
                ui.add_space(8.0);
                if studio_button(ui, "wave", "Open Audio File…", true, false, vec2(140.0, 28.0)).clicked() {
                    trigger_open_audio(app);
                }
            });
        });
    });
}

/// Studio toolbar group card matching SoundCraft's Edit toolbar aesthetic.
fn toolbar_group(ui: &mut Ui, height: f32, add: impl FnOnce(&mut Ui)) {
    let t = Tokens::current();
    egui::Frame::NONE
        .fill(t.toolbar_group)
        .stroke(Stroke::new(1.0, t.group_border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(7, 4))
        .show(ui, |ui| {
            ui.set_min_height((height - 10.0).max(20.0));
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                add(ui);
            });
        });
}

/// Studio top toolbar: source picker, transport + record + LED counter, quick edit icons, and zoom icons.
fn studio_toolbar(app: &mut SoundApp, ui: &mut Ui, sid: Option<SourceId>, frames: usize, sample_rate: u32, live_rec: Option<&LiveRecSnap>) {
    let t = Tokens::current();
    let full = ui.max_rect();
    ui.painter().hline(full.min.x..=full.max.x, full.max.y - 0.5, Stroke::new(1.0, t.border));

    ui.add_space(4.0);
    egui::ScrollArea::horizontal()
        .id_salt("waveform_toolbar_scroll")
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.x = 8.0;
                let h = TOP_BAR_H - 12.0;

                source_toolbar_group(app, ui, sid, frames, sample_rate, h);
                transport_toolbar_group(app, ui, frames, sample_rate, h, live_rec);
                edit_toolbar_group(app, ui, sid, frames, h);
                zoom_toolbar_group(app, ui, frames, h);

                ui.add_space(8.0);
            });
        });
}

fn source_toolbar_group(app: &mut SoundApp, ui: &mut Ui, sid: Option<SourceId>, frames: usize, sample_rate: u32, h: f32) {
    let t = Tokens::current();
    let recording = app.waveform_recording.is_some();
    let sources: Vec<(SourceId, String, bool, u16, u32)> = app
        .engine
        .session()
        .sources
        .iter()
        .filter(|s| app.engine.session().pool.get(s.id).is_some())
        .map(|s| (s.id, s.name.clone(), s.unsaved, s.channels, s.sample_rate))
        .collect();
    let cur = sid.and_then(|active| sources.iter().find(|(id, ..)| *id == active).cloned());
    let current_label = cur.as_ref().map_or_else(
        || crate::localization::text("No Audio File").to_owned(),
        |(_, name, unsaved, ..)| if *unsaved { format!("{name} *") } else { name.clone() },
    );
    let unsaved = cur.as_ref().is_some_and(|(_, _, u, ..)| *u);
    let ch = cur.as_ref().map_or(app.waveform.new_wave_channels as u16, |(_, _, _, ch, _)| *ch);
    let secs = frames as f64 / sample_rate.max(1) as f64;

    toolbar_group(ui, h, |ui| {
        let (ir, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
        let wave_col = if recording {
            t.rec
        } else if unsaved {
            t.accent
        } else {
            t.meter_green
        };
        icons::draw(ui.painter(), ir, "wave", wave_col);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                egui::ComboBox::from_id_salt("waveform_source_picker")
                    .selected_text(egui::RichText::new(current_label).font(bold(11.0)).color(t.text))
                    .width(174.0)
                    .show_ui(ui, |ui| {
                        for (id, name, dirty, ch_n, sr_n) in &sources {
                            let label = format!("{}{}  ({}ch · {} Hz)", name, if *dirty { " *" } else { "" }, ch_n, sr_n);
                            if ui.selectable_label(app.waveform.source_id == Some(*id), label).clicked() {
                                app.open_waveform_source(*id, None);
                            }
                        }
                    });
                if enabled_icon_btn(ui, "plus", false, !recording, "New empty audio file").clicked() {
                    trigger_new_wave(app);
                }
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let ch_text = match ch {
                    1 => crate::localization::text("Mono").to_owned(),
                    2 => crate::localization::text("Stereo").to_owned(),
                    n => format!("{n}ch"),
                };
                let dur = if sid.is_none() {
                    crate::localization::text("None").to_owned()
                } else if frames == 0 {
                    crate::localization::text("Empty").to_owned()
                } else {
                    format_secs(secs)
                };
                ui.label(egui::RichText::new(format!("{sample_rate} Hz · {ch_text} · {dur}")).font(mono(9.5)).color(t.text_dim));
                if recording {
                    let (dot_r, _) = ui.allocate_exact_size(vec2(6.0, 6.0), Sense::hover());
                    ui.painter().circle_filled(dot_r.center(), 3.0, t.rec);
                    ui.label(egui::RichText::new(crate::localization::text("REC")).font(bold(9.5)).color(t.rec));
                } else if unsaved {
                    let (dot_r, _) = ui.allocate_exact_size(vec2(6.0, 6.0), Sense::hover());
                    ui.painter().circle_filled(dot_r.center(), 3.0, t.accent);
                    ui.label(egui::RichText::new(crate::localization::text("Unsaved")).font(bold(9.5)).color(t.accent));
                }
            });
        });
    });
}

fn transport_toolbar_group(app: &mut SoundApp, ui: &mut Ui, frames: usize, sample_rate: u32, h: f32, live_rec: Option<&LiveRecSnap>) {
    let t = Tokens::current();
    let sr = sample_rate as f64;
    let recording = app.waveform_recording.is_some();
    let can_play = !recording && frames > 0;
    let cur_f = current_play_frame(app);
    toolbar_group(ui, h, |ui| {
        if enabled_icon_btn(ui, "rtz", false, can_play, "Return to start").clicked() {
            app.waveform.cursor = 0;
            if app.waveform_playing {
                app.start_waveform_preview(false);
            }
        }
        let play_icon = if app.waveform_playing || recording { "stop" } else { "play" };
        let play_tip = if recording {
            "Stop recording (Space)"
        } else if app.waveform_playing {
            "Stop preview (Space)"
        } else {
            "Play preview (Space)"
        };
        if enabled_icon_btn(ui, play_icon, app.waveform_playing, can_play || recording, play_tip).clicked() {
            if recording {
                app.stop_waveform_recording();
            } else if app.waveform_playing {
                app.stop_waveform_preview();
            } else {
                app.start_waveform_preview(app.waveform.loop_selection);
            }
        }

        // Studio Record button matching SoundCraft's Edit transport style.
        let (rec_r, rec_resp) = ui.allocate_exact_size(vec2(28.0, 26.0), Sense::click());
        let rec_tip = if recording {
            crate::localization::text("Stop recording (F12 / R)")
        } else {
            crate::localization::text("Record directly into waveform (F12 / R)")
        };
        rec_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, recording, rec_tip));
        let rec_fill = if recording { Color32::from_rgb(120, 28, 28) } else { key_fill(&rec_resp) };
        key(ui.painter(), rec_r, &rec_resp, rec_fill);
        if recording {
            ui.painter().rect_stroke(rec_r, CornerRadius::same(3), Stroke::new(1.0, t.rec), StrokeKind::Inside);
        }
        icons::draw(ui.painter(), rec_r.shrink(4.0), "record", t.rec);
        if rec_resp.on_hover_text(rec_tip).clicked() {
            if recording {
                app.stop_waveform_recording();
            } else {
                app.start_waveform_recording();
            }
        }

        if enabled_icon_btn(ui, "loop", app.waveform.loop_selection, !recording, "Loop selection").clicked() {
            app.waveform.loop_selection = !app.waveform.loop_selection;
        }
        ui.add_space(4.0);
        // Recessed LED-style position, recording timer + peak meter, & selection counter.
        let counter_w = if recording {
            188.0
        } else if app.waveform.selection.is_some() {
            208.0
        } else {
            96.0
        };
        let (cr, _) = ui.allocate_exact_size(vec2(counter_w, 34.0), Sense::hover());
        inset(ui.painter(), cr, t.counter_bg);
        if let Some(lr) = live_rec {
            ui.painter().text(pos2(cr.min.x + 6.0, cr.min.y + 4.0), Align2::LEFT_TOP, "REC", bold(8.0), t.rec);
            ui.painter().text(pos2(cr.min.x + 6.0, cr.max.y - 4.0), Align2::LEFT_BOTTOM, format_secs(lr.elapsed_secs), mono(12.5), t.rec);
            let mid_x = cr.min.x + 92.0;
            ui.painter().vline(mid_x, cr.min.y + 4.0..=cr.max.y - 4.0, Stroke::new(1.0, t.counter_rule));
            ui.painter().text(pos2(mid_x + 7.0, cr.min.y + 4.0), Align2::LEFT_TOP, "INPUT", bold(8.0), t.counter_label);
            let bar = Rect::from_min_max(pos2(mid_x + 7.0, cr.max.y - 13.0), pos2(cr.max.x - 7.0, cr.max.y - 6.0));
            ui.painter().rect_filled(bar, 2.0, shade(t.counter_bg, -0.3));
            let level = (lr.peak.sqrt()).clamp(0.0, 1.0);
            if level > 0.005 {
                let fill_r = Rect::from_min_max(bar.min, pos2(bar.min.x + bar.width() * level, bar.max.y));
                let col = if lr.peak > 0.92 {
                    t.rec
                } else if lr.peak > 0.7 {
                    t.accent
                } else {
                    t.meter_green
                };
                ui.painter().rect_filled(fill_r, 2.0, col);
            }
        } else {
            ui.painter().text(pos2(cr.min.x + 6.0, cr.min.y + 4.0), Align2::LEFT_TOP, "POS", bold(8.0), t.counter_label);
            ui.painter().text(pos2(cr.min.x + 6.0, cr.max.y - 4.0), Align2::LEFT_BOTTOM, format_secs(cur_f as f64 / sr), mono(12.5), t.counter_text);
            if let Some((a, b)) = app.waveform.selection {
                let mid_x = cr.min.x + 92.0;
                ui.painter().vline(mid_x, cr.min.y + 4.0..=cr.max.y - 4.0, Stroke::new(1.0, t.counter_rule));
                ui.painter().text(pos2(mid_x + 7.0, cr.min.y + 4.0), Align2::LEFT_TOP, "SELECTION", bold(8.0), t.counter_label);
                ui.painter().text(
                    pos2(mid_x + 7.0, cr.max.y - 4.0),
                    Align2::LEFT_BOTTOM,
                    format!("{} ({} smp)", format_secs((b - a) as f64 / sr), b - a),
                    mono(10.5),
                    t.accent,
                );
            }
        }
    });
}

fn edit_toolbar_group(app: &mut SoundApp, ui: &mut Ui, sid: Option<SourceId>, frames: usize, h: f32) {
    let editable = sid.is_some() && app.waveform_recording.is_none();
    let has_audio = editable && frames > 0;
    let has_sel = has_audio && app.waveform.selection.is_some();
    let has_clip = editable && app.engine.waveform_clipboard.is_some();
    toolbar_group(ui, h, |ui| {
        if enabled_icon_btn(ui, "cut", false, has_sel, "Cut selection (Cmd+X)").clicked()
            && let Some(id) = sid
        {
            let p = range_params(app, id, frames, true);
            run_wave_cmd(app, "wave.cut", p);
            app.waveform.selection = None;
        }
        if enabled_icon_btn(ui, "copy", false, has_sel, "Copy selection (Cmd+C)").clicked()
            && let Some(id) = sid
        {
            let p = range_params(app, id, frames, false);
            run_wave_cmd(app, "wave.copy", p);
        }
        if enabled_icon_btn(ui, "paste", false, has_clip, "Paste Insert at cursor (Cmd+V)").clicked()
            && let Some(id) = sid
        {
            let mut p = json!({"source": id.0, "at": app.waveform.cursor, "mode": "insert"});
            if let Some((a, b)) = app.waveform.selection {
                p["start"] = json!(a);
                p["end"] = json!(b);
            }
            run_wave_cmd(app, "wave.paste", p);
            if frames == 0 {
                let new_len = app.engine.session().pool.get(id).map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));
                app.waveform.zoom_full(new_len);
            }
        }
        if enabled_icon_btn(ui, "paste_mix", false, has_clip && frames > 0, "Paste Mix over audio (Cmd+Shift+V)").clicked()
            && let Some(id) = sid
        {
            let at = app.waveform.selection.map_or(app.waveform.cursor, |(a, _)| a);
            run_wave_cmd(
                app,
                "wave.paste_mix",
                json!({
                    "source": id.0,
                    "at": at,
                    "existing_db": app.waveform.paste_mix_existing_db,
                    "clip_db": app.waveform.paste_mix_clip_db,
                    "invert": app.waveform.paste_mix_invert,
                    "channels": app.waveform.enabled_channels,
                }),
            );
        }
        if enabled_icon_btn(ui, "trash", false, has_sel, "Delete selection (Delete)").clicked()
            && let Some(id) = sid
        {
            let p = range_params(app, id, frames, true);
            run_wave_cmd(app, "wave.delete", p);
            app.waveform.selection = None;
        }
        if enabled_icon_btn(ui, "crop", false, has_sel, "Crop to selection").clicked()
            && let Some(id) = sid
        {
            let p = range_params(app, id, frames, false);
            run_wave_cmd(app, "wave.crop", p);
            app.waveform.selection = None;
            let new_len = app.engine.session().pool.get(id).map_or(frames, |a| waveform_ops::frame_len(&a.buffer.channels));
            app.waveform.zoom_full(new_len);
        }
        if enabled_icon_btn(ui, "silence", false, has_audio, "Silence selection or file").clicked()
            && let Some(id) = sid
        {
            let p = range_params(app, id, frames, true);
            run_wave_cmd(app, "wave.silence", p);
        }
        if icon_button(ui, vec2(26.0, 26.0), "snap_zero", app.waveform.snap_zero_crossing, "Snap selection to zero-crossings").clicked() {
            app.waveform.snap_zero_crossing = !app.waveform.snap_zero_crossing;
        }
    });
}

fn zoom_toolbar_group(app: &mut SoundApp, ui: &mut Ui, frames: usize, h: f32) {
    let active = frames > 0;
    toolbar_group(ui, h, |ui| {
        if enabled_icon_btn(ui, "zoom_out", false, active, "Zoom out (-)").clicked() {
            app.waveform.zoom_horizontal(2.0, 0.5, frames);
        }
        if enabled_icon_btn(ui, "zoom_in", false, active, "Zoom in (+)").clicked() {
            app.waveform.zoom_horizontal(0.5, 0.5, frames);
        }
        if enabled_icon_btn(ui, "zoom_sel", false, active && app.waveform.selection.is_some(), "Zoom to selection").clicked() {
            app.waveform.zoom_selection(frames);
        }
        if enabled_icon_btn(ui, "zoom_fit", false, active, "Zoom out full (Fit)").clicked() {
            app.waveform.zoom_full(frames);
        }
        if enabled_icon_btn(ui, "v_zoom_out", false, active, "Zoom amplitude out (Shift+-)").clicked() {
            app.waveform.v_zoom = (app.waveform.v_zoom / 1.4).clamp(0.5, 16.0);
        }
        if enabled_icon_btn(ui, "v_zoom_in", false, active, "Zoom amplitude in (Shift++)").clicked() {
            app.waveform.v_zoom = (app.waveform.v_zoom * 1.4).clamp(0.5, 16.0);
        }
    });
}

/// An icon button that greys out cleanly when disabled.
fn enabled_icon_btn(ui: &mut Ui, icon: &str, on: bool, enabled: bool, tip: &str) -> Response {
    ui.add_enabled_ui(enabled, |ui| icon_button(ui, vec2(26.0, 26.0), icon, on, tip)).inner
}

/// Studio-styled beveled button with a procedural vector icon and text label.
fn studio_button(ui: &mut Ui, icon: &str, label: &str, enabled: bool, accent: bool, size: egui::Vec2) -> Response {
    let t = Tokens::current();
    let translated = crate::localization::text(label);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (r, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, translated));
    let fill = if !enabled {
        shade(t.button, -0.22)
    } else if accent {
        if resp.hovered() { t.accent } else { t.accent_dark }
    } else {
        key_fill(&resp)
    };
    key(ui.painter(), r, &resp, fill);
    let fg = if !enabled {
        t.text_dim.gamma_multiply(0.55)
    } else if accent {
        Color32::WHITE
    } else {
        t.text
    };
    let icon_sz = (size.y * 0.54).clamp(11.0, 15.0);
    let g = ui.painter().layout_no_wrap(translated.to_string(), bold(10.5), fg);
    let content_w = icon_sz + 5.0 + g.size().x;
    let start_x = (r.center().x - content_w * 0.5).max(r.min.x + 6.0);
    let ir = Rect::from_center_size(pos2(start_x + icon_sz * 0.5, r.center().y), vec2(icon_sz, icon_sz));
    icons::draw(ui.painter(), ir, icon, fg);
    ui.painter().with_clip_rect(r.shrink(2.0)).galley(pos2(ir.max.x + 5.0, r.center().y - g.size().y * 0.5), g, fg);
    resp
}

/// Dispatch a `wave.*` command, automatically updating `waveform.source_id` if a shared source was
/// forked into a dedicated edit copy.
fn run_wave_cmd(app: &mut SoundApp, cmd_id: &str, mut params: serde_json::Value) {
    if let Some(cid) = app.waveform.clip_id
        && params.get("clip").is_none()
    {
        params["clip"] = json!(cid.0);
    }
    match app.run(cmd_id, params) {
        Ok(val) => {
            if let Some(new_sid) = val.get("source").and_then(serde_json::Value::as_u64) {
                app.waveform.source_id = Some(SourceId(new_sid));
            }
            if let Some(frames) = val.get("frames").and_then(serde_json::Value::as_u64) {
                let f = frames as usize;
                let ch = val.get("channels").and_then(serde_json::Value::as_u64).unwrap_or(1) as usize;
                app.waveform.sync_with_source(f, ch);
            }
        }
        Err(err) => {
            app.ui.status = err;
        }
    }
}

fn range_params(app: &SoundApp, sid: SourceId, frames: usize, include_mask: bool) -> serde_json::Value {
    let (a, b) = app.waveform.active_range(frames);
    let mut p = json!({"source": sid.0, "start": a, "end": b});
    if include_mask && !app.waveform.enabled_channels.is_empty() {
        p["channels"] = json!(app.waveform.enabled_channels);
    }
    p
}

/// Grouped card inside the left destructive tools rail.
fn inspector_card(ui: &mut Ui, t: &Tokens, icon: &str, title: &str, body: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(t.panel_bg2)
        .stroke(Stroke::new(1.0, t.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (ir, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                icons::draw(ui.painter(), ir, icon, t.accent);
                ui.label(egui::RichText::new(crate::localization::text(title)).font(bold(10.0)).color(t.header_text));
            });
            let sep_r = ui.available_rect_before_wrap();
            ui.painter().hline(sep_r.min.x..=sep_r.max.x, sep_r.min.y + 1.0, Stroke::new(1.0, t.border));
            ui.add_space(5.0);
            body(ui);
        });
}

/// Left studio sidebar: Files & Clips browser (top, resizable) + destructive Waveform Tools (bottom).
fn left_rail(app: &mut SoundApp, ui: &mut Ui, sid: Option<SourceId>, frames: usize, channels: usize, sample_rate: u32) {
    let t = Tokens::current();
    let full = ui.max_rect();
    ui.painter().vline(full.max.x - 0.5, full.min.y..=full.max.y, Stroke::new(1.0, t.border));

    let total_h = full.height().max(260.0);
    let max_clips_h = (total_h - 140.0).max(140.0);
    let clips_h = app.waveform.clips_pane_height.clamp(130.0, max_clips_h);

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let clips_rect = ui.allocate_space(vec2(ui.available_width(), clips_h)).1;
        let mut clips_ui = ui.new_child(egui::UiBuilder::new().max_rect(clips_rect).layout(egui::Layout::top_down(egui::Align::Min)));
        clips_browser_pane(app, &mut clips_ui, &t, sid);

        // Draggable horizontal splitter between Files & Clips and Waveform Tools.
        let (split_r, split_resp) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::drag());
        ui.painter().rect_filled(split_r, 0.0, t.panel_bg2);
        ui.painter().hline(split_r.min.x..=split_r.max.x, split_r.min.y + 0.5, Stroke::new(1.0, t.border));
        ui.painter().hline(split_r.min.x..=split_r.max.x, split_r.max.y - 0.5, Stroke::new(1.0, t.border));
        let grip_c = if split_resp.hovered() || split_resp.dragged() { t.accent } else { t.text_dim.gamma_multiply(0.55) };
        ui.painter().line_segment(
            [pos2(split_r.center().x - 16.0, split_r.center().y), pos2(split_r.center().x + 16.0, split_r.center().y)],
            Stroke::new(1.5, grip_c),
        );
        if split_resp.hovered() || split_resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if split_resp.dragged() {
            app.waveform.clips_pane_height = (app.waveform.clips_pane_height + split_resp.drag_delta().y).clamp(130.0, max_clips_h);
        }

        let tools_enabled = sid.is_some() && frames > 0 && app.waveform_recording.is_none();
        egui::ScrollArea::vertical().id_salt("waveform_rail_scroll").auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 8)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                if let Some(id) = sid {
                    ui.add_enabled_ui(tools_enabled, |ui| {
                        amplitude_card(app, ui, &t, id, frames);
                    });
                    ui.add_enabled_ui(app.waveform_recording.is_none(), |ui| {
                        paste_mix_card(app, ui, &t, id);
                    });
                    ui.add_enabled_ui(tools_enabled, |ui| {
                        time_pitch_card(app, ui, &t, id, frames);
                        if channels >= 2 {
                            channels_card(app, ui, &t, id, frames, sample_rate);
                        }
                        effect_card(app, ui, &t, id, frames);
                    });
                } else {
                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new(crate::localization::text("Select or create an audio file above to unlock editing tools."))
                            .font(regular(10.5))
                            .color(t.text_dim),
                    );
                }
                ui.add_space(4.0);
            });
        });
    });
}

/// Snapshot of one row in the Waveform Editor's left-hand Files & Clips browser.
struct WaveBrowserItem {
    id: u64,
    source_id: SourceId,
    clip_id: Option<ClipId>,
    name: String,
    whole: bool,
    unsaved: bool,
    channels: u16,
    duration_label: String,
    color: [u8; 3],
    active: bool,
}

fn collect_browser_items(app: &SoundApp, active_sid: Option<SourceId>, needle: &str) -> Vec<WaveBrowserItem> {
    let s = app.engine.session();
    let shown = |text: &str| needle.is_empty() || text.to_lowercase().contains(needle);
    let mut items = Vec::new();
    for src in &s.sources {
        let Some(audio) = s.pool.get(src.id) else { continue };
        if !shown(&src.name) {
            continue;
        }
        let frames = waveform_ops::frame_len(&audio.buffer.channels);
        let sr = audio.buffer.sample_rate.max(1);
        let duration_label =
            if frames == 0 { crate::localization::text("Empty").to_owned() } else { format_short_secs(frames as f64 / f64::from(sr)) };
        let active = active_sid == Some(src.id) && app.waveform.clip_id.is_none();
        items.push(WaveBrowserItem {
            id: src.id.0,
            source_id: src.id,
            clip_id: None,
            name: src.name.clone(),
            whole: true,
            unsaved: src.unsaved,
            channels: src.channels.max(1),
            duration_label,
            color: [110, 210, 145],
            active,
        });
    }
    let session_sr = s.sample_rate.hz().max(1);
    for tr in &s.tracks {
        for clip in tr.clips() {
            let Some(csid) = clip.source() else { continue };
            if s.pool.get(csid).is_none() || !shown(&clip.name) {
                continue;
            }
            let sr = s.pool.get(csid).map_or(session_sr, |a| a.buffer.sample_rate.max(1));
            let active = app.waveform.clip_id == Some(clip.id);
            items.push(WaveBrowserItem {
                id: clip.id.0,
                source_id: csid,
                clip_id: Some(clip.id),
                name: clip.name.clone(),
                whole: false,
                unsaved: s.source(csid).is_some_and(|x| x.unsaved),
                channels: s.source(csid).map_or(1, |x| x.channels.max(1)),
                duration_label: format_short_secs(clip.length.max(0) as f64 / f64::from(sr)),
                color: clip.color.unwrap_or(tr.color),
                active,
            });
        }
    }
    items
}

/// Top section of the Waveform left sidebar: Files & Clips list + `+ New Wave` + Mono/Stereo toggle.
fn clips_browser_pane(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, active_sid: Option<SourceId>) {
    let recording = app.waveform_recording.is_some();
    // Section header matching SoundCraft's CLIPS panel header.
    let (hdr_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    ui.painter().rect_filled(hdr_r, 0.0, t.panel_bg2);
    ui.painter().hline(hdr_r.min.x..=hdr_r.max.x, hdr_r.max.y - 0.5, Stroke::new(1.0, t.border));
    icons::draw(ui.painter(), Rect::from_center_size(pos2(hdr_r.min.x + 14.0, hdr_r.center().y), vec2(12.0, 12.0)), "wave", t.accent);
    ui.painter().text(
        pos2(hdr_r.min.x + 25.0, hdr_r.center().y),
        Align2::LEFT_CENTER,
        crate::localization::text("FILES & CLIPS"),
        bold(10.0),
        t.header_text,
    );
    let src_count = app.engine.session().sources.len();
    ui.painter().text(pos2(hdr_r.max.x - 8.0, hdr_r.center().y), Align2::RIGHT_CENTER, format!("{src_count}"), mono(9.5), t.text_dim);

    // Compact action strip: [+ New Wave] [M|ST] [Open]
    egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 5)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let new_w = (full_w - 86.0).max(88.0);
            if studio_button(ui, "plus", "New Wave", !recording, true, vec2(new_w, 23.0))
                .on_hover_text(crate::localization::text("Create a new empty audio file without adding a track"))
                .clicked()
            {
                trigger_new_wave(app);
            }
            for (ch, lbl, tip) in [(1_usize, "M", "New wave format: Mono"), (2_usize, "ST", "New wave format: Stereo")] {
                let on = app.waveform.new_wave_channels == ch;
                let (r, resp) = ui.allocate_exact_size(vec2(26.0, 23.0), Sense::click());
                key(ui.painter(), r, &resp, if on { t.accent_dark } else { key_fill(&resp) });
                if on {
                    ui.painter().rect_stroke(r, CornerRadius::same(3), Stroke::new(1.0, t.accent), StrokeKind::Inside);
                }
                ui.painter().text(r.center(), Align2::CENTER_CENTER, lbl, bold(9.5), if on { Color32::WHITE } else { t.text_dim });
                resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, crate::localization::text(tip)));
                if resp.on_hover_text(crate::localization::text(tip)).clicked() {
                    app.waveform.new_wave_channels = ch;
                }
            }
            if enabled_icon_btn(ui, "wave", false, !recording, "Open Audio File…").clicked() {
                trigger_open_audio(app);
            }
        });

        let edit_resp = ui.add(
            egui::TextEdit::singleline(&mut app.waveform.clips_filter)
                .hint_text(crate::localization::text("Find clips…"))
                .desired_width(f32::INFINITY),
        );
        let _ = named_text_field(edit_resp, crate::localization::text("Find clips"));
    });

    let needle = app.waveform.clips_filter.to_lowercase();
    let items = collect_browser_items(app, active_sid, &needle);

    egui::ScrollArea::vertical().id_salt("waveform_clips_scroll").auto_shrink([false, false]).show(ui, |ui| {
        if items.is_empty() {
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(10, 12)).show(ui, |ui| {
                ui.label(
                    egui::RichText::new(crate::localization::text("No audio files yet. Click + New Wave or Record."))
                        .font(regular(10.5))
                        .color(t.text_dim),
                );
            });
            return;
        }
        let row_h = 21.0;
        for item in items {
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
            let tip = if item.whole { format!("{} ({}ch)", item.name, item.channels) } else { format!("{} (clip)", item.name) };
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, item.active, &tip));

            if item.active {
                ui.painter().rect_filled(r, 0.0, t.row_selected);
                ui.painter().rect_filled(Rect::from_min_size(r.min, vec2(2.5, r.height())), 0.0, t.accent);
            } else if resp.hovered() {
                ui.painter().rect_filled(r, 0.0, t.button.gamma_multiply(0.55));
            }

            let swatch = Rect::from_center_size(pos2(r.min.x + 12.0, r.center().y), vec2(8.0, 8.0));
            let swatch_col = if item.whole { if item.unsaved { t.accent } else { t.meter_green } } else { rgb(item.color) };
            ui.painter().rect_filled(swatch, 1.5, swatch_col);

            let meta = format!("{} · {}", if item.channels <= 1 { "M" } else { "ST" }, item.duration_label);
            let meta_g = ui.painter().layout_no_wrap(meta, mono(9.0), t.text_dim);
            let meta_x = r.max.x - 8.0 - meta_g.size().x;
            ui.painter().galley(pos2(meta_x, r.center().y - meta_g.size().y * 0.5), meta_g, t.text_dim);

            let display_name = if item.unsaved && item.whole { format!("{} *", item.name) } else { item.name.clone() };
            let name_clip = Rect::from_min_max(pos2(r.min.x + 22.0, r.min.y), pos2((meta_x - 6.0).max(r.min.x + 24.0), r.max.y));
            ui.painter().with_clip_rect(name_clip).text(
                pos2(r.min.x + 22.0, r.center().y),
                Align2::LEFT_CENTER,
                &display_name,
                if item.whole { bold(10.5) } else { regular(10.5) },
                if item.active { Color32::WHITE } else { t.text },
            );

            if resp.clicked() {
                app.open_waveform_source(item.source_id, item.clip_id);
            }

            resp.context_menu(|ui| {
                if ui.button(crate::localization::text("Open in Waveform Editor")).clicked() {
                    app.open_waveform_source(item.source_id, item.clip_id);
                    ui.close();
                }
                if item.whole {
                    ui.separator();
                    if ui.button(crate::localization::text("Save Audio File")).clicked() {
                        trigger_save(app, item.source_id);
                        ui.close();
                    }
                    if ui.button(crate::localization::text("Save Audio File As…")).clicked() {
                        trigger_save_as(app, item.source_id);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(crate::localization::text("Place on New Track")).clicked() {
                        let _ = app.run("clip.place_source", json!({"source": item.id}));
                        ui.close();
                    }
                    let sel_track = app.engine.session().edit.selected_tracks.first().map(|tr| tr.0);
                    if let Some(tid) = sel_track
                        && ui.button(crate::localization::text("Place on Selected Track")).clicked()
                    {
                        let _ = app.run("clip.place_source", json!({"source": item.id, "track": tid}));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(crate::localization::text("Clear…")).clicked() {
                        app.dialogs.open_clear(&app.engine, vec![], vec![item.source_id]);
                        ui.close();
                    }
                } else if let Some(cid) = item.clip_id {
                    ui.separator();
                    if ui.button(crate::localization::text("Auto Rename…")).clicked() {
                        app.dialogs.open_auto_rename(&app.engine, vec![cid]);
                        ui.close();
                    }
                    if ui.button(crate::localization::text("Clear…")).clicked() {
                        app.dialogs.open_clear(&app.engine, vec![cid], vec![]);
                        ui.close();
                    }
                }
            });
        }
    });
}

fn format_short_secs(secs: f64) -> String {
    let s = secs.max(0.0);
    if s < 60.0 {
        format!("{s:.1}s")
    } else {
        let mins = (s / 60.0).floor() as u64;
        let rem = s - (mins as f64) * 60.0;
        format!("{mins}:{rem:04.1}")
    }
}

fn amplitude_card(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, sid: SourceId, frames: usize) {
    inspector_card(ui, t, "gain", "AMPLITUDE & FADES", |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        let half_w = (full_w - 6.0) * 0.5;
        ui.horizontal(|ui| {
            ui.add_sized(vec2(82.0, 22.0), egui::DragValue::new(&mut app.waveform.gain_db).speed(0.2).range(-60.0..=24.0).suffix(" dB"));
            if studio_button(ui, "gain", "Apply Gain", true, false, vec2((full_w - 88.0).max(80.0), 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, true);
                p["db"] = json!(app.waveform.gain_db);
                run_wave_cmd(app, "wave.gain", p);
            }
        });
        ui.horizontal(|ui| {
            ui.add_sized(vec2(82.0, 22.0), egui::DragValue::new(&mut app.waveform.norm_target_db).speed(0.2).range(-36.0..=0.0).suffix(" dB"));
            if studio_button(ui, "normalize", "Normalize", true, false, vec2((full_w - 88.0).max(80.0), 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, true);
                p["target_db"] = json!(app.waveform.norm_target_db);
                p["per_channel"] = json!(app.waveform.norm_per_channel);
                run_wave_cmd(app, "wave.normalize", p);
            }
        });
        ui.checkbox(
            &mut app.waveform.norm_per_channel,
            egui::RichText::new(crate::localization::text("Normalize channels independently")).font(regular(10.5)),
        );
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(crate::localization::text("Curve")).font(regular(10.5)).color(t.text_dim));
            egui::ComboBox::from_id_salt("wave_fade_shape")
                .selected_text(egui::RichText::new(&app.waveform.fade_shape).font(regular(10.5)))
                .width((full_w - 46.0).max(90.0))
                .show_ui(ui, |ui| {
                    for shape in ["linear", "exponential", "logarithmic", "s_curve"] {
                        ui.selectable_value(&mut app.waveform.fade_shape, shape.into(), shape);
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if studio_button(ui, "fade_in", "Fade In", true, false, vec2(half_w, 23.0)).clicked() {
                let mut p = range_params(app, sid, frames, true);
                p["direction"] = json!("in");
                p["shape"] = json!(app.waveform.fade_shape);
                run_wave_cmd(app, "wave.fade", p);
            }
            if studio_button(ui, "fade_out", "Fade Out", true, false, vec2(half_w, 23.0)).clicked() {
                let mut p = range_params(app, sid, frames, true);
                p["direction"] = json!("out");
                p["shape"] = json!(app.waveform.fade_shape);
                run_wave_cmd(app, "wave.fade", p);
            }
        });
        let third_w = (full_w - 8.0) / 3.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if studio_button(ui, "reverse", "Rev", true, false, vec2(third_w, 22.0))
                .on_hover_text(crate::localization::text("Reverse audio"))
                .clicked()
            {
                let p = range_params(app, sid, frames, true);
                run_wave_cmd(app, "wave.reverse", p);
            }
            if studio_button(ui, "invert", "Invert", true, false, vec2(third_w, 22.0))
                .on_hover_text(crate::localization::text("Invert waveform polarity"))
                .clicked()
            {
                let p = range_params(app, sid, frames, true);
                run_wave_cmd(app, "wave.invert", p);
            }
            if studio_button(ui, "dc_offset", "DC", true, false, vec2(third_w, 22.0))
                .on_hover_text(crate::localization::text("Remove DC offset"))
                .clicked()
            {
                let p = range_params(app, sid, frames, true);
                run_wave_cmd(app, "wave.remove_dc", p);
            }
        });
    });
}

fn paste_mix_card(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, sid: SourceId) {
    let has_clip = app.engine.waveform_clipboard.is_some();
    inspector_card(ui, t, "paste_mix", "PASTE & PASTE MIX", |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        let half_w = (full_w - 6.0) * 0.5;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if studio_button(ui, "paste", "Insert", has_clip, false, vec2(half_w, 22.0))
                .on_hover_text(crate::localization::text("Insert clipboard audio at cursor"))
                .clicked()
            {
                let mut p = json!({"source": sid.0, "at": app.waveform.cursor, "mode": "insert"});
                if let Some((a, b)) = app.waveform.selection {
                    p["start"] = json!(a);
                    p["end"] = json!(b);
                }
                run_wave_cmd(app, "wave.paste", p);
            }
            if studio_button(ui, "paste", "Replace", has_clip, false, vec2(half_w, 22.0))
                .on_hover_text(crate::localization::text("Overwrite audio at cursor with clipboard"))
                .clicked()
            {
                let mut p = json!({"source": sid.0, "at": app.waveform.cursor, "mode": "replace", "channels": app.waveform.enabled_channels});
                if let Some((a, b)) = app.waveform.selection {
                    p["start"] = json!(a);
                    p["end"] = json!(b);
                }
                run_wave_cmd(app, "wave.paste", p);
            }
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(crate::localization::text("Existing")).font(regular(10.5)).color(t.text_dim));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_sized(
                    vec2(82.0, 20.0),
                    egui::DragValue::new(&mut app.waveform.paste_mix_existing_db).speed(0.2).range(-60.0..=12.0).suffix(" dB"),
                );
            });
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(crate::localization::text("Clipboard")).font(regular(10.5)).color(t.text_dim));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_sized(
                    vec2(82.0, 20.0),
                    egui::DragValue::new(&mut app.waveform.paste_mix_clip_db).speed(0.2).range(-60.0..=12.0).suffix(" dB"),
                );
            });
        });
        ui.checkbox(&mut app.waveform.paste_mix_invert, egui::RichText::new(crate::localization::text("Invert clipboard phase")).font(regular(10.5)));
        let resp = studio_button(ui, "paste_mix", "Apply Paste Mix", has_clip, has_clip, vec2(full_w, 24.0));
        if resp.clicked() {
            let at = app.waveform.selection.map_or(app.waveform.cursor, |(a, _)| a);
            run_wave_cmd(
                app,
                "wave.paste_mix",
                json!({
                    "source": sid.0,
                    "at": at,
                    "existing_db": app.waveform.paste_mix_existing_db,
                    "clip_db": app.waveform.paste_mix_clip_db,
                    "invert": app.waveform.paste_mix_invert,
                    "channels": app.waveform.enabled_channels,
                }),
            );
        }
        if !has_clip {
            resp.on_hover_text(crate::localization::text("Copy a waveform selection first (Cmd+C)"));
        }
    });
}

fn time_pitch_card(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, sid: SourceId, frames: usize) {
    inspector_card(ui, t, "stretch", "TIME & PITCH", |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        ui.horizontal(|ui| {
            ui.add_sized(vec2(82.0, 22.0), egui::DragValue::new(&mut app.waveform.stretch_ratio).speed(0.01).range(0.25..=4.0).suffix("x"));
            if studio_button(ui, "stretch", "Time Stretch", true, false, vec2((full_w - 88.0).max(80.0), 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, false);
                p["ratio"] = json!(app.waveform.stretch_ratio);
                run_wave_cmd(app, "wave.time_stretch", p);
            }
        });
        ui.horizontal(|ui| {
            ui.add_sized(vec2(82.0, 22.0), egui::DragValue::new(&mut app.waveform.pitch_semitones).speed(0.1).range(-24.0..=24.0).suffix(" st"));
            if studio_button(ui, "pitch", "Pitch Shift", true, false, vec2((full_w - 88.0).max(80.0), 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, true);
                p["semitones"] = json!(app.waveform.pitch_semitones);
                run_wave_cmd(app, "wave.pitch_shift", p);
            }
        });
    });
}

fn channels_card(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, sid: SourceId, frames: usize, sample_rate: u32) {
    inspector_card(ui, t, "swap", "CHANNELS & STEREO", |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        let half_w = (full_w - 6.0) * 0.5;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if studio_button(ui, "swap", "Swap L/R", true, false, vec2(half_w, 22.0)).clicked() {
                let p = range_params(app, sid, frames, false);
                run_wave_cmd(app, "wave.channel_swap", p);
            }
            if studio_button(ui, "mono", "To Mono", true, false, vec2(half_w, 22.0)).clicked() {
                let p = range_params(app, sid, frames, false);
                run_wave_cmd(app, "wave.mix_to_mono", p);
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if studio_button(ui, "copy", "Copy L → R", true, false, vec2(half_w, 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, false);
                p["from"] = json!(0);
                p["to"] = json!(1);
                run_wave_cmd(app, "wave.channel_copy", p);
            }
            if studio_button(ui, "copy", "Copy R → L", true, false, vec2(half_w, 22.0)).clicked() {
                let mut p = range_params(app, sid, frames, false);
                p["from"] = json!(1);
                p["to"] = json!(0);
                run_wave_cmd(app, "wave.channel_copy", p);
            }
        });
        if studio_button(ui, "mid_side", "Diff (L − R)", true, false, vec2(full_w, 22.0))
            .on_hover_text(crate::localization::text("Extract stereo side difference (removes centered mono signal)"))
            .clicked()
        {
            let mut p = range_params(app, sid, frames, false);
            p["ll"] = json!(1.0);
            p["lr"] = json!(-1.0);
            p["rl"] = json!(1.0);
            p["rr"] = json!(-1.0);
            run_wave_cmd(app, "wave.channel_matrix", p);
        }
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(crate::localization::text("Delay")).font(regular(10.5)).color(t.text_dim));
            if ui.selectable_label(app.waveform.delay_channel == 0, "L").clicked() {
                app.waveform.delay_channel = 0;
            }
            if ui.selectable_label(app.waveform.delay_channel == 1, "R").clicked() {
                app.waveform.delay_channel = 1;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_sized(vec2(76.0, 20.0), egui::DragValue::new(&mut app.waveform.delay_ms).speed(0.1).range(-50.0..=50.0).suffix(" ms"));
            });
        });
        let delay_samples = (f64::from(app.waveform.delay_ms) * 0.001 * f64::from(sample_rate)).round() as i64;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("{delay_samples:+} smp")).font(mono(10.0)).color(t.text_dim));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if studio_button(ui, "delay", "Apply Delay", true, false, vec2(114.0, 22.0)).clicked() {
                    let mut p = range_params(app, sid, frames, false);
                    p["channel"] = json!(app.waveform.delay_channel);
                    p["ms"] = json!(app.waveform.delay_ms);
                    run_wave_cmd(app, "wave.channel_delay", p);
                }
            });
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Mid").font(regular(10.5)).color(t.text_dim));
            ui.add_sized(vec2(62.0, 20.0), egui::DragValue::new(&mut app.waveform.mid_db).speed(0.2).range(-60.0..=18.0).suffix(" dB"));
            ui.label(egui::RichText::new("Side").font(regular(10.5)).color(t.text_dim));
            ui.add_sized(vec2(62.0, 20.0), egui::DragValue::new(&mut app.waveform.side_db).speed(0.2).range(-60.0..=18.0).suffix(" dB"));
        });
        if studio_button(ui, "mid_side", "Apply Mid / Side", true, false, vec2(full_w, 22.0)).clicked() {
            let mut p = range_params(app, sid, frames, false);
            p["mid_db"] = json!(app.waveform.mid_db);
            p["side_db"] = json!(app.waveform.side_db);
            run_wave_cmd(app, "wave.mid_side", p);
        }
    });
}

fn effect_card(app: &mut SoundApp, ui: &mut Ui, t: &Tokens, sid: SourceId, frames: usize) {
    inspector_card(ui, t, "effect", "DESTRUCTIVE EFFECT", |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        let full_w = ui.available_width();
        let plugins = soundcraft_dsp::plugins();
        let current_name = plugins.iter().find(|p| p.id == app.waveform.selected_plugin).map_or(app.waveform.selected_plugin.as_str(), |p| p.name);
        egui::ComboBox::from_id_salt("wave_plugin_picker")
            .selected_text(egui::RichText::new(current_name).font(regular(10.5)))
            .width(full_w)
            .show_ui(ui, |ui| {
                for info in plugins {
                    ui.selectable_value(&mut app.waveform.selected_plugin, info.id.to_string(), info.name);
                }
            });
        if studio_button(ui, "effect", "Apply Effect", true, true, vec2(full_w, 24.0)).clicked() {
            let mut p = range_params(app, sid, frames, true);
            p["plugin"] = json!(app.waveform.selected_plugin);
            run_wave_cmd(app, "wave.apply_plugin", p);
        }
    });
}

/// Bundled audio/recording context passed into the center waveform workspace renderers.
struct WorkspaceAudio<'a> {
    sid: SourceId,
    audio: &'a SourceAudio,
    display_frames: usize,
    actual_frames: usize,
    channels: usize,
    sample_rate: u32,
    live_rec: Option<&'a LiveRecSnap>,
}

/// Center workspace: overview minimap + time ruler + multi-channel waveform canvas + channel gutter.
fn waveform_workspace(app: &mut SoundApp, ui: &mut Ui, ws: &WorkspaceAudio<'_>) {
    let t = Tokens::current();
    let full = ui.available_rect_before_wrap();
    if full.width() < 80.0 || full.height() < 80.0 {
        return;
    }

    let minimap_rect = Rect::from_min_size(full.min, vec2(full.width(), MINIMAP_H));
    let ruler_rect = Rect::from_min_size(pos2(full.min.x, minimap_rect.max.y), vec2((full.width() - CH_GUTTER_W).max(40.0), RULER_H));
    let ruler_cap = Rect::from_min_size(pos2(ruler_rect.max.x, ruler_rect.min.y), vec2(CH_GUTTER_W, RULER_H));
    let wave_rect = Rect::from_min_max(pos2(full.min.x, ruler_rect.max.y), pos2(ruler_rect.max.x, full.max.y));
    let gutter_rect = Rect::from_min_max(pos2(wave_rect.max.x, ruler_rect.max.y), full.max);

    draw_minimap(app, ui, minimap_rect, ws.audio, ws.display_frames, ws.live_rec);
    draw_ruler(app, ui, ruler_rect, ws.display_frames, ws.sample_rate, ws.live_rec);
    // Top-right corner above the dB gutter showing the scale unit.
    ui.painter().rect_filled(ruler_cap, 0.0, t.ruler_label_bg);
    ui.painter().text(ruler_cap.center(), Align2::CENTER_CENTER, "dB / CH", bold(8.5), t.text_dim);

    draw_waveform_lanes(app, ui, wave_rect, ws);
    draw_channel_gutter(app, ui, gutter_rect, ws.channels);

    let p = ui.painter();
    p.line_segment([pos2(full.min.x, minimap_rect.max.y), pos2(full.max.x, minimap_rect.max.y)], Stroke::new(1.0, t.border));
    p.line_segment([pos2(full.min.x, ruler_rect.max.y), pos2(full.max.x, ruler_rect.max.y)], Stroke::new(1.0, t.border));
    p.line_segment([pos2(wave_rect.max.x, ruler_rect.min.y), pos2(wave_rect.max.x, full.max.y)], Stroke::new(1.0, t.border));
}

fn draw_minimap(app: &mut SoundApp, ui: &mut Ui, rect: Rect, audio: &SourceAudio, frames: usize, live_rec: Option<&LiveRecSnap>) {
    let t = Tokens::current();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, t.universe_bg);

    let resp = ui.interact(rect, ui.scope_id().with("wave_minimap"), Sense::click_and_drag());
    let max_f = frames.max(1) as f64;
    let x_of = |f: f64| rect.min.x + ((f / max_f) as f32) * rect.width();
    let f_of = |x: f32| (((x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64) * max_f;

    painter.line_segment([pos2(rect.min.x, rect.center().y), pos2(rect.max.x, rect.center().y)], Stroke::new(1.0, t.border));
    draw_channel_samples(
        &painter,
        rect.shrink2(vec2(0.0, 5.0)),
        audio,
        0,
        WaveView { start: 0.0, end: max_f, v_zoom: 1.0 },
        t.meter_green.gamma_multiply(0.72),
    );
    if let Some(lr) = live_rec {
        draw_live_rec_blocks(&painter, rect.shrink2(vec2(0.0, 5.0)), lr, 0, WaveView { start: 0.0, end: max_f, v_zoom: 1.0 }, t.rec);
    }

    let vp_l = x_of(app.waveform.view_start);
    let vp_r = x_of(app.waveform.view_end).max(vp_l + 8.0);
    let vp = Rect::from_min_max(pos2(vp_l, rect.min.y + 1.0), pos2(vp_r, rect.max.y - 1.0));

    let dim = Color32::from_black_alpha(135);
    if vp.min.x > rect.min.x {
        painter.rect_filled(Rect::from_min_max(rect.min, pos2(vp.min.x, rect.max.y)), 0.0, dim);
    }
    if vp.max.x < rect.max.x {
        painter.rect_filled(Rect::from_min_max(pos2(vp.max.x, rect.min.y), rect.max), 0.0, dim);
    }
    painter.rect_stroke(vp, 2.0, Stroke::new(1.5, t.accent), StrokeKind::Inside);

    // Resize edge handle pills on the minimap viewport frame.
    let handle_h = (vp.height() * 0.44).clamp(10.0, 20.0);
    for hx in [vp.min.x + 1.5, vp.max.x - 1.5] {
        let hr = Rect::from_center_size(pos2(hx, vp.center().y), vec2(4.0, handle_h));
        painter.rect_filled(hr, CornerRadius::same(2), t.accent);
    }

    if let Some((a, b)) = app.waveform.selection {
        let sr = Rect::from_min_max(pos2(x_of(a as f64), rect.min.y + 2.0), pos2(x_of(b as f64), rect.max.y - 2.0));
        painter.rect_filled(sr, 0.0, t.accent.gamma_multiply(0.28));
    }

    let (play_f, head_col) = match live_rec {
        Some(lr) => ((lr.insert_at + lr.live_frames) as f64, t.rec),
        None => (current_play_frame(app) as f64, Color32::WHITE),
    };
    let px = x_of(play_f);
    painter.line_segment([pos2(px, rect.min.y), pos2(px, rect.max.y)], Stroke::new(1.5, head_col));

    if resp.drag_started()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        if (pos.x - vp.min.x).abs() <= 7.0 {
            app.waveform.minimap_drag = Some(MinimapDrag::LeftEdge);
        } else if (pos.x - vp.max.x).abs() <= 7.0 {
            app.waveform.minimap_drag = Some(MinimapDrag::RightEdge);
        } else if pos.x >= vp.min.x && pos.x <= vp.max.x {
            app.waveform.minimap_drag =
                Some(MinimapDrag::Pan { anchor_x: pos.x, orig_start: app.waveform.view_start, orig_end: app.waveform.view_end });
        } else {
            let span = app.waveform.view_end - app.waveform.view_start;
            let center = f_of(pos.x);
            let s = (center - span * 0.5).clamp(0.0, (max_f - span).max(0.0));
            app.waveform.view_start = s;
            app.waveform.view_end = (s + span).min(max_f);
            app.waveform.minimap_drag = Some(MinimapDrag::Pan { anchor_x: pos.x, orig_start: s, orig_end: app.waveform.view_end });
        }
    }
    if resp.dragged()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let min_span = 16.0_f64.min(max_f);
        match app.waveform.minimap_drag {
            Some(MinimapDrag::Pan { anchor_x, orig_start, orig_end }) => {
                let df = ((pos.x - anchor_x) as f64 / rect.width().max(1.0) as f64) * max_f;
                let span = orig_end - orig_start;
                let s = (orig_start + df).clamp(0.0, (max_f - span).max(0.0));
                app.waveform.view_start = s;
                app.waveform.view_end = (s + span).min(max_f);
            }
            Some(MinimapDrag::LeftEdge) => {
                app.waveform.view_start = f_of(pos.x).clamp(0.0, (app.waveform.view_end - min_span).max(0.0));
            }
            Some(MinimapDrag::RightEdge) => {
                app.waveform.view_end = f_of(pos.x).clamp((app.waveform.view_start + min_span).min(max_f), max_f);
            }
            None => {}
        }
    }
    if resp.drag_stopped() {
        app.waveform.minimap_drag = None;
    }
    if resp.double_clicked() {
        app.waveform.zoom_full(frames);
    }
}

fn draw_ruler(app: &mut SoundApp, ui: &mut Ui, rect: Rect, frames: usize, sample_rate: u32, live_rec: Option<&LiveRecSnap>) {
    let t = Tokens::current();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, t.ruler_bg);

    let resp = ui.interact(rect, ui.scope_id().with("wave_ruler"), Sense::click_and_drag());
    let span = (app.waveform.view_end - app.waveform.view_start).max(1.0);
    let sr = sample_rate as f64;
    let secs_span = span / sr;

    let target_ticks = (rect.width() / 92.0).max(2.0) as f64;
    let raw_step = secs_span / target_ticks;
    let nice_steps = [0.0005, 0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0];
    let step_s = nice_steps.iter().copied().find(|&s| s >= raw_step).unwrap_or(60.0);

    let first_t = ((app.waveform.view_start / sr) / step_s).floor() * step_s;
    let end_t = app.waveform.view_end / sr;
    let mut cur_t = first_t;
    while cur_t <= end_t + step_s * 0.5 {
        let f = cur_t * sr;
        let x = rect.min.x + (((f - app.waveform.view_start) / span) as f32) * rect.width();
        if x >= rect.min.x - 1.0 && x <= rect.max.x + 1.0 {
            painter.line_segment([pos2(x, rect.max.y - 8.0), pos2(x, rect.max.y)], Stroke::new(1.0, t.ruler_tick));
            painter.text(pos2(x + 4.0, rect.min.y + 3.0), Align2::LEFT_TOP, format_secs(cur_t.max(0.0)), mono(9.5), t.ruler_text);
        }
        // Subtle minor quarter-ticks between major timestamps.
        for sub in 1..4 {
            let sf = (cur_t + step_s * (sub as f64) * 0.25) * sr;
            let sx = rect.min.x + (((sf - app.waveform.view_start) / span) as f32) * rect.width();
            if sx >= rect.min.x && sx <= rect.max.x {
                let h = if sub == 2 { 5.0 } else { 3.0 };
                painter.line_segment([pos2(sx, rect.max.y - h), pos2(sx, rect.max.y)], Stroke::new(1.0, t.ruler_tick.gamma_multiply(0.55)));
            }
        }
        cur_t += step_s;
    }

    // Playhead cap triangle on the ruler (red while recording).
    let (play_f, cap_col) = match live_rec {
        Some(lr) => ((lr.insert_at + lr.live_frames) as f64, t.rec),
        None => (current_play_frame(app) as f64, t.accent),
    };
    let px = rect.min.x + (((play_f - app.waveform.view_start) / span) as f32) * rect.width();
    if px >= rect.min.x && px <= rect.max.x {
        painter.add(Shape::convex_polygon(
            vec![pos2(px - 5.0, rect.max.y - 8.0), pos2(px + 5.0, rect.max.y - 8.0), pos2(px, rect.max.y)],
            cap_col,
            Stroke::NONE,
        ));
    }

    if live_rec.is_none()
        && (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let frac = ((pos.x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
        let f = (app.waveform.view_start + frac * span).round() as usize;
        app.waveform.cursor = f.min(frames);
        if app.waveform_playing {
            app.start_waveform_preview(false);
        }
    }
}

/// Draw the live-recorded `(min, max)` blocks in red on top of a waveform band.
fn draw_live_rec_blocks(painter: &egui::Painter, band: Rect, lr: &LiveRecSnap, ch: usize, view: WaveView, col: Color32) {
    let blocks = lr.blocks.get(ch).or_else(|| lr.blocks.first());
    let Some(blocks) = blocks else { return };
    if blocks.is_empty() || band.width() < 2.0 || band.height() < 4.0 {
        return;
    }
    let span = (view.end - view.start).max(1.0);
    let cy = band.center().y;
    let half = band.height() * 0.46;
    let x_of = |f: f64| band.min.x + (((f - view.start) / span) as f32) * band.width();
    let to_y = |v: f32| cy - (if v.is_finite() { (v * view.v_zoom).clamp(-1.0, 1.0) } else { 0.0 }) * half;

    let rx0 = x_of(lr.insert_at as f64).clamp(band.min.x, band.max.x);
    let rx1 = x_of((lr.insert_at + lr.live_frames) as f64).clamp(band.min.x, band.max.x);
    if rx1 > rx0 {
        painter.rect_filled(Rect::from_min_max(pos2(rx0, band.min.y), pos2(rx1, band.max.y)), 0.0, col.gamma_multiply(0.14));
    }

    let px_w = (band.width() / span as f32 * lr.block_frames as f32).clamp(1.0, 3.0);
    let stroke = Stroke::new(px_w, col);
    for (idx, &(lo, hi)) in blocks.iter().enumerate() {
        let f = lr.insert_at as f64 + (idx as f64 + 0.5) * lr.block_frames;
        if f < view.start || f > view.end {
            continue;
        }
        let x = x_of(f);
        let y_top = to_y(hi);
        let y_bot = to_y(lo);
        let y_bot = if (y_bot - y_top).abs() < 1.0 { y_top + 1.0 } else { y_bot };
        painter.line_segment([pos2(x, y_top), pos2(x, y_bot)], stroke);
    }
}

fn draw_waveform_lanes(app: &mut SoundApp, ui: &mut Ui, rect: Rect, ws: &WorkspaceAudio<'_>) {
    let WorkspaceAudio { sid, audio, display_frames, actual_frames, channels, live_rec, .. } = *ws;
    let t = Tokens::current();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, t.counter_bg);

    let resp = ui.interact(rect, ui.scope_id().with("wave_canvas"), Sense::click_and_drag());
    let view_start = app.waveform.view_start;
    let span = (app.waveform.view_end - view_start).max(1.0);
    let x_of = move |f: f64| rect.min.x + (((f - view_start) / span) as f32) * rect.width();

    // Shade outside active Multitrack clip window if opened from a specific clip.
    if let Some(cid) = app.waveform.clip_id
        && let Some((_, clip)) = app.engine.session().find_clip(cid)
        && clip.source() == Some(sid)
    {
        let c_start = clip.source_offset().max(0) as f64;
        let c_end = (clip.source_offset().saturating_add(clip.length)).max(0) as f64;
        let x0 = x_of(c_start).clamp(rect.min.x, rect.max.x);
        let x1 = x_of(c_end).clamp(rect.min.x, rect.max.x);
        let shade_col = Color32::from_black_alpha(95);
        if x0 > rect.min.x {
            painter.rect_filled(Rect::from_min_max(rect.min, pos2(x0, rect.max.y)), 0.0, shade_col);
        }
        if x1 < rect.max.x {
            painter.rect_filled(Rect::from_min_max(pos2(x1, rect.min.y), rect.max), 0.0, shade_col);
        }
    }

    let lane_h = rect.height() / channels.max(1) as f32;
    let active_wave = t.meter_green;
    let locked_wave = t.text_dim.gamma_multiply(0.38);

    for ch in 0..channels {
        let band = Rect::from_min_size(pos2(rect.min.x, rect.min.y + lane_h * ch as f32), vec2(rect.width(), lane_h));
        let enabled = app.waveform.enabled_channels.get(ch).copied().unwrap_or(true);
        if !enabled {
            painter.rect_filled(band, 0.0, Color32::from_black_alpha(75));
        }

        let cy = band.center().y;
        painter.line_segment([pos2(band.min.x, cy), pos2(band.max.x, cy)], Stroke::new(1.0, t.border_light.gamma_multiply(0.45)));
        let half = band.height() * 0.46;
        for g in [0.5_f32, 0.25] {
            let dy = half * g * app.waveform.v_zoom;
            if dy < band.height() * 0.49 {
                let guide = Stroke::new(0.5, t.border_light.gamma_multiply(0.24));
                painter.line_segment([pos2(band.min.x, cy - dy), pos2(band.max.x, cy - dy)], guide);
                painter.line_segment([pos2(band.min.x, cy + dy), pos2(band.max.x, cy + dy)], guide);
            }
        }

        if enabled && let Some((a, b)) = app.waveform.selection {
            let sx0 = x_of(a as f64).clamp(band.min.x, band.max.x);
            let sx1 = x_of(b as f64).clamp(band.min.x, band.max.x);
            if sx1 > sx0 {
                painter.rect_filled(Rect::from_min_max(pos2(sx0, band.min.y), pos2(sx1, band.max.y)), 0.0, t.accent.gamma_multiply(0.24));
            }
        }

        let wave_view = WaveView { start: app.waveform.view_start, end: app.waveform.view_end, v_zoom: app.waveform.v_zoom };
        draw_channel_samples(&painter, band.shrink2(vec2(0.0, 2.0)), audio, ch, wave_view, if enabled { active_wave } else { locked_wave });
        if let Some(lr) = live_rec {
            draw_live_rec_blocks(&painter, band.shrink2(vec2(0.0, 2.0)), lr, ch, wave_view, t.rec);
        }

        if ch + 1 < channels {
            painter.line_segment([pos2(band.min.x, band.max.y), pos2(band.max.x, band.max.y)], Stroke::new(1.0, t.border_light.gamma_multiply(0.5)));
        }
    }

    if actual_frames == 0 && live_rec.is_none() {
        let hint_r = Rect::from_center_size(rect.center(), vec2(430.0_f32.min(rect.width() - 24.0), 54.0));
        painter.rect(hint_r, CornerRadius::same(6), t.panel_bg2.gamma_multiply(0.88), Stroke::new(1.0, t.border), StrokeKind::Inside);
        painter.text(
            pos2(hint_r.center().x, hint_r.center().y - 9.0),
            Align2::CENTER_CENTER,
            crate::localization::text("Empty audio file"),
            bold(12.0),
            t.text,
        );
        painter.text(
            pos2(hint_r.center().x, hint_r.center().y + 10.0),
            Align2::CENTER_CENTER,
            crate::localization::text("Click Record (● / F12 / R) to record from your microphone, or Cmd+V to paste."),
            regular(10.5),
            t.text_dim,
        );
    }

    if let Some(lr) = live_rec {
        let badge = Rect::from_min_size(pos2(rect.max.x - 110.0, rect.min.y + 10.0), vec2(98.0, 22.0));
        painter.rect(badge, CornerRadius::same(4), Color32::from_rgb(95, 22, 22), Stroke::new(1.0, t.rec), StrokeKind::Inside);
        painter.circle_filled(pos2(badge.min.x + 12.0, badge.center().y), 4.0, t.rec);
        painter.text(
            pos2(badge.min.x + 22.0, badge.center().y),
            Align2::LEFT_CENTER,
            format!("REC {}", format_short_secs(lr.elapsed_secs)),
            bold(10.0),
            Color32::WHITE,
        );
    }

    if let Some((a, b)) = app.waveform.selection {
        let sx0 = x_of(a as f64);
        let sx1 = x_of(b as f64);
        let edge_stroke = Stroke::new(1.5, t.accent);
        if sx0 >= rect.min.x && sx0 <= rect.max.x {
            painter.line_segment([pos2(sx0, rect.min.y), pos2(sx0, rect.max.y)], edge_stroke);
        }
        if sx1 >= rect.min.x && sx1 <= rect.max.x {
            painter.line_segment([pos2(sx1, rect.min.y), pos2(sx1, rect.max.y)], edge_stroke);
        }
    }

    let (play_f, head_col) = match live_rec {
        Some(lr) => ((lr.insert_at + lr.live_frames) as f64, t.rec),
        None => (current_play_frame(app) as f64, Color32::WHITE),
    };
    let px = x_of(play_f);
    if px >= rect.min.x && px <= rect.max.x {
        painter.line_segment([pos2(px, rect.min.y), pos2(px, rect.max.y)], Stroke::new(1.5, head_col));
    }

    if live_rec.is_none() && actual_frames > 0 {
        let coords = CanvasCoords { rect, view_start, span, frames: display_frames };
        draw_selection_hud(app, ui, sid, coords);
        handle_wave_canvas_input(app, ui, &resp, audio, coords);
    }
}

fn draw_selection_hud(app: &mut SoundApp, ui: &Ui, sid: SourceId, coords: CanvasCoords) {
    let t = Tokens::current();
    let Some((a, b)) = app.waveform.selection else { return };
    let rect = coords.rect;
    let frames = coords.frames;
    let sx0 = coords.x_of(a as f64).clamp(rect.min.x, rect.max.x);
    let sx1 = coords.x_of(b as f64).clamp(rect.min.x, rect.max.x);
    if sx1 - sx0 <= 12.0 {
        return;
    }
    let hud_pos = pos2(((sx0 + sx1) * 0.5 - 98.0).clamp(rect.min.x + 8.0, (rect.max.x - 210.0).max(rect.min.x + 8.0)), rect.min.y + 10.0);
    egui::Area::new(ui.scope_id().with("wave_gain_hud")).order(egui::Order::Foreground).fixed_pos(hud_pos).show(ui.ctx(), |ui| {
        egui::Frame::NONE
            .fill(t.toolbar_group.gamma_multiply(0.95))
            .stroke(Stroke::new(1.0, t.accent))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(7, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let (ir, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                    icons::draw(ui.painter(), ir, "gain", t.accent);
                    if ui.small_button("-3").clicked() {
                        let mut p = range_params(app, sid, frames, true);
                        p["db"] = json!(-3.0);
                        run_wave_cmd(app, "wave.gain", p);
                    }
                    ui.add(egui::DragValue::new(&mut app.waveform.hud_gain_db).speed(0.2).range(-36.0..=24.0).suffix(" dB"));
                    if ui.small_button("+3").clicked() {
                        let mut p = range_params(app, sid, frames, true);
                        p["db"] = json!(3.0);
                        run_wave_cmd(app, "wave.gain", p);
                    }
                    if app.waveform.hud_gain_db.abs() > 0.01 && ui.small_button(crate::localization::text("Apply")).clicked() {
                        let mut p = range_params(app, sid, frames, true);
                        p["db"] = json!(app.waveform.hud_gain_db);
                        run_wave_cmd(app, "wave.gain", p);
                        app.waveform.hud_gain_db = 0.0;
                    }
                });
            });
    });
}

fn handle_wave_canvas_input(app: &mut SoundApp, ui: &Ui, resp: &egui::Response, audio: &SourceAudio, coords: CanvasCoords) {
    let CanvasCoords { rect, view_start, span, frames } = coords;
    if resp.hovered() {
        let (scroll_delta, zoom_delta, mods, hover_x) =
            ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.modifiers, i.pointer.hover_pos().map(|p| p.x)));
        let pivot_t = hover_x.map_or(0.5, |x| ((x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64);
        if (zoom_delta - 1.0).abs() > 0.001 {
            app.waveform.zoom_horizontal(1.0 / f64::from(zoom_delta), pivot_t, frames);
        } else if scroll_delta.y.abs() > 0.1 && (mods.command || mods.ctrl || scroll_delta.x.abs() < 0.1) {
            if mods.shift {
                app.waveform.v_zoom = (app.waveform.v_zoom * (1.0 + scroll_delta.y * 0.004)).clamp(0.5, 16.0);
            } else {
                let factor = (1.0 - f64::from(scroll_delta.y) * 0.004).clamp(0.65, 1.5);
                app.waveform.zoom_horizontal(factor, pivot_t, frames);
            }
        }
        if scroll_delta.x.abs() > 0.1 {
            let df = -(f64::from(scroll_delta.x) / f64::from(rect.width().max(1.0))) * span;
            let max_f = frames.max(1) as f64;
            let s = (view_start + df).clamp(0.0, (max_f - span).max(0.0));
            app.waveform.view_start = s;
            app.waveform.view_end = (s + span).min(max_f);
        }
    }

    let snap = |raw: usize, snap_on: bool, mask: &[bool]| -> usize {
        if snap_on { waveform_ops::nearest_zero_crossing(&audio.buffer.channels, raw.min(frames), 256, Some(mask)) } else { raw.min(frames) }
    };

    if resp.drag_started()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let f = snap(coords.f_of(pos.x), app.waveform.snap_zero_crossing, &app.waveform.enabled_channels);
        if let Some((a, b)) = app.waveform.selection {
            if (pos.x - coords.x_of(a as f64)).abs() <= 7.0 {
                app.waveform.wave_drag = Some(WaveDrag::LeftEdge);
            } else if (pos.x - coords.x_of(b as f64)).abs() <= 7.0 {
                app.waveform.wave_drag = Some(WaveDrag::RightEdge);
            } else {
                app.waveform.wave_drag = Some(WaveDrag::Select { anchor: f });
                app.waveform.cursor = f;
                app.waveform.selection = None;
            }
        } else {
            app.waveform.wave_drag = Some(WaveDrag::Select { anchor: f });
            app.waveform.cursor = f;
        }
    }
    if resp.dragged()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let f = snap(coords.f_of(pos.x), app.waveform.snap_zero_crossing, &app.waveform.enabled_channels);
        match app.waveform.wave_drag {
            Some(WaveDrag::Select { anchor }) => {
                let (a, b) = if anchor <= f { (anchor, f) } else { (f, anchor) };
                app.waveform.selection = (b > a).then_some((a, b));
                app.waveform.cursor = a;
            }
            Some(WaveDrag::LeftEdge) => {
                if let Some((_, b)) = app.waveform.selection {
                    let (na, nb) = if f <= b { (f, b) } else { (b, f) };
                    app.waveform.selection = (nb > na).then_some((na, nb));
                    app.waveform.cursor = na;
                }
            }
            Some(WaveDrag::RightEdge) => {
                if let Some((a, _)) = app.waveform.selection {
                    let (na, nb) = if a <= f { (a, f) } else { (f, a) };
                    app.waveform.selection = (nb > na).then_some((na, nb));
                    app.waveform.cursor = na;
                }
            }
            None => {}
        }
    }
    if resp.drag_stopped() {
        app.waveform.wave_drag = None;
    }
    if resp.clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let f = snap(coords.f_of(pos.x), app.waveform.snap_zero_crossing, &app.waveform.enabled_channels);
        let shift = ui.input(|i| i.modifiers.shift);
        if shift {
            let anchor = app.waveform.selection.map_or(app.waveform.cursor, |(a, _)| a);
            let (a, b) = if anchor <= f { (anchor, f) } else { (f, anchor) };
            app.waveform.selection = (b > a).then_some((a, b));
        } else {
            app.waveform.selection = None;
            app.waveform.cursor = f;
        }
    }
    if resp.double_clicked() {
        app.waveform.selection = (frames > 0).then_some((0, frames));
    }
}

/// Draw one channel's waveform across `band` for sample window `view`.
fn draw_channel_samples(painter: &egui::Painter, band: Rect, audio: &SourceAudio, ch: usize, view: WaveView, wave: Color32) {
    let (Some(samples), Some(peaks)) = (audio.channel(ch), audio.peaks.get(ch)) else { return };
    if samples.is_empty() || band.width() < 2.0 || band.height() < 4.0 {
        return;
    }
    let span = (view.end - view.start).max(1.0);
    let cy = band.center().y;
    let half = band.height() * 0.46;
    let spp = span / f64::from(band.width());
    let ppp = painter.pixels_per_point();
    let step = spp / f64::from(ppp);
    let to_y = |v: f32| cy - (if v.is_finite() { (v * view.v_zoom).clamp(-1.0, 1.0) } else { 0.0 }) * half;

    if step <= 1.0 {
        let first = (view.start.floor().max(0.0) as usize).saturating_sub(1);
        let last = (view.end.ceil().max(0.0) as usize).saturating_add(1).min(samples.len());
        let mut pts = Vec::with_capacity(last.saturating_sub(first));
        for (i, &v) in samples.get(first..last).unwrap_or_default().iter().enumerate() {
            let idx = first + i;
            let x = band.min.x + (((idx as f64 - view.start) / span) as f32) * band.width();
            pts.push(pos2(x, to_y(v)));
        }
        let show_dots = spp < 0.2;
        if pts.len() >= 2 {
            painter.add(Shape::line(pts.clone(), Stroke::new(1.3, wave)));
        }
        if show_dots {
            for pt in pts {
                painter.circle_filled(pt, 2.2, wave);
            }
        }
        return;
    }

    let cols = (band.width() * ppp).ceil().max(1.0) as usize;
    let spans = peaks.spans(samples, view.start, step, 0.0, cols);
    let px = 1.0 / ppp;
    let stroke = Stroke::new(px.max(1.0), wave);
    for (c, s) in spans.into_iter().enumerate() {
        let Some((lo, hi)) = s else { continue };
        let x = band.min.x + (c as f32 + 0.5) * px;
        let y_top = to_y(hi);
        let y_bot = to_y(lo);
        let y_bot = if (y_bot - y_top).abs() < px { y_top + px } else { y_bot };
        painter.line_segment([pos2(x, y_top), pos2(x, y_bot)], stroke);
    }
}

/// Right-hand channel gutter with dB scale ticks and beveled `L`/`R` toggle keys.
fn draw_channel_gutter(app: &mut SoundApp, ui: &mut Ui, rect: Rect, channels: usize) {
    let t = Tokens::current();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, t.panel_bg2);

    let lane_h = rect.height() / channels.max(1) as f32;
    for ch in 0..channels {
        let band = Rect::from_min_size(pos2(rect.min.x, rect.min.y + lane_h * ch as f32), vec2(rect.width(), lane_h));
        let label = match (channels, ch) {
            (1, 0) => "M".to_string(),
            (2, 0) => "L".to_string(),
            (2, 1) => "R".to_string(),
            _ => format!("C{}", ch + 1),
        };
        let enabled = app.waveform.enabled_channels.get(ch).copied().unwrap_or(true);
        let cy = band.center().y;
        let half = band.height() * 0.46;

        for (db_label, lin) in [("0", 1.0_f32), ("-6", 0.5), ("-12", 0.25)] {
            let dy = (lin * app.waveform.v_zoom).min(1.0) * half;
            if dy > 10.0 && band.height() > 64.0 {
                painter.line_segment([pos2(band.min.x, cy - dy), pos2(band.min.x + 3.0, cy - dy)], Stroke::new(1.0, t.ruler_tick));
                painter.line_segment([pos2(band.min.x, cy + dy), pos2(band.min.x + 3.0, cy + dy)], Stroke::new(1.0, t.ruler_tick));
                painter.text(pos2(band.min.x + 5.0, cy - dy), Align2::LEFT_CENTER, db_label, mono(8.5), t.text_dim);
                painter.text(pos2(band.min.x + 5.0, cy + dy), Align2::LEFT_CENTER, db_label, mono(8.5), t.text_dim);
            }
        }
        painter.line_segment([pos2(band.min.x, cy), pos2(band.min.x + 4.0, cy)], Stroke::new(1.0, t.ruler_tick));
        painter.text(pos2(band.min.x + 5.0, cy), Align2::LEFT_CENTER, "-∞", mono(8.5), t.text_dim);

        let btn_rect = Rect::from_center_size(pos2(band.max.x - 16.0, cy), vec2(24.0, 22.0));
        let resp = ui.interact(btn_rect, ui.scope_id().with(("wave_ch_toggle", ch)), Sense::click());
        key(&painter, btn_rect, &resp, if enabled { t.accent_dark } else { key_fill(&resp) });
        if enabled {
            painter.rect_stroke(btn_rect, CornerRadius::same(3), Stroke::new(1.0, t.accent), StrokeKind::Inside);
        }
        painter.text(btn_rect.center(), Align2::CENTER_CENTER, &label, bold(10.5), if enabled { Color32::WHITE } else { t.text_dim });
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, enabled, format!("Channel {label} enabled")));
        if resp.clicked()
            && let Some(slot) = app.waveform.enabled_channels.get_mut(ch)
        {
            *slot = !*slot;
            if app.waveform_playing {
                app.refresh_waveform_preview_audio();
            }
        }
        resp.on_hover_text(crate::localization::text("Toggle channel for editing and playback"));

        if ch + 1 < channels {
            painter.line_segment([pos2(band.min.x, band.max.y), pos2(band.max.x, band.max.y)], Stroke::new(1.0, t.border));
        }
    }
}

/// Bottom lower tab bar matching `edit_window::dock_tabs`, keeping `[TRACKS | WAVEFORM]`
/// pinned to the exact same bottom-right corner.
fn lower_tab_bar(app: &mut SoundApp, ui: &mut Ui) {
    let t = Tokens::current();
    let r = ui.max_rect();
    ui.painter().hline(r.min.x..=r.max.x, r.min.y + 0.5, Stroke::new(1.0, t.border));

    let mut x = r.min.x + 10.0;
    for (label, on, toggle) in [("ZERO-CROSS SNAP", app.waveform.snap_zero_crossing, true), ("LOOP SELECTION", app.waveform.loop_selection, false)] {
        let translated = crate::localization::text(label);
        let g = ui.painter().layout_no_wrap(translated.to_string(), bold(10.0), if on { Color32::WHITE } else { t.text_dim });
        let tr = Rect::from_min_size(pos2(x, r.min.y + 2.0), vec2(g.size().x + 16.0, r.height() - 4.0));
        let resp = ui.interact(tr, ui.scope_id().with(("wave_tab", label)), Sense::click());
        if on {
            ui.painter().rect_filled(tr, 3.0, t.accent_dark);
            ui.painter().rect_stroke(tr, 3.0, Stroke::new(1.0, t.accent), StrokeKind::Inside);
        } else if resp.hovered() {
            ui.painter().rect_filled(tr, 3.0, t.button);
        }
        ui.painter().galley(pos2(tr.min.x + 8.0, tr.center().y - g.size().y * 0.5), g, Color32::WHITE);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, on, translated));
        if resp.clicked() {
            if toggle {
                app.waveform.snap_zero_crossing = !app.waveform.snap_zero_crossing;
            } else {
                app.waveform.loop_selection = !app.waveform.loop_selection;
            }
        }
        x = tr.max.x + 6.0;
    }

    crate::edit_window::draw_view_switcher(app, ui, r, x + 8.0);
}

fn status_bar(app: &SoundApp, ui: &mut Ui) {
    let t = Tokens::current();
    let r = ui.max_rect();
    let left = if let Some(sid) = active_source(app)
        && let Some(src) = app.engine.session().source(sid)
    {
        let status = if app.ui.status.is_empty() {
            crate::localization::text("Edits stay in memory until File › Save Audio File (Cmd+S)").to_owned()
        } else {
            app.ui.status.clone()
        };
        let dirty = if src.unsaved { " *" } else { "" };
        format!("{}{} · {} Hz · {}ch · {}", src.name, dirty, src.sample_rate, src.channels, status)
    } else if app.ui.status.is_empty() {
        crate::localization::text("Waveform Editor").to_owned()
    } else {
        app.ui.status.clone()
    };
    ui.painter().text(pos2(r.min.x + 10.0, r.center().y), Align2::LEFT_CENTER, left, regular(11.0), t.text_dim);
    let undo = app.engine.undo_label().map_or(String::new(), |l| crate::localized_format!("Undo {l}", l = crate::localization::text(l)));
    ui.painter().text(
        pos2(r.max.x - 10.0, r.center().y),
        Align2::RIGHT_CENTER,
        if app.frame_ms < 50.0 { crate::localized_format!("{undo}   {ms:.1} ms/frame", undo = undo, ms = app.frame_ms) } else { undo },
        regular(11.0),
        t.text_dim,
    );
}

fn current_play_frame(app: &SoundApp) -> usize {
    if app.waveform_playing { app.engine.transport.position.max(0) as usize } else { app.waveform.cursor }
}

fn format_secs(secs: f64) -> String {
    let s = secs.max(0.0);
    let mins = (s / 60.0).floor() as u64;
    let rem = s - (mins as f64) * 60.0;
    format!("{mins:02}:{rem:06.3}")
}

/// Handle keyboard shortcuts specific to the Waveform Editor view.
fn handle_shortcuts(app: &mut SoundApp, ctx: &egui::Context) {
    if crate::framework::widget_has_keyboard(ctx) || app.dialogs.open.is_some() {
        return;
    }
    let (space, rec_key) = ctx.input_mut(|i| {
        let none = egui::Modifiers::NONE;
        (i.consume_key(none, Key::Space), i.consume_key(none, Key::F12) || i.consume_key(none, Key::R))
    });
    if rec_key {
        if app.waveform_recording.is_some() {
            app.stop_waveform_recording();
        } else {
            app.start_waveform_recording();
        }
        return;
    }
    if space {
        if app.waveform_recording.is_some() {
            app.stop_waveform_recording();
        } else if app.waveform_playing {
            app.stop_waveform_preview();
        } else {
            app.start_waveform_preview(app.waveform.loop_selection);
        }
        return;
    }
    if app.waveform_recording.is_some() {
        return;
    }
    let Some(sid) = active_source(app) else { return };
    let frames = app.engine.session().pool.get(sid).map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));

    let (copy, cut, paste, paste_mix, delete, select_all, save, save_as, zoom_in, zoom_out, v_in, v_out) = ctx.input_mut(|i| {
        let cmd = egui::Modifiers::COMMAND;
        let cmd_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        let none = egui::Modifiers::NONE;
        let shift = egui::Modifiers::SHIFT;
        (
            i.consume_key(cmd, Key::C),
            i.consume_key(cmd, Key::X),
            i.consume_key(cmd, Key::V),
            i.consume_key(cmd_shift, Key::V),
            i.consume_key(none, Key::Delete) || i.consume_key(none, Key::Backspace),
            i.consume_key(cmd, Key::A),
            i.consume_key(cmd, Key::S),
            i.consume_key(cmd_shift, Key::S),
            i.consume_key(none, Key::Equals) || i.consume_key(none, Key::Plus),
            i.consume_key(none, Key::Minus),
            i.consume_key(shift, Key::Equals) || i.consume_key(shift, Key::Plus),
            i.consume_key(shift, Key::Minus),
        )
    });

    if select_all && frames > 0 {
        app.waveform.selection = Some((0, frames));
    }
    if copy && app.waveform.selection.is_some() {
        let p = range_params(app, sid, frames, false);
        run_wave_cmd(app, "wave.copy", p);
    }
    if cut && app.waveform.selection.is_some() {
        let p = range_params(app, sid, frames, true);
        run_wave_cmd(app, "wave.cut", p);
        app.waveform.selection = None;
    }
    if delete && app.waveform.selection.is_some() {
        let p = range_params(app, sid, frames, true);
        run_wave_cmd(app, "wave.delete", p);
        app.waveform.selection = None;
    }
    if paste && app.engine.waveform_clipboard.is_some() {
        let mut p = json!({"source": sid.0, "at": app.waveform.cursor, "mode": "insert"});
        if let Some((a, b)) = app.waveform.selection {
            p["start"] = json!(a);
            p["end"] = json!(b);
        }
        run_wave_cmd(app, "wave.paste", p);
        if frames == 0 {
            let new_len = app.engine.session().pool.get(sid).map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));
            app.waveform.zoom_full(new_len);
        }
    }
    if paste_mix && frames > 0 && app.engine.waveform_clipboard.is_some() {
        let at = app.waveform.selection.map_or(app.waveform.cursor, |(a, _)| a);
        run_wave_cmd(
            app,
            "wave.paste_mix",
            json!({
                "source": sid.0,
                "at": at,
                "existing_db": app.waveform.paste_mix_existing_db,
                "clip_db": app.waveform.paste_mix_clip_db,
                "invert": app.waveform.paste_mix_invert,
                "channels": app.waveform.enabled_channels,
            }),
        );
    }
    if save {
        trigger_save(app, sid);
    }
    if save_as {
        trigger_save_as(app, sid);
    }
    if frames > 0 {
        if zoom_in {
            app.waveform.zoom_horizontal(0.5, 0.5, frames);
        }
        if zoom_out {
            app.waveform.zoom_horizontal(2.0, 0.5, frames);
        }
        if v_in {
            app.waveform.v_zoom = (app.waveform.v_zoom * 1.35).clamp(0.5, 16.0);
        }
        if v_out {
            app.waveform.v_zoom = (app.waveform.v_zoom / 1.35).clamp(0.5, 16.0);
        }
    }
}
