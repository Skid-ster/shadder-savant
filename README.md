# SHADDER v10.0 — Next-Gen PC Runtime & Launcher

> **This fork: Shadder Savant.** Tuned and patched for one machine - see [SAVANT.md](SAVANT.md) for the exact hardware, measured results, honest struggles and the patch branches. Everything upstream below is unchanged.

**SHADDER v10.0** is a high-performance Windows PC runtime and modern glassmorphic launcher engineered for crisp **>= 720p / 800p internal rendering**, full **DLSS, Intel XeSS 3.0 & AMD FSR 3.1.6** upscaling with **2x / 3x / 4x Multi-Frame Generation** (including RTX 20 & 30 series GPUs), disciplined **6 GB & 8 GB VRAM streaming**, and **Ultimate Edition + Trainer Mod Menu** support out of the box.

- **Latest Release Download:** https://github.com/shadder6/SHADDER/releases/tag/v10.0
- **Official Website:** https://shadder6.github.io/website/
- **Community Discord:** https://discord.gg/wyNFTC5TtH

---

## Key Features in v10.0

- **>= 720p / 800p Internal Base Render:** Tuned for sharp `1280x800 -> 1920x1200` (16:10) and `1280x720 -> 1920x1080` (16:9) internal rendering on Quality mode instead of blurry 540p scaling.
- **All-In-One Upscaling & Multi-Frame Gen:** Supports NVIDIA DLSS (with Auto-INT8 2x/3x/4x MFG on RTX 20/30/40/50 and zero popup overlay), Intel XeSS 3.0 (SR + XeFG + XeLL), and AMD FSR 3.1.6.
- **HDR-Safe Anti-Flashbang Sharpening:** AMD RCAS & CAS sharpening with strict fp16 radiance clamping to prevent bright sunlit auto-exposure spikes and RGB edge halos.
- **6 GB / 8 GB Dense-City VRAM Optimization:** Proportional texture category streaming with geometry protection, tightened 6 GB placement caps, 32 MiB D3D12MA texture pools, and `<9 GiB` RT acceleration structure memory minimization.
- **CPU & Streaming Engine Upgrades:** Hardware BMI2 BC7 texture decoding, `libdeflate 1.27` DirectStorage decompression, longest-first multi-threaded command recording, batched root-UAVs, AVX2 spatial audio DSP, and 95 replacement shaders.
- **True Glassmorphic In-Game Overlays (~0.01 ms GPU cost):** Alpha-blended F9 Telemetry HUD (Compact & Expanded) and F10 Settings & Controls Menu with zero black corner borders, blended artwork inspector, live key rebinding, live First-Person View (`F7`) + FOV slider, and permanent header-bar `F5 Restart` / `F6 Exit` buttons.
- **Unlocked Extras & Mod Menu:** Ultimate Edition & Vice City Pack unlocked by default, plus 1-click toggleable Trainer Mod Menu support.

---

## Quickstart & One-Time NVIDIA Driver Setup

1. Download **`SHADDER-v10.0-Windows.zip`** from [GitHub Releases](https://github.com/shadder6/SHADDER/releases/tag/v10.0) and extract it onto an SSD.
2. Run **`Shadder.exe`** and select your legal `game_scarlett_master.exe`.
3. **One-Time NVIDIA 1 GB Shader Heap Setup (NVIDIA GPUs only):**
   - On first launch, **`Shadder.exe` will automatically detect NVIDIA GPUs and prompt you once** to apply the **NVIDIA 1 GB Shader Heap** driver profile (`shadder-v10-engine.exe nvprofile`).
   - Click **Yes** and accept the Windows Administrator prompt once — this prevents NVIDIA driver shader-heap crashes and persists permanently in your driver profile (you only ever need to do it once; it can also be triggered anytime under **Tools & Telemetry -> Apply NVIDIA 1 GB Shader Heap**).
4. *(Recommended, one-time)* Click **Pre-Warm & Compile Pipelines** in **Tools & Telemetry** so shaders compile upfront.
5. Select your hardware preset (`6 GB Laptop`, `8 GB Mid-Range`, or `12 GB+ High-End`) and click **PLAY**.

---

## In-Game Hotkeys

| Key | Action |
|---|---|
| `F9` | Cycle Glassmorphic Performance HUD (Off -> Compact -> Expanded) |
| `F10` | Open / Close Glassmorphic Settings & Controls Menu |
| `F5` *(inside F10)* | Quick Restart Game cleanly (or click **F5 Restart** in the header bar) |
| `F6` *(inside F10)* | Quick Exit Game cleanly (or click **F6 Exit** in the header bar) |
| `F7` | Toggle First-Person View live |
| `F8` | Cycle Vehicle Camera Auto-Center (`Auto` / `Off` / `On`) |
| `F11` | Toggle Borderless Fullscreen (16:10 / 16:9 / 21:9) |
| `[` / `]` | Adjust Mouse Aim Sensitivity live |

---

## Building From Source (Windows x64)

### 1. Build the Rust Engine (`shadder-v10-engine.exe`)
Requires Rust (see `rust-toolchain.toml`) and MSVC Build Tools (x64):
```powershell
cargo build --release -p larp
```
Output binary: `target\release\shadder-v10-engine.exe`

### 2. Build the WPF Launcher (`Shadder.exe`)
Requires Windows .NET Framework 4.x (`csc.exe`, built into Windows 10/11):
```powershell
powershell -ExecutionPolicy Bypass -File shadder-launcher\build-launcher.ps1
```

---

## Legal Notice
This repository contains source code only. No copyrighted game executables, game assets, or proprietary third-party SDK binaries are included in this repository — users must supply their own legal game files.
