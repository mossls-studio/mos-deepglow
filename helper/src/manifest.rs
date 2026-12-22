// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! EffectCraft API 2 manifest and flat-parameter mapping for `mos.deepglow`.

use crate::engine::{self, BlendMode, Params, ToneMap};
use serde_json::{json, Value};

// Flat parameter indices (18 f64 slots total).
pub const I_RADIUS: usize = 0;
pub const I_INTENSITY: usize = 1;
pub const I_THRESHOLD: usize = 2;
pub const I_THRESHOLD_SMOOTH: usize = 3;

pub const I_FALLOFF_GAMMA: usize = 4;
pub const I_ASPECT_RATIO: usize = 5;
pub const I_CHROMATIC_SPREAD: usize = 6;

pub const I_TINT_ENABLE: usize = 7;
pub const I_TINT_COLOR_R: usize = 8;
pub const I_TINT_COLOR_G: usize = 9;
pub const I_TINT_COLOR_B: usize = 10;
#[allow(dead_code)]
pub const I_TINT_COLOR_A: usize = 11;
pub const I_TINT_STRENGTH: usize = 12;

pub const I_TONE_MAP: usize = 13;
pub const I_BLEND_MODE: usize = 14;
pub const I_GLOW_ONLY: usize = 15;
pub const I_UNMULT: usize = 16;
pub const I_MIX: usize = 17;

#[inline]
fn get_f(flat: &[f64], idx: usize, default: f32) -> f32 {
    flat.get(idx)
        .copied()
        .filter(|v| v.is_finite())
        .map(|v| v as f32)
        .unwrap_or(default)
}

#[inline]
fn get_b(flat: &[f64], idx: usize, default: bool) -> bool {
    flat.get(idx)
        .copied()
        .filter(|v| v.is_finite())
        .map(|v| v >= 0.5)
        .unwrap_or(default)
}

#[inline]
fn get_i(flat: &[f64], idx: usize, default: i32) -> i32 {
    flat.get(idx)
        .copied()
        .filter(|v| v.is_finite())
        .map(|v| v.round() as i32)
        .unwrap_or(default)
}

pub fn manifest() -> Value {
    json!({
        "api": 2,
        "id": "mos.deepglow",
        "name": "mos_深层辉光",
        "category": "MOS 光效",
        "version": "1.0.0",
        "author": "MOSSLS",
        "description": "物理反平方衰减多层辉光插件：基于 6–8 层 Dual-Kawase 金字塔与线性空间软拐点 HDR 阈值提取，支持纵横比拉伸、RGB 色散扩展、着色、Reinhard / ACES 色调映射、混合模式、仅辉光与 Unmult 透明通道提取。",
        "params": [
            // Top-level main controls
            {"id": "radius", "name": "辉光半径 px", "type": "slider", "default": 80.0, "min": 0.0, "max": 500.0, "sliderMax": 250.0, "decimals": 1},
            {"id": "intensity", "name": "辉光强度", "type": "slider", "default": 1.0, "min": 0.0, "max": 10.0, "sliderMax": 4.0, "decimals": 2},
            {"id": "threshold", "name": "阈值 %", "type": "slider", "default": 40.0, "min": 0.0, "max": 400.0, "sliderMax": 100.0, "decimals": 1},
            {"id": "threshold_smooth", "name": "阈值平滑 %", "type": "slider", "default": 40.0, "min": 0.0, "max": 100.0, "decimals": 1},

            // Optical Falloff
            {"id": "falloff_gamma", "name": "衰减指数", "type": "slider", "default": 2.0, "min": 0.5, "max": 4.0, "decimals": 2, "group": "光学衰减"},
            {"id": "aspect_ratio", "name": "纵横比", "type": "slider", "default": 1.0, "min": 0.25, "max": 4.0, "decimals": 2, "group": "光学衰减"},
            {"id": "chromatic_spread", "name": "色散扩展 %", "type": "slider", "default": 0.0, "min": -100.0, "max": 100.0, "decimals": 1, "group": "光学衰减"},

            // Tint
            {"id": "tint_enable", "name": "启用着色", "type": "checkbox", "default": false, "group": "着色"},
            {"id": "tint_color", "name": "辉光颜色", "type": "color", "default": [1.0, 0.72, 0.38, 1.0], "group": "着色"},
            {"id": "tint_strength", "name": "着色强度 %", "type": "slider", "default": 60.0, "min": 0.0, "max": 100.0, "decimals": 1, "group": "着色"},

            // Tone & Composite
            {"id": "tone_map", "name": "色调映射", "type": "popup", "options": ["无 (线性 HDR)", "Reinhard", "ACES 电影"], "default": 2, "group": "色调与合成"},
            {"id": "blend_mode", "name": "混合模式", "type": "popup", "options": ["相加 (Add)", "滤色 (Screen)", "变亮 (Lighten)"], "default": 0, "group": "色调与合成"},
            {"id": "glow_only", "name": "仅显示辉光", "type": "checkbox", "default": false, "group": "色调与合成"},
            {"id": "unmult", "name": "提取透明通道 (Unmult)", "type": "checkbox", "default": true, "group": "色调与合成"},
            {"id": "mix", "name": "总体混合 %", "type": "slider", "default": 100.0, "min": 0.0, "max": 100.0, "decimals": 1, "group": "色调与合成"}
        ]
    })
}

pub fn parse_params(
    flat: &[f64],
    _texts: &[String],
    _origin: [f64; 2],
    _layer_size: [f64; 2],
    scale: f64,
) -> Params {
    let s = if scale.is_finite() && scale > 0.0 {
        scale as f32
    } else {
        1.0
    };
    Params {
        radius: get_f(flat, I_RADIUS, 80.0).clamp(0.0, 500.0) * s,
        intensity: get_f(flat, I_INTENSITY, 1.0).clamp(0.0, 10.0),
        threshold: (get_f(flat, I_THRESHOLD, 40.0) / 100.0).clamp(0.0, 4.0),
        threshold_smooth: (get_f(flat, I_THRESHOLD_SMOOTH, 40.0) / 100.0).clamp(0.0, 1.0),
        falloff_gamma: get_f(flat, I_FALLOFF_GAMMA, 2.0).clamp(0.5, 4.0),
        aspect_ratio: get_f(flat, I_ASPECT_RATIO, 1.0).clamp(0.25, 4.0),
        chromatic_spread: (get_f(flat, I_CHROMATIC_SPREAD, 0.0) / 100.0).clamp(-1.0, 1.0),
        tint_enable: get_b(flat, I_TINT_ENABLE, false),
        tint_color: [
            get_f(flat, I_TINT_COLOR_R, 1.0).max(0.0),
            get_f(flat, I_TINT_COLOR_G, 0.72).max(0.0),
            get_f(flat, I_TINT_COLOR_B, 0.38).max(0.0),
        ],
        tint_strength: (get_f(flat, I_TINT_STRENGTH, 60.0) / 100.0).clamp(0.0, 1.0),
        tone_map: ToneMap::from_i32(get_i(flat, I_TONE_MAP, 2).clamp(0, 2)),
        blend_mode: BlendMode::from_i32(get_i(flat, I_BLEND_MODE, 0).clamp(0, 2)),
        glow_only: get_b(flat, I_GLOW_ONLY, false),
        unmult: get_b(flat, I_UNMULT, true),
        mix: (get_f(flat, I_MIX, 100.0) / 100.0).clamp(0.0, 1.0),
    }
}

pub fn padding_from_flat(flat: &[f64], scale: f64) -> u32 {
    // Parse with scale = 1.0 because engine::padding applies `scale`.
    let params = parse_params(flat, &[], [0.0, 0.0], [0.0, 0.0], 1.0);
    engine::padding(&params, scale)
}
