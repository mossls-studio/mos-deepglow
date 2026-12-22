# mos_深层辉光 / mos_deepglow

EffectCraft 外部效果辅助程序（`mos.deepglow`，分类 `MOS 光效 / MOS Light`）。

- 对应 AE 原插件：Deep Glow 2 (`PEDG2`)
- 版本 / 状态：**v1.0.0**（已实现完整渲染引擎、双语本地化、自动化单测与 EffectCraft 端到端验证）
- 协议：EffectCraft Helper Protocol v1 / Plug-in API 2（单输入，启用 `padding: true`）
- 产物名称：`effectcraft-helper-mos-deepglow`

## 已实现特性

- **6–8 层 Dual-Kawase 金字塔辉光**：根据缩放后的半径自动选择 6–8 个倍频层，采用能量守恒的 5-tap 下采样与 8-tap 上采样（边界归零衰减，配合画布自动扩展无硬边裁切），并用平滑窗口消除半径拖拽跳变。
- **物理反平方衰减**：归一化倍频层权重 $w_i \propto r_i^{2 - \text{falloff\_gamma}}$（等价于未归一化面积积分层按 $1 / r_i^{\text{falloff\_gamma}}$ 加权），`falloff_gamma = 2.0` 对应标准 $1/d^2$ 物理反平方衰减，权重归一化 $\sum w_i = 1$ 保证能量守恒。
- **线性空间软拐点 HDR 阈值提取**：安全反预乘、NaN/Inf 净化后转入扩展 sRGB → 线性光空间，以 `max(R, G, B)` 与二次软拐点曲线提取发光能量（半透明亮边准确发光，纯透明区域无虚假溢光）。
- **变形宽银幕纵横比 (`aspect_ratio`)**：基于可分离精确分数面积盒式滤波下采样与双线性上采样，无振铃、无 1px 细线闪烁。
- **色散辉光 (`chromatic_spread`)**：共享下采样金字塔并独立计算 R/G/B 三通道倍频权重，均匀白面保持纯白不偏色，点光源与亮边呈现冷内暖外的棱镜色散光晕。
- **着色、色调映射与合成**：支持保留亮度的着色混合、Reinhard 与 ACES 电影色调映射（无裁剪线性 HDR 可选）、Add / Screen / Lighten 混合模式、`glow_only`（仅辉光）、`unmult`（从辉光亮度提取透明通道，**默认开启**，确保 EffectCraft 透明图层与 PNG 导出正确显示外溢辉光）以及 `mix` 总体混合。

## 参数概览（15 项）

| 分组 | 参数 ID | 中文 / 英文 | 默认值 | 说明 |
|---|---|---|---|---|
| 顶层 | `radius` | 辉光半径 px / Radius px | `80.0` | 0–500（按预览缩放自适应） |
| 顶层 | `intensity` | 辉光强度 / Intensity | `1.0` | 0–10 线性倍率 |
| 顶层 | `threshold` | 阈值 % / Threshold % | `40.0` | 0–400（支持 HDR 超白阈值） |
| 顶层 | `threshold_smooth` | 阈值平滑 % / Threshold Smooth % | `40.0` | 0–100 软拐点过渡 |
| 光学衰减 / Optical Falloff | `falloff_gamma` | 衰减指数 / Falloff Gamma | `2.0` | 0.5–4.0（2.0 = 反平方） |
| 光学衰减 / Optical Falloff | `aspect_ratio` | 纵横比 / Aspect Ratio | `1.0` | 0.25–4.0 水平/垂直拉伸 |
| 光学衰减 / Optical Falloff | `chromatic_spread` | 色散扩展 % / Chromatic Spread % | `0.0` | -100–100 RGB 半径色散 |
| 着色 / Tint | `tint_enable` | 启用着色 / Enable Tint | `false` | 开关 |
| 着色 / Tint | `tint_color` | 辉光颜色 / Tint Color | `[1.0, 0.72, 0.38, 1.0]` | RGBA |
| 着色 / Tint | `tint_strength` | 着色强度 % / Tint Strength % | `60.0` | 0–100 |
| 色调与合成 / Tone & Composite | `tone_map` | 色调映射 / Tone Map | `2` (ACES) | 无 (线性 HDR) / Reinhard / ACES |
| 色调与合成 / Tone & Composite | `blend_mode` | 混合模式 / Blend Mode | `0` (Add) | Add / Screen / Lighten |
| 色调与合成 / Tone & Composite | `glow_only` | 仅显示辉光 / Glow Only | `false` | 开关 |
| 色调与合成 / Tone & Composite | `unmult` | 提取透明通道 (Unmult) / Unmult | `true` | 透明图层外溢辉光与黑底抠像 |
| 色调与合成 / Tone & Composite | `mix` | 总体混合 % / Mix % | `100.0` | 0–100（0% 严格恒等） |

> **提示**：EffectCraft 的图层 `over` 合成器会忽略 `alpha == 0` 处的 RGB 值，因此在形状/文字等透明图层上应保持 `unmult = true`（默认值）；若在纯黑不透明底图上配合 `glow_only` 并使用图层混合模式（如相加/滤色），可按需关闭 `unmult`。

## 目录结构

```text
mos_深层辉光/
  helper/
    Cargo.toml        固定版本离线可构建配置
    src/
      blur.rs         纯 Rust 多层 Dual-Kawase 金字塔与各向异性重采样
      engine.rs       纯 Rust 辉光渲染引擎（无 serde_json / std::io / lang 依赖）
      manifest.rs     API 2 manifest 与 flat 参数映射
      lang.rs         多路径 mos-suite.json 与 MOS_LANG 本地化
      i18n.json       中英双语翻译表
      main.rs         Helper Protocol v1 通信壳
  tools/
    test_helper.py    双语 manifest、算法断言、1080p 基准与 effectcraft-cli 端到端测试
  tests/out/          测试输出 PNG 与临时工程（已加入 .gitignore）
```

## 构建与测试

```bash
# 单元测试
cargo test --manifest-path helper/Cargo.toml --offline

# Release 编译并拷入 dist/
cargo build --release --manifest-path helper/Cargo.toml --offline
mkdir -p dist
cp helper/target/release/effectcraft-helper-mos-deepglow dist/effectcraft-helper-mos-deepglow
chmod +x dist/effectcraft-helper-mos-deepglow

# 协议、渲染断言与 EffectCraft CLI 端到端验证
python3 tools/test_helper.py dist/effectcraft-helper-mos-deepglow
```

## 许可

Apache-2.0，见 `LICENSE`。
