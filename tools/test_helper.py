#!/usr/bin/env python3
"""mos_深层辉光 (mos.deepglow) v1.0.0 协议、算法与 EffectCraft 端到端验证脚本。

用法：
  python3 tools/test_helper.py [effectcraft-helper-mos-deepglow 路径]
"""

import array
import json
import math
import os
import queue
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

PROTO = 1
EFFECT = "mos.deepglow"
HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT_DIR = os.path.join(HERE, "tests", "out")
EC_CLI = "/run/media/koggua/43B58C294509EAD9/ruanjian/EffectCraft/effectcraft-cli"

IDX = {
    "radius": 0,
    "intensity": 1,
    "threshold": 2,
    "threshold_smooth": 3,
    "falloff_gamma": 4,
    "aspect_ratio": 5,
    "chromatic_spread": 6,
    "tint_enable": 7,
    "tint_r": 8,
    "tint_g": 9,
    "tint_b": 10,
    "tint_a": 11,
    "tint_strength": 12,
    "tone_map": 13,
    "blend_mode": 14,
    "glow_only": 15,
    "unmult": 16,
    "mix": 17,
}


class Helper:
    def __init__(self, exe, env_extra=None):
        env = dict(os.environ)
        if env_extra:
            env.update(env_extra)
        self.proc = subprocess.Popen(
            [exe, "--effectcraft-helper"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            bufsize=0,
            env=env,
        )
        self.q = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for raw in self.proc.stdout:
            line = raw.decode("utf-8", "replace").strip()
            if not line:
                continue
            if line.startswith("@ec-helper "):
                line = line[len("@ec-helper "):]
            else:
                continue
            try:
                self.q.put(json.loads(line))
            except ValueError:
                self.q.put({"op": "@@raw", "line": line})

    def send(self, obj):
        self.proc.stdin.write((json.dumps(obj) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def recv(self, timeout=30.0):
        return self.q.get(timeout=timeout)

    def close(self):
        try:
            self.send({"op": "shutdown"})
        except OSError:
            pass
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()


def make_params(**overrides):
    # Matches 18 f64 slots in helper/src/manifest.rs
    p = [
        80.0, 1.0, 40.0, 40.0,          # 0..3: radius, intensity, threshold, threshold_smooth
        2.0, 1.0, 0.0,                  # 4..6: falloff_gamma, aspect_ratio, chromatic_spread
        0.0, 1.0, 0.72, 0.38, 1.0, 60.0,# 7..12: tint_enable, tint_color RGBA, tint_strength
        2.0, 0.0, 0.0, 1.0, 100.0,      # 13..17: tone_map, blend_mode, glow_only, unmult, mix
    ]
    for k, v in overrides.items():
        if k == "tint_color":
            p[8], p[9], p[10], p[11] = [float(x) for x in v]
        else:
            p[IDX[k]] = float(v)
    return p


def write_frame(fh, offset, floats):
    arr = array.array("f", floats)
    if sys.byteorder != "little":
        arr.byteswap()
    fh.seek(offset)
    fh.write(arr.tobytes())
    fh.flush()


def read_frame(fh, offset, n_floats):
    fh.seek(offset)
    raw = fh.read(n_floats * 4)
    arr = array.array("f")
    arr.frombytes(raw)
    if sys.byteorder != "little":
        arr.byteswap()
    return arr


def save_png(path, w, h, premul_rgba, bg=(0.03, 0.04, 0.07), keep_alpha=False):
    rows = bytearray()
    for y in range(h):
        rows.append(0)
        row_off = y * w * 4
        for x in range(w):
            o = row_off + x * 4
            r = premul_rgba[o]
            g = premul_rgba[o + 1]
            b = premul_rgba[o + 2]
            a = max(0.0, min(1.0, premul_rgba[o + 3]))
            if keep_alpha:
                if a > 1e-5:
                    cr = max(0.0, min(1.0, r / a))
                    cg = max(0.0, min(1.0, g / a))
                    cb = max(0.0, min(1.0, b / a))
                else:
                    cr = cg = cb = 0.0
                rows.append(int(round(cr * 255)))
                rows.append(int(round(cg * 255)))
                rows.append(int(round(cb * 255)))
                rows.append(int(round(a * 255)))
            else:
                inv = 1.0 - a
                cr = max(0.0, min(1.0, r + bg[0] * inv))
                cg = max(0.0, min(1.0, g + bg[1] * inv))
                cb = max(0.0, min(1.0, b + bg[2] * inv))
                rows.append(int(round(cr * 255)))
                rows.append(int(round(cg * 255)))
                rows.append(int(round(cb * 255)))
                rows.append(255)

    def chunk(tag, data):
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 6))
        + chunk(b"IEND", b"")
    )
    with open(path, "wb") as f:
        f.write(png)


def decode_png_rgba(path):
    """Minimal pure-stdlib PNG decoder supporting 8-bit RGB/RGBA non-interlaced PNGs."""
    with open(path, "rb") as f:
        data = f.read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", f"not a PNG: {path}"
    pos = 8
    w = h = color_type = bit_depth = 0
    idat = bytearray()
    while pos < len(data):
        length = struct.unpack(">I", data[pos:pos + 4])[0]
        ctype = data[pos + 4:pos + 8]
        chunk_data = data[pos + 8:pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            w, h, bit_depth, color_type, comp, flt, inter = struct.unpack(">IIBBBBB", chunk_data)
            assert bit_depth == 8 and comp == 0 and flt == 0 and inter == 0, (bit_depth, color_type, inter)
        elif ctype == b"IDAT":
            idat.extend(chunk_data)
        elif ctype == b"IEND":
            break
    bpp = 4 if color_type == 6 else 3
    stride = w * bpp
    raw = zlib.decompress(bytes(idat))
    out = bytearray(h * stride)
    src_pos = 0
    for y in range(h):
        flt = raw[src_pos]
        src_pos += 1
        row = raw[src_pos:src_pos + stride]
        src_pos += stride
        dst_off = y * stride
        prev_off = (y - 1) * stride
        for x in range(stride):
            a = out[dst_off + x - bpp] if x >= bpp else 0
            b = out[prev_off + x] if y > 0 else 0
            c = out[prev_off + x - bpp] if (y > 0 and x >= bpp) else 0
            v = row[x]
            if flt == 0:
                out[dst_off + x] = v
            elif flt == 1:
                out[dst_off + x] = (v + a) & 0xFF
            elif flt == 2:
                out[dst_off + x] = (v + b) & 0xFF
            elif flt == 3:
                out[dst_off + x] = (v + ((a + b) >> 1)) & 0xFF
            elif flt == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                out[dst_off + x] = (v + pr) & 0xFF
            else:
                raise ValueError(f"unknown PNG filter {flt}")
    return w, h, bpp, out


def make_test_scene(w, h):
    """Bright white orb + neon RGB bars + dim grey patch on transparent background."""
    buf = [0.0] * (w * h * 4)
    cx, cy = w * 0.5, h * 0.5
    rad = min(w, h) * 0.12
    for y in range(h):
        for x in range(w):
            o = (y * w + x) * 4
            dx, dy = x - cx, y - cy
            d = math.sqrt(dx * dx + dy * dy)
            # Central HDR white orb
            if d < rad:
                k = 1.0
                if d > rad - 2.0:
                    k = max(0.0, (rad - d) * 0.5)
                buf[o] = 1.0 * k
                buf[o + 1] = 0.98 * k
                buf[o + 2] = 0.92 * k
                buf[o + 3] = k
            # Left neon cyan vertical bar
            elif abs(x - w * 0.22) <= 5 and abs(y - cy) <= h * 0.22:
                buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = 0.15, 0.92, 1.0, 1.0
            # Right neon orange horizontal bar
            elif abs(x - w * 0.78) <= w * 0.08 and abs(y - cy) <= 5:
                buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = 1.0, 0.52, 0.08, 1.0
            # Bottom dim grey bar (below default threshold=40%)
            elif abs(x - cx) <= w * 0.18 and abs(y - h * 0.80) <= 10:
                buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = 0.25, 0.25, 0.25, 1.0
    return buf


def make_single_orb(w, h, val=1.0, opaque_black=False):
    buf = [0.0] * (w * h * 4)
    if opaque_black:
        for i in range(w * h):
            buf[i * 4 + 3] = 1.0
    cx, cy = w // 2, h // 2
    r = 12
    for y in range(max(0, cy - r), min(h, cy + r + 1)):
        for x in range(max(0, cx - r), min(w, cx + r + 1)):
            d2 = (x - cx) ** 2 + (y - cy) ** 2
            if d2 <= r * r:
                o = (y * w + x) * 4
                buf[o] = val
                buf[o + 1] = val
                buf[o + 2] = val
                buf[o + 3] = 1.0
    return buf


def assert_all_finite(arr, label):
    for v in arr:
        if not math.isfinite(v):
            raise AssertionError(f"Non-finite pixel in {label}: {v}")


def test_manifest_i18n(exe, frames_path):
    manifests = {}
    expected = [
        ("zh", "mos_深层辉光", "MOS 光效"),
        ("en", "mos_deepglow", "MOS Light"),
    ]
    required_ids = {
        "radius", "intensity", "threshold", "threshold_smooth",
        "falloff_gamma", "aspect_ratio", "chromatic_spread",
        "tint_enable", "tint_color", "tint_strength",
        "tone_map", "blend_mode", "glow_only", "unmult", "mix",
    }
    for lang, exp_name, exp_cat in expected:
        h = Helper(exe, {"MOS_LANG": lang})
        h.send({"op": "hello", "version": PROTO, "frames": frames_path})
        hello = h.recv()
        assert hello["op"] == "hello" and hello["version"] == PROTO, hello
        assert hello["name"] == exp_name, hello
        assert hello["loads"] == [], hello

        h.send({"op": "describe"})
        desc = h.recv()
        assert desc["op"] == "effects" and not desc["errors"], desc
        entry = desc["effects"][0]
        assert entry["padding"] is True, entry
        m = entry["manifest"]
        assert m["api"] == 2 and m["id"] == EFFECT, m
        assert m["name"] == exp_name and m["category"] == exp_cat, m
        assert m.get("description"), m

        params = m["params"]
        ids = {p["id"] for p in params}
        assert ids == required_ids, (ids ^ required_ids)
        for p in params:
            assert p.get("name"), p
            if p["type"] == "slider":
                assert p["min"] <= p["default"] <= p["max"], p
                if "sliderMin" in p and "sliderMax" in p:
                    assert p["sliderMin"] <= p["sliderMax"], p
            elif p["type"] == "popup":
                assert isinstance(p["default"], int) and 0 <= p["default"] < len(p["options"]), p

        manifests[lang] = m
        h.send({"op": "ping"})
        assert h.recv()["op"] == "pong"
        h.close()

    # Verify zh/en parameter order, groups, and popup lengths match.
    zh_p = manifests["zh"]["params"]
    en_p = manifests["en"]["params"]
    assert len(zh_p) == len(en_p)
    for zp, ep in zip(zh_p, en_p):
        assert zp["id"] == ep["id"] and zp["type"] == ep["type"]
        if "group" in zp:
            assert "group" in ep and zp["group"] != ep["group"], (zp, ep)
        if zp["type"] == "popup":
            assert len(zp["options"]) == len(ep["options"]), (zp, ep)
            assert zp["default"] == ep["default"]
    print(f"[OK] 双语 manifest 校验通过 ({len(zh_p)} params, zh/en groups & popup lengths match)")


def test_render_modes(exe, frames_path):
    w, hh = 640, 360
    scene = make_test_scene(w, hh)
    orb = make_single_orb(320, 240, val=1.0)
    orb_hdr = make_single_orb(240, 180, val=4.0)
    orb_black = make_single_orb(320, 240, val=1.0, opaque_black=True)

    h = Helper(exe, {"MOS_LANG": "zh"})
    h.send({"op": "hello", "version": PROTO, "frames": frames_path})
    assert h.recv()["op"] == "hello"
    h.send({"op": "describe"})
    h.recv()
    h.send({"op": "ping"})
    assert h.recv()["op"] == "pong"

    # Padding checks
    def query_padding(flat, scale=1.0):
        h.send({
            "op": "padding",
            "effect": EFFECT,
            "instance": 1,
            "time": 0.0,
            "scale": scale,
            "layer_size": [float(w), float(hh)],
            "flat": flat,
        })
        rep = h.recv()
        assert rep["op"] == "padding", rep
        return rep["pixels"]

    pad_default = query_padding(make_params(), 1.0)
    pad_half = query_padding(make_params(), 0.5)
    pad_zero = query_padding(make_params(mix=0.0), 1.0)
    pad_zero_int = query_padding(make_params(intensity=0.0), 1.0)
    pad_chroma = query_padding(make_params(chromatic_spread=100.0), 1.0)
    pad_aspect = query_padding(make_params(aspect_ratio=3.0), 1.0)
    assert pad_default > 100 and pad_half < pad_default and pad_half > 0
    assert pad_zero == 0 and pad_zero_int == 0
    assert pad_chroma > pad_default and pad_aspect > pad_default
    print(f"[OK] padding 校验通过 (default={pad_default}px, half={pad_half}px, chroma={pad_chroma}px, aspect3={pad_aspect}px)")

    def run_render(fh, img, rw, rh, flat, scale=1.0):
        write_frame(fh, 0, img)
        h.send({
            "op": "render",
            "effect": EFFECT,
            "instance": 1,
            "time": 0.0,
            "frame": {"offset": 0, "width": rw, "height": rh, "origin": [0.0, 0.0], "scale": scale},
            "layer_size": [float(rw), float(rh)],
            "flat": flat,
        })
        rep = h.recv()
        assert rep["op"] == "done", rep
        out = read_frame(fh, 0, rw * rh * 4)
        assert_all_finite(out, "render")
        return out

    with open(frames_path, "r+b") as fh:
        # 1. mix=0 identity (compare against f32-quantized input for true bit-exactness)
        scene_f32 = array.array("f", scene)
        out_id = run_render(fh, scene, w, hh, make_params(mix=0.0, glow_only=1.0, intensity=3.0))
        max_diff = max(abs(a - b) for a, b in zip(out_id, scene_f32))
        assert max_diff == 0.0, f"mix=0 not exact identity: max_diff={max_diff}"
        print("[OK] mix=0 像素级完全恒等校验通过")

        # 2. Default Deep Glow sample
        out_def = run_render(fh, scene, w, hh, make_params(radius=72.0, intensity=1.35, threshold=40.0, unmult=1.0))
        save_png(os.path.join(OUT_DIR, "01_default_aces.png"), w, hh, out_def)
        # Ensure dim grey patch (y=0.80*h, x=cx) stays dim while bright orb spills outside radius
        dim_px = out_def[(int(hh * 0.80) * w + w // 2) * 4]
        halo_px = out_def[(int(hh * 0.50) * w + int(w * 0.50 + min(w, hh) * 0.12 + 24)) * 4]
        assert halo_px > 0.05 and dim_px < 0.30, (halo_px, dim_px)

        # 3. Anamorphic wide stretch (aspect_ratio=3.0)
        out_ana = run_render(fh, orb, 320, 240, make_params(radius=45.0, intensity=1.8, threshold=10.0, aspect_ratio=3.0, tone_map=0.0, glow_only=1.0, unmult=1.0))
        save_png(os.path.join(OUT_DIR, "02_anamorphic_wide.png"), 320, 240, out_ana)
        horiz = out_ana[(120 * 320 + 160 + 50) * 4]
        vert = out_ana[((120 + 50) * 320 + 160) * 4]
        assert horiz > vert * 2.0, (horiz, vert)

        # 4. Chromatic spread (red wider than blue)
        out_chr = run_render(fh, orb, 320, 240, make_params(radius=50.0, intensity=1.8, threshold=10.0, chromatic_spread=100.0, tone_map=0.0, glow_only=1.0, unmult=1.0))
        save_png(os.path.join(OUT_DIR, "03_chromatic_spread.png"), 320, 240, out_chr)
        far_o = (120 * 320 + 160 + 48) * 4
        assert out_chr[far_o] > out_chr[far_o + 2] * 1.15, out_chr[far_o:far_o + 3]

        # 5. Tint + glow_only + unmult over opaque black source -> black keyed out!
        out_tgu = run_render(fh, orb_black, 320, 240, make_params(
            radius=48.0, intensity=1.6, threshold=20.0,
            tint_enable=1.0, tint_color=[0.18, 0.78, 1.0, 1.0], tint_strength=90.0,
            glow_only=1.0, unmult=1.0, tone_map=2.0,
        ))
        save_png(os.path.join(OUT_DIR, "04_glow_only_unmult_tint.png"), 320, 240, out_tgu, keep_alpha=True)
        corner_a = out_tgu[3]
        halo_o = (120 * 320 + 160 + 30) * 4
        assert corner_a < 0.01 and out_tgu[halo_o + 3] > 0.05 and out_tgu[halo_o + 2] > out_tgu[halo_o], (
            corner_a, out_tgu[halo_o:halo_o + 4]
        )

        # 6. Tone map modes on HDR emitter (4.0)
        tm_none = run_render(fh, orb_hdr, 240, 180, make_params(radius=24.0, intensity=4.0, threshold=0.0, tone_map=0.0, glow_only=1.0))
        tm_rein = run_render(fh, orb_hdr, 240, 180, make_params(radius=24.0, intensity=4.0, threshold=0.0, tone_map=1.0, glow_only=1.0))
        tm_aces = run_render(fh, orb_hdr, 240, 180, make_params(radius=24.0, intensity=4.0, threshold=0.0, tone_map=2.0, glow_only=1.0))
        co = (90 * 240 + 120) * 4
        assert tm_none[co] > 1.0 and tm_rein[co] < 1.0 and tm_aces[co] <= 1.0, (tm_none[co], tm_rein[co], tm_aces[co])

        # 7. Falloff gamma comparison
        fg_low = run_render(fh, orb, 320, 240, make_params(radius=60.0, intensity=2.0, threshold=0.0, falloff_gamma=0.8, tone_map=0.0, glow_only=1.0))
        fg_hi = run_render(fh, orb, 320, 240, make_params(radius=60.0, intensity=2.0, threshold=0.0, falloff_gamma=3.5, tone_map=0.0, glow_only=1.0))
        fo = (120 * 320 + 160 + 55) * 4
        assert fg_low[fo] > fg_hi[fo] * 2.0, (fg_low[fo], fg_hi[fo])

        # 8. Blend modes Add / Screen / Lighten
        b_add = run_render(fh, orb, 320, 240, make_params(radius=24.0, intensity=1.5, threshold=20.0, blend_mode=0.0, tone_map=0.0))
        b_scr = run_render(fh, orb, 320, 240, make_params(radius=24.0, intensity=1.5, threshold=20.0, blend_mode=1.0, tone_map=0.0))
        b_lgt = run_render(fh, orb, 320, 240, make_params(radius=24.0, intensity=1.5, threshold=20.0, blend_mode=2.0, tone_map=0.0))
        mo = (120 * 320 + 160) * 4
        assert b_add[mo] >= b_scr[mo] - 1e-4 >= b_lgt[mo] - 1e-4, (b_add[mo], b_scr[mo], b_lgt[mo])

        # 9. NaN / Inf input sanitization
        dirty = list(orb)
        dirty[0], dirty[1], dirty[2], dirty[3] = float("nan"), float("inf"), float("-inf"), float("nan")
        run_render(fh, dirty, 320, 240, make_params(radius=24.0, intensity=1.5))

        # 10. 1080p performance check
        fw, fhh = 1920, 1080
        hd = [0.0] * (fw * fhh * 4)
        for y in range(440, 640):
            for x in range(860, 1060):
                o = (y * fw + x) * 4
                hd[o] = hd[o + 1] = hd[o + 2] = hd[o + 3] = 1.0
        write_frame(fh, 0, hd)
        t0 = time.perf_counter()
        h.send({
            "op": "render",
            "effect": EFFECT,
            "instance": 2,
            "time": 0.0,
            "frame": {"offset": 0, "width": fw, "height": fhh, "origin": [0.0, 0.0], "scale": 1.0},
            "layer_size": [float(fw), float(fhh)],
            "flat": make_params(radius=80.0, intensity=1.4, chromatic_spread=35.0),
        })
        assert h.recv()["op"] == "done"
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        print(f"[OK] 核心算法断言通过 | 1080p(含色散) 渲染耗时: {elapsed_ms:.1f} ms")

    h.close()


def test_effectcraft_e2e(exe):
    assert os.path.exists(EC_CLI), f"EffectCraft CLI not found: {EC_CLI}"
    env = dict(os.environ)
    env["EFFECTCRAFT_HELPERS"] = "1"
    env["EFFECTCRAFT_HELPER_PATH"] = exe

    proj = os.path.join(OUT_DIR, "e2e_deepglow.ecproj")
    out_def = os.path.join(OUT_DIR, "05_ec_e2e_default.png")
    out_chr = os.path.join(OUT_DIR, "06_ec_e2e_anamorphic_chroma.png")
    out_tr_add = os.path.join(OUT_DIR, "07_ec_e2e_transparent_add.png")
    out_tr_unm = os.path.join(OUT_DIR, "08_ec_e2e_transparent_unmult.png")

    cmds = [
        {"command": "comp.new", "params": {"name": "DG", "width": 640, "height": 360, "frameRate": 30, "duration": 1.0, "background": [0.02, 0.03, 0.06]}},
        {"command": "layer.newShape", "params": {"kind": "ellipse", "name": "Orb", "size": [140, 140], "fill": [1.0, 0.96, 0.9], "position": [320, 180]}},
        {"command": "effect.apply", "params": {"comp": "DG", "layer": "#1", "effect": EFFECT}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/radius", "value": 90.0}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/intensity", "value": 1.6}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/threshold", "value": 30.0}},
    ]
    proc = subprocess.run(
        [EC_CLI, "--empty", "--save-as", proj, "run", "--commands", "-"],
        input=json.dumps(cmds).encode("utf-8"),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        timeout=60,
    )
    assert proc.returncode == 0, proc.stderr.decode("utf-8", "replace")

    # Render default composite over dark comp bg
    r1 = subprocess.run(
        [EC_CLI, "--project", proj, "render-frame", "--comp", "DG", "--time", "0", "--out", out_def],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert r1.returncode == 0, r1.stderr.decode("utf-8", "replace")
    w1, h1, bpp1, px1 = decode_png_rgba(out_def)
    assert w1 == 640 and h1 == 360 and len(px1) > 0
    # At (cx + 100, cy), well outside the 70px radius orb, brightness must exceed bg [5, 8, 15]
    out_o = (180 * w1 + 420) * bpp1
    bg_o = (10 * w1 + 10) * bpp1
    assert px1[out_o] > px1[bg_o] + 25, (px1[out_o:out_o + 3], px1[bg_o:bg_o + 3])

    # Render transparent comparison: default (unmult=true) vs explicit unmult=false
    rt1 = subprocess.run(
        [EC_CLI, "--project", proj, "render-frame", "--comp", "DG", "--time", "0", "--transparent", "--out", out_tr_unm],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert rt1.returncode == 0, rt1.stderr.decode("utf-8", "replace")

    # Apply anamorphic + chromatic + tint variant (keeping default unmult=true)
    cmds2 = [
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u5149u5b66u8870u51cf/aspect_ratio", "value": 2.4}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u5149u5b66u8870u51cf/chromatic_spread", "value": 85.0}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u7740u8272/tint_enable", "value": True}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u7740u8272/tint_color", "value": [0.35, 0.82, 1.0, 1.0]}},
        {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u7740u8272/tint_strength", "value": 45.0}},
    ]
    p2 = subprocess.run(
        [EC_CLI, "--project", proj, "--save", "run", "--commands", "-"],
        input=json.dumps(cmds2).encode("utf-8"),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert p2.returncode == 0, p2.stderr.decode("utf-8", "replace")

    r2 = subprocess.run(
        [EC_CLI, "--project", proj, "render-frame", "--comp", "DG", "--time", "0", "--out", out_chr],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert r2.returncode == 0, r2.stderr.decode("utf-8", "replace")

    # Also test explicit unmult=false transparent output (preserves raw layer alpha)
    p3 = subprocess.run(
        [EC_CLI, "--project", proj, "--save", "run", "--commands", "-"],
        input=json.dumps([
            {"command": "prop.set", "params": {"comp": "DG", "layer": "#1", "path": "effects/#1/u8272u8c03u4e0eu5408u6210/unmult", "value": False}},
        ]).encode("utf-8"),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert p3.returncode == 0, p3.stderr.decode("utf-8", "replace")
    rt2 = subprocess.run(
        [EC_CLI, "--project", proj, "render-frame", "--comp", "DG", "--time", "0", "--transparent", "--out", out_tr_add],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60,
    )
    assert rt2.returncode == 0, rt2.stderr.decode("utf-8", "replace")

    w2, h2, bpp2, px2 = decode_png_rgba(out_chr)
    assert w2 == 640 and h2 == 360
    # Horizontal glow well beyond orb must exceed vertical glow at same distance
    ho = (180 * w2 + 460) * bpp2
    vo = (320 * w2 + 320) * bpp2
    assert px2[ho + 2] > px2[vo + 2] + 10, (px2[ho:ho + 3], px2[vo:vo + 3])

    wt1, ht1, bppt1, pxt1 = decode_png_rgba(out_tr_add)
    wt2, ht2, bppt2, pxt2 = decode_png_rgba(out_tr_unm)
    a_add = pxt1[(180 * wt1 + 420) * bppt1 + 3] if bppt1 == 4 else 255
    a_unm = pxt2[(180 * wt2 + 420) * bppt2 + 3] if bppt2 == 4 else 255
    assert a_unm > 20, (a_unm, a_add)
    print(f"[OK] EffectCraft CLI 端到端渲染通过 (default halo={list(px1[out_o:out_o+3])}, bg={list(px1[bg_o:bg_o+3])}, transparent alpha unmult={a_unm} raw={a_add})")


def main():
    os.makedirs(OUT_DIR, exist_ok=True)
    exe = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "dist", "effectcraft-helper-mos-deepglow")
    assert os.path.exists(exe), f"binary not found: {exe}"

    with tempfile.NamedTemporaryFile(delete=False) as tf:
        frames_path = tf.name
    try:
        test_manifest_i18n(exe, frames_path)
        test_render_modes(exe, frames_path)
    finally:
        if os.path.exists(frames_path):
            os.remove(frames_path)

    test_effectcraft_e2e(exe)
    print("\n全部测试通过！")


if __name__ == "__main__":
    main()
