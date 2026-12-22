// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! Multi-octave Dual-Kawase bloom pyramid (strictly pure Rust, zero external deps).
//!
//! Features:
//! - Energy-conserving 5-tap Dual-Kawase downsample and 8-tap Dual-Kawase upsample with
//!   clamp-to-zero borders so padded canvas edges decay smoothly to black.
//! - Anamorphic aspect stretch via exact separable fractional-coverage area downsampling
//!   (conserves energy of 1px lines without shimmer or aliasing) and bilinear upsampling.
//! - 6 to 8 octaves chosen dynamically from the scaled radius, with continuous smoothstep
//!   windowing so dragging `radius` produces zero discrete octave pops.
//! - Physical inverse-square / power-law falloff weighting: normalized octaves carry weight
//!   `w_i ∝ r_i^(2 - falloff_gamma)` (mathematically equivalent to unnormalized area-summed
//!   octaves weighted by `1 / r_i^falloff_gamma`), normalized so `∑ w_i = 1.0`.
//! - Shared pyramid with independent per-channel RGB octave weights for chromatic glow spread
//!   (white uniform regions stay pure white while point sources and edges disperse smoothly).

use std::thread;

const MIN_PARALLEL_ROWS: usize = 64;
const MIN_PARALLEL_PIXELS: usize = 16_384;
const BASE_DS_THRESHOLD: f32 = 280.0;

#[derive(Clone)]
pub struct RgbBuf {
    pub w: usize,
    pub h: usize,
    pub data: Vec<f32>, // interleaved RGB, length w * h * 3
}

impl RgbBuf {
    pub fn zeros(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            data: vec![0.0; w * h * 3],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BloomConfig {
    /// Scaled glow radius in buffer pixels (before aspect/chromatic scaling).
    pub radius: f32,
    /// Physical falloff exponent (2.0 = inverse-square 1/r^2).
    pub falloff_gamma: f32,
    /// Anamorphic horizontal-to-vertical stretch ratio (0.25..4.0).
    pub aspect_ratio: f32,
    /// Chromatic RGB radius spread in [-1.0, 1.0] (positive = wider red, tighter blue).
    pub chromatic_spread: f32,
}

fn threads_for(w: usize, h: usize) -> usize {
    if h < MIN_PARALLEL_ROWS || w * h < MIN_PARALLEL_PIXELS {
        return 1;
    }
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(h)
        .max(1)
}

/// Precomputed 1D exact fractional-coverage box filter spans for energy-conserving downsampling.
struct Span1D {
    start: usize,
    end: usize, // exclusive
    first_w: f32,
    last_w: f32,
    inv_len: f32,
}

fn build_box_spans(src_len: usize, dst_len: usize) -> Vec<Span1D> {
    let scale = src_len as f32 / dst_len as f32;
    let mut spans = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        let u0 = i as f32 * scale;
        let u1 = ((i + 1) as f32 * scale).min(src_len as f32);
        let start = (u0.floor() as usize).min(src_len - 1);
        let end = (u1.ceil() as usize).clamp(start + 1, src_len);
        let len = (u1 - u0).max(1e-6);
        let (first_w, last_w) = if end == start + 1 {
            (len, 0.0)
        } else {
            (
                ((start + 1) as f32 - u0).max(0.0),
                (u1 - (end - 1) as f32).max(0.0),
            )
        };
        spans.push(Span1D {
            start,
            end,
            first_w,
            last_w,
            inv_len: 1.0 / len,
        });
    }
    spans
}

fn resample_down_x(src: &RgbBuf, dst_w: usize) -> RgbBuf {
    if dst_w == src.w {
        return src.clone();
    }
    let spans = build_box_spans(src.w, dst_w);
    let mut dst = RgbBuf::zeros(dst_w, src.h);
    let threads = threads_for(dst_w, src.h);
    let chunk = src.h.div_ceil(threads);
    let sw = src.w;
    let src_data = &src.data;

    thread::scope(|scope| {
        for (ci, out_chunk) in dst.data.chunks_mut(chunk * dst_w * 3).enumerate() {
            let y0 = ci * chunk;
            let spans = &spans;
            scope.spawn(move || {
                let rows = out_chunk.len() / (dst_w * 3);
                for ri in 0..rows {
                    let srow = &src_data[(y0 + ri) * sw * 3..(y0 + ri + 1) * sw * 3];
                    let drow = &mut out_chunk[ri * dst_w * 3..(ri + 1) * dst_w * 3];
                    for (x, sp) in spans.iter().enumerate() {
                        let o0 = sp.start * 3;
                        let mut r = srow[o0] * sp.first_w;
                        let mut g = srow[o0 + 1] * sp.first_w;
                        let mut b = srow[o0 + 2] * sp.first_w;
                        if sp.end > sp.start + 1 {
                            for sx in (sp.start + 1)..(sp.end - 1) {
                                let o = sx * 3;
                                r += srow[o];
                                g += srow[o + 1];
                                b += srow[o + 2];
                            }
                            let ol = (sp.end - 1) * 3;
                            r += srow[ol] * sp.last_w;
                            g += srow[ol + 1] * sp.last_w;
                            b += srow[ol + 2] * sp.last_w;
                        }
                        let doff = x * 3;
                        drow[doff] = r * sp.inv_len;
                        drow[doff + 1] = g * sp.inv_len;
                        drow[doff + 2] = b * sp.inv_len;
                    }
                }
            });
        }
    });
    dst
}

fn resample_down_y(src: &RgbBuf, dst_h: usize) -> RgbBuf {
    if dst_h == src.h {
        return src.clone();
    }
    let spans = build_box_spans(src.h, dst_h);
    let mut dst = RgbBuf::zeros(src.w, dst_h);
    let threads = threads_for(src.w, dst_h);
    let chunk = dst_h.div_ceil(threads);
    let w = src.w;
    let stride = w * 3;
    let src_data = &src.data;

    thread::scope(|scope| {
        for (ci, out_chunk) in dst.data.chunks_mut(chunk * stride).enumerate() {
            let y0 = ci * chunk;
            let spans = &spans;
            scope.spawn(move || {
                let rows = out_chunk.len() / stride;
                for ri in 0..rows {
                    let sp = &spans[y0 + ri];
                    let drow = &mut out_chunk[ri * stride..(ri + 1) * stride];
                    let s0 = &src_data[sp.start * stride..(sp.start + 1) * stride];
                    for (d, &s) in drow.iter_mut().zip(s0.iter()) {
                        *d = s * sp.first_w;
                    }
                    if sp.end > sp.start + 1 {
                        for sy in (sp.start + 1)..(sp.end - 1) {
                            let srow = &src_data[sy * stride..(sy + 1) * stride];
                            for (d, &s) in drow.iter_mut().zip(srow.iter()) {
                                *d += s;
                            }
                        }
                        let sl = &src_data[(sp.end - 1) * stride..sp.end * stride];
                        for (d, &s) in drow.iter_mut().zip(sl.iter()) {
                            *d += s * sp.last_w;
                        }
                    }
                    let inv = sp.inv_len;
                    for d in drow.iter_mut() {
                        *d *= inv;
                    }
                }
            });
        }
    });
    dst
}

fn resample_down_separable(src: &RgbBuf, dst_w: usize, dst_h: usize) -> RgbBuf {
    if dst_w == src.w && dst_h == src.h {
        return src.clone();
    }
    if dst_w == src.w {
        return resample_down_y(src, dst_h);
    }
    if dst_h == src.h {
        return resample_down_x(src, dst_w);
    }
    let tmp = resample_down_x(src, dst_w);
    resample_down_y(&tmp, dst_h)
}

fn build_bilinear_table(src_len: usize, dst_len: usize) -> Vec<(usize, usize, f32)> {
    let scale = src_len as f32 / dst_len as f32;
    let mut table = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        let f = ((i as f32 + 0.5) * scale - 0.5).clamp(0.0, (src_len - 1) as f32);
        let i0 = f.floor() as usize;
        let i1 = (i0 + 1).min(src_len - 1);
        table.push((i0, i1, f - i0 as f32));
    }
    table
}

/// Bilinear upsample with clamp-to-edge boundaries back to full resolution `(dst_w, dst_h)`.
fn upsample_bilinear(src: &RgbBuf, dst_w: usize, dst_h: usize) -> RgbBuf {
    if src.w == dst_w && src.h == dst_h {
        return src.clone();
    }
    let xs = build_bilinear_table(src.w, dst_w);
    let ys = build_bilinear_table(src.h, dst_h);
    let mut dst = RgbBuf::zeros(dst_w, dst_h);
    let threads = threads_for(dst_w, dst_h);
    let chunk = dst_h.div_ceil(threads);
    let sw = src.w;
    let src_data = &src.data;

    thread::scope(|scope| {
        for (ci, out_chunk) in dst.data.chunks_mut(chunk * dst_w * 3).enumerate() {
            let y0 = ci * chunk;
            let xs = &xs;
            let ys = &ys;
            scope.spawn(move || {
                let rows = out_chunk.len() / (dst_w * 3);
                for ri in 0..rows {
                    let (iy0, iy1, wy) = ys[y0 + ri];
                    let wy0 = 1.0 - wy;
                    let r0 = &src_data[iy0 * sw * 3..(iy0 + 1) * sw * 3];
                    let r1 = &src_data[iy1 * sw * 3..(iy1 + 1) * sw * 3];
                    let drow = &mut out_chunk[ri * dst_w * 3..(ri + 1) * dst_w * 3];
                    for (x, &(ix0, ix1, wx)) in xs.iter().enumerate() {
                        let wx0 = 1.0 - wx;
                        let o0 = ix0 * 3;
                        let o1 = ix1 * 3;
                        let d = x * 3;
                        drow[d] = (r0[o0] * wx0 + r0[o1] * wx) * wy0
                            + (r1[o0] * wx0 + r1[o1] * wx) * wy;
                        drow[d + 1] = (r0[o0 + 1] * wx0 + r0[o1 + 1] * wx) * wy0
                            + (r1[o0 + 1] * wx0 + r1[o1 + 1] * wx) * wy;
                        drow[d + 2] = (r0[o0 + 2] * wx0 + r0[o1 + 2] * wx) * wy0
                            + (r1[o0 + 2] * wx0 + r1[o1 + 2] * wx) * wy;
                    }
                }
            });
        }
    });
    dst
}

/// Bilinear RGB sample with clamp-to-zero border (light fades out naturally into space).
#[inline]
fn sample_zero(src: &[f32], w: usize, h: usize, x: f32, y: f32) -> [f32; 3] {
    let fx = x.floor();
    let fy = y.floor();
    let ix0 = fx as i64;
    let iy0 = fy as i64;
    let tx = x - fx;
    let ty = y - fy;
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let wi = w as i64;
    let hi = h as i64;
    let mut r = 0.0f32;
    let mut g = 0.0f32;
    let mut b = 0.0f32;

    if iy0 >= 0 && iy0 < hi {
        let row = (iy0 as usize) * w;
        if ix0 >= 0 && ix0 < wi {
            let o = (row + ix0 as usize) * 3;
            r += src[o] * w00;
            g += src[o + 1] * w00;
            b += src[o + 2] * w00;
        }
        if ix0 + 1 >= 0 && ix0 + 1 < wi {
            let o = (row + (ix0 + 1) as usize) * 3;
            r += src[o] * w10;
            g += src[o + 1] * w10;
            b += src[o + 2] * w10;
        }
    }
    if iy0 + 1 >= 0 && iy0 + 1 < hi {
        let row = ((iy0 + 1) as usize) * w;
        if ix0 >= 0 && ix0 < wi {
            let o = (row + ix0 as usize) * 3;
            r += src[o] * w01;
            g += src[o + 1] * w01;
            b += src[o + 2] * w01;
        }
        if ix0 + 1 >= 0 && ix0 + 1 < wi {
            let o = (row + (ix0 + 1) as usize) * 3;
            r += src[o] * w11;
            g += src[o + 1] * w11;
            b += src[o + 2] * w11;
        }
    }
    [r, g, b]
}

/// Classic 5-tap Dual-Kawase downsample (weight sum = (4 + 1 + 1 + 1 + 1) / 8 = 1.0).
fn kawase_downsample(src: &RgbBuf, dst_w: usize, dst_h: usize) -> RgbBuf {
    let mut dst = RgbBuf::zeros(dst_w, dst_h);
    let sx = src.w as f32 / dst_w as f32;
    let sy = src.h as f32 / dst_h as f32;
    let hx = 1.0f32;
    let hy = 1.0f32;
    let sw = src.w;
    let sh = src.h;
    let sdata = &src.data;
    let threads = threads_for(dst_w, dst_h);
    let chunk = dst_h.div_ceil(threads);

    thread::scope(|scope| {
        for (ci, out_chunk) in dst.data.chunks_mut(chunk * dst_w * 3).enumerate() {
            let y0 = ci * chunk;
            scope.spawn(move || {
                let rows = out_chunk.len() / (dst_w * 3);
                for ri in 0..rows {
                    let cy = (y0 + ri) as f32 * sy + 0.5 * sy - 0.5;
                    let drow = &mut out_chunk[ri * dst_w * 3..(ri + 1) * dst_w * 3];
                    for x in 0..dst_w {
                        let cx = x as f32 * sx + 0.5 * sx - 0.5;
                        let c = sample_zero(sdata, sw, sh, cx, cy);
                        let tl = sample_zero(sdata, sw, sh, cx - hx, cy - hy);
                        let tr = sample_zero(sdata, sw, sh, cx + hx, cy - hy);
                        let bl = sample_zero(sdata, sw, sh, cx - hx, cy + hy);
                        let br = sample_zero(sdata, sw, sh, cx + hx, cy + hy);
                        let o = x * 3;
                        drow[o] = (c[0] * 4.0 + tl[0] + tr[0] + bl[0] + br[0]) * 0.125;
                        drow[o + 1] = (c[1] * 4.0 + tl[1] + tr[1] + bl[1] + br[1]) * 0.125;
                        drow[o + 2] = (c[2] * 4.0 + tl[2] + tr[2] + bl[2] + br[2]) * 0.125;
                    }
                }
            });
        }
    });
    dst
}

/// Classic 8-tap Dual-Kawase upsample (weight sum = (4*1 + 4*2) / 12 = 1.0).
/// Computes `dst[p] = upsample(src)[p] + add_rgb[i] * add_src[p]` when `add_src` is `Some`.
fn kawase_upsample_add(
    src: &RgbBuf,
    dst_w: usize,
    dst_h: usize,
    add_src: Option<&RgbBuf>,
    add_w: [f32; 3],
) -> RgbBuf {
    let mut dst = RgbBuf::zeros(dst_w, dst_h);
    let sx = src.w as f32 / dst_w as f32;
    let sy = src.h as f32 / dst_h as f32;
    let hx = 0.5f32;
    let hy = 0.5f32;
    let sw = src.w;
    let sh = src.h;
    let sdata = &src.data;
    let add_data = add_src.map(|b| b.data.as_slice());
    let inv12 = 1.0f32 / 12.0;
    let threads = threads_for(dst_w, dst_h);
    let chunk = dst_h.div_ceil(threads);

    thread::scope(|scope| {
        for (ci, out_chunk) in dst.data.chunks_mut(chunk * dst_w * 3).enumerate() {
            let y0 = ci * chunk;
            scope.spawn(move || {
                let rows = out_chunk.len() / (dst_w * 3);
                for ri in 0..rows {
                    let y = y0 + ri;
                    let cy = y as f32 * sy + 0.5 * sy - 0.5;
                    let drow = &mut out_chunk[ri * dst_w * 3..(ri + 1) * dst_w * 3];
                    let arow = add_data.map(|ad| &ad[y * dst_w * 3..(y + 1) * dst_w * 3]);
                    for x in 0..dst_w {
                        let cx = x as f32 * sx + 0.5 * sx - 0.5;
                        let l = sample_zero(sdata, sw, sh, cx - 2.0 * hx, cy);
                        let r = sample_zero(sdata, sw, sh, cx + 2.0 * hx, cy);
                        let u = sample_zero(sdata, sw, sh, cx, cy - 2.0 * hy);
                        let d = sample_zero(sdata, sw, sh, cx, cy + 2.0 * hy);
                        let tl = sample_zero(sdata, sw, sh, cx - hx, cy - hy);
                        let tr = sample_zero(sdata, sw, sh, cx + hx, cy - hy);
                        let bl = sample_zero(sdata, sw, sh, cx - hx, cy + hy);
                        let br = sample_zero(sdata, sw, sh, cx + hx, cy + hy);
                        let o = x * 3;
                        let mut vr = (l[0] + r[0] + u[0] + d[0] + 2.0 * (tl[0] + tr[0] + bl[0] + br[0])) * inv12;
                        let mut vg = (l[1] + r[1] + u[1] + d[1] + 2.0 * (tl[1] + tr[1] + bl[1] + br[1])) * inv12;
                        let mut vb = (l[2] + r[2] + u[2] + d[2] + 2.0 * (tl[2] + tr[2] + bl[2] + br[2])) * inv12;
                        if let Some(ar) = arow {
                            vr += ar[o] * add_w[0];
                            vg += ar[o + 1] * add_w[1];
                            vb += ar[o + 2] * add_w[2];
                        }
                        drow[o] = vr;
                        drow[o + 1] = vg;
                        drow[o + 2] = vb;
                    }
                }
            });
        }
    });
    dst
}

/// Choose 6–8 octaves dynamically from the effective grid radius.
pub fn octave_count(radius: f32) -> usize {
    if radius <= 48.0 {
        6
    } else if radius <= 160.0 {
        7
    } else {
        8
    }
}

/// Compute normalized physical inverse-square / power-law weights across `levels` octaves
/// (`1..=levels`), where level `i` has characteristic radius `r_i = 2^i` in grid pixels.
///
/// Each Dual-Kawase level preserves DC brightness (normalized average), so equal weights
/// across octaves yield natural `1/d^2` inverse-square falloff for point sources.
/// Exponentiating by `r_i^(2.0 - gamma)` generalizes this cleanly to arbitrary `gamma`
/// (equivalent to unnormalized area-integrated octaves weighted by `1 / r_i^gamma`),
/// and smoothstep windowing fades octaves cleanly above `eff_radius` with zero slider pops.
fn compute_octave_weights(levels: usize, eff_radius: f32, gamma: f32) -> Vec<f32> {
    if levels == 0 {
        return Vec::new();
    }
    let g = gamma.clamp(0.5, 4.0);
    let r_lim = eff_radius.max(0.01);
    let mut w = Vec::with_capacity(levels);
    let mut sum = 0.0f32;
    for i in 1..=levels {
        let r_i = 2.0f32.powi(i as i32);
        let win = if i == 1 {
            1.0
        } else {
            let t = ((r_i - 0.7 * r_lim) / (0.9 * r_lim).max(1e-4)).clamp(0.0, 1.0);
            1.0 - t * t * (3.0 - 2.0 * t)
        };
        let raw = r_i.powf(2.0 - g) * win;
        w.push(raw);
        sum += raw;
    }
    let inv = if sum > 1e-8 { 1.0 / sum } else { 0.0 };
    for v in &mut w {
        *v *= inv;
    }
    w
}

/// Compute per-channel scaled bloom radii `(r_red, r_green, r_blue)` in buffer pixels.
pub fn chromatic_radii(radius: f32, chromatic_spread: f32) -> (f32, f32, f32) {
    let cs = chromatic_spread.clamp(-1.0, 1.0) * 0.8;
    if cs.abs() < 1e-5 {
        (radius, radius, radius)
    } else {
        (
            radius * 2.0f32.powf(cs),
            radius,
            radius * 2.0f32.powf(-cs),
        )
    }
}

/// Compute required aspect-compensated pyramid base dimensions `(grid_w, grid_h, grid_r_scale)`
/// where `base_ds >= 1.0` smoothly engages above `BASE_DS_THRESHOLD` so huge radii remain fast
/// and continue growing smoothly up to 500+ px within 8 octaves.
fn grid_params(w: usize, h: usize, max_radius: f32, aspect_ratio: f32) -> (usize, usize, f32) {
    let aspect = aspect_ratio.clamp(0.25, 4.0);
    let aspect_sqrt = aspect.sqrt();
    // Geometric mean radius in aspect-compensated grid coordinates (where shorter axis stays 1x).
    let r_aspect_grid = max_radius / aspect_sqrt.max(1.0 / aspect_sqrt);
    let base_ds = (r_aspect_grid / BASE_DS_THRESHOLD).max(1.0);

    let (ds_x, ds_y) = if aspect >= 1.0 {
        (base_ds * aspect, base_ds)
    } else {
        (base_ds, base_ds / aspect)
    };
    let grid_w = ((w as f32) / ds_x).ceil().max(1.0) as usize;
    let grid_h = ((h as f32) / ds_y).ceil().max(1.0) as usize;
    let grid_w = grid_w.min(w);
    let grid_h = grid_h.min(h);
    // Scale converting original buffer radius into aspect-compensated grid pixels.
    let grid_r_scale = 1.0 / (base_ds * aspect_sqrt.max(1.0 / aspect_sqrt));
    (grid_w, grid_h, grid_r_scale)
}

/// Run the full multi-octave Dual-Kawase bloom pyramid on an extracted linear HDR RGB buffer.
pub fn dual_kawase_bloom(src: &RgbBuf, cfg: &BloomConfig) -> RgbBuf {
    let w = src.w;
    let h = src.h;
    if w == 0 || h == 0 || cfg.radius <= 0.05 {
        return RgbBuf::zeros(w, h);
    }

    let aspect = cfg.aspect_ratio.clamp(0.25, 4.0);
    let (rr, rg, rb) = chromatic_radii(cfg.radius, cfg.chromatic_spread);
    let max_r = rr.max(rg).max(rb);

    let (grid_w, grid_h, r_scale) = grid_params(w, h, max_r, aspect);
    let gr_r = rr * r_scale;
    let gr_g = rg * r_scale;
    let gr_b = rb * r_scale;
    let gr_max = gr_r.max(gr_g).max(gr_b);

    let target_octaves = octave_count(gr_max);

    // Build level 0 (exact fractional-area resample if aspect != 1 or huge radius > BASE_DS_THRESHOLD)
    let level0 = resample_down_separable(src, grid_w, grid_h);

    // Build Dual-Kawase downsample pyramid (levels 1..=actual_octaves).
    // Stop early if dimensions reach 2x2 so axes do not collapse to degenerate 1px lines.
    let mut pyramid: Vec<RgbBuf> = Vec::with_capacity(target_octaves);
    let mut prev = &level0;
    for _ in 0..target_octaves {
        if prev.w <= 2 && prev.h <= 2 {
            break;
        }
        let nw = prev.w.div_ceil(2).max(1);
        let nh = prev.h.div_ceil(2).max(1);
        pyramid.push(kawase_downsample(prev, nw, nh));
        prev = pyramid.last().unwrap();
    }

    if pyramid.is_empty() {
        return upsample_bilinear(&level0, w, h);
    }

    let actual_levels = pyramid.len();
    let wr = compute_octave_weights(actual_levels, gr_r, cfg.falloff_gamma);
    let wg = compute_octave_weights(actual_levels, gr_g, cfg.falloff_gamma);
    let wb = compute_octave_weights(actual_levels, gr_b, cfg.falloff_gamma);

    // Trim top levels where all 3 channel weights are effectively zero to skip dead work.
    let mut top = actual_levels;
    while top > 1 && wr[top - 1] < 1e-6 && wg[top - 1] < 1e-6 && wb[top - 1] < 1e-6 {
        top -= 1;
    }

    // Progressive Dual-Kawase upsample + per-channel weighted octave accumulation.
    let last = &pyramid[top - 1];
    let mut acc = RgbBuf::zeros(last.w, last.h);
    let tw = [wr[top - 1], wg[top - 1], wb[top - 1]];
    for (dst_px, src_px) in acc.data.chunks_exact_mut(3).zip(last.data.chunks_exact(3)) {
        dst_px[0] = src_px[0] * tw[0];
        dst_px[1] = src_px[1] * tw[1];
        dst_px[2] = src_px[2] * tw[2];
    }

    for i in (0..(top - 1)).rev() {
        let lvl = &pyramid[i];
        let w_rgb = [wr[i], wg[i], wb[i]];
        acc = kawase_upsample_add(&acc, lvl.w, lvl.h, Some(lvl), w_rgb);
    }

    // Final upsample from level 1 back to level 0 resolution, then to full buffer (w, h).
    let bloom_grid = kawase_upsample_add(&acc, grid_w, grid_h, None, [0.0, 0.0, 0.0]);
    let mut out = upsample_bilinear(&bloom_grid, w, h);

    // Smoothly ramp tiny sub-2px radii from 0 to full strength so radius=0 -> >0 never pops.
    if cfg.radius < 2.0 {
        let fade = (cfg.radius / 2.0).clamp(0.0, 1.0);
        for v in &mut out.data {
            *v *= fade;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum_channel(buf: &RgbBuf, c: usize) -> f64 {
        buf.data.iter().skip(c).step_by(3).map(|&v| v as f64).sum()
    }

    #[test]
    fn octave_count_scales_6_to_8() {
        assert_eq!(octave_count(10.0), 6);
        assert_eq!(octave_count(48.0), 6);
        assert_eq!(octave_count(80.0), 7);
        assert_eq!(octave_count(160.0), 7);
        assert_eq!(octave_count(220.0), 8);
        assert_eq!(octave_count(500.0), 8);
    }

    #[test]
    fn weights_sum_to_one_for_all_gammas() {
        for &gamma in &[0.5f32, 1.0, 2.0, 3.0, 4.0] {
            for &r in &[1.0f32, 10.0, 48.0, 100.0, 250.0, 500.0] {
                let w = compute_octave_weights(octave_count(r), r, gamma);
                let s: f32 = w.iter().sum();
                assert!(
                    (s - 1.0).abs() < 1e-4,
                    "gamma={gamma} r={r} sum={s}"
                );
                assert!(w.iter().all(|&v| v >= 0.0 && v.is_finite()));
            }
        }
    }

    #[test]
    fn flat_field_energy_conservation_and_no_nan() {
        let (w, h) = (128, 128);
        let mut src = RgbBuf::zeros(w, h);
        for px in src.data.chunks_exact_mut(3) {
            px[0] = 1.0;
            px[1] = 0.5;
            px[2] = 0.25;
        }
        let cfg = BloomConfig {
            radius: 24.0,
            falloff_gamma: 2.0,
            aspect_ratio: 1.0,
            chromatic_spread: 0.5,
        };
        let out = dual_kawase_bloom(&src, &cfg);
        assert!(out.data.iter().all(|v| v.is_finite() && *v >= 0.0));
        // Center pixel should be very close to input values (exact energy conservation).
        let o = ((h / 2) * w + (w / 2)) * 3;
        assert!((out.data[o] - 1.0).abs() < 0.05, "r={}", out.data[o]);
        assert!((out.data[o + 1] - 0.5).abs() < 0.03, "g={}", out.data[o + 1]);
        assert!((out.data[o + 2] - 0.25).abs() < 0.02, "b={}", out.data[o + 2]);
    }

    #[test]
    fn impulse_is_symmetric_and_conserves_energy() {
        let (w, h) = (192, 192);
        let mut src = RgbBuf::zeros(w, h);
        let cx = w / 2;
        let cy = h / 2;
        let o = (cy * w + cx) * 3;
        src.data[o] = 100.0;
        src.data[o + 1] = 100.0;
        src.data[o + 2] = 100.0;
        let cfg = BloomConfig {
            radius: 20.0,
            falloff_gamma: 2.0,
            aspect_ratio: 1.0,
            chromatic_spread: 0.0,
        };
        let out = dual_kawase_bloom(&src, &cfg);
        let energy_in = sum_channel(&src, 0);
        let energy_out = sum_channel(&out, 0);
        let rel = (energy_out - energy_in).abs() / energy_in;
        assert!(rel < 0.08, "energy_in={energy_in} energy_out={energy_out}");
        // Horizontal and vertical profiles at +12px vs -12px should match closely.
        let right = out.data[(cy * w + cx + 12) * 3];
        let left = out.data[(cy * w + cx - 12) * 3];
        let down = out.data[((cy + 12) * w + cx) * 3];
        let up = out.data[((cy - 12) * w + cx) * 3];
        assert!(right > 0.001, "expected visible halo at +12px");
        assert!((right - left).abs() / right.max(left) < 0.15, "left={left} right={right}");
        assert!((down - up).abs() / down.max(up) < 0.15, "up={up} down={down}");
        assert!((right - down).abs() / right.max(down) < 0.15, "right={right} down={down}");
    }

    #[test]
    fn anamorphic_aspect_stretches_correctly() {
        let (w, h) = (256, 256);
        let mut src = RgbBuf::zeros(w, h);
        let cx = w / 2;
        let cy = h / 2;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let o = (((cy as i32 + dy) as usize) * w + (cx as i32 + dx) as usize) * 3;
                src.data[o] = 10.0;
                src.data[o + 1] = 10.0;
                src.data[o + 2] = 10.0;
            }
        }
        let wide = dual_kawase_bloom(
            &src,
            &BloomConfig {
                radius: 30.0,
                falloff_gamma: 2.0,
                aspect_ratio: 3.0,
                chromatic_spread: 0.0,
            },
        );
        let horiz = wide.data[(cy * w + cx + 28) * 3];
        let vert = wide.data[((cy + 28) * w + cx) * 3];
        assert!(horiz > vert * 2.0, "wide: horiz={horiz} vert={vert}");

        let tall = dual_kawase_bloom(
            &src,
            &BloomConfig {
                radius: 30.0,
                falloff_gamma: 2.0,
                aspect_ratio: 1.0 / 3.0,
                chromatic_spread: 0.0,
            },
        );
        let horiz_t = tall.data[(cy * w + cx + 28) * 3];
        let vert_t = tall.data[((cy + 28) * w + cx) * 3];
        assert!(vert_t > horiz_t * 2.0, "tall: horiz={horiz_t} vert={vert_t}");
    }

    #[test]
    fn chromatic_spread_disperses_red_wider_than_blue() {
        let (w, h) = (256, 256);
        let mut src = RgbBuf::zeros(w, h);
        let cx = w / 2;
        let cy = h / 2;
        let o = (cy * w + cx) * 3;
        src.data[o] = 50.0;
        src.data[o + 1] = 50.0;
        src.data[o + 2] = 50.0;
        let out = dual_kawase_bloom(
            &src,
            &BloomConfig {
                radius: 36.0,
                falloff_gamma: 2.0,
                aspect_ratio: 1.0,
                chromatic_spread: 1.0,
            },
        );
        // Far outer halo should be red-dominant; tight inner halo should be blue-dominant.
        let inner = (cy * w + cx + 2) * 3;
        let outer = (cy * w + cx + 36) * 3;
        assert!(
            out.data[inner + 2] > out.data[inner],
            "inner expected B>R: r={} b={}",
            out.data[inner],
            out.data[inner + 2]
        );
        assert!(
            out.data[outer] > out.data[outer + 2],
            "outer expected R>B: r={} b={}",
            out.data[outer],
            out.data[outer + 2]
        );
    }

    #[test]
    fn zero_radius_and_tiny_frames_are_safe() {
        let src = RgbBuf {
            w: 1,
            h: 1,
            data: vec![1.0, 2.0, 3.0],
        };
        let z = dual_kawase_bloom(
            &src,
            &BloomConfig {
                radius: 0.0,
                falloff_gamma: 2.0,
                aspect_ratio: 1.0,
                chromatic_spread: 0.0,
            },
        );
        assert_eq!(z.data, vec![0.0, 0.0, 0.0]);
        let one = dual_kawase_bloom(
            &src,
            &BloomConfig {
                radius: 20.0,
                falloff_gamma: 2.0,
                aspect_ratio: 2.0,
                chromatic_spread: 0.5,
            },
        );
        assert!(one.data.iter().all(|v| v.is_finite()));
    }
}
