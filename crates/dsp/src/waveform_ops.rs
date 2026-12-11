//! Destructive sample-buffer editing and per-channel stereo operations for the Waveform Editor.
//!
//! All functions operate on planar `f32` audio (`channels[ch][frame]`), never panic on empty or
//! out-of-range inputs, and support optional per-channel edit masks and boundary crossfades to
//! prevent edit clicks.

use crate::offline::{self, FadeShape};

fn db_to_lin(db: f32) -> f32 {
    10.0_f32.powf(db * 0.05)
}

/// Default anti-click boundary crossfade length (~2.7 ms at 48 kHz).
pub const DEFAULT_XFADE: usize = 128;

/// Length in frames of a planar buffer (shortest channel, or 0 if empty).
pub fn frame_len(buf: &[Vec<f32>]) -> usize {
    buf.iter().map(Vec::len).min().unwrap_or(0)
}

/// Whether channel `ch` is enabled by `mask` (`None` enables every channel).
pub fn channel_active(mask: Option<&[bool]>, ch: usize) -> bool {
    mask.is_none_or(|m| m.get(ch).copied().unwrap_or(false))
}

/// Whether every channel in `0..channels` is enabled by `mask`.
pub fn all_channels_active(mask: Option<&[bool]>, channels: usize) -> bool {
    (0..channels).all(|ch| channel_active(mask, ch))
}

/// Clamp `[start, end)` into `0..len` with `start <= end`.
fn clamp_range(len: usize, start: usize, end: usize) -> (usize, usize) {
    let a = start.min(len);
    let b = end.min(len).max(a);
    (a, b)
}

/// Sanitize a sample to avoid NaN/Inf entering an edited waveform.
fn clean(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// Blend an edited segment `edited` (representing `src[start..end]`) back into `src` with a short
/// crossfade at the inner edges so there is no discontinuity at `start` or `end`.
fn blend_in_place(src: &[f32], edited: &[f32], start: usize, end: usize, xfade: usize) -> Vec<f32> {
    let mut out = src.to_vec();
    let seg_len = end.saturating_sub(start).min(edited.len()).min(out.len().saturating_sub(start));
    if seg_len == 0 {
        return out;
    }
    let xf = xfade.min(seg_len / 2);
    for i in 0..seg_len {
        let idx = start + i;
        let orig = src.get(idx).copied().unwrap_or(0.0);
        let new_s = clean(edited.get(i).copied().unwrap_or(0.0));
        let mut w = 1.0_f32;
        if xf > 0 {
            if start > 0 && i < xf {
                w = w.min((i as f32 + 0.5) / xf as f32);
            }
            if end < src.len() && i >= seg_len - xf {
                let from_end = seg_len - 1 - i;
                w = w.min((from_end as f32 + 0.5) / xf as f32);
            }
        }
        if let Some(slot) = out.get_mut(idx) {
            *slot = if w >= 1.0 { new_s } else { orig + (new_s - orig) * w };
        }
    }
    out
}

/// Splice `left` and `right` together, applying a short smoothing crossfade around the join.
fn splice_two(left: &[f32], right: &[f32], xfade: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    out.extend_from_slice(left);
    out.extend_from_slice(right);
    smooth_join(&mut out, left.len(), xfade);
    out
}

/// Smooth a discontinuity at `join` by tapering a few samples on either side toward their midpoint.
fn smooth_join(buf: &mut [f32], join: usize, xfade: usize) {
    if xfade == 0 || join == 0 || join >= buf.len() {
        return;
    }
    let left_val = buf.get(join - 1).copied().unwrap_or(0.0);
    let right_val = buf.get(join).copied().unwrap_or(0.0);
    let diff = right_val - left_val;
    if diff.abs() < 1e-6 {
        return;
    }
    let half = xfade.min(join).min(buf.len() - join);
    if half == 0 {
        return;
    }
    for i in 0..half {
        let t = (i + 1) as f32 / (half + 1) as f32;
        let fade = 0.5 * t;
        if let Some(s) = buf.get_mut(join - half + i) {
            *s += diff * fade;
        }
        if let Some(s) = buf.get_mut(join + half - 1 - i) {
            *s -= diff * fade;
        }
    }
}

/// Copy frames `[start..end)` from every channel.
pub fn copy_range(src: &[Vec<f32>], start: usize, end: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    src.iter().map(|ch| ch.get(a..b).unwrap_or_default().to_vec()).collect()
}

/// Delete frames `[start..end)`.
///
/// When all channels are active, removes the range and shortens the buffer with a boundary smooth.
/// When only a subset of channels is active, silences the range on those channels so multi-channel
/// audio stays length-aligned.
pub fn delete_range(src: &[Vec<f32>], start: usize, end: usize, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    if !all_channels_active(mask, src.len()) {
        return silence_range(src, a, b, mask, xfade);
    }
    src.iter()
        .map(|ch| {
            let left = ch.get(..a).unwrap_or_default();
            let right = ch.get(b..).unwrap_or_default();
            splice_two(left, right, xfade)
        })
        .collect()
}

/// Crop the buffer to keep only frames `[start..end)`.
pub fn crop_range(src: &[Vec<f32>], start: usize, end: usize) -> Vec<Vec<f32>> {
    copy_range(src, start, end)
}

/// Silence frames `[start..end)` on active channels with short edge crossfades.
pub fn silence_range(src: &[Vec<f32>], start: usize, end: usize, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let zeros = vec![0.0_f32; b - a];
    src.iter().enumerate().map(|(idx, ch)| if channel_active(mask, idx) { blend_in_place(ch, &zeros, a, b, xfade) } else { ch.clone() }).collect()
}

/// Map a clipboard channel to destination channel `ch` (mono clipboard feeds every channel).
fn clip_channel(clip: &[Vec<f32>], ch: usize) -> &[f32] {
    if clip.is_empty() {
        return &[];
    }
    clip.get(ch).or_else(|| clip.first()).map(Vec::as_slice).unwrap_or_default()
}

/// Insert `clip` at frame `at`, extending the buffer length by `frame_len(clip)`.
pub fn paste_insert(dst: &[Vec<f32>], clip: &[Vec<f32>], at: usize, xfade: usize) -> Vec<Vec<f32>> {
    let clip_len = frame_len(clip);
    if clip_len == 0 || dst.is_empty() {
        return dst.to_vec();
    }
    let len = frame_len(dst);
    let pos = at.min(len);
    dst.iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            let left = ch.get(..pos).unwrap_or_default();
            let mid = clip_channel(clip, ch_idx).get(..clip_len).unwrap_or_default();
            let right = ch.get(pos..).unwrap_or_default();
            let mut out = Vec::with_capacity(left.len() + mid.len() + right.len());
            out.extend_from_slice(left);
            out.extend_from_slice(mid);
            out.extend_from_slice(right);
            smooth_join(&mut out, left.len(), xfade);
            smooth_join(&mut out, left.len() + mid.len(), xfade);
            out
        })
        .collect()
}

/// Replace frames starting at `start` (or `[start..end)` if `end` is provided) with `clip`.
///
/// When `end` is `Some(e)` and all channels are active, `[start..e)` is replaced by `clip` (which
/// may shorten or lengthen the buffer). When only a subset of channels is active, overwrites up to
/// `clip_len` frames on active channels in place so all channels keep equal length.
pub fn paste_replace(dst: &[Vec<f32>], clip: &[Vec<f32>], start: usize, end: Option<usize>, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let clip_len = frame_len(clip);
    if clip_len == 0 || dst.is_empty() {
        return dst.to_vec();
    }
    let len = frame_len(dst);
    let a = start.min(len);
    if let Some(end_pos) = end
        && all_channels_active(mask, dst.len())
    {
        let b = end_pos.min(len).max(a);
        return dst
            .iter()
            .enumerate()
            .map(|(ch_idx, ch)| {
                let left = ch.get(..a).unwrap_or_default();
                let mid = clip_channel(clip, ch_idx).get(..clip_len).unwrap_or_default();
                let right = ch.get(b..).unwrap_or_default();
                let mut out = Vec::with_capacity(left.len() + mid.len() + right.len());
                out.extend_from_slice(left);
                out.extend_from_slice(mid);
                out.extend_from_slice(right);
                smooth_join(&mut out, left.len(), xfade);
                smooth_join(&mut out, left.len() + mid.len(), xfade);
                out
            })
            .collect();
    }
    let new_len = len.max(a.saturating_add(clip_len));
    dst.iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            let mut extended = ch.clone();
            if extended.len() < new_len {
                extended.resize(new_len, 0.0);
            }
            if !channel_active(mask, ch_idx) {
                return extended;
            }
            let mid = clip_channel(clip, ch_idx).get(..clip_len).unwrap_or_default();
            blend_in_place(&extended, mid, a, a + clip_len, xfade)
        })
        .collect()
}

/// Mixing options for [`paste_mix`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PasteMixOptions {
    pub existing_gain: f32,
    pub clip_gain: f32,
    pub invert_clip: bool,
    pub xfade: usize,
}

impl Default for PasteMixOptions {
    fn default() -> Self {
        Self { existing_gain: 1.0, clip_gain: 1.0, invert_clip: false, xfade: DEFAULT_XFADE }
    }
}

/// Mix (blend) `clip` into `dst` starting at frame `at` on active channels.
///
/// Extends `dst` with silence if `at + frame_len(clip) > frame_len(dst)`.
pub fn paste_mix(dst: &[Vec<f32>], clip: &[Vec<f32>], at: usize, opts: PasteMixOptions, mask: Option<&[bool]>) -> Vec<Vec<f32>> {
    let clip_len = frame_len(clip);
    if clip_len == 0 || dst.is_empty() {
        return dst.to_vec();
    }
    let len = frame_len(dst);
    let a = at.min(len);
    let new_len = len.max(a.saturating_add(clip_len));
    let eg = if opts.existing_gain.is_finite() { opts.existing_gain } else { 1.0 };
    let cg = if opts.clip_gain.is_finite() { opts.clip_gain } else { 1.0 } * if opts.invert_clip { -1.0 } else { 1.0 };
    dst.iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            let mut extended = ch.clone();
            if extended.len() < new_len {
                extended.resize(new_len, 0.0);
            }
            if !channel_active(mask, ch_idx) {
                return extended;
            }
            let c_slice = clip_channel(clip, ch_idx);
            let mixed: Vec<f32> = (0..clip_len)
                .map(|i| {
                    let orig = extended.get(a + i).copied().unwrap_or(0.0);
                    let add = c_slice.get(i).copied().unwrap_or(0.0);
                    clean(orig * eg + add * cg)
                })
                .collect();
            blend_in_place(&extended, &mixed, a, a + clip_len, opts.xfade)
        })
        .collect()
}

/// Apply dB gain to `[start..end)` on active channels.
pub fn apply_range_gain(src: &[Vec<f32>], start: usize, end: usize, db: f32, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b || !db.is_finite() {
        return src.to_vec();
    }
    let g = db_to_lin(db.clamp(-120.0, 48.0));
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            if !channel_active(mask, idx) {
                return ch.clone();
            }
            let edited: Vec<f32> = ch.get(a..b).unwrap_or_default().iter().map(|&x| clean(x * g)).collect();
            blend_in_place(ch, &edited, a, b, xfade)
        })
        .collect()
}

/// Peak-normalize `[start..end)` on active channels (`per_channel = false` links active channels).
pub fn apply_range_normalize(
    src: &[Vec<f32>],
    start: usize,
    end: usize,
    target_db: f32,
    per_channel: bool,
    mask: Option<&[bool]>,
    xfade: usize,
) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b || !target_db.is_finite() {
        return src.to_vec();
    }
    let mut active_segs: Vec<(usize, Vec<f32>)> = src
        .iter()
        .enumerate()
        .filter(|(idx, _)| channel_active(mask, *idx))
        .map(|(idx, ch)| (idx, ch.get(a..b).unwrap_or_default().to_vec()))
        .collect();
    if active_segs.is_empty() {
        return src.to_vec();
    }
    let mut buffers: Vec<Vec<f32>> = active_segs.iter().map(|(_, s)| s.clone()).collect();
    offline::normalize(&mut buffers, target_db.clamp(-60.0, 0.0), per_channel);
    for ((_, seg), processed) in active_segs.iter_mut().zip(buffers) {
        *seg = processed;
    }
    src.iter()
        .enumerate()
        .map(|(idx, ch)| match active_segs.iter().find(|(i, _)| *i == idx) {
            Some((_, seg)) => blend_in_place(ch, seg, a, b, xfade),
            None => ch.clone(),
        })
        .collect()
}

/// Apply a destructive fade-in or fade-out across `[start..end)` on active channels.
pub fn apply_range_fade(src: &[Vec<f32>], start: usize, end: usize, fade_in: bool, shape: FadeShape, mask: Option<&[bool]>) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    let n = b - a;
    if n == 0 {
        return src.to_vec();
    }
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            if !channel_active(mask, idx) {
                return ch.clone();
            }
            let mut out = ch.clone();
            for i in 0..n {
                let t = if n <= 1 {
                    if fade_in { 1.0 } else { 0.0 }
                } else if fade_in {
                    i as f32 / (n - 1) as f32
                } else {
                    1.0 - (i as f32 / (n - 1) as f32)
                };
                if let Some(s) = out.get_mut(a + i) {
                    *s = clean(*s * shape.gain(t));
                }
            }
            out
        })
        .collect()
}

/// Reverse `[start..end)` on active channels.
pub fn apply_range_reverse(src: &[Vec<f32>], start: usize, end: usize, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if b.saturating_sub(a) < 2 {
        return src.to_vec();
    }
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            if !channel_active(mask, idx) {
                return ch.clone();
            }
            let mut seg = ch.get(a..b).unwrap_or_default().to_vec();
            seg.reverse();
            blend_in_place(ch, &seg, a, b, xfade)
        })
        .collect()
}

/// Invert polarity (`-x`) on `[start..end)` for active channels.
pub fn apply_range_invert(src: &[Vec<f32>], start: usize, end: usize, mask: Option<&[bool]>) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            if !channel_active(mask, idx) {
                return ch.clone();
            }
            let mut out = ch.clone();
            if let Some(slice) = out.get_mut(a..b) {
                for s in slice {
                    *s = -*s;
                }
            }
            out
        })
        .collect()
}

/// Remove DC offset across `[start..end)` on active channels.
pub fn apply_range_remove_dc(src: &[Vec<f32>], start: usize, end: usize, mask: Option<&[bool]>, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            if !channel_active(mask, idx) {
                return ch.clone();
            }
            let mut seg = vec![ch.get(a..b).unwrap_or_default().to_vec()];
            offline::remove_dc(&mut seg);
            blend_in_place(ch, seg.first().map(Vec::as_slice).unwrap_or_default(), a, b, xfade)
        })
        .collect()
}

/// Time-stretch frames `[start..end)` by `ratio` (e.g. `1.5` = 50% longer, `0.5` = half as long)
/// and splice the stretched region cleanly back into the buffer.
pub fn stretch_range(src: &[Vec<f32>], start: usize, end: usize, ratio: f64, sample_rate: f32, xfade: usize) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b || !ratio.is_finite() || (ratio - 1.0).abs() < 1e-4 {
        return src.to_vec();
    }
    let ratio = ratio.clamp(0.25, 4.0);
    let seg: Vec<Vec<f32>> = src.iter().map(|ch| ch.get(a..b).unwrap_or_default().to_vec()).collect();
    let stretched = offline::time_stretch(&seg, ratio, sample_rate);
    src.iter()
        .enumerate()
        .map(|(idx, ch)| {
            let left = ch.get(..a).unwrap_or_default();
            let mid = stretched.get(idx).map(Vec::as_slice).unwrap_or_default();
            let right = ch.get(b..).unwrap_or_default();
            let mut out = Vec::with_capacity(left.len() + mid.len() + right.len());
            out.extend_from_slice(left);
            out.extend_from_slice(mid);
            out.extend_from_slice(right);
            smooth_join(&mut out, left.len(), xfade);
            smooth_join(&mut out, left.len() + mid.len(), xfade);
            out
        })
        .collect()
}

/// Pitch-shift `[start..end)` by `semitones` (preserving length) on active channels.
pub fn pitch_shift_range(
    src: &[Vec<f32>],
    start: usize,
    end: usize,
    semitones: f32,
    sample_rate: f32,
    mask: Option<&[bool]>,
    xfade: usize,
) -> Vec<Vec<f32>> {
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b || !semitones.is_finite() || semitones.abs() < 1e-4 {
        return src.to_vec();
    }
    let active: Vec<usize> = (0..src.len()).filter(|&i| channel_active(mask, i)).collect();
    if active.is_empty() {
        return src.to_vec();
    }
    let seg: Vec<Vec<f32>> = active.iter().map(|&i| src.get(i).and_then(|c| c.get(a..b)).unwrap_or_default().to_vec()).collect();
    let shifted = offline::pitch_shift(&seg, semitones.clamp(-24.0, 24.0), sample_rate);
    src.iter()
        .enumerate()
        .map(|(idx, ch)| match active.iter().position(|&a_idx| a_idx == idx) {
            Some(pos) => {
                let mut rep = shifted.get(pos).cloned().unwrap_or_default();
                rep.resize(b - a, 0.0);
                blend_in_place(ch, &rep, a, b, xfade)
            }
            None => ch.clone(),
        })
        .collect()
}

/// Swap two channels (`ch_a` and `ch_b`) across `[start..end)`.
pub fn swap_channels(src: &[Vec<f32>], ch_a: usize, ch_b: usize, start: usize, end: usize, xfade: usize) -> Vec<Vec<f32>> {
    if ch_a == ch_b || ch_a >= src.len() || ch_b >= src.len() {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let seg_a = src[ch_a].get(a..b).unwrap_or_default();
    let seg_b = src[ch_b].get(a..b).unwrap_or_default();
    let mut out = src.to_vec();
    out[ch_a] = blend_in_place(&src[ch_a], seg_b, a, b, xfade);
    out[ch_b] = blend_in_place(&src[ch_b], seg_a, a, b, xfade);
    out
}

/// Copy audio from `from_ch` into `to_ch` across `[start..end)`.
pub fn copy_channel(src: &[Vec<f32>], from_ch: usize, to_ch: usize, start: usize, end: usize, xfade: usize) -> Vec<Vec<f32>> {
    if from_ch == to_ch || from_ch >= src.len() || to_ch >= src.len() {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let seg = src[from_ch].get(a..b).unwrap_or_default();
    let mut out = src.to_vec();
    out[to_ch] = blend_in_place(&src[to_ch], seg, a, b, xfade);
    out
}

/// Mix all channels equally into a mono sum written back to every channel across `[start..end)`.
pub fn mix_to_mono(src: &[Vec<f32>], start: usize, end: usize, xfade: usize) -> Vec<Vec<f32>> {
    if src.len() < 2 {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let inv = 1.0 / src.len() as f32;
    let mono: Vec<f32> = (a..b)
        .map(|i| {
            let sum: f32 = src.iter().map(|ch| ch.get(i).copied().unwrap_or(0.0)).sum();
            clean(sum * inv)
        })
        .collect();
    src.iter().map(|ch| blend_in_place(ch, &mono, a, b, xfade)).collect()
}

/// Shift `channel` by `offset_samples` (positive = delay later, negative = advance earlier) inside
/// `[start..end)`. Useful for phase-aligning stereo recordings or creating Haas stereo widening.
pub fn channel_delay(src: &[Vec<f32>], channel: usize, offset_samples: isize, start: usize, end: usize, xfade: usize) -> Vec<Vec<f32>> {
    if channel >= src.len() || offset_samples == 0 {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let ch = &src[channel];
    let shifted: Vec<f32> = (a..b)
        .map(|i| {
            let src_i = (i as isize).saturating_sub(offset_samples);
            if src_i >= 0 && (src_i as usize) < ch.len() { ch.get(src_i as usize).copied().unwrap_or(0.0) } else { 0.0 }
        })
        .collect();
    let mut out = src.to_vec();
    out[channel] = blend_in_place(ch, &shifted, a, b, xfade);
    out
}

/// Adjust Mid and Side gains (in dB) on channels 0 and 1 across `[start..end)`.
pub fn mid_side_adjust(src: &[Vec<f32>], start: usize, end: usize, mid_db: f32, side_db: f32, xfade: usize) -> Vec<Vec<f32>> {
    if src.len() < 2 || !mid_db.is_finite() || !side_db.is_finite() {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let mg = if mid_db <= -119.5 { 0.0 } else { db_to_lin(mid_db.clamp(-120.0, 24.0)) };
    let sg = if side_db <= -119.5 { 0.0 } else { db_to_lin(side_db.clamp(-120.0, 24.0)) };
    let n = b - a;
    let mut new_l = Vec::with_capacity(n);
    let mut new_r = Vec::with_capacity(n);
    for i in a..b {
        let l = src[0].get(i).copied().unwrap_or(0.0);
        let r = src[1].get(i).copied().unwrap_or(0.0);
        let m = 0.5 * (l + r) * mg;
        let s = 0.5 * (l - r) * sg;
        new_l.push(clean(m + s));
        new_r.push(clean(m - s));
    }
    let mut out = src.to_vec();
    out[0] = blend_in_place(&src[0], &new_l, a, b, xfade);
    out[1] = blend_in_place(&src[1], &new_r, a, b, xfade);
    out
}

/// Coefficients for a 2×2 stereo channel matrix (`L' = ll*L + lr*R`, `R' = rl*L + rr*R`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StereoMatrix {
    pub ll: f32,
    pub lr: f32,
    pub rl: f32,
    pub rr: f32,
}

/// Apply a 2×2 stereo mixing matrix to channels 0 and 1 across `[start..end)`.
pub fn channel_matrix_stereo(src: &[Vec<f32>], start: usize, end: usize, m: StereoMatrix, xfade: usize) -> Vec<Vec<f32>> {
    if src.len() < 2 || !m.ll.is_finite() || !m.lr.is_finite() || !m.rl.is_finite() || !m.rr.is_finite() {
        return src.to_vec();
    }
    let len = frame_len(src);
    let (a, b) = clamp_range(len, start, end);
    if a == b {
        return src.to_vec();
    }
    let n = b - a;
    let mut new_l = Vec::with_capacity(n);
    let mut new_r = Vec::with_capacity(n);
    for i in a..b {
        let l = src[0].get(i).copied().unwrap_or(0.0);
        let r = src[1].get(i).copied().unwrap_or(0.0);
        new_l.push(clean(m.ll * l + m.lr * r));
        new_r.push(clean(m.rl * l + m.rr * r));
    }
    let mut out = src.to_vec();
    out[0] = blend_in_place(&src[0], &new_l, a, b, xfade);
    out[1] = blend_in_place(&src[1], &new_r, a, b, xfade);
    out
}

/// Find the frame nearest to `pos` (within `max_radius`) where the summed active-channel signal
/// crosses zero. Returns `pos` clamped to `0..=len` if no crossing exists in range.
pub fn nearest_zero_crossing(src: &[Vec<f32>], pos: usize, max_radius: usize, mask: Option<&[bool]>) -> usize {
    let len = frame_len(src);
    if len < 2 {
        return pos.min(len);
    }
    let center = pos.min(len - 1);
    let sample_at =
        |i: usize| -> f32 { src.iter().enumerate().filter(|(ch, _)| channel_active(mask, *ch)).map(|(_, c)| c.get(i).copied().unwrap_or(0.0)).sum() };
    let is_crossing = |i: usize| -> bool {
        if i == 0 || i >= len {
            return false;
        }
        let a = sample_at(i - 1);
        let b = sample_at(i);
        (a <= 0.0 && b >= 0.0) || (a >= 0.0 && b <= 0.0)
    };
    for dist in 0..=max_radius {
        if let Some(left) = center.checked_sub(dist)
            && is_crossing(left)
        {
            return left;
        }
        let right = center.saturating_add(dist);
        if dist > 0 && right < len && is_crossing(right) {
            return right;
        }
    }
    pos.min(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(l: Vec<f32>, r: Vec<f32>) -> Vec<Vec<f32>> {
        vec![l, r]
    }

    #[test]
    fn copy_delete_and_crop_preserve_expected_ranges() {
        let s = stereo((0..10).map(|i| i as f32).collect(), (0..10).map(|i| -(i as f32)).collect());
        let copied = copy_range(&s, 2, 6);
        assert_eq!(copied[0], vec![2.0, 3.0, 4.0, 5.0]);
        assert_eq!(copied[1], vec![-2.0, -3.0, -4.0, -5.0]);

        let deleted = delete_range(&s, 2, 6, None, 0);
        assert_eq!(deleted[0], vec![0.0, 1.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(deleted[1], vec![0.0, -1.0, -6.0, -7.0, -8.0, -9.0]);

        let cropped = crop_range(&s, 3, 7);
        assert_eq!(cropped[0], vec![3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn single_channel_delete_silences_active_channel_without_desyncing_lengths() {
        let s = stereo(vec![1.0; 10], vec![0.5; 10]);
        let out = delete_range(&s, 2, 6, Some(&[true, false]), 0);
        assert_eq!(out[0].len(), 10);
        assert_eq!(out[1].len(), 10);
        assert_eq!(&out[0][2..6], &[0.0, 0.0, 0.0, 0.0]);
        assert_eq!(&out[1][2..6], &[0.5, 0.5, 0.5, 0.5]);
    }

    #[test]
    fn paste_insert_replace_and_mix_work_as_expected() {
        let dst = stereo(vec![0.4; 8], vec![0.2; 8]);
        let clip = vec![vec![0.5; 4]]; // mono clip pastes across both stereo channels

        let inserted = paste_insert(&dst, &clip, 4, 0);
        assert_eq!(frame_len(&inserted), 12);
        assert_eq!(&inserted[0][4..8], &[0.5; 4]);
        assert_eq!(&inserted[1][4..8], &[0.5; 4]);

        let replaced = paste_replace(&dst, &clip, 2, Some(6), None, 0);
        assert_eq!(frame_len(&replaced), 8);
        assert_eq!(&replaced[0][2..6], &[0.5; 4]);

        // Paste Mix with inversion on right channel only: L stays untouched, R blends 0.2 - 0.5 = -0.3.
        let opts = PasteMixOptions { existing_gain: 1.0, clip_gain: 1.0, invert_clip: true, xfade: 0 };
        let mixed = paste_mix(&dst, &clip, 2, opts, Some(&[false, true]));
        assert_eq!(frame_len(&mixed), 8);
        assert!((mixed[0][3] - 0.4).abs() < 1e-6);
        assert!((mixed[1][3] - (-0.3)).abs() < 1e-6);
    }

    #[test]
    fn channel_swap_copy_delay_and_mid_side_behave_correctly() {
        let s = stereo(vec![1.0, 0.8, 0.6, 0.4, 0.2, 0.0], vec![-0.5; 6]);
        let swapped = swap_channels(&s, 0, 1, 0, 6, 0);
        assert_eq!(swapped[0], s[1]);
        assert_eq!(swapped[1], s[0]);

        let copied = copy_channel(&s, 0, 1, 0, 6, 0);
        assert_eq!(copied[1], s[0]);

        let delayed = channel_delay(&s, 0, 2, 0, 6, 0);
        assert_eq!(delayed[0], vec![0.0, 0.0, 1.0, 0.8, 0.6, 0.4]);
        assert_eq!(delayed[1], s[1]);

        // Killing Side (-120 dB) folds stereo to mono (Mid only).
        let mono_ms = mid_side_adjust(&s, 0, 6, 0.0, -120.0, 0);
        for i in 0..6 {
            assert!((mono_ms[0][i] - mono_ms[1][i]).abs() < 1e-5);
        }
    }

    #[test]
    fn stretch_range_changes_only_selected_region_length() {
        let sr = 48_000.0;
        let sine: Vec<f32> = (0..4800).map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr).sin()).collect();
        let s = vec![sine];
        let stretched = stretch_range(&s, 1000, 3000, 1.5, sr, 32);
        // 1000 untouched + ~3000 stretched + 1800 untouched = ~5800 frames (longer than 4800)
        assert!(stretched[0].len() > 5400 && stretched[0].len() < 6200);
    }

    #[test]
    fn zero_crossing_finds_sign_change() {
        let s = vec![vec![-0.4, -0.2, 0.1, 0.3, 0.5]];
        assert_eq!(nearest_zero_crossing(&s, 0, 4, None), 2);
    }
}
