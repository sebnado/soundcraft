//! Destructive sample-buffer editing, channel repair and file persistence commands for the
//! Waveform Editor.
//!
//! Every edit updates the in-memory `SourceAudio` in `session.pool`, marks `source.unsaved = true`,
//! and participates in SoundCraft's normal undo/redo stack. Disk files are never overwritten until
//! `wave.save` or `wave.save_as` is invoked.

use super::{CommandSpec, always, bad};
use crate::{Engine, EngineError, Result, cmd};
use craft_audio::{AudioBuffer, BitDepth, EncodeFormat, EncodeOptions};
use serde_json::{Value, json};
use soundcraft_dsp::offline::{self, FadeShape};
use soundcraft_dsp::waveform_ops::{self, DEFAULT_XFADE, PasteMixOptions, StereoMatrix};
use soundcraft_model::{ClipContent, ClipId, FileFormat, Source, SourceAudio, SourceId};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "wave.copy",
            "Waveform Copy",
            [],
            None,
            "{source, start?, end?} — copy sample range from source to the waveform clipboard",
            has_sources,
            copy
        ),
        cmd!(
            "wave.cut",
            "Waveform Cut",
            [],
            None,
            "{source, clip?, start?, end?, channels?, edit_shared?} — copy and remove sample range",
            has_sources,
            cut
        ),
        cmd!(
            "wave.delete",
            "Waveform Delete",
            [],
            None,
            "{source, clip?, start?, end?, channels?, edit_shared?} — remove sample range (or silence active channels)",
            has_sources,
            delete
        ),
        cmd!(
            "wave.crop",
            "Waveform Crop",
            [],
            None,
            "{source, clip?, start?, end?, edit_shared?} — keep only the selected sample range",
            has_sources,
            crop
        ),
        cmd!(
            "wave.silence",
            "Waveform Silence",
            [],
            None,
            "{source, start?, end?, channels?} — silence the selected sample range on active channels",
            has_sources,
            silence
        ),
        cmd!(
            "wave.paste",
            "Waveform Paste",
            [],
            None,
            "{source, clip?, at?, start?, end?, mode?: \"insert\"|\"replace\", channels?, edit_shared?} — paste waveform clipboard",
            has_wave_clipboard,
            paste
        ),
        cmd!(
            "wave.paste_mix",
            "Waveform Paste Mix",
            [],
            None,
            "{source, clip?, at?, existing_db?, clip_db?, invert?, channels?, edit_shared?} — blend waveform clipboard into audio",
            has_wave_clipboard,
            paste_mix
        ),
        cmd!(
            "wave.gain",
            "Waveform Gain",
            [],
            None,
            "{source, db, start?, end?, channels?} — apply destructive dB gain to selection",
            has_sources,
            gain
        ),
        cmd!(
            "wave.normalize",
            "Waveform Normalize",
            [],
            None,
            "{source, target_db?, per_channel?, start?, end?, channels?} — normalize selection peak level",
            has_sources,
            normalize
        ),
        cmd!(
            "wave.fade",
            "Waveform Fade",
            [],
            None,
            "{source, direction: \"in\"|\"out\", shape?: \"linear\"|\"exponential\"|\"logarithmic\"|\"s_curve\", start?, end?, channels?}",
            has_sources,
            fade
        ),
        cmd!("wave.reverse", "Waveform Reverse", [], None, "{source, start?, end?, channels?} — reverse audio in selection", has_sources, reverse),
        cmd!(
            "wave.invert",
            "Waveform Invert Phase",
            [],
            None,
            "{source, start?, end?, channels?} — invert polarity on active channels",
            has_sources,
            invert
        ),
        cmd!(
            "wave.remove_dc",
            "Waveform Remove DC Offset",
            [],
            None,
            "{source, start?, end?, channels?} — remove DC offset on active channels",
            has_sources,
            remove_dc
        ),
        cmd!(
            "wave.time_stretch",
            "Waveform Time Stretch",
            [],
            None,
            "{source, clip?, ratio, start?, end?, edit_shared?} — time-stretch selected range",
            has_sources,
            time_stretch
        ),
        cmd!(
            "wave.pitch_shift",
            "Waveform Pitch Shift",
            [],
            None,
            "{source, semitones, start?, end?, channels?} — pitch-shift selected range preserving length",
            has_sources,
            pitch_shift
        ),
        cmd!(
            "wave.channel_swap",
            "Swap Left / Right Channels",
            [],
            None,
            "{source, ch_a?, ch_b?, start?, end?} — swap two channels across selection",
            has_sources,
            channel_swap
        ),
        cmd!(
            "wave.channel_copy",
            "Copy Channel",
            [],
            None,
            "{source, from, to, start?, end?} — copy one channel onto another across selection",
            has_sources,
            channel_copy
        ),
        cmd!(
            "wave.mix_to_mono",
            "Mix Channels to Mono",
            [],
            None,
            "{source, start?, end?} — fold all channels equally to mono across selection",
            has_sources,
            mix_to_mono
        ),
        cmd!(
            "wave.channel_delay",
            "Channel Phase / Delay Shift",
            [],
            None,
            "{source, channel, samples? | ms?, start?, end?} — shift one channel in time for phase repair or stereo widening",
            has_sources,
            channel_delay
        ),
        cmd!(
            "wave.mid_side",
            "Mid / Side Gain",
            [],
            None,
            "{source, mid_db?, side_db?, start?, end?} — adjust Mid and Side levels on stereo audio",
            has_sources,
            mid_side
        ),
        cmd!(
            "wave.channel_matrix",
            "Stereo Channel Matrix",
            [],
            None,
            "{source, ll?, lr?, rl?, rr?, start?, end?} — apply 2x2 stereo mixing matrix",
            has_sources,
            channel_matrix
        ),
        cmd!(
            "wave.apply_plugin",
            "Waveform Apply Built-in Plugin",
            [],
            None,
            "{source, plugin, params?, start?, end?, channels?} — destructively apply a built-in DSP plugin to selection",
            has_sources,
            apply_plugin
        ),
        cmd!(
            "wave.new",
            "New Audio File",
            [],
            None,
            "{name?, channels?: 1|2, sample_rate?, duration_secs?} — create an empty in-memory audio source without adding a track",
            always,
            new_wave
        ),
        cmd!(
            "wave.commit_recording",
            "Waveform Record",
            [],
            None,
            "{source, paths, at?, end?, mode?: \"replace\"|\"insert\", xfade?, clip?, edit_shared?} — splice recorded take WAV file(s) into a waveform source",
            has_sources,
            commit_recording
        ),
        cmd!(
            noundo "wave.save",
            "Save Audio File",
            [],
            None,
            "{source} — overwrite the source audio file on disk with the edited in-memory buffer",
            has_sources,
            save_audio
        ),
        cmd!(
            "wave.save_as",
            "Save Audio File As…",
            [],
            None,
            "{source, path, clip?, as_copy?} — save edited audio to a new WAV file and link the source/clip",
            always,
            save_audio_as
        ),
        cmd!(
            "wave.revert",
            "Revert Audio File to Saved",
            [],
            None,
            "{source} — reload original audio from disk, discarding in-memory edits",
            has_sources,
            revert_audio
        ),
    ]
}

fn has_sources(e: &Engine) -> std::result::Result<(), String> {
    if e.session().sources.is_empty() { Err("the session has no audio sources".into()) } else { Ok(()) }
}

fn has_wave_clipboard(e: &Engine) -> std::result::Result<(), String> {
    if e.session().sources.is_empty() {
        return Err("the session has no audio sources".into());
    }
    if e.waveform_clipboard.is_none() {
        return Err("the waveform clipboard is empty".into());
    }
    Ok(())
}

fn u64_param(p: &Value, key: &str) -> Option<u64> {
    p.get(key).and_then(Value::as_u64)
}

fn f64_param(p: &Value, key: &str) -> Option<f64> {
    p.get(key).and_then(Value::as_f64).filter(|v| v.is_finite())
}

fn bool_param(p: &Value, key: &str) -> Option<bool> {
    p.get(key).and_then(Value::as_bool)
}

fn usize_param(p: &Value, key: &str) -> Option<usize> {
    u64_param(p, key).and_then(|v| usize::try_from(v).ok())
}

fn mask_param(p: &Value) -> Option<Vec<bool>> {
    let arr = p.get("channels")?.as_array()?;
    let flags: Vec<bool> = arr.iter().filter_map(Value::as_bool).collect();
    if flags.is_empty() { None } else { Some(flags) }
}

fn xfade_param(p: &Value) -> usize {
    usize_param(p, "xfade").unwrap_or(DEFAULT_XFADE).min(4800)
}

fn db_to_lin(db: f32) -> f32 {
    if db <= -119.5 { 0.0 } else { 10.0_f32.powf(db.clamp(-120.0, 48.0) * 0.05) }
}

fn resolve_source_id(e: &Engine, cmd_id: &str, p: &Value) -> Result<SourceId> {
    if let Some(id) = u64_param(p, "source") {
        let sid = SourceId(id);
        if e.session().source(sid).is_some() {
            return Ok(sid);
        }
        return Err(EngineError::NotFound(format!("source {id} not found")));
    }
    if let Some(cid) = u64_param(p, "clip")
        && let Some((_, clip)) = e.session().find_clip(ClipId(cid))
        && let Some(sid) = clip.source()
    {
        return Ok(sid);
    }
    Err(bad(cmd_id, "`source` (or audio `clip`) required"))
}

fn read_range(p: &Value, len: usize) -> (usize, usize) {
    let a = usize_param(p, "start").unwrap_or(0).min(len);
    let b = usize_param(p, "end").unwrap_or(len).min(len);
    if a <= b { (a, b) } else { (b, a) }
}

fn source_ref_count(e: &Engine, sid: SourceId) -> usize {
    e.session().tracks.iter().flat_map(|t| t.playlists.iter().flat_map(|pl| pl.clips.iter())).filter(|c| c.source() == Some(sid)).count()
}

/// Prepare the target `SourceId` for an edit. When a length-changing edit is performed on a clip
/// whose source is shared with other clips (and `edit_shared` is not true), clones the source into
/// a unique in-memory copy for that clip so other clips never shift unexpectedly.
fn prepare_edit_target(e: &mut Engine, cmd_id: &str, p: &Value, length_changing: bool) -> Result<(SourceId, Arc<SourceAudio>)> {
    let orig_sid = resolve_source_id(e, cmd_id, p)?;
    let audio = e
        .session()
        .pool
        .get(orig_sid)
        .cloned()
        .ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", orig_sid.0)))?;

    let clip_id = u64_param(p, "clip").map(ClipId);
    let edit_shared = bool_param(p, "edit_shared").unwrap_or(false);
    if length_changing
        && !edit_shared
        && let Some(cid) = clip_id
        && source_ref_count(e, orig_sid) > 1
    {
        let s = e.session_mut();
        let new_sid = SourceId(s.alloc());
        let orig_meta = s.source(orig_sid).cloned();
        let cur_frames = waveform_ops::frame_len(&audio.buffer.channels) as u64;
        let (name, path, sample_rate, channels, frames, time_reference) = match orig_meta {
            Some(m) => (format!("{} (Edit)", m.name), m.path, m.sample_rate, m.channels, m.frames, m.time_reference),
            None => (format!("Edit {}", new_sid.0), String::new(), audio.buffer.sample_rate, audio.buffer.channels.len() as u16, cur_frames, 0),
        };
        s.sources.push(Source { id: new_sid, name, path, sample_rate, channels, frames, format: FileFormat::Wav, time_reference, unsaved: true });
        s.pool.insert(new_sid, Arc::clone(&audio));
        if let Some(clip) = s.tracks.iter_mut().flat_map(|t| t.playlists.iter_mut().flat_map(|pl| pl.clips.iter_mut())).find(|c| c.id == cid)
            && let ClipContent::Audio { source, .. } = &mut clip.content
        {
            *source = new_sid;
        }
        return Ok((new_sid, audio));
    }

    Ok((orig_sid, audio))
}

/// Commit an edited channel buffer back into `session.pool`, mark the source `unsaved`, and adjust
/// referencing clips safely if the file length changed.
fn commit_buffer(e: &mut Engine, sid: SourceId, sample_rate: u32, new_channels: Vec<Vec<f32>>, edit_start: usize, old_len: usize) -> Value {
    let new_len = waveform_ops::frame_len(&new_channels);
    let ch_count = new_channels.len();
    let delta = new_len as i64 - old_len as i64;
    let new_audio = Arc::new(SourceAudio::new(AudioBuffer { sample_rate, channels: new_channels }));
    let s = e.session_mut();
    s.pool.insert(sid, new_audio);
    if let Some(src) = s.sources.iter_mut().find(|x| x.id == sid) {
        src.frames = new_len as u64;
        src.channels = ch_count as u16;
        src.sample_rate = sample_rate;
        src.unsaved = true;
    }
    if delta != 0 {
        let edit_pos = edit_start as i64;
        for track in &mut s.tracks {
            for pl in &mut track.playlists {
                for clip in &mut pl.clips {
                    if let ClipContent::Audio { source, offset } = &mut clip.content
                        && *source == sid
                    {
                        let off = *offset;
                        let clip_end = off.saturating_add(clip.length);
                        if off == 0 && clip.length == old_len as i64 {
                            clip.length = (new_len as i64).max(1);
                        } else if edit_pos <= off {
                            *offset = (off + delta).clamp(0, (new_len as i64).saturating_sub(1).max(0));
                            clip.length = clip.length.min((new_len as i64).saturating_sub(*offset)).max(1);
                        } else if edit_pos < clip_end {
                            clip.length = (clip.length + delta).clamp(1, (new_len as i64).saturating_sub(off).max(1));
                        } else {
                            clip.length = clip.length.min((new_len as i64).saturating_sub(off)).max(1);
                        }
                    }
                }
            }
        }
    }
    json!({
        "source": sid.0,
        "frames": new_len,
        "channels": ch_count,
        "sample_rate": sample_rate,
        "delta": delta,
        "unsaved": true
    })
}

fn copy(e: &mut Engine, p: &Value) -> Result<Value> {
    let sid = resolve_source_id(e, "wave.copy", p)?;
    let audio =
        e.session().pool.get(sid).cloned().ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", sid.0)))?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.copy", "select a non-empty range to copy"));
    }
    let copied = waveform_ops::copy_range(&audio.buffer.channels, a, b);
    let frames = waveform_ops::frame_len(&copied);
    let sr = audio.buffer.sample_rate;
    let ch = copied.len();
    e.waveform_clipboard = Some(AudioBuffer { sample_rate: sr, channels: copied });
    Ok(json!({"source": sid.0, "frames": frames, "channels": ch, "sample_rate": sr}))
}

fn cut(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let orig_sid = resolve_source_id(e, "wave.cut", p)?;
    let orig_audio = e
        .session()
        .pool
        .get(orig_sid)
        .cloned()
        .ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", orig_sid.0)))?;
    let len = waveform_ops::frame_len(&orig_audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.cut", "select a non-empty range to cut"));
    }
    let all_ch = waveform_ops::all_channels_active(mask.as_deref(), orig_audio.buffer.channels.len());
    let (sid, audio) = prepare_edit_target(e, "wave.cut", p, all_ch)?;
    let copied = waveform_ops::copy_range(&audio.buffer.channels, a, b);
    e.waveform_clipboard = Some(AudioBuffer { sample_rate: audio.buffer.sample_rate, channels: copied });
    let next = waveform_ops::delete_range(&audio.buffer.channels, a, b, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn delete(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let orig_sid = resolve_source_id(e, "wave.delete", p)?;
    let orig_audio = e
        .session()
        .pool
        .get(orig_sid)
        .cloned()
        .ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", orig_sid.0)))?;
    let len = waveform_ops::frame_len(&orig_audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.delete", "select a non-empty range to delete"));
    }
    let all_ch = waveform_ops::all_channels_active(mask.as_deref(), orig_audio.buffer.channels.len());
    let (sid, audio) = prepare_edit_target(e, "wave.delete", p, all_ch)?;
    let next = waveform_ops::delete_range(&audio.buffer.channels, a, b, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn crop(e: &mut Engine, p: &Value) -> Result<Value> {
    let (sid, audio) = prepare_edit_target(e, "wave.crop", p, true)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.crop", "select a non-empty range to crop"));
    }
    let next = waveform_ops::crop_range(&audio.buffer.channels, a, b);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, 0, len))
}

fn silence(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.silence", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::silence_range(&audio.buffer.channels, a, b, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn resampled_clipboard(clip: &AudioBuffer, target_sr: u32) -> Vec<Vec<f32>> {
    if clip.sample_rate == target_sr || clip.sample_rate == 0 || target_sr == 0 {
        clip.channels.clone()
    } else {
        offline::resample(&clip.channels, clip.sample_rate, target_sr)
    }
}

fn paste(e: &mut Engine, p: &Value) -> Result<Value> {
    let clip = e.waveform_clipboard.clone().ok_or_else(|| bad("wave.paste", "waveform clipboard is empty"))?;
    let mode = p.get("mode").and_then(Value::as_str).unwrap_or("insert");
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let length_changing = mode != "replace" || p.get("end").is_some();
    let (sid, audio) = prepare_edit_target(e, "wave.paste", p, length_changing)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let clip_ch = resampled_clipboard(&clip, audio.buffer.sample_rate);
    let at = usize_param(p, "at").or_else(|| usize_param(p, "start")).unwrap_or(0).min(len);
    let end = usize_param(p, "end").map(|v| v.min(len)).filter(|&b| b > at);
    let next = match mode {
        "replace" => waveform_ops::paste_replace(&audio.buffer.channels, &clip_ch, at, end, mask.as_deref(), xfade),
        _ => {
            if let Some(b) = end {
                waveform_ops::paste_replace(&audio.buffer.channels, &clip_ch, at, Some(b), mask.as_deref(), xfade)
            } else {
                waveform_ops::paste_insert(&audio.buffer.channels, &clip_ch, at, xfade)
            }
        }
    };
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, at, len))
}

fn paste_mix(e: &mut Engine, p: &Value) -> Result<Value> {
    let clip = e.waveform_clipboard.clone().ok_or_else(|| bad("wave.paste_mix", "waveform clipboard is empty"))?;
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let existing_db = f64_param(p, "existing_db").unwrap_or(0.0) as f32;
    let clip_db = f64_param(p, "clip_db").unwrap_or(0.0) as f32;
    let invert = bool_param(p, "invert").unwrap_or(false);
    let (sid, audio) = prepare_edit_target(e, "wave.paste_mix", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let clip_ch = resampled_clipboard(&clip, audio.buffer.sample_rate);
    let at = usize_param(p, "at").or_else(|| usize_param(p, "start")).unwrap_or(0).min(len);
    let opts = PasteMixOptions { existing_gain: db_to_lin(existing_db), clip_gain: db_to_lin(clip_db), invert_clip: invert, xfade };
    let next = waveform_ops::paste_mix(&audio.buffer.channels, &clip_ch, at, opts, mask.as_deref());
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, at, len))
}

fn gain(e: &mut Engine, p: &Value) -> Result<Value> {
    let db = f64_param(p, "db").ok_or_else(|| bad("wave.gain", "`db` required"))? as f32;
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.gain", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_gain(&audio.buffer.channels, a, b, db, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn normalize(e: &mut Engine, p: &Value) -> Result<Value> {
    let target_db = f64_param(p, "target_db").unwrap_or(-1.0) as f32;
    let per_channel = bool_param(p, "per_channel").unwrap_or(false);
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.normalize", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_normalize(&audio.buffer.channels, a, b, target_db, per_channel, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn fade(e: &mut Engine, p: &Value) -> Result<Value> {
    let fade_in = match p.get("direction").and_then(Value::as_str).unwrap_or("in") {
        "out" => false,
        "in" => true,
        other => return Err(bad("wave.fade", format!("unknown direction `{other}` (expected \"in\" or \"out\")"))),
    };
    let shape = match p.get("shape").and_then(Value::as_str).unwrap_or("linear") {
        "exponential" | "exp" => FadeShape::Exponential,
        "logarithmic" | "log" => FadeShape::Logarithmic,
        "s_curve" | "scurve" => FadeShape::SCurve,
        _ => FadeShape::Linear,
    };
    let mask = mask_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.fade", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_fade(&audio.buffer.channels, a, b, fade_in, shape, mask.as_deref());
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn reverse(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.reverse", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_reverse(&audio.buffer.channels, a, b, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn invert(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.invert", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_invert(&audio.buffer.channels, a, b, mask.as_deref());
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn remove_dc(e: &mut Engine, p: &Value) -> Result<Value> {
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.remove_dc", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::apply_range_remove_dc(&audio.buffer.channels, a, b, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn time_stretch(e: &mut Engine, p: &Value) -> Result<Value> {
    let ratio = f64_param(p, "ratio").ok_or_else(|| bad("wave.time_stretch", "`ratio` required"))?;
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.time_stretch", p, true)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.time_stretch", "select a non-empty range to time-stretch"));
    }
    let next = waveform_ops::stretch_range(&audio.buffer.channels, a, b, ratio, audio.buffer.sample_rate as f32, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn pitch_shift(e: &mut Engine, p: &Value) -> Result<Value> {
    let semitones = f64_param(p, "semitones").ok_or_else(|| bad("wave.pitch_shift", "`semitones` required"))? as f32;
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.pitch_shift", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::pitch_shift_range(&audio.buffer.channels, a, b, semitones, audio.buffer.sample_rate as f32, mask.as_deref(), xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn channel_swap(e: &mut Engine, p: &Value) -> Result<Value> {
    let ch_a = usize_param(p, "ch_a").unwrap_or(0);
    let ch_b = usize_param(p, "ch_b").unwrap_or(1);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.channel_swap", p, false)?;
    if audio.buffer.channels.len() < 2 {
        return Err(bad("wave.channel_swap", "source needs at least 2 channels to swap"));
    }
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::swap_channels(&audio.buffer.channels, ch_a, ch_b, a, b, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn channel_copy(e: &mut Engine, p: &Value) -> Result<Value> {
    let from = usize_param(p, "from").ok_or_else(|| bad("wave.channel_copy", "`from` channel index required"))?;
    let to = usize_param(p, "to").ok_or_else(|| bad("wave.channel_copy", "`to` channel index required"))?;
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.channel_copy", p, false)?;
    if from >= audio.buffer.channels.len() || to >= audio.buffer.channels.len() {
        return Err(bad("wave.channel_copy", "channel index out of bounds"));
    }
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::copy_channel(&audio.buffer.channels, from, to, a, b, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn mix_to_mono(e: &mut Engine, p: &Value) -> Result<Value> {
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.mix_to_mono", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::mix_to_mono(&audio.buffer.channels, a, b, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn channel_delay(e: &mut Engine, p: &Value) -> Result<Value> {
    let channel = usize_param(p, "channel").unwrap_or(0);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.channel_delay", p, false)?;
    if channel >= audio.buffer.channels.len() {
        return Err(bad("wave.channel_delay", "channel index out of bounds"));
    }
    let sr = audio.buffer.sample_rate as f64;
    let offset_samples = if let Some(s) = p.get("samples").and_then(Value::as_i64) {
        s as isize
    } else if let Some(ms) = f64_param(p, "ms") {
        (ms * 0.001 * sr).round() as isize
    } else {
        return Err(bad("wave.channel_delay", "`samples` or `ms` required"));
    };
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::channel_delay(&audio.buffer.channels, channel, offset_samples, a, b, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn mid_side(e: &mut Engine, p: &Value) -> Result<Value> {
    let mid_db = f64_param(p, "mid_db").unwrap_or(0.0) as f32;
    let side_db = f64_param(p, "side_db").unwrap_or(0.0) as f32;
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.mid_side", p, false)?;
    if audio.buffer.channels.len() < 2 {
        return Err(bad("wave.mid_side", "source needs at least 2 channels for Mid/Side"));
    }
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::mid_side_adjust(&audio.buffer.channels, a, b, mid_db, side_db, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn channel_matrix(e: &mut Engine, p: &Value) -> Result<Value> {
    let m = StereoMatrix {
        ll: f64_param(p, "ll").unwrap_or(1.0) as f32,
        lr: f64_param(p, "lr").unwrap_or(0.0) as f32,
        rl: f64_param(p, "rl").unwrap_or(0.0) as f32,
        rr: f64_param(p, "rr").unwrap_or(1.0) as f32,
    };
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.channel_matrix", p, false)?;
    if audio.buffer.channels.len() < 2 {
        return Err(bad("wave.channel_matrix", "source needs at least 2 channels"));
    }
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    let next = waveform_ops::channel_matrix_stereo(&audio.buffer.channels, a, b, m, xfade);
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn apply_plugin(e: &mut Engine, p: &Value) -> Result<Value> {
    let plugin_id = p.get("plugin").and_then(Value::as_str).ok_or_else(|| bad("wave.apply_plugin", "`plugin` required"))?;
    let mut plugin = soundcraft_dsp::create(plugin_id).ok_or_else(|| bad("wave.apply_plugin", format!("unknown built-in plugin `{plugin_id}`")))?;
    let mask = mask_param(p);
    let xfade = xfade_param(p);
    let (sid, audio) = prepare_edit_target(e, "wave.apply_plugin", p, false)?;
    let len = waveform_ops::frame_len(&audio.buffer.channels);
    let (a, b) = read_range(p, len);
    if a == b {
        return Err(bad("wave.apply_plugin", "select a non-empty range"));
    }
    let active: Vec<usize> = (0..audio.buffer.channels.len()).filter(|&ch| waveform_ops::channel_active(mask.as_deref(), ch)).collect();
    if active.is_empty() {
        return Ok(json!({"source": sid.0, "frames": len}));
    }
    let mut seg: Vec<Vec<f32>> = active.iter().map(|&ch| audio.buffer.channels[ch].get(a..b).unwrap_or_default().to_vec()).collect();
    plugin.prepare(audio.buffer.sample_rate as f32, 1024, seg.len().max(1));
    if let Some(obj) = p.get("params").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val) = v.as_f64().filter(|x| x.is_finite()) {
                plugin.set_param(k, val as f32);
            }
        }
    }
    offline::apply_plugin(&mut seg, plugin.as_mut(), audio.buffer.sample_rate as f32);
    let next: Vec<Vec<f32>> = audio
        .buffer
        .channels
        .iter()
        .enumerate()
        .map(|(ch_idx, ch)| match active.iter().position(|&k| k == ch_idx) {
            Some(pos) => {
                let mut blended = ch.clone();
                let seg_ch = &seg[pos];
                let seg_len = (b - a).min(seg_ch.len());
                let xf = xfade.min(seg_len / 2);
                for i in 0..seg_len {
                    let idx = a + i;
                    let orig = ch.get(idx).copied().unwrap_or(0.0);
                    let new_s = seg_ch.get(i).copied().unwrap_or(0.0);
                    let mut w = 1.0_f32;
                    if xf > 0 {
                        if a > 0 && i < xf {
                            w = w.min((i as f32 + 0.5) / xf as f32);
                        }
                        if b < ch.len() && i >= seg_len - xf {
                            w = w.min(((seg_len - 1 - i) as f32 + 0.5) / xf as f32);
                        }
                    }
                    if let Some(slot) = blended.get_mut(idx) {
                        *slot = if w >= 1.0 { new_s } else { orig + (new_s - orig) * w };
                    }
                }
                blended
            }
            None => ch.clone(),
        })
        .collect();
    Ok(commit_buffer(e, sid, audio.buffer.sample_rate, next, a, len))
}

fn next_untitled_wave_name(e: &Engine) -> String {
    let existing: std::collections::HashSet<&str> = e.session().sources.iter().map(|s| s.name.as_str()).collect();
    for i in 1..10_000_usize {
        let candidate = format!("Untitled Wave {i}");
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    "Untitled Wave".into()
}

fn new_wave(e: &mut Engine, p: &Value) -> Result<Value> {
    let channels = usize_param(p, "channels").unwrap_or(1).clamp(1, 8);
    let sr = u64_param(p, "sample_rate").and_then(|v| u32::try_from(v).ok()).filter(|&v| v > 0).unwrap_or_else(|| e.session().sample_rate.hz());
    let duration_secs = f64_param(p, "duration_secs").unwrap_or(0.0).clamp(0.0, 600.0);
    let frames = (duration_secs * f64::from(sr)).round() as usize;
    let name =
        p.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| next_untitled_wave_name(e), str::to_owned);

    let buf = AudioBuffer { sample_rate: sr, channels: vec![vec![0.0_f32; frames]; channels] };
    let audio = Arc::new(SourceAudio::new(buf));
    let s = e.session_mut();
    let sid = SourceId(s.alloc());
    s.sources.push(Source {
        id: sid,
        name: name.clone(),
        path: String::new(),
        sample_rate: sr,
        channels: channels as u16,
        frames: frames as u64,
        format: FileFormat::Wav,
        time_reference: 0,
        unsaved: true,
    });
    s.pool.insert(sid, audio);
    e.message(format!("Created new audio file “{name}”"));
    Ok(json!({
        "source": sid.0,
        "name": name,
        "frames": frames,
        "channels": channels,
        "sample_rate": sr,
        "unsaved": true
    }))
}

fn decode_recording_paths(paths: &[String], target_rate: u32, target_channels: usize) -> Result<Vec<Vec<f32>>> {
    let mut rec_channels: Vec<Vec<f32>> = Vec::new();
    for raw in paths {
        let path = Path::new(raw);
        let bytes = crate::io::read_file(path)?;
        let ext = path.extension().and_then(std::ffi::OsStr::to_str);
        let (_, mut buf) = craft_audio::decode(&bytes, ext).map_err(|err| EngineError::Io(format!("{}: {err}", path.display())))?;
        if buf.sample_rate != target_rate && buf.sample_rate > 0 {
            buf.channels = offline::resample(&buf.channels, buf.sample_rate, target_rate);
            buf.sample_rate = target_rate;
        }
        let n = waveform_ops::frame_len(&buf.channels);
        if n == 0 {
            continue;
        }
        if rec_channels.is_empty() {
            rec_channels = vec![Vec::with_capacity(n); target_channels];
        }
        for (ch_idx, dst_ch) in rec_channels.iter_mut().enumerate() {
            let src_ch = buf.channels.get(ch_idx).or_else(|| buf.channels.first()).map(Vec::as_slice).unwrap_or_default();
            dst_ch.extend_from_slice(src_ch.get(..n).unwrap_or_default());
        }
    }
    Ok(rec_channels)
}

fn commit_recording(e: &mut Engine, p: &Value) -> Result<Value> {
    let paths: Vec<String> = p
        .get("paths")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned).collect())
        .unwrap_or_default();
    if paths.is_empty() {
        return Err(bad("wave.commit_recording", "`paths` (non-empty array of WAV file paths) required"));
    }
    let (sid, audio) = prepare_edit_target(e, "wave.commit_recording", p, true)?;
    let target_rate = audio.buffer.sample_rate.max(1);
    let target_channels = audio.buffer.channels.len().max(1);
    let recorded = decode_recording_paths(&paths, target_rate, target_channels)?;
    let rec_frames = waveform_ops::frame_len(&recorded);
    if rec_frames == 0 {
        return Err(bad("wave.commit_recording", "recorded take contains no audio frames"));
    }

    let old_len = waveform_ops::frame_len(&audio.buffer.channels);
    let at = usize_param(p, "at").unwrap_or(old_len).min(old_len);
    let end = usize_param(p, "end").map(|v| v.min(old_len).max(at));
    let mode = p.get("mode").and_then(Value::as_str).unwrap_or("replace");
    let xfade = xfade_param(p);

    let next = if old_len == 0 {
        recorded
    } else if mode == "insert" {
        waveform_ops::paste_insert(&audio.buffer.channels, &recorded, at, xfade)
    } else {
        waveform_ops::paste_replace(&audio.buffer.channels, &recorded, at, end, None, xfade)
    };
    let mut res = commit_buffer(e, sid, target_rate, next, at, old_len);
    res["recorded_frames"] = json!(rec_frames);
    Ok(res)
}

fn resolve_source_disk_path(e: &Engine, src: &Source) -> Option<PathBuf> {
    if src.path.trim().is_empty() {
        return None;
    }
    let p = PathBuf::from(&src.path);
    if p.is_absolute() { Some(p) } else { e.session().folder.as_ref().map(|f| f.join(p)) }
}

fn encode_wav_float(audio: &SourceAudio) -> Result<Vec<u8>> {
    let opts = EncodeOptions::new(EncodeFormat::Wav).with_bit_depth(BitDepth::Float32);
    craft_audio::encode(&audio.buffer, &opts).map_err(|err| EngineError::Io(err.to_string()))
}

fn save_audio(e: &mut Engine, p: &Value) -> Result<Value> {
    let sid = resolve_source_id(e, "wave.save", p)?;
    let (src, audio) = {
        let s = e.session();
        let src = s.source(sid).cloned().ok_or_else(|| EngineError::NotFound(format!("source {} not found", sid.0)))?;
        let audio = s.pool.get(sid).cloned().ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", sid.0)))?;
        (src, audio)
    };
    let disk_path =
        resolve_source_disk_path(e, &src).ok_or_else(|| bad("wave.save", "this audio source has no path on disk yet; use Save Audio As…"))?;
    let bytes = encode_wav_float(&audio)?;
    crate::io::write_file(&disk_path.to_string_lossy(), &bytes)?;
    let s = e.session_mut();
    if let Some(entry) = s.sources.iter_mut().find(|x| x.id == sid) {
        entry.unsaved = false;
        entry.format = FileFormat::Wav;
    }
    e.message(format!("Saved audio to {}", disk_path.display()));
    Ok(json!({"source": sid.0, "path": disk_path.to_string_lossy()}))
}

fn save_audio_as(e: &mut Engine, p: &Value) -> Result<Value> {
    let sid = resolve_source_id(e, "wave.save_as", p)?;
    let path_str = p.get("path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| bad("wave.save_as", "`path` required"))?;
    let mut disk_path = PathBuf::from(path_str);
    if disk_path.extension().is_none() {
        disk_path.set_extension("wav");
    }
    let audio =
        e.session().pool.get(sid).cloned().ok_or_else(|| EngineError::NotFound(format!("audio buffer for source {} is not loaded", sid.0)))?;
    let bytes = encode_wav_float(&audio)?;
    crate::io::write_file(&disk_path.to_string_lossy(), &bytes)?;

    let stored = match &e.session().folder {
        Some(dir) => {
            disk_path.strip_prefix(dir).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| disk_path.to_string_lossy().into_owned())
        }
        None => disk_path.to_string_lossy().into_owned(),
    };
    let stem = disk_path.file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or("Audio").to_string();
    let as_copy = bool_param(p, "as_copy").unwrap_or(false);
    let clip_id = u64_param(p, "clip").map(ClipId);

    let out_sid = if as_copy {
        let s = e.session_mut();
        let new_sid = SourceId(s.alloc());
        let frames = waveform_ops::frame_len(&audio.buffer.channels) as u64;
        s.sources.push(Source {
            id: new_sid,
            name: stem,
            path: stored,
            sample_rate: audio.buffer.sample_rate,
            channels: audio.buffer.channels.len() as u16,
            frames,
            format: FileFormat::Wav,
            time_reference: 0,
            unsaved: false,
        });
        s.pool.insert(new_sid, audio);
        if let Some(cid) = clip_id
            && let Some(clip) = s.tracks.iter_mut().flat_map(|t| t.playlists.iter_mut().flat_map(|pl| pl.clips.iter_mut())).find(|c| c.id == cid)
            && let ClipContent::Audio { source, .. } = &mut clip.content
        {
            *source = new_sid;
        }
        new_sid
    } else {
        let s = e.session_mut();
        if let Some(entry) = s.sources.iter_mut().find(|x| x.id == sid) {
            entry.path = stored;
            entry.name = stem;
            entry.unsaved = false;
            entry.format = FileFormat::Wav;
        }
        sid
    };

    e.message(format!("Saved audio as {}", disk_path.display()));
    Ok(json!({"source": out_sid.0, "path": disk_path.to_string_lossy()}))
}

fn revert_audio(e: &mut Engine, p: &Value) -> Result<Value> {
    let sid = resolve_source_id(e, "wave.revert", p)?;
    let src = e.session().source(sid).cloned().ok_or_else(|| EngineError::NotFound(format!("source {} not found", sid.0)))?;
    let disk_path = resolve_source_disk_path(e, &src).ok_or_else(|| bad("wave.revert", "this source has no saved file on disk to revert to"))?;
    let bytes = crate::io::read_file(&disk_path)?;
    let ext = Path::new(&disk_path).extension().and_then(std::ffi::OsStr::to_str);
    let (_, mut buf) = craft_audio::decode(&bytes, ext).map_err(|err| EngineError::Io(err.to_string()))?;
    let session_sr = e.session().sample_rate.hz();
    if buf.sample_rate != session_sr && buf.sample_rate > 0 {
        let resampled = offline::resample(&buf.channels, buf.sample_rate, session_sr);
        buf = AudioBuffer { sample_rate: session_sr, channels: resampled };
    }
    let old_len = e.session().pool.get(sid).map_or(0, |a| waveform_ops::frame_len(&a.buffer.channels));
    let new_len = waveform_ops::frame_len(&buf.channels);
    let ch = buf.channels.len();
    let sr = buf.sample_rate;
    let res = commit_buffer(e, sid, sr, buf.channels, 0, old_len);
    if let Some(entry) = e.session_mut().sources.iter_mut().find(|x| x.id == sid) {
        entry.unsaved = false;
    }
    e.message(format!("Reverted audio from {}", disk_path.display()));
    Ok(json!({
        "source": sid.0,
        "frames": new_len,
        "channels": ch,
        "sample_rate": sr,
        "unsaved": false,
        "delta": res["delta"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_model::{ChannelFormat, Clip, TrackKind};

    fn engine_with_stereo_source() -> (Engine, SourceId, ClipId) {
        let mut e = Engine::default();
        let s = e.session_mut();
        let sr = s.sample_rate.hz();
        let sid = SourceId(s.alloc());
        let l: Vec<f32> = (0..4800).map(|i| (i as f32 / 4800.0) * 0.5).collect();
        let r: Vec<f32> = vec![-0.25; 4800];
        let buf = AudioBuffer { sample_rate: sr, channels: vec![l, r] };
        s.sources.push(Source {
            id: sid,
            name: "Take 1".into(),
            path: String::new(),
            sample_rate: sr,
            channels: 2,
            frames: 4800,
            format: FileFormat::Wav,
            time_reference: 0,
            unsaved: false,
        });
        s.pool.insert(sid, Arc::new(SourceAudio::new(buf)));
        let tid = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, Some("Voice"));
        let cid = ClipId(s.alloc());
        crate::edit::place_clip(s, tid, Clip::audio(cid, "Take 1", sid, 0, 0, 4800));
        (e, sid, cid)
    }

    fn source_frames(e: &Engine, sid: SourceId) -> usize {
        waveform_ops::frame_len(&e.session().pool.get(sid).unwrap().buffer.channels)
    }

    #[test]
    fn copy_cut_paste_mix_and_undo_work_in_memory() {
        let (mut e, sid, cid) = engine_with_stereo_source();
        e.execute("wave.copy", &json!({"source": sid.0, "start": 0, "end": 1000})).unwrap();
        assert!(e.waveform_clipboard.is_some());

        e.execute("wave.cut", &json!({"source": sid.0, "clip": cid.0, "start": 1000, "end": 2000, "xfade": 0})).unwrap();
        assert_eq!(source_frames(&e, sid), 3800);
        assert!(e.session().source(sid).unwrap().unsaved);

        e.execute("wave.paste_mix", &json!({"source": sid.0, "at": 0, "clip_db": 0.0, "existing_db": 0.0, "xfade": 0})).unwrap();
        assert_eq!(source_frames(&e, sid), 3800);

        // Undo restores the pre-paste-mix then pre-cut state cleanly.
        e.undo();
        e.undo();
        assert_eq!(source_frames(&e, sid), 4800);
        assert!(!e.session().source(sid).unwrap().unsaved);
    }

    #[test]
    fn shared_source_length_edit_clones_only_edited_clip() {
        let (mut e, sid, cid1) = engine_with_stereo_source();
        let cid2 = {
            let s = e.session_mut();
            let tid = s.tracks[0].id;
            let cid2 = ClipId(s.alloc());
            crate::edit::place_clip(s, tid, Clip::audio(cid2, "Take 1 Copy", sid, 0, 5000, 4800));
            cid2
        };
        let res = e.execute("wave.delete", &json!({"source": sid.0, "clip": cid1.0, "start": 0, "end": 1000, "xfade": 0})).unwrap();
        let edited_sid = SourceId(res["source"].as_u64().unwrap());
        assert_ne!(edited_sid, sid, "editing length of a shared clip forks a unique source");
        assert_eq!(source_frames(&e, sid), 4800, "other clip's source stays untouched");
        assert_eq!(source_frames(&e, edited_sid), 3800);
        let (_, c1) = e.session().find_clip(cid1).unwrap();
        let (_, c2) = e.session().find_clip(cid2).unwrap();
        assert_eq!(c1.source(), Some(edited_sid));
        assert_eq!(c2.source(), Some(sid));
    }

    #[test]
    fn channel_swap_delay_and_save_as_revert_roundtrip() {
        let (mut e, sid, _) = engine_with_stereo_source();
        let dir = std::env::temp_dir().join(format!("soundcraft_wave_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("edited.wav");
        e.execute("wave.channel_swap", &json!({"source": sid.0, "xfade": 0})).unwrap();
        e.execute("wave.save_as", &json!({"source": sid.0, "path": wav.to_string_lossy()})).unwrap();
        assert!(wav.exists());
        assert!(!e.session().source(sid).unwrap().unsaved);

        // Mutate in memory, then revert back to saved disk copy.
        e.execute("wave.silence", &json!({"source": sid.0, "start": 0, "end": 4800, "xfade": 0})).unwrap();
        assert!(e.session().source(sid).unwrap().unsaved);
        e.execute("wave.revert", &json!({"source": sid.0})).unwrap();
        assert!(!e.session().source(sid).unwrap().unsaved);
        let l0 = e.session().pool.get(sid).unwrap().buffer.channels[0][0];
        assert!((l0 - (-0.25)).abs() < 1e-4, "reverted audio matches saved swapped WAV");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_wave_and_commit_recording_work_without_tracks() {
        let mut e = Engine::default();
        assert!(e.session().tracks.is_empty());

        let created = e.execute("wave.new", &json!({"channels": 2})).unwrap();
        let sid = SourceId(created["source"].as_u64().unwrap());
        assert!(e.session().tracks.is_empty(), "wave.new must not create tracks");
        assert_eq!(source_frames(&e, sid), 0);
        assert!(e.session().source(sid).unwrap().unsaved);

        // Write a mono take WAV at 48 kHz and commit it into the stereo wave: it should duplicate to both channels.
        let dir = std::env::temp_dir().join(format!("soundcraft_wave_rec_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let take_path = dir.join("take.wav");
        let opts = EncodeOptions::new(EncodeFormat::Wav).with_bit_depth(BitDepth::Float32);
        let take_buf = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.4_f32; 1200]] };
        std::fs::write(&take_path, craft_audio::encode(&take_buf, &opts).unwrap()).unwrap();

        let res = e.execute("wave.commit_recording", &json!({"source": sid.0, "paths": [take_path.to_string_lossy()], "at": 0, "xfade": 0})).unwrap();
        assert_eq!(res["recorded_frames"].as_u64(), Some(1200));
        assert_eq!(source_frames(&e, sid), 1200);
        let audio = e.session().pool.get(sid).unwrap();
        assert_eq!(audio.buffer.channels.len(), 2);
        assert!((audio.buffer.channels[0][100] - 0.4).abs() < 1e-4);
        assert!((audio.buffer.channels[1][100] - 0.4).abs() < 1e-4);

        // Punch-replace [200..600) with a second 100-frame take.
        let take2_path = dir.join("take2.wav");
        let take2_buf = AudioBuffer { sample_rate: 48_000, channels: vec![vec![-0.2_f32; 100]] };
        std::fs::write(&take2_path, craft_audio::encode(&take2_buf, &opts).unwrap()).unwrap();
        e.execute("wave.commit_recording", &json!({"source": sid.0, "paths": [take2_path.to_string_lossy()], "at": 200, "end": 600, "xfade": 0}))
            .unwrap();
        assert_eq!(source_frames(&e, sid), 900);
        assert!((e.session().pool.get(sid).unwrap().buffer.channels[0][250] - (-0.2)).abs() < 1e-4);

        // Undo reverts the punch-replace back to 1200 frames.
        e.undo();
        assert_eq!(source_frames(&e, sid), 1200);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
