# SHADDER v10.0 — Next-Gen PC Runtime & Launcher

> **This fork: Shadder Savant - UNOFFICIAL.** Not affiliated with SHADDER, its authors, larp-more-better or any upstream project. It is tuned, patched and measured on **one machine** (the hardware below), so it may not help - and can even hurt - on other hardware. Everything here is built on a best-effort basis with no support guarantee. The upstream feature list below is unchanged; everything fork-specific lives here and in [SAVANT.md](SAVANT.md).

## Shadder Savant - what this fork is

A documented, measured fork of SHADDER: every change is backed by an adjacent A/B pair or a test,
and everything that did not win is written down as a rejection.

### Exact hardware

| part | detail |
|---|---|
| CPU | Intel Core i5-13400 (6 P-cores + 4 E-cores, 16 threads). No SSE4a - `EXTRQ`/`INSERTQ` are AMD-only and trap on this chip. |
| GPU | NVIDIA RTX 5060 Ti, **8 GB** (8,151 MiB) |
| RAM | 16 GB single-channel |
| OS | Windows 11 |

The frame is CPU-bound in submission prep on the title thread (`ExecuteCommandLists`,
`larp-gpu/src/host.rs`), with `gpu_wait` at 0 in most windows.

### Patches in this fork

| branch | commit | what |
|---|---|---|
| `feat/insertq-thunk` | `e356e95` | native SSE2 thunk for `INSERTQ`/`EXTRQ` faults instead of one exception-handler round trip per instruction; CAS-guarded with an emulation fallback |
| `feat/stream-budget-cap` | `4ea6352` | cap an *asked* stream budget at a third of a small card's budget (port of port-gellhorn `fc1aaca`) |
| `feat/stream-budget-cap` | `41a14c3` | reuse per-submission scratch allocations (`Batch`, `PreludeSends`, `mips_send`) through bounded thread-local slots |
| `feat/stream-budget-cap` | `b25f106` | conformance runner: synthetic RDNA2 program -> DXIL -> per-dword compare against CPU references on WARP and the card |
| `perf/translator-locks` | `7d04611` | keep driver work off translating threads (base of the above) |

The table lists the early patches only - the full, current commit list with every measurement lives in [SAVANT.md](SAVANT.md).

All Rust suites are green (`larp-gpu`: 623 passed at `db35a5b`; `larp-shader`: 194 passed (`llvm_names` needs an external corpus); `larp-formats`: 83; `larp-weather`: 44; `larp-settings-core`: 45; `larp-loader`: 35). The older 568/601 figures are stale.

### Measured notes (the short version)

- **Ray reconstruction must stay off here**: RR on renders the world pure white; RR off renders correctly. Isolated by changing one setting.
- The famous **28.15 fps reference is dead** - the exact settings re-measured at 26.45 median. Run-to-run spread is +/-3-4 fps and dominates small knobs.
- `LARP_DEFER_LISTS=0` and 12 in-world workers each lower *median* prep by ~25% in both run orders, but fps medians did not improve and the hitch tail got heavier - not adopted as a default.
- Per-draw prep (us/draw) is the honest comparator across runs: ~3.0-4.6 us/draw depending on config and machine state.
- Shader translation was dominated by lowering: lower ~52%, bitcode ~26%, structure ~13% (`9dd6d84`). After the descriptor-use precompute (`6244372`) and the lazy wave-uniform set (`6a46293`), lead runs put lower at ~36% and bitcode at ~30% - shares drift run to run on a noisy machine, so treat them as direction, not constants.
- Upstream adoption: this fork ports selected work from `larp-more-better` v0.8.1 (XMA carry/resume + SIMD IMDCT, varied weather, BVH far-slack, settings core, WDDM residency priorities, RT scratch, validator fallback, const-assumption API) and implements two PortWatch project ideas itself (JustCity-style ask-join cost model, vodka-style upload slab). Every port is default-off or behaviour-preserving until an in-game A/B proves it. Details in [SAVANT.md](SAVANT.md).

### Known issues and struggles

- A first-run setup wizard can reappear after title crashes; injected input is unreliable under automation, so finishing it interactively is the reliable path.
- The Agility SDK (`D3D12\D3D12Core.dll`) and the DLSS DLLs once vanished from the install (cause unknown, Defender ruled out); both were restored from a working Larp install.
- SHADDER and VODKA dstorage stores are mutually destructive - never share cache dirs.
- 16 GB RAM caps pipeline maker threads at 4 (`memory_cap`).

### The Savant loop

A scheduled 2-hour loop drives audits, patches, tests and documentation overnight; its queue and
log live outside the repo in the OpenCode temp directory (`state/savant-queue.md`,
`state/savant-log.md`), with the measurement ledger at `state/shadder-ledger.md`.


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
