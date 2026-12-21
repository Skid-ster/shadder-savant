# Shadder Savant

A fork of [SHADDER](https://github.com/shadder6/SHADDER) - a GTA VI D3D12 compatibility layer in Rust -
tuned and patched for one specific machine. Everything here is measured or marked unmeasured:
nothing is claimed without a run.

## Exact hardware

| part | detail |
|---|---|
| CPU | Intel Core i5-13400 (6 P-cores + 4 E-cores, 16 threads). Intel has SSE4.1/4.2 but **no SSE4a** - `EXTRQ`/`INSERTQ` are AMD-only and trap on this chip. |
| GPU | NVIDIA RTX 5060 Ti, **8 GB** (8,151 MiB) |
| RAM | 16 GB (single-channel) |
| OS | Windows 11 |
| Display | DLSS ultra performance, ray reconstruction on, frame generation off, Reflex on |

The GPU is never the bottleneck: `gpu_wait 0`, the GPU does ~21 ms of a ~36 ms frame, and the
frame is CPU-bound in submission prep on the title thread (`ExecuteCommandLists`,
`larp-gpu/src/host.rs`).

## What the numbers actually say

- **fps tracks draws/frame**: ~5.9k draws -> 22-23 fps; ~7k draws -> 17.6 fps. Camera movement raises
  draws, so walking drops fps with no separate "walking bug".
- **The 28.15 fps reference was one favorable sample and is not reproducible.** Identical configs now
  give 20.7-22.9 fps. Run-to-run spread is +/-3-4 fps and dominates the remaining knob effects.
- **Prep time drifted**: 13 ms early in the hunt, 17-19 ms later at the same draws. Attributed to
  background CPU contention (subagents/measurements), not thermals (CPU boosts 139-148%) and not a
  RAM leak (pools/modified list clean, ~11.5 GB free when idle).

## Struggles (honest list)

- The **25 fps floor is not reached**. Worst windows are ~17-22 fps. The remaining tail is
  title-side CPU prep (~22 ms HITCH_PREP inside `ExecuteCommandLists`, `host.rs:10912-11284`).
- **A/B pairs are mandatory**: machine drift moves fps more than most knobs. Single runs lie.
- Background work (subagents, builds, measurements) **poisons benches**. Runs are adjacent and
  isolated, or they are not trusted.
- The **insertq thunk A/B was inconclusive** on raw fps (22.1 fps @ 6.4k draws vs a control at
  23.8 fps @ 4.0k draws). It was kept on per-draw evidence: ~3.0 us/draw prep with the patch vs
  ~4.3 us/draw without, and it can only remove exception work.
- **16 GB RAM caps pipeline maker threads at 4** (`memory_cap`). `LARP_PIPELINE_WORKERS` can
  override it but measured worse.
- Many candidate forks are **DMCA'd or delisted** (HTTP 451 / 404): Belobug, MiniXS, larp-xmem,
  larp-amd, victory-bogdy. Their data survives only in archived READMEs and PortWatch's tracker.
- SHADDER and VODKA **dstorage stores are mutually destructive** - never share cache dirs.
- The official VODKA 0.8.1 install needed a dstorage cache rebuild after cache experiments; it
  previously failed to reach the world ("NO WORLD REACHED", 11 draws/frame).
- Subagents in this environment are sometimes **denied git/gh operations**, so forks, pushes and
  commits are done by the lead session.

## Method

- One game instance at a time; builds only while the game is closed.
- `cargo -j 2` always (16 GB box).
- Red-first Rust: a failing test first, targeted tests, then the touched crate suite, then build.
- Adjacent A/B pairs, 90 s measurement window, median fps; keep only measured wins.
- Launches require pressing F+Enter in the game window titled "Americas".

## Kept configuration

SHADDER source build (fat LTO, CGU=1, mimalloc, unwind), `LARP_IN_WORLD_PIPELINE_WORKERS=8`,
DLSS ultra performance, ray reconstruction on, crowd/traffic 0%, texture detail one step down,
`small_cull_threshold 2`, frame gen off, Reflex on, tearing on. The A/B script sets
`frame_rate = 60` for measurement and restores `settings.ini` afterwards.

## Rejected knobs (all measured)

| knob | fps |
|---|---|
| `LARP_THIN_CORES=1` | 21.35 |
| `lod_scale` 0.25 | 21.5 |
| `LARP_DEFER_LISTS=0` | 26.2 then 24.9 (not reproducible) |
| 8 maker threads | 25.05 |
| `LARP_SUBMIT_AHEAD=1` | 23.35 |
| subrender 6 | 26.25 |
| title priority highest | 22.7 |
| 5 P-core affinity | 22.1 |
| frame gen 2x | 24.3 |
| small cull 4 | 26.8 |

## Patches in this fork

| branch | commit | what |
|---|---|---|
| `feat/insertq-thunk` | `e356e95` | native SSE2 thunk for `INSERTQ`/`EXTRQ` faults instead of an exception-handler round trip per instruction; CAS-guarded patch with emulation fallback |
| `feat/stream-budget-cap` | `4ea6352` | cap an *asked* stream budget at a third of a small card's budget (port of port-gellhorn `fc1aaca`); on this 8 GB card the launcher's 3,200 MB ask becomes ~2,150-2,450 MB |
| `perf/translator-locks` | `7d04611` | keep driver work off translating threads (the base of the two above) |

## The Savant loop

A scheduled job runs every 2 hours in the lead session: it reads the queue and log, launches up to
10 subagents on the highest-payoff open items, re-ranks the queue as results land, applies proven
patches red-first, and pushes them here. Queue: `state/savant-queue.md`, log:
`state/savant-log.md` (outside the repo, in the OpenCode temp directory).
