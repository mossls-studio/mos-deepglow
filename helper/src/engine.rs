// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! Pure-Rust rendering engine for `mos_深层辉光` (`mos.deepglow`).
//!
//! Strictly decoupled from EffectCraft's protocol, `serde_json`, `std::io`, and `lang`,
//! so it can be reused directly in future EffectCraft plugin APIs / craft-extensions.
//!
//! Pipeline:
//! 1. Unpremultiply RGBA `f32` pixels (sanitizing NaN/Inf) and convert sRGB → linear light.
//! 2. Soft-knee quadratic HDR threshold extraction weighted by coverage alpha so transparent
//!    regions never leak phantom RGB energy and bright semi-transparent edges glow accurately.
//! 3. Multi-octave Dual-Kawase bloom pyramid (6–8 octaves) with physical inverse-square
//!    falloff weighting, anamorphic aspect stretch, and chromatic RGB radius dispersion.
//! 4. Linear-light intensity scaling, optional luminance-preserving tinting, optional highlight
//!    tone mapping (None / Reinhard / ACES), and linear-light compositing (Add / Screen / Lighten)
//!    with continuous alpha handling, optional `glow_only`, `unmult`, and dry/wet `mix`.

use crate::blur::{self, BloomConfig, RgbBuf};
use std::thread;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToneMap {
    None = 0,
    Reinhard = 1,
    Aces = 2,
}

impl ToneMap {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Reinhard,
            2 => Self::Aces,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Add = 0,
    Screen = 1,
    Lighten = 2,
}

impl BlendMode {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Screen,
            2 => Self::Lighten,
            _ => Self::Add,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    /// Glow radius in **scaled buffer pixels**.
    pub radius: f32,
    /// Linear glow multiplier (0..10).
    pub intensity: f32,
    /// Threshold in perceptual sRGB fraction (0..4.0, where 1.0 = 100%).
    pub threshold: f32,
    /// Soft-knee smoothness fraction (0..1.0).
    pub threshold_smooth: f32,
    /// Physical falloff exponent (0.5..4.0; 2.0 = inverse-square 1/r^2).
    pub falloff_gamma: f32,
    /// Anamorphic horizontal-to-vertical aspect stretch (0.25..4.0).
    pub aspect_ratio: f32,
    /// Chromatic RGB radius spread (-1.0..1.0).
    pub chromatic_spread: f32,
    /// Enable color tinting of glow.
    pub tint_enable: bool,
    /// Tint color RGB in sRGB 0..1+.
    pub tint_color: [f32; 3],
    /// Tint blend strength (0..1.0).
    pub tint_strength: f32,
    /// Highlight rolloff tone mapping.
    pub tone_map: ToneMap,
    /// Glow compositing blend mode.
    pub blend_mode: BlendMode,
    /// Output only the glow buffer.
    pub glow_only: bool,
    /// Derive clean coverage alpha from glow luminance so it composites over transparency.
    pub unmult: bool,
    /// Overall wet/dry mix (0..1.0).
    pub mix: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            radius: 80.0,
            intensity: 1.0,
            threshold: 0.40,
            threshold_smooth: 0.40,
            falloff_gamma: 2.0,
            aspect_ratio: 1.0,
            chromatic_spread: 0.0,
            tint_enable: false,
            tint_color: [1.0, 0.72, 0.38],
            tint_strength: 0.60,
            tone_map: ToneMap::Aces,
            blend_mode: BlendMode::Add,
            glow_only: false,
            unmult: true,
            mix: 1.0,
        }
    }
}

/// Padding in buffer pixels required on each side of the layer before rendering.
pub fn padding(params: &Params, scale: f64) -> u32 {
    let s = if scale.is_finite() && scale > 0.0 {
        scale as f32
    } else {
        1.0
    };
    if params.mix <= 1e-4 || params.intensity <= 1e-4 || params.radius <= 0.05 {
        return 0;
    }
    let scaled_r = (params.radius * s).max(0.0);
    let (rr, rg, rb) = blur::chromatic_radii(scaled_r, params.chromatic_spread);
    let max_r = rr.max(rg).max(rb);
    let aspect = params.aspect_ratio.clamp(0.25, 4.0);
    let aspect_sqrt = aspect.sqrt();
    let max_axis = (max_r * aspect_sqrt).max(max_r / aspect_sqrt);
    // 2.2x covers >98% of physical inverse-square halo energy while capping extreme memory usage.
    let pad = (max_axis * 2.2).ceil();
    if !pad.is_finite() || pad <= 0.0 {
        0
    } else {
        (pad as u32).min(1536)
    }
}

#[inline]
fn sanitize(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Extended piecewise sRGB → linear light transfer (preserves HDR values > 1.0).
#[inline]
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.0 {
        0.0
    } else if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Extended piecewise linear light → sRGB transfer (preserves HDR values > 1.0).
#[inline]
pub fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0 {
        0.0
    } else if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn apply_tone_map(c: f32, mode: ToneMap) -> f32 {
    let x = sanitize(c).max(0.0);
    match mode {
        ToneMap::None => x,
        ToneMap::Reinhard => x / (1.0 + x),
        ToneMap::Aces => {
            ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14)).clamp(0.0, 1.0)
        }
    }
}

#[inline]
fn blend_linear(base: f32, glow: f32, mode: BlendMode) -> f32 {
    match mode {
        BlendMode::Add => base + glow,
        // Clamp multiplicand to [0, 1] so HDR base highlights never darken under Screen.
        BlendMode::Screen => base + glow - base.clamp(0.0, 1.0) * glow.clamp(0.0, 1.0),
        BlendMode::Lighten => base.max(glow),
    }
}

/// Soft-knee HDR threshold factor for linear RGB `(r, g, b)` using max-channel brightness
/// so saturated neon primaries trigger thresholds consistently alongside neutrals.
#[inline]
fn soft_knee_weight(lr: f32, lg: f32, lb: f32, thresh_lin: f32, knee: f32) -> f32 {
    let br = lr.max(lg).max(lb);
    if br <= 1e-6 {
        return 0.0;
    }
    let soft = (br - thresh_lin + knee).clamp(0.0, 2.0 * knee);
    let soft_contrib = if knee > 1e-6 {
        (soft * soft) / (4.0 * knee)
    } else {
        0.0
    };
    let contrib = soft_contrib.max(br - thresh_lin);
    (contrib / br).max(0.0)
}

/// Render `mos.deepglow` in place on a premultiplied RGBA `f32` buffer of size `w * h`.
pub fn render(px: &mut [f32], w: usize, h: usize, params: &Params) -> Result<(), String> {
    let expected = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "frame dimensions overflow".to_owned())?;
    if px.len() < expected {
        return Err(format!(
            "buffer too small: got {} floats, expected {expected}",
            px.len()
        ));
    }
    if w == 0 || h == 0 {
        return Ok(());
    }

    let mix = sanitize(params.mix).clamp(0.0, 1.0);
    if mix <= 1e-5 {
        return Ok(());
    }

    let intensity = sanitize(params.intensity).max(0.0);
    let radius = sanitize(params.radius).max(0.0);
    let active_glow = intensity > 1e-5 && radius > 0.05;

    if !active_glow {
        if !params.glow_only {
            return Ok(());
        }
        // glow_only with zero bloom: blend toward transparent (if unmult) or black.
        for p in px[..expected].chunks_exact_mut(4) {
            let orig_r = sanitize(p[0]);
            let orig_g = sanitize(p[1]);
            let orig_b = sanitize(p[2]);
            let orig_a = sanitize(p[3]).clamp(0.0, 1.0);
            let target_a = if params.unmult { 0.0 } else { orig_a };
            p[0] = orig_r * (1.0 - mix);
            p[1] = orig_g * (1.0 - mix);
            p[2] = orig_b * (1.0 - mix);
            p[3] = orig_a + (target_a - orig_a) * mix;
        }
        return Ok(());
    }

    let thresh_lin = srgb_to_linear(sanitize(params.threshold).max(0.0));
    let smooth_frac = sanitize(params.threshold_smooth).clamp(0.0, 1.0);
    let knee = if smooth_frac > 0.0 {
        (thresh_lin * smooth_frac).max(0.02 * smooth_frac)
    } else {
        0.0
    };

    // 1. Extract thresholded premultiplied linear HDR emission into RGB buffer.
    let mut glow_src = RgbBuf::zeros(w, h);
    let threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(h)
        .max(1);
    let use_threads = threads > 1 && h >= 64 && w * h >= 16_384;
    let src_view: &[f32] = &px[..expected];

    if use_threads {
        let chunk = h.div_ceil(threads);
        thread::scope(|scope| {
            for (ci, gchunk) in glow_src.data.chunks_mut(chunk * w * 3).enumerate() {
                let y0 = ci * chunk;
                scope.spawn(move || {
                    let rows = gchunk.len() / (w * 3);
                    for ri in 0..rows {
                        let prow = &src_view[(y0 + ri) * w * 4..(y0 + ri + 1) * w * 4];
                        let grow = &mut gchunk[ri * w * 3..(ri + 1) * w * 3];
                        for x in 0..w {
                            let po = x * 4;
                            let go = x * 3;
                            let a = sanitize(prow[po + 3]).clamp(0.0, 1.0);
                            if a <= 1e-6 {
                                continue;
                            }
                            let inv_a = 1.0 / a;
                            let sr = sanitize(prow[po] * inv_a).max(0.0);
                            let sg = sanitize(prow[po + 1] * inv_a).max(0.0);
                            let sb = sanitize(prow[po + 2] * inv_a).max(0.0);
                            let lr = srgb_to_linear(sr);
                            let lg = srgb_to_linear(sg);
                            let lb = srgb_to_linear(sb);
                            let wt = soft_knee_weight(lr, lg, lb, thresh_lin, knee) * a;
                            grow[go] = lr * wt;
                            grow[go + 1] = lg * wt;
                            grow[go + 2] = lb * wt;
                        }
                    }
                });
            }
        });
    } else {
        for (p, g) in src_view.chunks_exact(4).zip(glow_src.data.chunks_exact_mut(3)) {
            let a = sanitize(p[3]).clamp(0.0, 1.0);
            if a <= 1e-6 {
                continue;
            }
            let inv_a = 1.0 / a;
            let lr = srgb_to_linear(sanitize(p[0] * inv_a).max(0.0));
            let lg = srgb_to_linear(sanitize(p[1] * inv_a).max(0.0));
            let lb = srgb_to_linear(sanitize(p[2] * inv_a).max(0.0));
            let wt = soft_knee_weight(lr, lg, lb, thresh_lin, knee) * a;
            g[0] = lr * wt;
            g[1] = lg * wt;
            g[2] = lb * wt;
        }
    }

    // 2. Multi-octave Dual-Kawase bloom pyramid.
    let bloom = blur::dual_kawase_bloom(
        &glow_src,
        &BloomConfig {
            radius,
            falloff_gamma: sanitize(params.falloff_gamma).clamp(0.5, 4.0),
            aspect_ratio: sanitize(params.aspect_ratio).clamp(0.25, 4.0),
            chromatic_spread: sanitize(params.chromatic_spread).clamp(-1.0, 1.0),
        },
    );

    // Precompute tint parameters in linear space.
    let tint_strength = if params.tint_enable {
        sanitize(params.tint_strength).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tint_lin = [
        srgb_to_linear(sanitize(params.tint_color[0]).max(0.0)),
        srgb_to_linear(sanitize(params.tint_color[1]).max(0.0)),
        srgb_to_linear(sanitize(params.tint_color[2]).max(0.0)),
    ];
    let tone_map = params.tone_map;
    let blend_mode = params.blend_mode;
    let glow_only = params.glow_only;
    let unmult = params.unmult;

    // 3. Apply intensity, tint, tone mapping, blend mode, unmult, and dry/wet mix.
    let bloom_data = &bloom.data;
    let composite_row = |p_row: &mut [f32], g_row: &[f32]| {
        for (p, g) in p_row.chunks_exact_mut(4).zip(g_row.chunks_exact(3)) {
            let orig_r = sanitize(p[0]);
            let orig_g = sanitize(p[1]);
            let orig_b = sanitize(p[2]);
            let orig_a = sanitize(p[3]).clamp(0.0, 1.0);

            let mut gr = sanitize(g[0]).max(0.0) * intensity;
            let mut gg = sanitize(g[1]).max(0.0) * intensity;
            let mut gb = sanitize(g[2]).max(0.0) * intensity;

            if tint_strength > 1e-5 {
                let lum = 0.2126 * gr + 0.7152 * gg + 0.0722 * gb;
                let mag = lum.max(gr.max(gg).max(gb) * 0.65);
                let inv_ts = 1.0 - tint_strength;
                gr = gr * inv_ts + tint_lin[0] * mag * tint_strength;
                gg = gg * inv_ts + tint_lin[1] * mag * tint_strength;
                gb = gb * inv_ts + tint_lin[2] * mag * tint_strength;
            }

            gr = apply_tone_map(gr, tone_map);
            gg = apply_tone_map(gg, tone_map);
            gb = apply_tone_map(gb, tone_map);

            let gl_sr = linear_to_srgb(gr);
            let gl_sg = linear_to_srgb(gg);
            let gl_sb = linear_to_srgb(gb);
            let gl_a = gl_sr.max(gl_sg).max(gl_sb).clamp(0.0, 1.0);

            let (comp_r, comp_g, comp_b, comp_a) = if glow_only {
                let a = if unmult { gl_a } else { orig_a };
                (gl_sr, gl_sg, gl_sb, a)
            } else if gr <= 1e-7 && gg <= 1e-7 && gb <= 1e-7 {
                // Exact identity when glow is zero.
                (orig_r, orig_g, orig_b, orig_a)
            } else {
                let (on_r, on_g, on_b) = if orig_a > 1e-6 {
                    let inv_a = 1.0 / orig_a;
                    let src_lr = srgb_to_linear(sanitize(orig_r * inv_a).max(0.0));
                    let src_lg = srgb_to_linear(sanitize(orig_g * inv_a).max(0.0));
                    let src_lb = srgb_to_linear(sanitize(orig_b * inv_a).max(0.0));
                    (
                        linear_to_srgb(blend_linear(src_lr, gr, blend_mode)) * orig_a,
                        linear_to_srgb(blend_linear(src_lg, gg, blend_mode)) * orig_a,
                        linear_to_srgb(blend_linear(src_lb, gb, blend_mode)) * orig_a,
                    )
                } else {
                    (0.0, 0.0, 0.0)
                };
                let inv_a = 1.0 - orig_a;
                let r = on_r + gl_sr * inv_a;
                let g = on_g + gl_sg * inv_a;
                let b = on_b + gl_sb * inv_a;
                let a = if unmult {
                    (orig_a + gl_a * inv_a).clamp(0.0, 1.0)
                } else {
                    orig_a
                };
                (r, g, b, a)
            };

            p[0] = sanitize(orig_r + (comp_r - orig_r) * mix);
            p[1] = sanitize(orig_g + (comp_g - orig_g) * mix);
            p[2] = sanitize(orig_b + (comp_b - orig_b) * mix);
            p[3] = sanitize(orig_a + (comp_a - orig_a) * mix).clamp(0.0, 1.0);
        }
    };

    if use_threads {
        let chunk = h.div_ceil(threads);
        thread::scope(|scope| {
            for (ci, pchunk) in px[..expected].chunks_mut(chunk * w * 4).enumerate() {
                let y0 = ci * chunk;
                let rows = pchunk.len() / (w * 4);
                let gchunk = &bloom_data[y0 * w * 3..(y0 + rows) * w * 3];
                scope.spawn(move || {
                    for ri in 0..rows {
                        composite_row(
                            &mut pchunk[ri * w * 4..(ri + 1) * w * 4],
                            &gchunk[ri * w * 3..(ri + 1) * w * 3],
                        );
                    }
                });
            }
        });
    } else {
        composite_row(&mut px[..expected], bloom_data);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_spot(w: usize, h: usize, val: f32) -> Vec<f32> {
        let mut buf = vec![0.0f32; w * h * 4];
        let cx = w / 2;
        let cy = h / 2;
        for dy in -4i32..=4 {
            for dx in -4i32..=4 {
                if dx * dx + dy * dy <= 16 {
                    let o = (((cy as i32 + dy) as usize) * w + (cx as i32 + dx) as usize) * 4;
                    buf[o] = val;
                    buf[o + 1] = val;
                    buf[o + 2] = val;
                    buf[o + 3] = 1.0;
                }
            }
        }
        buf
    }

    #[test]
    fn mix_zero_is_bit_exact_identity() {
        let src = make_spot(96, 96, 1.5);
        let mut buf = src.clone();
        let params = Params {
            mix: 0.0,
            intensity: 3.0,
            radius: 40.0,
            glow_only: true,
            ..Params::default()
        };
        render(&mut buf, 96, 96, &params).unwrap();
        assert_eq!(buf, src);
    }

    #[test]
    fn intensity_zero_preserves_image() {
        let src = make_spot(64, 64, 0.9);
        let mut buf = src.clone();
        let params = Params {
            intensity: 0.0,
            ..Params::default()
        };
        render(&mut buf, 64, 64, &params).unwrap();
        assert_eq!(buf, src);
    }

    #[test]
    fn threshold_and_soft_knee_behavior() {
        let (w, h) = (64, 64);
        let dim = make_spot(w, h, 0.30);
        let mut buf_hard = dim.clone();
        render(
            &mut buf_hard,
            w,
            h,
            &Params {
                radius: 16.0,
                intensity: 2.0,
                threshold: 0.60,
                threshold_smooth: 0.0,
                tone_map: ToneMap::None,
                glow_only: true,
                ..Params::default()
            },
        )
        .unwrap();
        assert!(buf_hard.iter().step_by(4).all(|&r| r < 1e-6));

        let mut buf_soft = dim.clone();
        render(
            &mut buf_soft,
            w,
            h,
            &Params {
                radius: 16.0,
                intensity: 2.0,
                threshold: 0.50,
                threshold_smooth: 1.0,
                tone_map: ToneMap::None,
                glow_only: true,
                ..Params::default()
            },
        )
        .unwrap();
        let peak_soft = buf_soft.iter().step_by(4).cloned().fold(0.0f32, f32::max);
        assert!(peak_soft > 0.05, "soft knee should pass near-threshold pixels: {peak_soft}");
    }

    #[test]
    fn falloff_gamma_controls_spread() {
        let (w, h) = (192, 192);
        let src = make_spot(w, h, 1.0);
        let mut wide = src.clone();
        let mut tight = src.clone();
        render(
            &mut wide,
            w,
            h,
            &Params {
                radius: 60.0,
                intensity: 2.0,
                threshold: 0.0,
                falloff_gamma: 0.8,
                tone_map: ToneMap::None,
                glow_only: true,
                ..Params::default()
            },
        )
        .unwrap();
        render(
            &mut tight,
            w,
            h,
            &Params {
                radius: 60.0,
                intensity: 2.0,
                threshold: 0.0,
                falloff_gamma: 3.5,
                tone_map: ToneMap::None,
                glow_only: true,
                ..Params::default()
            },
        )
        .unwrap();
        let far_idx = ((h / 2) * w + (w / 2 + 45)) * 4;
        assert!(
            wide[far_idx] > tight[far_idx] * 2.0,
            "low gamma should spread farther: wide={} tight={}",
            wide[far_idx],
            tight[far_idx]
        );
    }

    #[test]
    fn tone_mapping_rolls_off_hdr() {
        let (w, h) = (96, 96);
        let src = make_spot(w, h, 4.0);
        let mut none_b = src.clone();
        let mut rein_b = src.clone();
        let mut aces_b = src.clone();
        let base = Params {
            radius: 16.0,
            intensity: 4.0,
            threshold: 0.0,
            glow_only: true,
            ..Params::default()
        };
        render(&mut none_b, w, h, &Params { tone_map: ToneMap::None, ..base }).unwrap();
        render(&mut rein_b, w, h, &Params { tone_map: ToneMap::Reinhard, ..base }).unwrap();
        render(&mut aces_b, w, h, &Params { tone_map: ToneMap::Aces, ..base }).unwrap();

        let center = ((h / 2) * w + (w / 2)) * 4;
        assert!(none_b[center] > 1.0, "HDR linear should exceed 1.0: {}", none_b[center]);
        assert!(rein_b[center] > 0.5 && rein_b[center] < 1.0, "reinhard={}", rein_b[center]);
        assert!(aces_b[center] > 0.5 && aces_b[center] <= 1.0, "aces={}", aces_b[center]);
    }

    #[test]
    fn unmult_derives_alpha_from_glow_and_keys_black() {
        let (w, h) = (96, 96);
        // Opaque black background with bright white spot.
        let mut src = vec![0.0f32; w * h * 4];
        for i in 0..w * h {
            src[i * 4 + 3] = 1.0;
        }
        let cx = w / 2;
        let cy = h / 2;
        for dy in -2i32..=2 {
            for dx in -2i32..=2 {
                let o = (((cy as i32 + dy) as usize) * w + (cx as i32 + dx) as usize) * 4;
                src[o] = 1.0;
                src[o + 1] = 1.0;
                src[o + 2] = 1.0;
            }
        }
        let mut out_u = src.clone();
        render(
            &mut out_u,
            w,
            h,
            &Params {
                radius: 16.0,
                intensity: 1.5,
                threshold: 0.2,
                glow_only: true,
                unmult: true,
                ..Params::default()
            },
        )
        .unwrap();
        // Far corner should have near-zero alpha (black keyed out), halo should have 0 < a < 1.
        let corner_a = out_u[3];
        let halo_a = out_u[(cy * w + cx + 12) * 4 + 3];
        assert!(corner_a < 0.01, "corner_a={corner_a}");
        assert!(halo_a > 0.02 && halo_a < 0.99, "halo_a={halo_a}");
    }

    #[test]
    fn blend_modes_and_tint_work_and_sanitize_nan() {
        let (w, h) = (96, 96);
        let mut src = make_spot(w, h, 0.9);
        src[0] = f32::NAN;
        src[1] = f32::INFINITY;
        src[2] = f32::NEG_INFINITY;
        src[3] = f32::NAN;

        let mut add_b = src.clone();
        let mut scr_b = src.clone();
        let mut lgt_b = src.clone();
        let p = Params {
            radius: 24.0,
            intensity: 1.5,
            threshold: 0.2,
            tint_enable: true,
            tint_color: [0.1, 0.8, 1.0],
            tint_strength: 1.0,
            tone_map: ToneMap::None,
            ..Params::default()
        };
        render(&mut add_b, w, h, &Params { blend_mode: BlendMode::Add, ..p }).unwrap();
        render(&mut scr_b, w, h, &Params { blend_mode: BlendMode::Screen, ..p }).unwrap();
        render(&mut lgt_b, w, h, &Params { blend_mode: BlendMode::Lighten, ..p }).unwrap();

        for b in [&add_b, &scr_b, &lgt_b] {
            assert!(b.iter().all(|v| v.is_finite()));
        }
        let halo = ((h / 2) * w + (w / 2 + 12)) * 4;
        // Cyan tint => B > G > R.
        assert!(add_b[halo + 2] > add_b[halo], "tint failed: {:?}", &add_b[halo..halo + 3]);
        // On bright center, Add >= Screen >= Lighten.
        let center = ((h / 2) * w + (w / 2)) * 4;
        assert!(add_b[center + 2] >= scr_b[center + 2] - 1e-4);
        assert!(scr_b[center + 2] >= lgt_b[center + 2] - 1e-4);
    }

    #[test]
    fn padding_scales_and_zeros_when_inactive() {
        assert_eq!(padding(&Params { mix: 0.0, ..Params::default() }, 1.0), 0);
        assert_eq!(padding(&Params { intensity: 0.0, ..Params::default() }, 1.0), 0);
        let p1 = padding(&Params::default(), 1.0);
        let p_half = padding(&Params::default(), 0.5);
        assert!(p1 > 100 && p1 <= 1536);
        assert!(p_half < p1 && p_half > 0);
        let p_chroma = padding(&Params { chromatic_spread: 1.0, ..Params::default() }, 1.0);
        assert!(p_chroma > p1);
    }

    #[test]
    fn semi_transparent_bright_edge_preserves_continuity() {
        // Straight white at alpha=0.5 should trigger threshold=0.6 (unlike premul 0.5 which wouldn't).
        let (w, h) = (64, 64);
        let mut buf = vec![0.0f32; w * h * 4];
        let o = ((h / 2) * w + (w / 2)) * 4;
        buf[o] = 0.5;
        buf[o + 1] = 0.5;
        buf[o + 2] = 0.5;
        buf[o + 3] = 0.5;
        render(
            &mut buf,
            w,
            h,
            &Params {
                radius: 12.0,
                intensity: 4.0,
                threshold: 0.6,
                threshold_smooth: 0.0,
                tone_map: ToneMap::None,
                glow_only: true,
                ..Params::default()
            },
        )
        .unwrap();
        let neighbor = buf[((h / 2) * w + (w / 2 + 2)) * 4];
        assert!(neighbor > 0.01, "expected semi-transparent white to glow: {neighbor}");
    }
}
