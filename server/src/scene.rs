// Hardware-Accelerated Exact OP / ED / Recap / Credits / Post-Credits Detection Engine.
//
// Operates 100% locally against the gigabit RAM spool (`http://127.0.0.1:{port}/spool/{gen}`),
// opening ZERO extra IPTV provider connections:
//   1. Samples 4 fps 160x90 gray8 frames via GPU NVDEC (`-hwaccel cuda`, auto-falling back
//      to CPU decode only if a codec lacks NVDEC support) over head [0..390s] & tail [dur-360..dur].
//   2. Computes native Rust per-frame black/white fade intervals, histogram+SAD scene cuts (+-0.25s),
//      scrolling/dark credits block detection (`text_scroll_score`), and compact 64-bit 2 fps visual
//      dHashes persisted to `data/fp/{ep}_vh.bin` & `{ep}_vt.bin`.
//   3. Extracts 8 kHz mono PCM from the local RAM spool for instant `intro.rs` cross-episode audio
//      fingerprinting AND computes per-0.25s silence valleys + WebRTC VAD speech density.
//   4. 4-Stage Fusion:
//      - Stage A: Cross-episode Audio + Visual dHash consensus (`rust-gpu-av`, confidence 0.98)
//      - Stage B: Remote DB (AniSkip/IntroDB/TheIntroDB) snapping onto exact frame-cuts & silence
//                 valleys within +-12s (`aniskip+scene` / `introdb+scene` / `theintrodb+scene`)
//      - Stage C: Zero-DB single-episode structural detector (75..105s OP/ED bounded by fades & cuts,
//                 scrolling credits detection, and >=30s post-credits C-part story preservation)
//      - Stage D: Persistent `data/scene-cache.json` + live hot-polling via `GET /api/skips/live/{ep}`.
use crate::app::App;
use crate::intro;
use crate::skipdb::{self, EpisodeSkips, SkipSeg};
use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use webrtc_vad::{SampleRate, Vad, VadMode};

pub const VISUAL_FPS: f64 = 4.0;
pub const HASH_STRIDE: usize = 2; // 4 fps / 2 = 2 fps dHash
pub const HASH_FPS: f64 = VISUAL_FPS / HASH_STRIDE as f64;
pub const FW: usize = 160;
pub const FH: usize = 90;
pub const FRAME_BYTES: usize = FW * FH;
pub const HEAD_SCAN_SECS: f64 = 390.0;
pub const TAIL_SCAN_SECS: f64 = 360.0;
const MAX_SCENE_ENTRIES: usize = 4000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SceneResult {
    pub ep: i64,
    #[serde(default)]
    pub sid: i64,
    #[serde(default)]
    pub season: i64,
    #[serde(default)]
    pub n: i64,
    #[serde(default)]
    pub dur: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro: Option<[f64; 2]>,
    #[serde(default)]
    pub intro_auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recap: Option<[f64; 2]>,
    #[serde(default)]
    pub recap_auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_end: Option<f64>,
    #[serde(default)]
    pub credits_mixed: bool,
    #[serde(default)]
    pub has_post_credits: bool,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub hw_accel: String,
    #[serde(default)]
    pub t: i64,
}

#[derive(Clone, Debug, Default)]
pub struct VisualScan {
    pub start_sec: f64,
    pub fps: f64,
    pub frames: usize,
    pub mean_luma: Vec<f32>,
    pub std_luma: Vec<f32>,
    pub cut_score: Vec<f32>,
    pub text_scroll: Vec<f32>,
    pub dhashes: Vec<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct AudioScan {
    pub start_sec: f64,
    pub step_secs: f64, // 0.25s bins
    pub rms_db: Vec<f32>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub speech_ratio: Vec<f32>,
}

pub struct SceneEngine {
    dir: PathBuf,
    cache_file: PathBuf,
    cache: Mutex<HashMap<i64, SceneResult>>,
    in_flight: Mutex<HashSet<i64>>,
    hw_ok: AtomicBool,
    hw_probed: AtomicBool,
    cuda_fails: AtomicU8,
}

impl SceneEngine {
    pub fn new(data: &Path) -> Self {
        let dir = data.join("fp");
        let _ = std::fs::create_dir_all(&dir);
        let cache_file = data.join("scene-cache.json");
        let map: HashMap<i64, SceneResult> = std::fs::read(&cache_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        SceneEngine {
            dir,
            cache_file,
            cache: Mutex::new(map),
            in_flight: Mutex::new(HashSet::new()),
            hw_ok: AtomicBool::new(true),
            hw_probed: AtomicBool::new(false),
            cuda_fails: AtomicU8::new(0),
        }
    }

    pub fn get(&self, ep: i64) -> Option<SceneResult> {
        self.cache.lock().unwrap().get(&ep).cloned()
    }

    pub fn is_analyzing(&self, ep: i64) -> bool {
        self.in_flight.lock().unwrap().contains(&ep)
    }

    pub fn count(&self) -> usize {
        self.cache.lock().unwrap().len()
    }

    fn mark_start(&self, ep: i64) -> bool {
        self.in_flight.lock().unwrap().insert(ep)
    }

    fn mark_done(&self, ep: i64) {
        self.in_flight.lock().unwrap().remove(&ep);
    }

    pub fn put(&self, res: SceneResult) {
        let ep = res.ep;
        let bytes = {
            let mut g = self.cache.lock().unwrap();
            g.insert(ep, res);
            if g.len() > MAX_SCENE_ENTRIES {
                let drop_n = g.len() - MAX_SCENE_ENTRIES + 200;
                let mut by_age: Vec<(i64, i64)> = g.iter().map(|(&k, v)| (v.t, k)).collect();
                by_age.sort_unstable_by_key(|x| x.0);
                for (_, k) in by_age.into_iter().take(drop_n) {
                    g.remove(&k);
                }
            }
            serde_json::to_vec(&*g).ok()
        };
        if let Some(b) = bytes {
            let _ = crate::store::atomic_write(&self.cache_file, &b);
        }
    }

    fn vhash_path(&self, ep: i64, which: &str) -> PathBuf {
        self.dir.join(format!("{ep}_v{which}.bin"))
    }

    pub fn save_vhashes(&self, ep: i64, which: &str, hashes: &[u64]) {
        if hashes.len() < 20 {
            return;
        }
        let mut bytes = Vec::with_capacity(hashes.len() * 8);
        for &h in hashes {
            bytes.extend_from_slice(&h.to_le_bytes());
        }
        let _ = crate::store::atomic_write(&self.vhash_path(ep, which), &bytes);
    }

    pub fn load_vhashes(&self, ep: i64, which: &str) -> Option<Vec<u64>> {
        let bytes = std::fs::read(self.vhash_path(ep, which)).ok()?;
        if bytes.len() < 160 {
            return None;
        }
        Some(
            bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect(),
        )
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Compute 64-bit dHash on a `FW x FH` grayscale frame by downsampling to `9 x 8` box regions
/// and comparing horizontal adjacent intensities (`width 9` -> `8` bits per row x `8` rows = `64` bits).
pub fn frame_dhash(frame: &[u8], w: usize, h: usize) -> u64 {
    if frame.len() < w * h || w < 9 || h < 8 {
        return 0;
    }
    let mut grid = [0u32; 72];
    for gy in 0..8 {
        let y0 = gy * h / 8;
        let y1 = ((gy + 1) * h / 8).max(y0 + 1);
        for gx in 0..9 {
            let x0 = gx * w / 9;
            let x1 = ((gx + 1) * w / 9).max(x0 + 1);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for y in y0..y1 {
                let row = y * w;
                for x in x0..x1 {
                    sum += frame[row + x] as u32;
                    cnt += 1;
                }
            }
            grid[gy * 9 + gx] = if cnt > 0 { sum / cnt } else { 0 };
        }
    }
    let mut hash = 0u64;
    let mut bit = 0u32;
    for gy in 0..8 {
        for gx in 0..8 {
            if grid[gy * 9 + gx] > grid[gy * 9 + gx + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

/// Analyze raw concatenated `FW x FH` gray8 frames into black/white levels, scene-cut spikes,
/// scrolling credits edge density, and 2 fps perceptual dHashes.
pub fn analyze_gray_frames(raw: &[u8], start_sec: f64, fps: f64) -> VisualScan {
    let n = raw.len() / FRAME_BYTES;
    if n == 0 {
        return VisualScan {
            start_sec,
            fps,
            ..Default::default()
        };
    }
    let mut mean_luma = Vec::with_capacity(n);
    let mut std_luma = Vec::with_capacity(n);
    let mut cut_score = Vec::with_capacity(n);
    let mut text_scroll = Vec::with_capacity(n);
    let mut dhashes = Vec::with_capacity(n / HASH_STRIDE + 1);

    let mut prev_hist = [0u32; 16];
    let mut prev_frame: Option<&[u8]> = None;
    let mut prev_row_energy = vec![0f32; FH];

    for idx in 0..n {
        let f = &raw[idx * FRAME_BYTES..(idx + 1) * FRAME_BYTES];
        let mut sum: u64 = 0;
        let mut sum_sq: u64 = 0;
        let mut hist = [0u32; 16];
        for &px in f {
            let v = px as u64;
            sum += v;
            sum_sq += v * v;
            hist[(px >> 4) as usize] += 1;
        }
        let inv_n = 1.0 / FRAME_BYTES as f64;
        let mean = sum as f64 * inv_n;
        let var = (sum_sq as f64 * inv_n - mean * mean).max(0.0);
        let std = var.sqrt();
        mean_luma.push(mean as f32);
        std_luma.push(std as f32);

        // Edge / credits text density: dark/medium background with sharp small horizontal transitions
        // + vertical shift correlation between consecutive row edge energy vectors.
        let mut edge_sum = 0u64;
        let mut row_energy = vec![0f32; FH];
        for y in 2..(FH - 2) {
            let row = y * FW;
            let mut re = 0u32;
            for x in 1..(FW - 1) {
                let d = (f[row + x] as i32 - f[row + x - 1] as i32).abs();
                if d > 28 {
                    re += 1;
                }
            }
            row_energy[y] = re as f32 / FW as f32;
            edge_sum += re as u64;
        }
        let edge_density = edge_sum as f32 / ((FH - 4) * (FW - 2)) as f32;
        let dark_bg_credits = if mean < 55.0 && edge_density > 0.03 && edge_density < 0.38 {
            // Check if text bands shifted up 1-3 rows vs previous frame (scrolling credits!)
            let mut shift_corr = 0.0f32;
            if idx > 0 {
                let mut best_s = 0.0f32;
                let curr_sum: f32 = row_energy[4..(FH - 4)].iter().sum();
                let prev_sum: f32 = prev_row_energy[4..(FH - 4)].iter().sum();
                let norm_denom = (curr_sum * prev_sum).sqrt().max(0.25);
                for dy in 1..=3 {
                    let mut acc = 0.0f32;
                    for y in 4..(FH - 4) {
                        acc += (prev_row_energy[y] * row_energy[y - dy]).sqrt();
                    }
                    if acc > best_s {
                        best_s = acc;
                    }
                }
                shift_corr = (best_s / norm_denom).min(1.0);
            }
            (0.45 + 0.55 * shift_corr) * (edge_density * 8.0).min(1.0)
        } else {
            0.0
        };
        text_scroll.push(dark_bg_credits);
        prev_row_energy = row_energy;

        if let Some(pf) = prev_frame {
            // Subsample every 2nd pixel for blazing SAD speed (~3600 checks/frame)
            let mut sad: u64 = 0;
            let mut cnt: u64 = 0;
            let mut k = 0usize;
            while k < FRAME_BYTES {
                sad += (f[k] as i32 - pf[k] as i32).abs() as u64;
                cnt += 1;
                k += 2;
            }
            let sad_norm = (sad as f32 / (cnt.max(1) as f32 * 255.0)).min(1.0);
            let mut h_diff: u64 = 0;
            for b in 0..16 {
                h_diff += (hist[b] as i64 - prev_hist[b] as i64).unsigned_abs();
            }
            let hist_norm = (h_diff as f32 / (2.0 * FRAME_BYTES as f32)).min(1.0);
            cut_score.push((0.55 * sad_norm + 0.45 * hist_norm).min(1.0));
        } else {
            cut_score.push(0.0);
        }
        prev_hist = hist;
        prev_frame = Some(f);

        if idx % HASH_STRIDE == 0 {
            dhashes.push(frame_dhash(f, FW, FH));
        }
    }

    VisualScan {
        start_sec,
        fps,
        frames: n,
        mean_luma,
        std_luma,
        cut_score,
        text_scroll,
        dhashes,
    }
}

/// Cross-episode visual dHash sequence matcher: finds longest continuous stretch where visual
/// frames match (`Hamming <= 10/64`), tolerating title-card overlays and brief cuts.
pub fn best_visual_match(a: &[u64], b: &[u64], fps: f64, min_secs: f64) -> Option<(f64, f64, f64, f64)> {
    if a.len() < 30 || b.len() < 30 {
        return None;
    }
    let min_frames = (min_secs * fps) as usize;
    // Candidate lag histogram using coarse 4-byte bucket similarity? With Hamming <=10 we test candidate
    // lags using subsampled anchor points + quick diagonal scan (a.len() <= 800, very fast in Rust <1ms!).
    let step = 4usize;
    let max_lag = (b.len() as isize) - (min_frames as isize);
    let min_lag = -(a.len() as isize - min_frames as isize);
    let mut cand: Vec<(isize, u32)> = Vec::new();
    for lag in min_lag..=max_lag {
        let lo = 0isize.max(-lag) as usize;
        let hi = (a.len() as isize).min(b.len() as isize - lag) as usize;
        if hi <= lo + min_frames {
            continue;
        }
        let mut hits = 0u32;
        let mut i = lo;
        while i < hi {
            // Skip all-zero/constant dHashes (pure black frames match any black frame!)
            if a[i] != 0 && b[(i as isize + lag) as usize] != 0 {
                if (a[i] ^ b[(i as isize + lag) as usize]).count_ones() <= 11 {
                    hits += 1;
                }
            }
            i += step;
        }
        let need = ((hi - lo) / step / 4).max(6) as u32;
        if hits >= need {
            cand.push((lag, hits));
        }
    }
    cand.sort_by(|x, y| y.1.cmp(&x.1));
    let mut best: Option<(usize, usize, isize)> = None;
    let w = (2.0 * fps).round().max(3.0) as usize;
    let gap = (3.0 * fps).round().max(4.0) as usize;
    for (lag, _) in cand.into_iter().take(12) {
        let lo = 0isize.max(-lag) as usize;
        let hi = (a.len() as isize).min(b.len() as isize - lag) as usize;
        if hi <= lo + min_frames {
            continue;
        }
        let mut dists = Vec::with_capacity(hi - lo);
        let mut active_pairs = 0usize;
        for i in lo..hi {
            let ha = a[i];
            let hb = b[(i as isize + lag) as usize];
            if ha != 0 && hb != 0 {
                active_pairs += 1;
                dists.push((ha ^ hb).count_ones() as f32 / 64.0);
            } else if ha == 0 && hb == 0 {
                dists.push(0.30); // pure black / flat frame — never extend boundaries
            } else {
                dists.push(0.5);
            }
        }
        if active_pairs < min_frames / 2 {
            continue;
        }
        let mut good = vec![false; dists.len()];
        let mut acc = 0.0f32;
        for k in 0..dists.len() {
            acc += dists[k];
            if k >= w {
                acc -= dists[k - w];
            }
            let mean_d = acc / (k.min(w - 1) + 1) as f32;
            if k >= w / 2 {
                good[k - w / 2] = mean_d < 0.24;
            }
        }
        let mut last_g: Option<usize> = None;
        for k in 0..good.len() {
            if good[k] {
                if let Some(l) = last_g {
                    if k - l > 1 && k - l <= gap {
                        for x in l..k {
                            good[x] = true;
                        }
                    }
                }
                last_g = Some(k);
            }
        }
        let (mut rs, mut bs, mut bl) = (None, 0usize, 0usize);
        for k in 0..=good.len() {
            let g = k < good.len() && good[k];
            match (g, rs) {
                (true, None) => rs = Some(k),
                (false, Some(s)) => {
                    if k - s > bl {
                        bl = k - s;
                        bs = s;
                    }
                    rs = None;
                }
                _ => {}
            }
        }
        if bl > best.map_or(0, |b| b.1 - b.0) {
            best = Some((lo + bs, lo + bs + bl, lag));
        }
    }
    let (s, e, lag) = best?;
    if e - s < min_frames {
        return None;
    }
    Some((
        s as f64 / fps,
        e as f64 / fps,
        (s as isize + lag) as f64 / fps,
        (e as isize + lag) as f64 / fps,
    ))
}

/// Analyze 8 kHz s16le mono PCM into 0.25s bins of RMS dBFS + WebRTC VAD speech density.
pub fn analyze_audio_pcm(pcm: &[i16], start_sec: f64) -> AudioScan {
    let bin_samples = 2000usize; // 0.25s at 8 kHz
    let n_bins = pcm.len() / bin_samples;
    if n_bins == 0 {
        return AudioScan {
            start_sec,
            step_secs: 0.25,
            ..Default::default()
        };
    }
    let mut rms_db = Vec::with_capacity(n_bins);
    let mut speech_ratio = Vec::with_capacity(n_bins);
    let mut vad = Vad::new_with_rate_and_mode(SampleRate::Rate8kHz, VadMode::Aggressive);
    let frame_20ms = 160usize; // 20 ms at 8 kHz

    for b in 0..n_bins {
        let sl = &pcm[b * bin_samples..(b + 1) * bin_samples];
        let mut sq = 0.0f64;
        for &s in sl {
            let x = s as f64 / 32768.0;
            sq += x * x;
        }
        let rms = (sq / bin_samples as f64).sqrt().max(1e-6);
        rms_db.push((20.0 * rms.log10()) as f32);

        let mut voiced = 0u32;
        let mut total = 0u32;
        for chunk in sl.chunks_exact(frame_20ms) {
            total += 1;
            if vad.is_voice_segment(chunk).unwrap_or(false) {
                voiced += 1;
            }
        }
        speech_ratio.push(if total > 0 {
            voiced as f32 / total as f32
        } else {
            0.0
        });
    }
    AudioScan {
        start_sec,
        step_secs: 0.25,
        rms_db,
        speech_ratio,
    }
}

/// Score a candidate boundary timestamp `t` (how sharp of a scene transition / fade / silence it is).
fn boundary_strength(t: f64, vis: Option<&VisualScan>, aud: Option<&AudioScan>) -> f64 {
    let mut score = 0.0f64;
    if let Some(v) = vis {
        if v.fps > 0.0 && v.frames > 2 {
            let rel = t - v.start_sec;
            if rel >= 0.0 {
                let c = (rel * v.fps).round() as isize;
                let lo = (c - 1).max(0) as usize;
                let hi = (c + 1).min(v.frames as isize - 1) as usize;
                if hi >= lo {
                    let mut best_cut = 0.0f64;
                    let mut black = false;
                    for idx in lo..=hi {
                        best_cut = best_cut.max(v.cut_score[idx] as f64);
                        if v.mean_luma[idx] < 16.0 && v.std_luma[idx] < 12.0 {
                            black = true;
                        }
                    }
                    score += best_cut * 1.4 + if black { 0.85 } else { 0.0 };
                }
            }
        }
    }
    if let Some(a) = aud {
        if a.step_secs > 0.0 && !a.rms_db.is_empty() {
            let rel = t - a.start_sec;
            if rel >= 0.0 {
                let c = (rel / a.step_secs).round() as isize;
                let lo = (c - 1).max(0) as usize;
                let hi = (c + 1).min(a.rms_db.len() as isize - 1) as usize;
                if hi >= lo {
                    let min_db = a.rms_db[lo..=hi].iter().copied().fold(0.0f32, f32::min);
                    if min_db < -42.0 {
                        score += 0.9;
                    } else if min_db < -34.0 {
                        score += 0.45;
                    }
                }
            }
        }
    }
    score
}

/// Snap a timestamp `t` within `±window` seconds to the strongest scene-cut / black-frame / silence boundary.
pub fn snap_boundary(t: f64, window: f64, vis: Option<&VisualScan>, aud: Option<&AudioScan>) -> (f64, f64) {
    let base_s = boundary_strength(t, vis, aud);
    let mut best_t = t;
    let mut best_score = base_s + 0.15; // slight prior favoring original boundary if ties
    let steps = (window / 0.25).round() as isize;
    for k in -steps..=steps {
        let cand = t + k as f64 * 0.25;
        if cand < 0.0 {
            continue;
        }
        // Mild distance penalty so we don't drift 10s away for a weak blip
        let dist_pen = (k.abs() as f64 * 0.25) * 0.04;
        let sc = boundary_strength(cand, vis, aud) - dist_pen;
        if sc > best_score {
            best_score = sc;
            best_t = cand;
        }
    }
    (round1(best_t), best_score.max(0.0))
}

/// Detect scrolling/static dark end credits block from visual edge density (`text_scroll >= 0.28` sustained >= 14s).
pub fn detect_scrolling_credits(vis: &VisualScan) -> Option<(f64, f64, f64)> {
    if vis.fps <= 0.0 || vis.text_scroll.len() < 60 {
        return None;
    }
    let win = (3.0 * vis.fps).round().max(4.0) as usize;
    let min_frames = (14.0 * vis.fps).round() as usize;
    let mut smoothed = vec![false; vis.text_scroll.len()];
    let mut acc = 0.0f32;
    for i in 0..vis.text_scroll.len() {
        acc += vis.text_scroll[i];
        if i >= win {
            acc -= vis.text_scroll[i - win];
        }
        let m = acc / (i.min(win - 1) + 1) as f32;
        if i >= win / 2 {
            smoothed[i - win / 2] = m >= 0.25;
        }
    }
    let (mut rs, mut best_s, mut best_len) = (None, 0usize, 0usize);
    for i in 0..=smoothed.len() {
        let on = i < smoothed.len() && smoothed[i];
        match (on, rs) {
            (true, None) => rs = Some(i),
            (false, Some(s)) => {
                if i - s > best_len {
                    best_len = i - s;
                    best_s = s;
                }
                rs = None;
            }
            _ => {}
        }
    }
    if best_len < min_frames {
        return None;
    }
    let st = vis.start_sec + best_s as f64 / vis.fps;
    let en = vis.start_sec + (best_s + best_len) as f64 / vis.fps;
    let conf = (0.72 + ((best_len as f64 / vis.fps - 14.0) / 80.0).min(0.22)).min(0.95);
    Some((round1(st), round1(en), conf))
}

/// Zero-DB single-episode structural anime OP detector: searches head scan for a `76..104s` span
/// whose start & end sit on sharp scene-cut / black-frame / silence boundaries.
pub fn detect_structural_op(vis: &VisualScan, aud: Option<&AudioScan>, is_anime: bool) -> Option<(f64, f64, f64)> {
    if !is_anime || vis.fps <= 0.0 || vis.frames < (120.0 * vis.fps) as usize {
        return None;
    }
    let max_start = (vis.start_sec + (vis.frames as f64 / vis.fps) - 82.0).min(240.0);
    let mut peaks: Vec<(f64, f64)> = Vec::new();
    let total_secs = vis.frames as f64 / vis.fps;
    let mut t = vis.start_sec + 0.5;
    while t < vis.start_sec + total_secs - 1.0 {
        let sc = boundary_strength(t, Some(vis), aud);
        if sc >= 0.95 {
            peaks.push((t, sc));
        }
        t += 0.5;
    }
    let mut best: Option<(f64, f64, f64)> = None;
    for &(s, sc_s) in &peaks {
        if s > max_start {
            continue;
        }
        for &(e, sc_e) in &peaks {
            let len = e - s;
            if len < 76.0 || len > 104.0 {
                continue;
            }
            // Canonical Japanese anime OP length is almost always 88–92s
            let len_prior = if (87.0..=93.0).contains(&len) {
                0.75
            } else if (82.0..=96.0).contains(&len) {
                0.35
            } else {
                0.0
            };
            let score = sc_s + sc_e + len_prior;
            if best.map_or(true, |b| score > b.2) {
                best = Some((round1(s), round1(e), score));
            }
        }
    }
    let (s, e, score) = best?;
    if score < 2.85 {
        return None;
    }
    let conf = (0.68 + ((score - 2.85) * 0.14)).min(0.84);
    Some((s, e, conf))
}

/// Build `ffmpeg` frame capture command: prefers CUDA NVDEC (`-hwaccel cuda`) and falls back to CPU cleanly.
fn spawn_gray_extract(url: &str, from: f64, len: f64, use_cuda: bool) -> std::io::Result<tokio::process::Child> {
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if use_cuda {
        cmd.args(["-hwaccel", "cuda"]);
    }
    if from > 0.0 {
        cmd.args(["-ss", &format!("{from:.2}")]);
    }
    cmd.args([
        "-t",
        &format!("{len:.2}"),
        "-i",
        url,
        "-an",
        "-sn",
        "-vf",
        &format!("fps={VISUAL_FPS},scale={FW}:{FH},format=gray"),
        "-f",
        "rawvideo",
        "pipe:1",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.spawn()
}

async fn extract_gray_frames(app: &App, url: &str, from: f64, len: f64) -> Option<(Vec<u8>, &'static str)> {
    // Only disable NVDEC permanently if it fails on 5 consecutive decodes (one 10-bit Hi10p anime never disables GPU forever!).
    let try_cuda = app.scene.cuda_fails.load(SeqCst) < 5;
    let attempts: &[bool] = if try_cuda { &[true, false] } else { &[false] };
    for &cuda in attempts {
        let Ok(mut child) = spawn_gray_extract(url, from, len, cuda) else {
            continue;
        };
        let Some(mut out) = child.stdout.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            continue;
        };
        let res = tokio::time::timeout(std::time::Duration::from_secs(45), async {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf).await;
            let st = child.wait().await;
            (buf, st)
        })
        .await;
        match res {
            Ok((buf, Ok(st))) if st.success() && buf.len() >= FRAME_BYTES * 20 => {
                app.scene.hw_probed.store(true, SeqCst);
                if cuda {
                    app.scene.hw_ok.store(true, SeqCst);
                    app.scene.cuda_fails.store(0, SeqCst);
                }
                return Some((buf, if cuda { "cuda-nvdec" } else { "cpu" }));
            }
            _ => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                if cuda {
                    let prev = app.scene.cuda_fails.fetch_add(1, SeqCst);
                    if prev + 1 >= 5 {
                        app.scene.hw_ok.store(false, SeqCst);
                        app.scene.hw_probed.store(true, SeqCst);
                    }
                }
            }
        }
    }
    None
}

async fn extract_local_pcm(url: &str, from: f64, len: f64) -> Option<Vec<i16>> {
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if from > 0.0 {
        cmd.args(["-ss", &format!("{from:.2}")]);
    }
    cmd.args([
        "-t",
        &format!("{len:.2}"),
        "-i",
        url,
        "-map",
        "0:a:0?",
        "-vn",
        "-ac",
        "1",
        "-ar",
        "8000",
        "-f",
        "s16le",
        "pipe:1",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let res = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf).await;
        let _ = child.wait().await;
        buf
    })
    .await
    .ok()?;
    if res.len() < 8000 * 10 * 2 {
        return None;
    }
    Some(
        res.chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect(),
    )
}

/// Core live RAM-spool analysis task: never touches upstream IPTV provider slots!
/// Waits briefly until local RAM spool caches head & tail (or up to 18s), scans with CUDA NVDEC
/// + Rust DSP, runs cross-episode Audio+Visual matching, snaps remote DB cuts to exact frames,
/// and saves to `App.scene`.
pub async fn analyze_spooled_episode(
    app: Arc<App>,
    ep: i64,
    sid: i64,
    season: i64,
    ep_num: i64,
    provider_url: String,
    dur: f64,
    is_anime: bool,
    remote: Option<EpisodeSkips>,
) {
    if ep <= 0 || dur < 120.0 {
        return;
    }
    if let Some(prev) = app.scene.get(ep) {
        if prev.t > 0 && now_ms() - prev.t < 7 * 86_400_000 {
            return;
        }
    }
    if !app.scene.mark_start(ep) {
        return;
    }
    struct DoneGuard(Arc<App>, i64);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            self.0.scene.mark_done(self.1);
        }
    }
    let _guard = DoneGuard(app.clone(), ep);

    // Wait strictly until local RAM spool reaches EOF (100% resident in RAM, up to 45s) so
    // scene/audio extraction NEVER triggers upstream Range-seek churn or 460/509 lockouts!
    // Exits immediately if the player switches/closes this spool before EOF.
    let mut local_url = None;
    let mut sp_eof = false;
    for _ in 0..90 {
        let Some((_, u, _total, _frontier0, eof)) = crate::spool::meta_for(&provider_url) else {
            return;
        };
        local_url = Some(u);
        if eof {
            sp_eof = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if !sp_eof {
        return;
    }
    let Some(local) = local_url else {
        return;
    };

    let head_len = HEAD_SCAN_SECS.min(dur * 0.45);
    let tail_start = (dur - TAIL_SCAN_SECS).max(head_len + 10.0);
    let tail_len = (dur - tail_start).max(0.0);

    // Run Head Video + Audio and Tail Video + Audio strictly against 100%-resident localhost RAM!
    let (h_vid_res, h_aud_res) = tokio::join!(
        extract_gray_frames(&app, &local, 0.0, head_len),
        extract_local_pcm(&local, 0.0, head_len)
    );
    let (t_vid_res, t_aud_res) = if tail_len >= 45.0 {
        tokio::join!(
            extract_gray_frames(&app, &local, tail_start, tail_len),
            extract_local_pcm(&local, tail_start, tail_len)
        )
    } else {
        (None, None)
    };

    let a_scan = app.clone();
    let computed: Option<SceneResult> = tokio::task::spawn_blocking(move || {
        let hw_used = h_vid_res
            .as_ref()
            .map(|x| x.1)
            .or_else(|| t_vid_res.as_ref().map(|x| x.1))
            .unwrap_or("audio-only");

        let h_vis = h_vid_res.as_ref().map(|(raw, _)| analyze_gray_frames(raw, 0.0, VISUAL_FPS));
        let t_vis = t_vid_res.as_ref().map(|(raw, _)| analyze_gray_frames(raw, tail_start, VISUAL_FPS));
        let h_aud = h_aud_res.as_ref().map(|pcm| analyze_audio_pcm(pcm, 0.0));
        let t_aud = t_aud_res.as_ref().map(|pcm| analyze_audio_pcm(pcm, tail_start));

        // Feed audio fingerprints into `intro::Skips` & persist 2 fps visual dHashes!
        let mut fp_updated = false;
        if let Some(pcm) = &h_aud_res {
            let fp = intro::fingerprint(pcm);
            a_scan.skips.register(ep, sid, season, ep_num, dur);
            a_scan.skips.put(ep, "h", &fp, 0.0);
            fp_updated = true;
        }
        if let Some(pcm) = &t_aud_res {
            let fp = intro::fingerprint(pcm);
            a_scan.skips.register(ep, sid, season, ep_num, dur);
            a_scan.skips.put(ep, "t", &fp, tail_start);
            fp_updated = true;
        }
        if let Some(v) = &h_vis {
            a_scan.scene.save_vhashes(ep, "h", &v.dhashes);
        }
        if let Some(v) = &t_vis {
            a_scan.scene.save_vhashes(ep, "t", &v.dhashes);
        }
        if fp_updated && sid > 0 {
            a_scan.skips.analyze(sid);
        }

        // Pull sibling episodes from intro DB + visual hash cache for cross-episode AV matching!
        let a_entry = a_scan.skips.entry(ep);
        let a_intro = a_entry["intro"]
            .as_array()
            .and_then(|arr| Some((arr.first()?.as_f64()?, arr.get(1)?.as_f64()?)));
        let a_credits = a_entry["credits"].as_f64();
        let a_credits_end = a_entry["creditsEnd"].as_f64();

        // Cross-episode visual dHash matching (works even on dubbed anime where OP song was dubbed or audio shifted!)
        let mut vis_intro: Option<(f64, f64)> = None;
        let mut vis_credits: Option<(f64, f64)> = None;
        if sid > 0 {
            let mut siblings: Vec<i64> = a_scan
                .scene
                .cache
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.sid == sid && r.ep != ep)
                .map(|r| r.ep)
                .collect();
            siblings.sort();
            siblings.truncate(4);
            if let Some(v) = &h_vis {
                for &sib in &siblings {
                    if let Some(sh) = a_scan.scene.load_vhashes(sib, "h") {
                        if let Some(m) = best_visual_match(&v.dhashes, &sh, HASH_FPS, 40.0) {
                            let len = m.1 - m.0;
                            if (45.0..=145.0).contains(&len) {
                                vis_intro = Some((round1(v.start_sec + m.0), round1(v.start_sec + m.1)));
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(v) = &t_vis {
                for &sib in &siblings {
                    if let Some(st_h) = a_scan.scene.load_vhashes(sib, "t") {
                        if let Some(m) = best_visual_match(&v.dhashes, &st_h, HASH_FPS, 25.0) {
                            let len = m.1 - m.0;
                            if (25.0..=150.0).contains(&len) {
                                vis_credits = Some((round1(v.start_sec + m.0), round1(v.start_sec + m.1)));
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Fuse Audio + Visual + Remote DB + Structural Detection
        let mut intro: Option<[f64; 2]> = None;
        let mut intro_auto = false;
        let mut recap: Option<[f64; 2]> = None;
        let mut recap_auto = false;
        let mut credits: Option<f64> = None;
        let mut credits_end: Option<f64> = None;
        let mut credits_mixed = false;
        let mut has_post_credits = false;
        let mut confidence = 0.0f64;
        let mut source = String::new();
        let mut method = String::new();

        // 1. Intro Resolution
        if let (Some((as0, ae0)), Some((vs0, ve0))) = (a_intro, vis_intro) {
            // Audio + Visual sibling consensus -> near-100% precision!
            let s0 = if (as0 - vs0).abs() <= 4.0 { (as0 + vs0) * 0.5 } else { as0 };
            let e0 = if (ae0 - ve0).abs() <= 4.0 { (ae0 + ve0) * 0.5 } else { ae0 };
            let (ss, _) = snap_boundary(s0, 4.0, h_vis.as_ref(), h_aud.as_ref());
            let (se, _) = snap_boundary(e0, 4.0, h_vis.as_ref(), h_aud.as_ref());
            if se > ss + 15.0 {
                intro = Some([ss, se]);
                intro_auto = true;
                confidence = 0.98;
                source = "rust-gpu-av".into();
                method = "Audio + Visual dHash + Scene Cut Snap".into();
            }
        } else if let Some((as0, ae0)) = a_intro.or(vis_intro) {
            let (ss, _) = snap_boundary(as0, 6.0, h_vis.as_ref(), h_aud.as_ref());
            let (se, _) = snap_boundary(ae0, 6.0, h_vis.as_ref(), h_aud.as_ref());
            if se > ss + 15.0 {
                intro = Some([ss, se]);
                intro_auto = true;
                confidence = 0.94;
                source = if a_intro.is_some() { "rust-audio+scene" } else { "rust-visual+scene" }.into();
                method = "Sibling Fingerprint + Frame Cut Snap".into();
            }
        } else if let Some(ref rem) = remote {
            if let Some(ref ri) = rem.intro {
                // Snap remote DB timestamps onto local stream's EXACT scene cuts & silence valleys!
                let (ss, s_sc) = snap_boundary(ri.s, 10.0, h_vis.as_ref(), h_aud.as_ref());
                let (se, e_sc) = snap_boundary(ri.e, 10.0, h_vis.as_ref(), h_aud.as_ref());
                let raw_len = ri.e - ri.s;
                let snapped_len = se - ss;
                if snapped_len >= 10.0 && (snapped_len - raw_len).abs() <= 8.0 {
                    intro = Some([ss, se]);
                    intro_auto = !rem.intro_mixed && (!rem.intro_uncertain || (s_sc > 1.2 && e_sc > 1.2));
                    confidence = if s_sc > 1.1 && e_sc > 1.1 { 0.93 } else { 0.84 };
                    source = format!("{}+scene", if rem.source.is_empty() { "remote" } else { &rem.source });
                    method = "Remote DB Snapped to Frame Cuts & Silence".into();
                }
            }
        } else if let Some(v) = &h_vis {
            // Single-episode Zero-DB fallback structural detector
            if let Some((ss, se, conf)) = detect_structural_op(v, h_aud.as_ref(), is_anime) {
                intro = Some([ss, se]);
                intro_auto = false; // structural single-ep always offers instant Skip button safely
                confidence = conf;
                source = "rust-scene".into();
                method = "Zero-DB Structural Transition Detector".into();
            }
        }

        // Preserve verified recap from remote
        if let Some(ref rem) = remote {
            if let Some(ref rc) = rem.recap {
                let (ss, _) = snap_boundary(rc.s, 6.0, h_vis.as_ref(), h_aud.as_ref());
                let (se, _) = snap_boundary(rc.e, 6.0, h_vis.as_ref(), h_aud.as_ref());
                if se > ss + 8.0 {
                    recap = Some([ss, se]);
                    recap_auto = rem.recap_auto;
                }
            }
        }

        // 2. Ending / Credits / C-Part Post-Credits Resolution
        if let Some((cs0, ce0)) = vis_credits.or(a_credits.map(|s| (s, a_credits_end.unwrap_or(dur)))) {
            let (cs, _) = snap_boundary(cs0, 6.0, t_vis.as_ref(), t_aud.as_ref());
            let (ce, _) = snap_boundary(ce0, 6.0, t_vis.as_ref(), t_aud.as_ref());
            if cs > dur * 0.50 && ce > cs + 10.0 {
                credits = Some(cs);
                credits_end = Some(ce);
                if dur - ce >= 32.0 {
                    has_post_credits = true;
                }
                confidence = confidence.max(0.94);
                if source.is_empty() {
                    source = "rust-gpu-av".into();
                    method = "Tail Fingerprint + Scroll & Scene Snap".into();
                }
            }
        } else if let Some(ref rem) = remote {
            credits_mixed = rem.credits_mixed;
            if let Some(rc) = rem.credits {
                let (cs, _) = snap_boundary(rc, 10.0, t_vis.as_ref(), t_aud.as_ref());
                credits = Some(cs);
                if let Some(rce) = rem.credits_end {
                    let (ce, _) = snap_boundary(rce, 10.0, t_vis.as_ref(), t_aud.as_ref());
                    if ce > cs + 10.0 {
                        credits_end = Some(ce);
                        if dur - ce >= 32.0 {
                            has_post_credits = true;
                        }
                    }
                }
            }
        } else if let Some(tv) = &t_vis {
            if let Some((cs, ce, conf)) = detect_scrolling_credits(tv) {
                if cs > dur * 0.60 {
                    credits = Some(cs);
                    credits_end = Some(ce);
                    if dur - ce >= 32.0 {
                        has_post_credits = true;
                    }
                    confidence = confidence.max(conf);
                    if source.is_empty() {
                        source = "rust-scene".into();
                        method = "Scrolling Credits Edge Detector".into();
                    }
                }
            }
        }

        if intro.is_none() && recap.is_none() && credits.is_none() {
            return None;
        }

        Some(SceneResult {
            ep,
            sid,
            season,
            n: ep_num,
            dur,
            intro,
            intro_auto,
            recap,
            recap_auto,
            credits,
            credits_end,
            credits_mixed,
            has_post_credits,
            confidence: (confidence * 100.0).round() / 100.0,
            source,
            method,
            hw_accel: hw_used.into(),
            t: now_ms(),
        })
    })
    .await
    .ok()
    .flatten();

    if let Some(res) = computed {
        println!(
            "[scene] ep={ep} source={} hw={} conf={:.2} intro={:?} credits={:?}",
            res.source, res.hw_accel, res.confidence, res.intro, res.credits
        );
        app.scene.put(res);
    }
}

/// Convert cached `SceneResult` back into an `EpisodeSkips` layer for `skipdb::merge_all`.
pub fn to_episode_skips(sc: &SceneResult) -> EpisodeSkips {
    let mut out = EpisodeSkips {
        source: sc.source.clone(),
        ep_len: if sc.dur > 0.0 { Some(sc.dur) } else { None },
        t: sc.t,
        v: 4,
        ..Default::default()
    };
    if let Some([s, e]) = sc.intro {
        out.intro = Some(SkipSeg { s, e });
        out.intro_uncertain = !sc.intro_auto;
    }
    if let Some([s, e]) = sc.recap {
        out.recap = Some(SkipSeg { s, e });
        out.recap_auto = sc.recap_auto;
    }
    out.credits = sc.credits;
    out.credits_end = sc.credits_end;
    out.credits_mixed = sc.credits_mixed;
    if sc.has_post_credits {
        if let Some(ce) = sc.credits_end {
            if sc.dur > ce + 10.0 {
                out.post_credits = Some(SkipSeg { s: ce, e: sc.dur });
            }
        }
    }
    out
}

pub fn live_status_json(app: &App, ep: i64, is_anime: bool) -> Value {
    if let Some(sc) = app.scene.get(ep) {
        let ep_skips = to_episode_skips(&sc);
        let merged = skipdb::merge_all(
            &[],
            None,
            None,
            sc.intro.map(|a| (a[0], a[1])),
            sc.credits,
            sc.credits_end,
            Some(&ep_skips),
            sc.dur,
            is_anime,
        );
        return json!({
            "ready": true,
            "analyzing": app.scene.is_analyzing(ep),
            "skips": merged.skips,
            "intro": merged.intro.map(|(s, e)| json!([s, e])),
            "recap": merged.recap.map(|(s, e)| json!([s, e])),
            "ending": merged.ending.map(|(s, e)| json!([s, e])),
            "credits": merged.credits,
            "creditsEnd": merged.credits_end,
            "creditsMixed": merged.credits_mixed,
            "postCredits": merged.post_credits.map(|(s, e)| json!([s, e])),
            "hasPostCredits": merged.has_post_credits,
            "source": sc.source,
            "confidence": sc.confidence,
            "method": sc.method,
            "hwAccel": sc.hw_accel,
        });
    }
    json!({
        "ready": false,
        "analyzing": app.scene.is_analyzing(ep),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint_stripe_frame(seed: u8, w: usize, h: usize) -> Vec<u8> {
        let mut f = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                f[y * w + x] = (((x * 7 + y * 13 + seed as usize * 29) % 210) + 25) as u8;
            }
        }
        f
    }

    #[test]
    fn scene_cut_snapping_and_scrolling_credits_and_dhash_matching() {
        // 1) Synthetic 120s sequence @ 4fps: 0..20s dark calm -> 20s black cut -> 20..65s unique striped OP -> 65s cut -> 85..110s scrolling credits
        let mut raw = Vec::new();
        let fps = VISUAL_FPS;
        let mut seq_a_hashes = Vec::new();
        for fi in 0..480 {
            let t = fi as f64 / fps;
            let frame = if (19.5..20.25).contains(&t) || (64.75..65.5).contains(&t) {
                vec![2u8; FRAME_BYTES] // crisp fade-to-black boundary!
            } else if t >= 20.25 && t < 64.75 {
                let f = paint_stripe_frame((fi as f64 - 81.0) as u8, FW, FH);
                if fi % HASH_STRIDE == 0 {
                    seq_a_hashes.push(frame_dhash(&f, FW, FH));
                }
                f
            } else if t >= 85.0 {
                // Scrolling white text bars over dark backdrop shifting up cleanly at 1 row/frame!
                let mut f = vec![8u8; FRAME_BYTES];
                let scroll = fi % 30;
                for line in 0..5 {
                    let y = (line * 16 + (90 - scroll * 3)) % (FH - 4);
                    for x in 35..125 {
                        if x % 3 != 0 {
                            f[y * FW + x] = 230;
                            f[(y + 1) * FW + x] = 210;
                        }
                    }
                }
                f
            } else {
                vec![60u8; FRAME_BYTES]
            };
            if t < 20.25 || t >= 64.75 {
                if fi % HASH_STRIDE == 0 {
                    seq_a_hashes.push(frame_dhash(&frame, FW, FH));
                }
            }
            raw.extend_from_slice(&frame);
        }

        let vis = analyze_gray_frames(&raw, 0.0, fps);
        assert_eq!(vis.frames, 480);

        // Remote OP estimate was off by +3.5s (23.5..68.0): snap_boundary MUST lock onto 20.0 & 65.0 fade-to-black!
        let (snapped_s, sc_s) = snap_boundary(23.5, 6.0, Some(&vis), None);
        let (snapped_e, sc_e) = snap_boundary(68.0, 6.0, Some(&vis), None);
        assert!((snapped_s - 20.0).abs() <= 0.75 && sc_s > 0.8, "got start {snapped_s} ({sc_s})");
        assert!((snapped_e - 65.0).abs() <= 0.75 && sc_e > 0.8, "got end {snapped_e} ({sc_e})");

        // Scrolling credits detector MUST find the >=85s scrolling block!
        let (cs, ce, conf) = detect_scrolling_credits(&vis).expect("scrolling credits");
        assert!(cs >= 82.0 && cs <= 88.0, "credits start {cs}");
        assert!(ce >= 105.0 && conf >= 0.72, "credits end {ce}, conf {conf}");

        // Visual dHash sibling matching: place same OP pattern shifted to 10..54.5s in Episode B
        let mut seq_b_hashes = vec![frame_dhash(&vec![95u8; FRAME_BYTES], FW, FH); 20];
        let op_slice_start = (20.5 * HASH_FPS) as usize;
        let op_slice_end = (64.5 * HASH_FPS) as usize;
        seq_b_hashes.extend_from_slice(&seq_a_hashes[op_slice_start..op_slice_end]);
        seq_b_hashes.extend(vec![frame_dhash(&vec![110u8; FRAME_BYTES], FW, FH); 40]);

        let m = best_visual_match(&seq_a_hashes, &seq_b_hashes, HASH_FPS, 30.0).expect("dhash match");
        assert!((m.0 - 20.5).abs() <= 2.5, "matched start in A={}", m.0);
        assert!((m.1 - 64.5).abs() <= 2.5, "matched end in A={}", m.1);
    }
}
