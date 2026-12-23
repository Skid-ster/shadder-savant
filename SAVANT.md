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

- **fps tracks draws/frame**: ~5.1k draws -> ~25.8 fps; ~7k draws -> 17.6 fps. Camera movement
  raises draws, so walking drops fps with no separate "walking bug". Per-draw prep spans
  3.0-4.3 us, so draws explain most of the fps spread but not all of it.
- **The 28.15 fps reference was one favorable sample and is not reproducible.** Identical configs
  give 20.7-26.5 fps; tonight's exact re-run of the reference settings gave 26.45 median
  (23.8-26.9). Typical is ~24-26. Run-to-run spread is +/-3-4 fps and dominates the remaining
  knob effects.
- **Prep time drifted**: 13 ms early in the hunt, 17-19 ms later at the same draws. Attributed to
  background CPU contention (subagents/measurements), not thermals (CPU boosts 139-148%) and not a
  RAM leak (pools/modified list clean, ~11.5 GB free when idle).

## Measured 2026-12-23

In-game A/B battery on the one-commit exe `9817BFE9` (same commit both sides, settings restored and
verified after every leg), graded on matched-draw us/draw under the v2 rule:

| flag | order 1 | order 2 | verdict |
|---|---|---|---|
| `LARP_FAST_HEAP_TABLES=1` | -10.2% | -0.7% | HOLD (sign disagrees) |
| `LARP_V2_DESC_FAST=1` | -3.3% | +2.1% | HOLD (sign disagrees) |
| `LARP_GUEST_CPU_TOPOLOGY=console` | -4.5% | -1.0% | HOLD (same sign, below margin) |
| `LARP_RESIDENCY_DEMOTION=1` | -3.1% | -1.3% | REJECT (harness: control draws differed 5.3% > 5% band, pair unmatched) |

- **Noise floor is ~10%, not the assumed 3%.** The FAST_HEAP_TABLES pair was repeated: the same
  order swung 7.3 and 10.3 points between campaigns (-10.2/-2.9 and -0.7/+9.6). The 6% margin
  built on a 3% floor is too tight; an honest margin at this magnitude is ~20% or many more
  repeats per order. Every HOLD above is consistent with pure noise.
- **No switch was adopted.** GUEST_CPU_TOPOLOGY is the best-supported candidate (four order
  samples all negative, mean ~-4.2%) but is not an adoption under the rule.
- Consequence: a single pair cannot decide a micro-port. The battery needs repeats per order (or a
  steadier workload) before it can decide anything at this magnitude.

## VODKA 0.9.0 comparison (2026-12-22)

Same completed-game save and settings, 2560x1440, matched draws (~3% apart). Ledger entry
`2026-12-22 vodka 0.9.0 vs shadder savant` (`shadder-ledger.md:274-280`).

| build | fps median | prep | draws | hitches |
|---|---|---|---|---|
| Shadder Savant installed exe (`CC77F37E`, older revision) | 24.45 both legs | 13.7 / 13.55 ms | 7830 / 7636 | 210 / 198 |
| vodka 0.9.0 (`815B6AB5`) | 21.25 (min 15.6, max 24.3) | 15.2 ms | 7778 | 229 |

Read (challenger audit, `challenge-vodka-verdict.md`): **fps NOT DECIDABLE** - the ~15% half is a
3.2 fps difference against the ledger's own +/-3-4 fps spread, one clean vodka sample,
p=0.17-0.33, and the median-interval statistic says only 8-12% (`:9-14`, `:65-72`); **prep /
us-draw ADOPT** - the matched ruler passes it at -10.4% (both orders same sign, 18/18 samples per
leg), and it survives the measured ~3.5% cross-sample spread -> ~7% margin (`:60-61`). Neither
half is attributable to the newest source: the shadder legs ran the OLD exe, and TAA / DLSS preset /
frame pacer differed between the engines (`:14`, `:89-102`). Caveats: the installed exe is an older
revision than the source tree (version skew above), vodka has one clean sample (its cold first run
was 20.6 median - a lower bound), and the run-to-run spread is +/-3-4 fps. Two-way idea lists (what
vodka has that we lack and vice versa) are in `state/proposals/vodka-vs-us.md`.

Environment notes for that session: the completed-game save (profile GUID ends `7952987a`) was
installed at `data\7952987A\saves\0009000000000001` (the earlier slot was empty and backed up); no
VSS shadow copies existed, so the deleted saves were unrecoverable. DLSS/FSR DLLs were restored from
the Larp install (`Documents\Larp\bin` -> `shadder-run\dlss|fsr`). vodka 0.9.0 refuses the pre-0.9.0
replacement shader set (245 files: its 8-bit tile layout vs vodka's 9-bit), so that set is passed
only to our engine.

## What changed (recent commits, branch `feat/stream-budget-cap`)

| commit | change | evidence / status |
|---|---|---|
| `9b7b954` | view mirror on by default (`renderopt.rs`, `Mirror::new`); `LARP_OPT_VIEW_MIRROR=0` restores the old path | both-order pairs: us/draw -3.7% / -2.2%, prep -2.6% / -3.8%; no fps claim; `LARP_OPT_RELEASE_HELD` stays opt-in (rejected) |
| `d0a257a` | aside handoff seam for the heap buffer-view pass (`aside.rs`: `Coming<T>`, `begin`, `Pending::splice`; two tests) | design + tests only, **not wired**: `LARP_HEAP_PASS_ASIDE` is reserved, default off, read by no code; blockers in `state/proposals/impl-aside-heap.md` §5 |
| `434236f` | RDNA2 ISA XML deltas: 27 MIMG g16/gather forms, `v_dot8_i32_i4`, `v_mac/v_mad_legacy_f32` -> `v_fmac/v_fma_legacy_f32`, g16 packed derivatives (`fields.rs`) | corpus 0 mismatches, 44 unnamed (all VOP3 `VINTERP`, separate gap); suite 171 + 18 integration |
| `9252de6` | lock-free `is_buffer` bitset fast path on freed descriptor slots (`descriptor/host.rs`) | 11 new tests; `larp-gpu` suite 574 passed; standalone bitset bench 7.1x the locked path |
| `dd3a97d` | self-indexing shader cache prototype (`larp-pipeline/src/cache_pack.rs`): one append-only CRC-checked file, in-memory index, sidecar lock, atomic compaction, legacy fallback | 11 new tests; overhead 1,133,156 B for 25,753 entries (~0.14% of 795 MB); **live cache path untouched - switch pending** |
| `78a01d2` | adopt vendored `fast-bcpack` for BCPack decode; A/B byte-identical across BC1/3/4/5/6H/7 at 16/1024/4096 blocks | hunt-measured on this i5-13400: BC7 1.77x, BC6H 1.89x, BC1/BC4 1.17x; **in-game A/B pending** |
| `cc643e5` | LLVM gfx10 corpus conformance test: 20,140 encodings, named decode (`tests/llvm_names.rs`) | test only, no runtime change |
| `696d447` | dispatch VOP3-encoded VINTERP (`0x200-0x202`) into the existing `Fields::Vintrp` | corpus 0 unnamed / 0 mismatches; known limit: interpolation modifiers dropped |
| `c495306` | Absidian's root-binding promotion planner ported (`emit/abi.rs`, unwired) | 9 invariant tests; the promoted-stage cache needs the ABI first |
| `9074d8b` | `PackCache` store selectable via `LARP_SHADER_CACHE_PACK` (default off) | switch tests 12 + 8; **in-game A/B pending**; rollback = unset |
| `5bc5cff` | memoize container hash (`OnceLock`), strips and rules per `Shader` | ~28-44 us per program - microseconds, not milliseconds |
| `1ba342b` | `SubmittedFences`: padded per-queue fences, `fetch_max` | red test: a plain store loses a higher fence; the SPSC ring is declined |
| `bab93f6` | heapfeed per-stripe write orders for disjoint in-place copies | 13 tests; behind `LARP_HEAP_DIRECT` (opt-in) |
| `3626316` | PSO wait bounded: newest frame owns the budget, atomic request+claim | root cause of the 3.9 s hitch; suite 591 passed |
| `dc04240` | TLS layout-decode cache + O(1) shape compare (`tablefill.rs`, `draw.rs`) | release bench: decode 3.7x, shape compare 33.6x |
| `dfb8699` | cardmem idle-chunk residency ledger behind `LARP_CARD_LEDGER` (16 MiB chunks, Evict/MakeResident, frame pin) | pure ledger, default off; red 5 -> green 15; suite 601; no `Evict` exists in `cardmem.rs` yet - in-game must show lower card_mb with refused/no_room not rising and flat paging waits |
| `11fd25d` | descriptor: 16 stripes for RANGED/RANGED_ENTRIES/RANGED_PLACED, `met` moved out of the index lock (`stage.rs`) | red at `RANGED_SHARDS=1` (both disjointness tests fail), suite 601; maker/maker collisions ~16x lower - saving is reasoned, not measured (in-game A/B via `Looked`/`Searched`/`MetWhileMade`) |
| `9dd6d84` | always-on per-stage translation timing accumulator (`emit/mod.rs`), bitcode carved out of lower | stock binary within 3% of the instrumented run; release corpus (1,035 containers, two runs): lower 51.7/52.5%, bitcode 25.5/26.1%, structure 13.5/12.2%, ir ~4.7%, resource ~3.4% - lowering plus its optimiser is ~78% of a translation; 74.6 ms/container; larp-shader 184 passed |
| `6a46293` | interval-scan loops build the wave-uniform fixed point and operand-use table only where they are read (`opt.rs:7106-7119`, `7407-7409`, `7458`, `7495`) | red first: `interval_scan_pass_builds_no_wave_uniform_set_without_a_candidate` fails on the old code (left 1, right 0); A/B same build alternating: bitcode min 15.43 -> 14.08 s per corpus run, lower in all three pairs (ratio to lower 0.860 -> 0.809); lib 186 passed; corpus share 34.3% -> 30.4% (noisy machine - direction only) |
| `f12fc62` | BVH far-slack in the box test (port from larp-more-better): `FAR_SLACK`/`box_entry` in `bvh.rs:101`, slack added before the ordered compare in `emit/intersect.rs:377-383` | red: `box_entry_keeps_a_grazing_hit_the_plain_test_loses`; `box_entry_keeps_every_plain_hit` (10k random cases - slack only widens); shader suite 188 passed; `llvm_names` fails only on the missing external corpus |
| `98f0300` | XMA carry/resume, SIMD IMDCT and PCM kernels ported from larp-more-better (`xma.rs`); SIMD IMDCT opt-in (`LARP_XMA_SIMD=1`), PCM kernel default on (bit-exact with `to_i16`) | XMA subset 9 -> 17; larp-formats 83 passed, 2 ignored; the cached-reservoir bit-reader rewrite was dropped (it would force editing our tests) |
| `a0316ed` | `larp-weather` crate (varied weather, port from larp-more-better v0.8.1), wired as `LARP_WEATHER=off\|fix\|varied` with `LARP_WEATHER_VARIANCE` and diagnostics `LARP_WEATHER_DEV`/`FORCE`; default unchanged (our `LARP_WEATHER_FIX=1` stays opt-in) | larp-weather 44 passed (46 with diagnostics); `cargo check -p larp` clean; larp 'weather' tests 4 passed; only host interface is `larp_loader::replace` (`detour.rs:225`) - no loader changes |
| `69c8f7a` | `larp-settings-core`: canonical settings registry ported from larp-more-better (`registry`, `toml` + migration, `presets`, `pipeline`, `lock`, upstream's contracts oracle); its `Cargo.lock` entry is `e514374` | red first: tests present with no modules (unresolved imports x4); green 45 tests (11 unit + 34 contracts), lead re-verified; no consumer wired - our `larp-game/src/settings.rs` model is richer, so adapting it is a migration, not an adapter; i18n assessed and deliberately not ported |
| `c49711e` | WDDM residency priorities beside our async paging (`residency_priority.rs`: `ID3D12Device1::SetResidencyPriority` tiering, texture-flag classification, set_resource/set_heap/set_pageable, counters, capability latch); `LARP_RESIDENCY_PRIORITY`, default off, `auto` follows the 10 GiB line | port from larp-more-better; our `residency.rs` paging stays intact (only a gated `tag_resource` call); honest red: the first red run was a compile error (stub referenced a non-dependency), a post-hoc mutation (`decide -> todo!()`) gave a genuine red (2 failed / 3 passed), restored 5/5; suite 610 passed, lead re-verified |
| `a1f18bb` | RT `record_jobs` scratch reuse (`rt/scratch.rs`: per-thread reuse of the six list vectors, taken at `rt.rs:3523` and returned on every exit path `3968`/`3987`/`4064`); `LARP_RT_RECORD_SCRATCH`, default off | port from larp-more-better (upstream defaults on); red: `on_keeps_capacity_but_no_contents` failed against a stub (3 passed / 1 failed), green after; suite 610 passed, lead re-verified; `async_blas` blocked (our tree has no `t4.rs`/`nvapi.rs`) |
| `11da6e8` | validator Linux fallback: the Win32 loader import, `Guid`, both GUID consts and `CreateInstance` are `#[cfg(windows)]`; elsewhere `load()` returns an error saying dxil.dll validation requires Windows | port; red first: a portability test asserting the cfg structure failed before and passes after (a cross-target compile check is not possible here - only the MSVC target is installed); not ported: upstream's `build.rs` source-digest, which flips `sources()` from contents to names (`shader_cache.rs:303` hashes whatever it returns) and would stop a source edit from invalidating the cache; shader suite 189 passed |
| `c3e0a2d` | const-assumption API (`ConstKind`, `ConstAssumption` with `same_location`, `ConstAssumptions` recorded during lowering, thread-local scope `active`/`lookup`/`cbv_value`/`ud_value`, factored `with_scope`, `translate_with_const_assumptions`) in `emit/const_fold.rs` | port from larp-more-better, adapted: our `new()` drops a location seen with conflicting values (order-independent) and `record()` invalidates on change - a deliberate deviation from upstream's plain sort+dedup; red: the invalidation test failed at `const_fold.rs:184` (left `Some(23)`, expected `None`); green 5/5; suite 194 passed, lead re-verified; consumed by lowering in `4a95663` |
| `69863de` | ask-join cost model instead of the fixed 8 MiB gap: `floor(call / (walk + found*written))` from a decayed-least-squares fit on real `GetWriteWatch` askings (`call + walk*pages + found*found_pages`), capped at 8 MiB so it can only shorten (`watch.rs:567-805`); sampling only under `LARP_ASK_JOIN_COST=1`, the default path takes no clock and keeps the fixed gap (`watch.rs:1031`, `1055-1058`); grouping extracted to a pure `ask_groups(pieces, gap)` (`:810-831`, used at `:879`) | idea from JustCity (PortWatch); red: `the_model_shortens_the_fixed_gap_once_warm` fails when `Model::gap` is forced back to the fixed gap; `a_joined_asking_sees_the_same_pages_as_separate_ones` (real 130-page MEM_WRITE_WATCH allocation) proves the join is semantically identical; suite 623 passed, lead re-verified; in-game A/B pending (prep ms + p99 from the 'write watch: ask ahead' zone, pages walked, no stale refreshes) |
| `db35a5b` | GPU upload slab suballocator (`rt/upload_slab.rs`, adapted from vodka's `directslab`; `ALIGN 1536`, 4 MiB slabs, coalescing free runs, bump-then-first-fit ranges, oldest-first pool with a fence-gated retire queue and empty-slab drop); wired in `rt.rs`: `UploadLease` retires at `started()+1`, `keep_lease` holds a list's slice until reset; `LARP_RT_UPLOAD_SUBALLOC`, default off (when off the old append-only path behaves exactly as before) | idea from vodka (PortWatch); red: 6 tests against a stubbed API (0 passed / 6 failed), green 6/6; suite 623 passed, lead re-verified; in-game must show unchanged TABLES rebuilds, prep not regressing, and 4 MiB slabs plateauing instead of recurring 2 MiB ones with `LARP_NOTE_BUFFERS=1` |
| `5aade71` | persistent-TLAS slot decision layer behind `LARP_PTLAS` (`rt/ptlas.rs`, port of upstream `rt/ptlas.rs`: flag constants, the `INSTANCES_PTLAS` HLSL, `LARP_PTLAS_REBUILD_EVERY`, the Slot/Resident/SizeBudget/Decision state machine, the slot table with recording rollback, counters); strictly default off | red: 7 of 8 ported tests failed against stubs; green 8 passed; suite 631 passed (lead re-verified); **wired on the build path in `6a5be5c`; `704fe27` adds the device-owned inert BLAS** - the instance-pass swap and the hardware tests are still deferred, `can_activate` is false in production, so the module keeps `allow(dead_code)`; no in-game claim |
| `4849366` | `TV_GenerateTiles` patch narrowed from 2 merged hunks (30 words) to upstream's 8 exact hunks (14 entries), keyed by the same `(len, fnv)` input identity; the upstream generic `tile_alloc` post-pass is a safety net with no measured win here - it matches 0 of 1035 corpus programs on our tree and porting it needs files outside `emit/` (documented follow-up) | red-first pin at `emit/by_hash.rs:667-710` (red: 30 written vs 14 expected); green, suite 196 passed |
| `4a95663` | const-assumption API wired into lowering, sites 1-3: `ud_value` -> `user_folded` (`lower.rs:5062`, used at the root-constant reads `:4945`/`:16242`); `active()` + `cbv_value` -> `folded_constants` (`:9338`, `cbv_value` `:9372`) wrapping the merged smem (`:9322`); site 4 (`retries_after`) is structurally inapplicable because our `Stop::Retry(Value, Why)` carries no next list | red: `no constant assumption was used in 41 shaders with root constants` with the fold forced off; green with it on; corpus timing **NO measurable effect** - 139.8 s before (loaded machine) vs 48.1 and 62.1 s after, every stage scaled together including stages this cannot touch; kept as a correct, upstream-faithful, zero-cost consumer of the API; **no win claimed**; suite 196 passed |
| `9b495eb` | adaptive blocking-flip pacing controller behind `LARP_FRAME_PACING` (`frame_pace.rs`, 769 lines; port of vodka v0.9.0's `frame/framepace.rs`, not a sleeper): learns the interval the title's chain actually produces, engages only when the median release gap exceeds it by 6% (`frame_pace.rs:153-162`), raises the interval on late arrivals, lowers it per spare frame, and a 12-quick-frame menu ends the hold; our native pacing is open-loop only (`frame.rs:26-61`, `227-243`, `249-346`) | default **OFF** (vodka's is on) and at this commit unwired (`allow(dead_code)`), so the default path is unchanged; red: tests failed to compile, green 10 passed (lead re-verified); suite 648 on the agent run (a first full run failed on concurrent-agent workspace state, not this change); wired into the flip wait in `8b30794`; **in-game A/B pending** |
| `482e1df` | mirrored HUDless margin around the NGX Latewarp evaluate (port of vodka v0.9.0's `framewarp/margin.rs`: 587 lines + 166 test lines): mirrored colour/depth borders with the camera projection scaled to the wide image and the centre cropped back, fixing repeated-scanline smears at frame edges when Frame Warp turns past the rendered FOV (it does not recover scene outside the FOV); adapted to our API with an 8-slot descriptor ring (`margin.rs:26`) and targets dropped only in `before_resize` (`:497` - the GPU-idle contract our NGX release uses); default 96 px per edge, `LARP_FRAME_WARP_EDGE_PAD=0` disables (`framewarp.rs:69`, `:82-85`) | anti-dup: ours already had the NGX 4-matrix gather (`framewarp.rs:975-1192`), `clip_to_clip_of` (`dlssfg.rs:901`) and `to_f32_16` (`:897`); no Layout, mirror pass, Margin or WarpPath existed; red 46 compile errors, green suite 648 passed (lead re-verified), 7 margin tests; `field.rs` (~300 lines) was **not ported in this commit** - our `dlssfg` had no `WarpPath::RotationField` consumer then (`port-framewarp-margin.md`; `291ab71` later adds the field and the path); **in-game visual/perf check pending** |
| `6545bd8` | mip-compaction increment 1 (`survey-mips.md`), single-threaded and Mutex-guarded as before: retry history keyed by (heap, hosted ptr) with (revision, retry frame) and per-reason backoff - NoFit 16, Rejected 8, Driver 0 frames (`mips.rs:2393-2442`); a per-page resume cursor saved at the 4th refusal that rotates the next look's order (`:2413-2431`); pressure-adaptive limits 8 MiB/12 textures calm vs 32 MiB/48 under pressure, history cleared on a pressure change (`:2280-2281`, `:2352-2358`, `:2404-2408`); `place_limited` extracted (`:2363`, `:2394-2441`); the copy, descriptor exchange and store update stay in the same critical section | red: with the history stubbed, `a_blocked_prefix_does_not_hide_the_next_texture` returned [] instead of [5], the 41-candidate companion retried heaps 1-4 forever, and the pressure-reopen test saw no remembered refusal; green 4/4 refusal tests, mips 18/18 (lead re-verified); kept our movable predicate (unsent none + sent) over vodka's landing/readback one - no such fields, no placement->publish window until worker placement is ported; **limitation** (closed by `9128fed`): the shim reported heap ids only, so page/revision/level wired as 0 in production until it exported them; **in-game A/B pending** |
| `6a5be5c` | PTLAS consulted on the TLAS build path: `rt/ptlas.rs` gains `Plan` + `plan()` mapping a `Decision` to build flags and slot state (`:333`, `:343`); `record_jobs` consults the layer (`rt.rs:3915-3955`, call `:3925`), records counters and notes the slot after put (`:4108-4119`), drops slots when a structure ends (`:1464`), with the seam kept pure via `ptlas_build` (`:3664`) and `ptlas_inert_blas_gpu` (`:3656`); new test at `rt.rs:4470` | red: left FallbackNormalFull, right FullAllowUpdate(Initial); green rt:: 48 passed, rt::ptlas 9 passed (lead re-verified), suite 654; **activation still incomplete**: an in-place PERFORM_UPDATE needs the layer-owned inert stand-in BLAS; `704fe27` now builds it when `LARP_PTLAS=1` (`ptlas_inert_blas_gpu` `rt.rs:3693-3694`), but the instance-pass swap is deferred, so `can_activate` is false in production and `LARP_PTLAS` stays default OFF; slots use record_id = 0 (no discarded-recording rollback on this path) |
| `8b30794` | adaptive pacer wired into the flip wait: `pace_flip` (`frame.rs:255`) consults `Pacer::arrived` only for a blocking flip (kind == FLIP, pacing on, limit >= interval, wait <= limit) and extends the wait as `wait.max(hold.min(limit))` (`:274`) - the same arithmetic as vodka v0.9.0 `frame.rs:656-663`; call site `:328-329`, release after a successful wait `:338-342`; FLIP = 2 (`:26`) for parity with vodka | `LARP_FRAME_PACING` still default **OFF**; red: `the_flip_wait_is_held_by_the_pacer_within_its_limit` failed left 5ms right 25ms with `pace_flip` stubbed; green suite 654 passed (lead re-verified, no flakes); the test also asserts a poll and the origin wait are untouched and that with pacing off the clock closure is never called; **in-game A/B pending** - 120 s heavy scene, both arms, p99 frame time + p95 jitter (`wire-framepace.md`) |
| `704fe27` | PTLAS inert-BLAS activation + RT opt port (two reports in one commit because `rt.rs` carries both in the same `record_jobs` hunk): `rt/ptlas.rs` gains `InertAnswer` (`Built`/`Rejected`) + an `inert_gpu` gate and `build_inert_blas` with real D3D12 calls (NaN-x triangle, prebuild, structure/scratch buffers, host list build, execute), degrading to `Rejected` on every failure so activation fails closed; `Ready` owns `ptlas_inert_blas`, built once in `make_ready` when `LARP_PTLAS=1`, and the build path reads its VA instead of a hard-coded `None` (`rt.rs:3687`, `:3951`; at HEAD `ptlas_inert_blas_gpu` `rt.rs:3693-3694`, use `:3954`). RT opt (`port-rt-opt.md`): `PREBUILD_MEMO`, `KEPT_PLACE`, `ONE_READ`, `SAID_LOCAL` ported to `rt/opt.rs`; `LIVE_LEAN` already present; `NO_POSITIONS` has no equivalent switch (documented follow-up) | red: the mocked-device test failed left `Some(0)` right `None` before the null/rejection guard; stubbing the three ported opt bodies failed 3/3; rt:: 53 passed, 0 failed, 3 ignored; full suite 668 passed, 0 failed, 21 ignored (lead-verified); `LARP_OPT_RT_PREBUILD_MEMO`, `_KEPT_PLACE`, `_ONE_READ`, `_SAID_LOCAL` all default **OFF** (upstream on); **the instance-pass swap is still deferred, so `LARP_PTLAS=1` stays OFF in-game** |
| `9128fed` | mip-compaction increment 2 (`impl-shim-mipstats.md`), closing `6545bd8`'s "heap ids only" limitation: `shim.cpp` keeps `revision[5]` per pool, bumped under the lock when a piece is taken (`:194`) or actually returned (`:216`), plus a `sparse_scan` counter, and exports `larp_d3d12ma_sparse_stats` (`:487`, page + one revision per returned heap, false past 64) and `larp_d3d12ma_sparse_page` (`:500`); `larp_d3d12ma_sparse` (`:526-586`) pages its list and computes pooled/taken/free over genuinely movable pools, matching vodka v0.9.0. Rust: `texheap.rs:285-298` `sparse_stats(count)` + `SPARSE_HEAPS`; `mips.rs` wires page/revisions by rank, uses `cardmem::pressure_level()` for level, and keeps the page-0/revision-0 fallback when the shim reports nothing | red: `the_production_mapping_wires_the_shims_page_and_revisions` (`mips.rs:4050`) asserts the fallback zeros and the wired `Some((2,[7,8]))` case; `a_multi_page_snapshot_resumes_on_its_own_page` (`:4064`); `a_refusal_waits_for_its_frame_or_a_new_revision` (`:4096`); the WARP test checks the shim's stats (`texheap.rs:516-528`); full suite 668 passed, 0 failed, 21 ignored (lead-verified); **in-game A/B pending** |
| `291ab71` | DLSS-G bidirectional distortion field (`impl-framewarp-field.md`, port of vodka v0.9.0; only the ignored GPU test's adapter check adapted, `0x10de` instead of the absent `crate::vendor`): new `framewarp/field.rs` + `field/tests.rs`; `WarpPath { Direct, FrameGeneration, RotationField }`, `for_generation`, `generation_path`, `LARP_FRAME_WARP_FG_FIELD` (**default on**) at `framewarp.rs:212-218`; `RotationField` forces orbit radius 0 (`:1557`) so the views differ by pure rotation; `record_warp` takes a path and returns `Warped { output, target }` (`:1492-1665`); `dlssfg.rs:972-974`, `1863-1975` `Presenting` owns `warp_field`/`field_refused` (reset on resize `:2153-2154`), records the field after the warp (zero on still frames, never recycling the previous rotation), tags `BUFFER_DISTORTION = 50`, and uses the warped picture only when `use_warped_picture` agrees (`:1719-1730`); a field failure latches refusal. Seams outside the named files: `streamline.rs:79`, `876-914` (tag gained the optional distortion input, array 3->4) and `host.rs:15693-15705` (direct caller passes `WarpPath::Direct`, takes `.output`) | red: selection test first; after a package clean, 6 errors, all `WarpPath` missing in the new test; green framewarp:: 22 passed / 1 ignored, `dlssfg::tests::` 5 passed; full suite 668 passed, 0 failed, 21 ignored (lead-verified); **in-game validation pending** - DLSS-G on, rotate at the 1.9 degree clamp, field on vs `LARP_FRAME_WARP_FG_FIELD=0` |
| `13ef259` | Darner screen-pass split (`bf9947d`): the queue premise was wrong - unread indirect dispatches already run as the title made them (`draw.rs:8035-8043` + `indirect.rs:787-800`: `bounded` returns `Some(Unread)` for unknown hashes, so `parts` is `None` and one `ExecuteIndirect` is recorded). The genuinely missing piece is `bf9947d`'s six-hash `OVER` mitigation for screen-sized passes: `SCREEN_PASSES` (`indirect.rs:612-619`), flag `LARP_SPLIT_SCREEN_PASSES` (**default OFF**, read at `:626`), `bounded_with` (`:795-799`). Anti-dup: a sorted-set diff of our `OVER` (`:633-645`) against upstream's 11+6 shows exactly six additions, no removals, and none exists on the split path (two appear only in `GUARDED`, a clamp guard) | red: left `Some(Unread)` right `None`; green indirect 11 passed (lead re-verified); **honest limitation**: Darner's source was unreachable this run (no URL in `fork-darner.md`, clone gone), so the upstream hunk comes from `patch-unread-indirect.md`; **in-game A/B pending** |
| `2aeb5f0` | shader purity fix: `Global::is_constant_table()` = `init.is_some() && !private`, used by the load effect at `opt.rs:3353` (the only site - no `in_constant_table`/`in_bounds_constant` here). `private_global` sets an initializer AND `private` (`bitcode.rs:720-727`) and is stored to (loop phi slots, `loops.rs:337`), so classifying its load `Pure` let LICM (`REUSE` -> `hoist_loop_invariant`, `opt.rs:6109`) hoist it out of a loop that stores to it. Idea from LarpCity `51f8112` (#436), found by the ecosystem scout | **red first**: `a_private_global_load_is_not_hoisted_out_of_a_loop_that_stores_to_it` (`opt.rs:13366`) failed left 0 right 1 (the load left the loop); green after the predicate; larp-shader suite 197 passed; only the known `llvm_names` corpus test fails (external LLVM corpus absent) |
| `5504ea1` | copy-queue stall instrumentation (`stab-copyqueue-experiment.md`): code coupling first - `Host::behind_copies` waits for the copy fence on the host queue (`host.rs:8310-8330`), `residency::execute` -> `gate` puts a wait on the COPY queue for every pending texture-residency fence before each copy `ExecuteCommandLists` (`residency.rs:154-193`), and the texture side is budget-driven (`mips.rs:2021-2060` trim, `cardmem.rs:335-420` pressure, compaction `mips.rs:2229-2264`, `2456-2547`). Three explanations (H1 mip-eviction churn, H2 sparse-heap compaction, H3 copy-queue serialization; H1/H2 can feed H3) and the counters that distinguish them: copy-queue lag, host behind-copy waits + worst lag, kept-mip churn (dropped then re-asked within 120 frames), compaction moved/bytes, card used/target/budget + pressure level, window classification. **Default OFF** (`LARP_STAB_COUNTERS=1` read once, `stabviz.rs:38-41`), counter-only when on (`host.rs:8283-8288`, `8332-8339`, `15287`; `mips.rs:1944-1975`, `2118-2123`) | red first with stubs (5/6 failed) -> 6/6 pass; full suite 675 passed, 0 failed, 21 ignored (lead-verified); **in-game A/B specified, not run**: Control vs `LARP_COMPACT_TEXTURES=0` (H2) vs `--card-budget 5200` (H1), both orders, matched ruler, ADOPT only if p99 AND stall count improve by >=2x noise in both orders with us/draw not worse |
| `aebe2e1` | mips content-index steps 1-2 (`plan-mips-content-index.md`, LarpCity `576de5a`): `Hosted::leaving()` (`texevents.rs:877`), a `StoreTexture` trait + `Store<T>` with a `ContentIndex` (`by_content`), and all mutations routed through `insert_entry`/`remove_entry` (`mips.rs:2047-2216`; find returns `T` `:2064`) | **plumbing only, behaviour identical**; red: `E0433 cannot find type ContentIndex` (`mips.rs:4138`); green mips 24 passed (lead re-verified), full suite 681 after one rerun (flakes in concurrently edited RR files); steps 3-6 remained |
| `9950c30` | RR: no auto-exposure on RR (`wants_auto_exposure = auto_exposure && packed.is_none()`, `dlss.rs:1297`, used at the create-flag site `:1332`) and a clean hit guide (`hit_sanitize` default ON, `hit_filter` default OFF, `rr.rs:382`/`:390`; HLSL `clean_hit` `convert.rs:125-138` keeps finite in-range values, maps NaN/Inf/\|v\|>65504 to 0) | red: both tests failed with the fixes reverted; green suite 681 passed (lead re-verified); **unit tests check shader source and the CPU model only - they cannot run HLSL**; E1/E1b/E1c/E5 are the GPU evidence |
| `fd50b11` | mips steps 3-4: `short_of_room` variant 3a (`mips.rs:2119`, `limit == 0 \|\| kept_bytes + adding > limit` - this lineage has no `pressure_need`/`Room`, so 3b would exceed steps 3-4), `has_usable_finer` (`:2102`), `drop_coarser_kept` (`:2159`), `enter_at` (`:2132`), `release_at` (`:2210`); copy/descriptor/store critical section and trim order unchanged | red: `E0599` no method `short_of_room`, then a stubbed `drop_coarser_kept` assertion `!store.by_name.contains_key(&coarse_kept)`; green mips 32 passed (lead re-verified), full suite 695; **needs an in-game corruption + VRAM check** (fast-drive scene, kept-mips and cardmem lines, pressure case - `impl-mips-content-index-2.md`) |
| `deadd80` | RR patch 1B (`plan-rr-fixes.md`): a sanitized HDR colour copy for DLSSD - `rr/convert.rs` `clean_hdr` HLSL (`:141`, mirrors lmb `mask_combine.rs:77-80`), the `flags & 4u` clamped copy (`:168`), `sanitize_color_format` (`:272`), VIEWS 11->12 (`:285`), colour UAV at descriptor 11; `rr.rs` `color_sanitize()` (`:399`, `LARP_RR_SANITIZE_COLOR`) wired through the convert path (`:619`); NGX Color binds the copy when present (`dlss.rs:1857-1858`) | **default OFF** (shader root-constant bit 2, not a define); red: `the_colour_copy_to_dlssd_is_sanitized` failed (no `if ((flags & 4u) != 0u) {` in the shader); green `rr::` 33 passed, 1 ignored (lead re-verified), full suite 695 on the agent run (one unrelated mips flake passed on rerun); unit tests cannot run HLSL; in-game E1d (`LARP_RR_SANITIZE_COLOR=1`) after E6 localizes which layer is white |
| `bfcb7d7` | size-bounded prune of the on-disk caches (`stab-disk-growth.md`): new `larp-pipeline/src/prune.rs` - `plan` (`:89`) takes whole files oldest-first by mtime until under budget, stops at the first entry modified at/after run start and skips `in_use`; `prune` (`:124`) walks the dir, keeps files another process holds, cleans empty shard dirs, returns before/after/removed/kept; wired into `shader_cache.rs:83-84` (`Store::open` -> `prune_dir`) and `blobs.rs:66-68` (`use_pipeline_cache` -> `prune_cache`, blobs + `created-*`); caps `LARP_SHADER_CACHE_MB` (default 2048, `prune.rs:32`) and `LARP_PIPELINE_CACHE_MB` (default 4096, `:37`); 0 empties older entries, unset/empty/non-numeric falls back | red: with `plan` stubbed no-op, 8 prune tests failed; green larp-pipeline 31/31, larp-gpu prune 3/3 (lead re-verified); **at the defaults nothing is pruned today** (798 MB shaders, 713 MB pipelines, `stab-disk-growth.md:44-50`) - the caps bound future growth only; the dstorage store stays separately capped (`LARP_DSTORAGE_CACHE_GB`) |
| `ff03898` | `sources()` listed every compiled shader source but `emit/const_fold.rs` (`lib.rs:48`; compiled `emit/mod.rs:108`, re-exported `:109`) | red: `sources_holds_every_source_but_the_data_entries_once` (`tests/sources.rs:58`, assertion `:95`) printed "add to larp_shader::sources: emit/const_fold.rs"; fix is `include_str!` at `lib.rs:60`; green: sources 2 passed, larp-shader 197 unit passed (only the known `llvm_names` corpus test fails - external corpus absent); missing since `c3e0a2d` |
| `3e51f96` | mips content-index steps 5-6: `COARSER_RETIRED = 55`, `COUNTS = 56` (`mips.rs:3874-3875`, appended after `LANDING_US` - upstream's 44 is our `EARLY_MADE` `:3863`), added at both upstream sites (`:2191` `drop_coarser_kept`, `:2229` `release_at`), stats line after `SUPERSEDED` (`:3988`, `:4001`); seeded random test `:4694`, ignored benchmark `:4759-4847`, counter test `:4849` | red: `E0425` cannot find `COARSER_RETIRED` at the three reads; green: mips 34 passed, 1 ignored, full crate 697 passed, 22 ignored; upstream's ignored benchmark was latently broken (its target is never seeded, so the indexed path early-returns) - fixed here, 6.85x in debug; **the counter increments need the `diagnostics` feature**, so the committed test pins only the index/`COUNTS` wiring; **in-game corruption/VRAM check (step 4) still outstanding** |
| `e6e9d6a` | buffered read opens (`LARP_FILES_BUFFERED`): inline `opens` module in `files.rs:259-402` (`NO_BUFFERING`/`RANDOM_ACCESS`/`SEQUENTIAL_SCAN`, `buffered()`, `flags_for()`), wired into `CreateFileW` (`:404-461`), `CreateFileA` (`:463-521`, wide twin and ANSI), `CreateFile2` (`:523-576`, flags read only for the exact extended-struct size); `dstorage.rs:140-148` opens via `open_w_as_given` so DirectStorage's random-access handles keep their flags | red: `only_reads_lose_no_buffering_and_only_with_the_switch` failed left `0x6000_0080` right `0x4800_0080` (`files.rs:368`); green: files 4 passed, broader file filter 6; **pure logic tests only - the OS-cache effect needs a game run with and without the switch** |
| `cbdeaba` | D16 depth-bias scaling (`D16_S8`): `title_bias`/`d16` on `GraphicsState` with defaults, `D16_S8 = 118`, `d16_bias` = `saturating_mul(256)`, `d16_bias_on` (`LARP_D16_BIAS` kill switch), `scale_bias()`; the kind-10 (rasterizer) and kind-16 (depth format) read arms rescale from the saved title bias in either stream order | red: both plan tests failed to compile (8 errors - the symbols were absent); green: pipeline 84 passed, full crate 700 passed, 22 ignored; **in-game check pending**: night headlight shadow edges, `LARP_D16_BIAS=0` vs unset (expect the ripples to go and the shadow to stay attached) |
| `8fc888c` | internal SSA/type verifier (`emit/bitcode/verify.rs`, 708 lines): `Module::verify` checks ranges, unique placement, dominance, phi placement/preds/edge availability and per-opcode types, adapted to our model (no `Half`/`Vector` arms, no `nuw`/`nsw`, no `FpTrunc`/`FpExt`) | wired at `bitcode.rs:14`, `lib.rs:59`, `opt.rs:773`, `shader.rs:1219,1222`, **behind `LARP_VERIFY` (default off)**; red: `E0599` no method `verify`; green: 26/26 verifier tests, lib 223 passed, conformance 3 passed with `LARP_VERIFY=1` on real shaders, no panic - a correctness net, not a runtime change |
| `70fbe74` | ownerless views get a second chance: `asked_again: Vec<u64>` on `Views` (`descriptor.rs:545-549`, init `:564`), `entry_kept` (`:913`) sets the bit on an ownerless hit, `keep_ownerless` (`:955`) makes room by popping the front and requeuing it when its generation is current and its bit is set (clearing the bit, else freeing it), so each entry is passed over at most once per ask | red: assertion failed `views.index.contains_key(&a)` (`descriptor.rs:2197`); green: descriptor 34 passed, 2 ignored; **capacity unchanged** - ours stays 2^20; upstream's 2^21 with `LARP_OWNERLESS_VIEWS` is proposed in the report, not changed here |
| `e9882eb` | out-of-process minidump (`crash_dump.rs`, port of larpcity `6cc38b1`'s 2558-line module with a local Wine probe): prepared at log setup, written from `report_unhandled`; hidden `CrashDump` subcommand intercepted in `apps/larp/src/main.rs` before logging/allocator/D3D12; two `windows-sys` features, no new crates | red: the MDMP-writer test failed against a stub; green: larp-loader 74 passed (the first run had one flake that did not reproduce), including a deliberate-crash child leaving a `0xC0000005` MDMP dump; the hidden subcommand smoke test prints only `no pid=` and exits 87, proving interception; **small dumps only** - `MiniDumpWithFullMemory` is never used at this disk size; the out-of-process helper path rests on upstream's two green tests, and a real game crash has not produced a dump yet |
| `17a0043` | queue: join held submissions behind met waits (`queue.rs`) | `LARP_JOIN_HELD` default **OFF**; only the late path joins |
| `be93e44` | shadow: pre-create a taken buffer's host copy ahead of the draw (`shadow.rs`) | `LARP_BUFFER_AHEAD` default **OFF**; ported from larp-more-better + tequila (no `bufahead.rs` in Darner) |
| `abcf0cb` | aside: handoff seam and wait accounting for the heap pass beside a list (`aside.rs`, `draw.rs`) | `LARP_HEAP_PASS_ASIDE` default **OFF**; the pass is **not moved** - boundary is the private `HostList` splice, worker device work and heap lifetime |
| `f5f0f6b` | host: the present queue and the once-a-second sweep off the submit thread (`present_queue.rs`, `host/sweepthread.rs`; present_queue was rescued uncommitted work HEAD never had) | `LARP_PRESENT_QUEUE` / `LARP_SWEEP_OFF_THREAD` both default **OFF** |
| `ae4fe73` | list: declare the `v2_bind` module | no behaviour |
| `ca40cd5` | loader TLS remainder: rewrite log, dirty-page commit with rollback, keep-index planning (`tls.rs`) | `LARP_TLS_ELIDE` / `LARP_TLS_KEEP_INDEX` default **OFF**; loader 99 passed / 1 ignored |
| `494daa5` | mips level-set recovery: `level_delta`, `read_levels`, `missing_pieces`, `record_pieces` (`mips.rs:825-872`) - a mip's level set rebuilt from the pieces that landed | always on, **no switch**; `pressure_need` skipped (no upstream symbol - nearest is `kept_deficit`); larp-gpu 785 / 0 / 22 |
| `b379433` | list: recycle in batches - one `SPARE_STATES` + one IDLE lock per pool per call, thread-local scratch | **unconditional**, behaviour-preserving (same items/limits/counters); no switch |
| `d9ec9d7` | descriptor `v2_fast` slot pool + change ring (`v2_fast.rs`: `AtomicSlotPool`, `AtomicChangeRing`; host/stage wiring) | `LARP_V2_DESC_FAST` default **OFF** (upstream on); 8 MiB ring, lazily |
| `d7d3654` | xmem: reserve physical sections and commit pages as the views map (`xmem.rs`) | `LARP_XMEM_LAZY_COMMIT` default **OFF** here (upstream on) - `=1` enables |
| `237ccd5` | larp-hle: read XVD/XVC containers and decrypt content pages (AES-128-CBC 4 KiB pages, SHA-256 block tree; hand-written AES/SHA, NIST/FIPS vectors) | no switch; new `modules/xvd.rs`; 14/14 tests |
| `41712a0` | PIX3 event markers around each command list (`pix3.rs` encoder + `Sink`, nesting `Scope`; `host.rs` open/end) | `LARP_PIX3` default **OFF** (only `1` turns it on); larp-gpu 797 / 22 |
| `e1da8bc` | GDK slots: XGameSave 6/6, XUser 11/11, XPackage 10/18 (the 8 above `0xd0` stay logged `E_NOTIMPL`) | no switch; larp-hle 329 / 0 / 2 |
| `60204ab` | DStorage console destinations: physical page targets, swizzled BC placement via `larp_formats::texture`, 1:1 GDeflate 32-lane tile decoder (`modules/dstorage.rs:1218-1230`) | no switch; replaces the `E_NOTIMPL` block |
| `6201287` | guest CPU topology presented to the title (`kernel.rs`): the console's shape instead of the host's | `LARP_GUEST_CPU_TOPOLOGY` unset = host answers unchanged; `console`/`auto`/`default` = 7 cores SMT, `smt-off`, `<cores>c<threads>t`, `off`/`host` |
| `929fa81` | draw: `heap_tables` keyed by `(list id, heaps, gpu)`, a `heap_table_hit` answered before heap resolution in `view_shifts`/`heap_buffers` (`draw.rs:4649-4669`), as upstream lmb `draw.rs:7516-7522`, `:7559-7565` | `LARP_FAST_HEAP_TABLES` default **OFF** in this tree (the lead flipped the agent's upstream-style default): the early hit trusts the cached address and upstream's ABA guard `view_heap_id` has no local equivalent yet; 1 targeted test, larp-gpu 804 passed / 22 ignored (lead re-run) |
| `a6b9508` | cardmem: the never-raising clamp named and tested as `clamped_budget` (`system.min(asked)`), plus tequila's pressure watchdog state machine (2 s checks, 3-check streak, 20 s cooldown; ticked once a frame after the look lock drops, escalates texture detail when the card stays past budget or OS RAM < 1 GiB) | `LARP_CARD_WATCHDOG` default **OFF** (`=1`/`on` enables); 22 cardmem tests, larp-gpu 804 passed / 22 ignored (lead re-run); tequila's stage-1 kept-mip cap is unreachable from `cardmem.rs`, so the watchdog has two texture-detail stages only |
| `c5ca6bc` | audio: new `audio/spatial.rs` (lmb `audio/spatial.rs:60-97`, `:329-487`) - detect a 5.1-Back endpoint (6ch, `0xFFFE`, `cbSize>=22`, mask `0x3F`), relabel mask `0x60` -> `0x180` and SideLeft/Right objects to BackLeft/Right, hook `IMMDevice::Activate` -> `ActivateSpatialAudioStream` -> `ActivateSpatialAudioObject`; `device.rs` installs it, `telemetry.rs` counts relabels | `LARP_AUDIO_51_REMAP` default **OFF** (opt-in, diverging from upstream's default-on); red then 10 green, larp-hle 333 passed / 2 ignored, larp-gpu 804 passed / 22 ignored (lead re-run); upstream's PCM diagnostics and cycle/gap telemetry left out |
| `2c9f75f` | barriers: `title_groups` folds `a` then `b` into `{before: a.before, after: b.after}` when `b.wait ⊆ a.wait` and `a.signal ⊆ b.signal`, drops exact non-wildcard inverse pairs, emits the settled barrier at the first slot of its run (blackwall `barrier_scope.cpp:176-180`, `:192-205`, `:207-214`, `:313-326`) | default **ON**, `LARP_BARRIER_FOLD=0` is the A/B kill switch (`barriers.rs:917-930`); split halves and execute-indirect ordering never fold, wildcard same-state pairs never cancel; 7 fold tests, larp-gpu 812 passed / 22 ignored (lead re-run); more conservative than upstream's per-resource keying on purpose |
| `262ac4f` | present: `PresentOutcome` + the pure `present_outcome(i32)` classifier, `after_retries` and bounded-retry constants in `present_queue.rs`; `host.rs` routes both present paths through `present_recovering` - retry recoverable statuses, device-removed fatal only once confirmed (reported), remake the swap chain after draining on a mode change (blackwall `present_recovery.cpp:19-29`) | no switch; red on the occluded status then green; larp-gpu 812 passed / 22 ignored (lead re-run) |
| `1156aa2` | xmem: reserve a 512 MiB virtual-only range wholly below 4 GiB (`VirtualAlloc2` `MEM_RESERVE` `PAGE_NOACCESS`, `[0x10000, 4 GiB)`) on the first 32-bit XMem request; a failed 32-bit placement releases it once and retries the identical call (blackwall `low4g_cushion.cpp:60-73`, `:227-259`) | `LARP_LOW4G_CUSHION` default **OFF** until an in-game run proves it (upstream defaults on); address space only, so it can never starve the title; 6 new tests, larp-hle 339 passed / 2 ignored (lead re-run); reserved lazily at the first 32-bit call, per-module static, no re-reserve |
| `340f696` | crash: `nearest_export` walks the faulting module's PE export directory with every read bounds-checked against `SizeOfImage`, keeps the highest export RVA <= the fault RVA, and prints module+rva export+offset (falling back to the old form); no-heap walk (blackwall `crash_symbolizer.cpp:34-111`) | no switch; red 2 failed then green 5 passed; larp-loader 104 passed / 1 ignored (lead re-run) |
| `f9099e0` | VRAM-saving ports from VIctory Bogdy: (1) `LARP_MIP_TAILS` - `PoolHeap` maps a prefix of a reserved tiled copy, `mipable`/`mip_tails` helpers and capped maps per member in `tile_layout` (victory-gpu `tiles.rs:266-320`); (2) `LARP_SMALL_TEXTURES` - new `resource/small.rs` packs title-owned small textures into shared 64 KiB heaps via `D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT`, heap kept through private data (victory-gpu `resource/small.rs:1-58`) | both default **OFF**; red (left 16 right 4; `candidate(&d)`) then green; larp-gpu 816 passed / 22 ignored (lead re-run); upstream's sampling demand hook not wired (files not owned) |
| `552296e` | formats: `Cursor::payload_into` replaces the byte-at-a-time XMA gather - bulk extend for aligned runs, 8-byte big-endian words plus byte pairs for unaligned, `bits(8)` only at packet boundaries; `read_frame_into_inner` calls it (pengvin-formats `xma.rs:128-165`) | no switch; equivalence proven against a frozen copy of the old loop over 300 random cases (every byte, success and failure), larp-formats 84 passed / 2 ignored (lead re-run); on truncated input the buffer may hold fewer partial bytes (return unchanged, sole caller discards on `None`) |
| `1e49e87` | loader: `prologue.rs` decodes and re-emits a detoured prologue - `Entry::{Jump,Call}`, RIP-relative re-aiming, direct jmp/jcc/call re-encoding (absolute forms when out of range), stack-displacement rebasing, loud refusals (frame-pointer setup, `and rsp`, `[rbp+..]`, indirect branches, returns, unrebased stack operands, branches into the prologue, >32 bytes); `detour_prologue()` with a shared `reserve()`/`install()` refactor (pengvin-loader `prologue.rs:46-192`) | no switch (always-on detour path); 12 prologue + 2 detour integration tests; larp-loader 117 passed / 1 ignored plus the known address-dependent insertq flake (passes in isolation) |
| `78da062` | pe: the section table is checked against the file before use (`:158-179`), and exports come from the generic `file.exports()` iterator (`:350-390`, call `:169`) instead of `table.exports()`, which overwrote a name when two exports shared an address slot (pengvin-pe `image.rs:150-171`, `:347-387`) | no switch; red (alpha lost to beta; an out-of-bounds section parsed `Ok`) then green; larp-pe 2 passed (lead re-run); export ordering becomes name-table order then ordinal-only, address-0 named exports are no longer filtered, no VirtualSize/SizeOfImage validation, BSS skipped |
| `f9779bd` | shader: per-opcode tally of emitted DXIL in new `optally.rs` - fixed `[AtomicU64; 512]` table, one relaxed add on the hot path, inline name copy only on first instruction, overflow row, atexit dump to stderr (pengvin-shader `spirv/op_tally.rs:8-95`) | `LARP_OP_TALLY` default **OFF** (`=1`; any value but `0` on); 3 passed, rest of larp-shader passes except the environmental llvm-corpus test; the call site (`emit/bitcode.rs:786`) is documented, not wired (file not owned) |
| `c135efd` | descriptor: `srv_shape` (`:3527-3622`) runs before the format/subresource checks for texture-object and placed views - 3D viewed as 2D/2DArray -> 3D view of the mip (refused past the depth), 2D viewed as 1D -> 2D with the same mip range, matching shapes forwarded, else a null view (blackwall `d3d12x_translate.cpp:1494-1600`, applied `d3d12_xs_shim.cpp:25246-25288`) | no switch; red (2DArray stayed dimension 5) then green; larp-gpu 831 passed / 22 ignored (lead re-run); 3D W-span is a documented gap (`D3D12_TEX3D_SRV` has no FirstWSlice/WSize) |
| `0fbefa5` | shader_cache: entries can carry a versioned unit-map trace (id = domain/name hash, value = dependency digest) in a new VSH2 payload beside legacy VSH1; `cached()` verifies exact match on read; `build()`/`dependencies()` share one `OnceLock<Build>` (pengvin-shader `dependencies.rs:12-57`, `trace.rs:124-284`, `receipts.rs:43-78`) | `LARP_SHADER_CACHE_TRACE=1` opt-in for the trace, default **OFF**; 15/15 shader_cache tests, larp-gpu 831 passed / 22 ignored (lead re-run); upstream's subset-invalidation win is not claimed - it needs build-time instrumentation in larp-shader |
| `b5fb71b` | residency: blackwall's `OnFrameBoundary` policy (`residency_policy.cpp:249-356`) - rung ladder, class mapping, pure Policy (protected raise, under-budget restore, two-pass one-rung demotion), a registry of live textures with refcount pruning, applied through `SetResidencyPriority` at most once per frame | `LARP_RESIDENCY_DEMOTION` default **OFF**, on top of `LARP_RESIDENCY_PRIORITY`; red 5 on a stub then 13/13; larp-gpu 831 passed / 22 ignored (lead re-run); the boundary runs lazily on the first texture tagged in a new frame (an exact per-frame hook needs `frame.rs`/`residency.rs`) |
| `06d8828` | shader: `hostmath` - run() evaluates PengVIn's 30 named FTZ/NaN/half-rounding cases on the CPU in IEEE and in an FTZ model, `ftz_probe_failures()` checks a GPU readback, `f32_to_f16_rne()` pins the half-rounding rule, `PROBE_HLSL` is the in-game compute spec (pengvin-shader `spirv/ftz_probe.rs:6-60`, answers `:227-258`) | no switch (CPU probe); 6 hostmath tests; larp-shader 236 lib tests pass except the external-corpus `llvm_names` test; the FTZ column matches all 30 hardware-FTZ answers (IEEE differs on 23), case 6 is the DAZ witness, cases 26/28 are pre-rounding flushes, case 11 vs 12 shows fma (one rounding) vs mad (two); the driver's own answer is only measured by the in-game dispatch |
| `084b039` | gpu: new `writeback.rs` over a `Memory` trait (`watch::title_memory_reading/writing`, `host::write_mapped`) - a write spanning a reassigned page is no longer merged blindly (the naive path wrote 196,608 B where 131,072 was owned); ported in model from victory-gpu `writeback.rs:1-6` | `LARP_WRITEBACK_OWNERSHIP` default **OFF** (unset/`0`/`off` = off); 3 ported tests; larp-gpu 866 passed / 22 ignored (lead re-run; module declared in `lib.rs` by the lead) |
| `41ccb21` | gpu: new `texback.rs` - tile the readback rows through `Layout::tile` and write them to title memory via `host::copy_mapped`, hooked into the kept-buffer path (`Kept.landing :200`, built `:386`, landed `:530`), with a `ResourceDesc::kind()` accessor (victory-gpu `texback.rs:1-26`, `land()` `:189-241`) | `LARP_TEXTURE_BACK` default **OFF** (kind list; unset = no buffer, no copy, no write); red (texel 1,0 left 0.0 right 1.0) then 2/2; larp-gpu 866 passed / 22 ignored (lead re-run); in-game visual correctness unverified, ocean kind list needs a run |
| `21f2e21` | hle: XMem small-block pool - power-of-two classes in 4 MiB `VirtualAlloc2` cells (one spare), a `Block` enum in the registry, a gated small path in alloc/free (pengvin-hle `xmem/small.rs:1-239`, wired `xmem.rs:25`, `:494`, `:558-573`, `:624-644`) | `LARP_XMEM_SMALL_POOL` default **OFF** (`1`/`on`/`true`; unset = old `std::alloc` path); 22 xmem tests, larp-hle 347 passed / 2 ignored (lead re-run); pool BTreeMap inserts are infallible (as upstream) so extreme OOM could abort, one pool only, env cached per process |
| `69633b9` | gpu: new `host/root_promote.rs` - the promotion planner, policy and plan digests, `PendingWriteRanges`, `PromotedBindingCache` (30 tests); ported from blackwall `root_binding.cpp:120-195`, `:426-552`; ours had only partial analogues (`pipeline/host.rs:1027-1149`, `draw.rs:2801-2822`, `shadow.rs:502-519`) | `LARP_ROOT_BINDING_PROMOTION` default **OFF** (must be set to opt in); red 14 planner tests then green 30/30; larp-gpu 866 passed / 22 ignored (lead re-run); bind-path wiring in `draw.rs` and `pipeline/host.rs` documented, not applied |
| `35bfa8b` | shader: new `corpus.rs` - recursive sorted module discovery, a generic `validate_dir` core (one verdict per module, read errors become failures, never aborts early), a dxil.dll-bound `validate_dxil_dir` via `emit::validator::Validator`, and a `Summary` with `failures_by_reason`; the method comes from pengvin's SPIR-V corpus harness (`examples/validate_corpus.rs`, `harness/corpus.rs:37-67`) bound to our DXIL validator | test-only, no runtime switch (`LARP_DXIL_CORPUS` points it at a real diagnose dump; `LARP_DXIL` picks the validator DLL); red (unresolved import) then 3 passed; larp-shader 238+ lib tests pass except the external-corpus failure |
| `e909a92` | shader: op-for-op CPU models of the emitted BVH box node (four boxes plus the sorting network, `bvh.rs:135`) and triangle entry (`:232`), with independent f64 oracles (`:173`, `:194`, `:293`) and seeded differential tests (`:417`, `:508`); ours had only `box_entry` (`:107`) (pengvin-shader `gfx10/exec/bvh.rs:42`, `:61`, `:93`, `:142`) | test-only, no switch; red (both seeded tests panicked 'not implemented') then 4/4 BVH tests; larp-shader lib 240 passed except the external-corpus failure |
| `61fee64` | shader: new `tests/random_gfx10.rs` - a seeded generator of whole gfx10 programs, checked by running our emitted DXIL on WARP against a CPU RDNA2 reference written in the test (small integer VALU vocabulary), plus GPU-free invariants (decode contiguity and named opcodes, SSA lift, CFG structuring, deterministic lowering) (pengvin `harness/generate.rs:36-407`, `examples/interpret_corpus.rs:20-59`) | test-only, no switch; red `unimplemented!` then green; 2000-seed soak 39.7 s; the harness caught a real MUBUF encoder bug in the test (data register is w1 bits 8-15), fixed; scope limited to one lane, wave32, straight-line, no VOPC/branches/LDS, 8 VGPRs |
| `9cf716a` | gpu: `cardwait` captures `GetLastError` the moment `WaitForSingleObject` fails, logs `wait_result`/`win32_error` and includes the error in the fatal message; a non-timeout stop no longer drops the error (tequila `host.rs:14143-14156`, `:14186-14224`) | no switch; red (a null handle must name `ERROR_INVALID_HANDLE` and not read as a timeout) then green; signaled/timeout paths unchanged; larp-gpu 867 passed / 22 ignored, larp-hle 351 passed / 2 ignored (lead re-run); three diagnostics-only `host.rs` sites still treat a non-timeout as done |
| `4f5dd1d` | hle: a 256 MiB / 256-batch bounded `sync_channel` release thread - `XMemFreePhysicalPages` hands a freed page's section to it instead of dropping it (`CloseHandle`) under the PHYSICAL lock, falling back inline when full or stopped (upstream `xmem_release_queue.cpp:121-185`; our `ReleaseQueue` `host.rs:1183-1288` handles GPU host objects only) | `LARP_XMEM_RELEASE_THREAD` default **OFF** (`=1`); red (unresolved imports) then 4/4 release-queue tests; larp-hle 351 passed / 2 ignored, larp-gpu 867 passed / 22 ignored (lead re-run); writer-stall around remaps already present in copy-free form (`watch.rs:3001-3048`, `:3075-3104`), so no change there |

## Upstream adoption (larp-more-better v0.8.1)

Gap survey of upstream `larp-more-better` v0.8.1 (`82a3657`, engine `ec5b73a`) against our `b7aab3d`.
The two histories share no merge-base, so this is a semantic comparison, not a patch series. The
licence is unchanged: both trees are GPL-3.0-or-later (`Cargo.toml:9`, `LICENSE`;
`savant-queue.md:142`).

**Taken (ports):**

- **XMA carry/resume + SIMD IMDCT/PCM kernels** (`98f0300`): stream continuation and bit-exact
  kernels. SIMD IMDCT stays opt-in (`LARP_XMA_SIMD=1`, unlike upstream's default-on) so today's
  default output bits are unchanged; the PCM kernel is on by default because it is bit-exact.
- **Varied weather** (`a0316ed`): the `larp-weather` crate, selected by `LARP_WEATHER=off|fix|varied`;
  our existing fix stays the default (upstream's default-on was deliberately not copied).
- **BVH far-slack robust traversal** (`f12fc62`): Ize 2013 slack so a grazing ray is not lost to
  f32 rounding - `FAR_SLACK` at `bvh.rs:101`, applied at `emit/intersect.rs:377-383`.
- **Settings core** (`69c8f7a`, lock `e514374`): upstream's zero-dependency settings registry,
  lossless TOML codec + migration, presets, pipeline resolution and portable `.running` lock, plus
  its contracts oracle. No consumer is wired: our `larp-game/src/settings.rs` model is richer, so
  adapting it is a data-model migration, not an adapter; i18n was assessed and not ported
  (`port-settings-core.md`).
- **WDDM residency priorities** (`c49711e`): `ID3D12Device1::SetResidencyPriority` tiering in
  `residency_priority.rs` beside our async paging. `LARP_RESIDENCY_PRIORITY` is default OFF in our
  port (upstream is auto-on at 10 GiB); `auto` follows the same 10 GiB line and `enabled()` does not
  query the host when off (`port-wddm-residency.md`).
- **RT record-jobs scratch reuse** (`a1f18bb`): per-thread reuse of the six list vectors in
  `record_jobs`. `LARP_RT_RECORD_SCRATCH` is default OFF in our port (upstream defaults on); the
  `ptlas` decision layer has since landed behind `LARP_PTLAS` (`5aade71`) and is consulted on the build path (`6a5be5c`), though activation still needs a device-owned inert BLAS so it stays default OFF; `opt`
  is the remaining RT candidate, and `async_blas` is blocked without `t4.rs`/`nvapi.rs`.
- **Validator Linux fallback** (`11da6e8`): the Win32 loader import, `Guid`, both GUID constants and
  `CreateInstance` are `#[cfg(windows)]`, so other targets build and `load()` returns a clear error
  saying dxil.dll validation requires Windows. Upstream's `build.rs` source-digest was not copied:
  it flips `sources()` from contents to names (`shader_cache.rs:303` hashes whatever it returns), so
  editing a source would stop invalidating the cache.
- **Const-assumption API** (`c3e0a2d`): `ConstKind`/`ConstAssumption`/`ConstAssumptions`, a
  thread-local scope and `translate_with_const_assumptions`, adapted so `new()` drops a location
  seen with conflicting values (order-independent) and `record()` invalidates on change. Lowering
  now consumes it (`4a95663`, sites 1-3; site 4 is structurally inapplicable) with no measurable
  timing effect (`impl-const-assumption.md`, `impl-const-wiring.md`).

**Our own, not upstream:** the lazy wave-uniform build in interval-scan loops (`6a46293`) is a local
optimisation, not a port; the ask-join cost model (`69863de`, idea from JustCity) and the upload slab
suballocator (`db35a5b`, idea from vodka) are our own implementations of PortWatch ideas, not
larp-more-better ports (`scout-portwatch-top5.md` §5). Upstream's large bitcode pass set (`d2.rs`,
`opt/*`, `wavec_barriers.rs`, ...) stays unported - `opt.rs` is deeply entangled
(gap-upstream-shader.md §2c).

**Deliberately not taken:**

- `larp-recomp` whole (27.5k lines): its host glue needs `larp-gpu::sga_bridge` and
  `larp-gpu::recomp_mem`, which our tree does not have, and every target keys on exact upstream title
  offsets (gap-upstream-features.md §2.5, §5).
- `larp-ui-d3d12` as a second device owner: its own root signatures, DXIL and upload ring would
  duplicate bookkeeping `larp-gpu` already owns; any integration must go through
  `DeviceOwnership::SharedEngine` and our heap/descriptor code (gap-upstream-features.md §2.2, §5).

Full gap tables: `state/proposals/gap-upstream-gpu.md`, `gap-upstream-shader.md`,
`gap-upstream-features.md`; the take list is `state/savant-queue.md:141-153`.

## Knob verdicts (2026-12-21, two pairs, both orders, insertq-only exe `CC77F37E` - older revision, see version skew below)

| knob | verdict | us/draw (normal / reversed) | prep (normal / reversed) | what is claimed |
|---|---|---|---|---|
| `LARP_OPT_VIEW_MIRROR=1` | **adopted** as default (`9b7b954`) | 4.35 vs 4.517 (-3.7%) / 4.301 vs 4.399 (-2.2%) | -2.6% / -3.8% | prep and per-draw only; **no fps claim** (deltas inside the +/-3-4 spread) |
| `LARP_OPT_RELEASE_HELD=1` | **rejected**, stays opt-in | 4.562 vs 4.423 (+3.1%) / 4.564 vs 4.382 (+4.2%) | +0.6% / +4.4% | nothing: worse per-draw and prep in both orders, no fps win |

Honesty caveats: hitch counts contradict across orders for both knobs (150 vs 175 then 153 vs 86 for
RELEASE_HELD; 112 vs 136 then 101 vs 88 for VIEW_MIRROR) - they are noise, not evidence. fps medians
moved both ways and stay inside the run-to-run spread.

## Measurement rules (2026-12-21)

- **Margin = 2x noise.** Same-order repeats give a noise floor of ~2.4% (`shadder-pair-v2.ps1`), so a
  pair is graded on `margin = 2 x noise` (~4.8%): HOLD unless both orders agree in sign and every
  per-draw delta clears the margin. ADOPT if the mean is <= -margin; REJECT if >= +margin or the run
  is INVALID / GPU-stalled / draws mismatch > 5% (`shadder-ledger.md:157-158`).
- **Matched-draw ruler.** Cluster the union of both legs' draws, pick the largest mode with N=12 per
  leg, and grade us/draw medians with margin = 2x noise. N=12 is justified by resampling 26 legs
  (2-sigma ~5.6% fits a 6% margin; at N=9 it does not). The old +/-10% band could select nothing and
  its noise floor was computed on full-window us/draw, so workload drift poisoned the margin itself
  (worst pooled same-order spread 97.79% -> ~196% margin -> guaranteed HOLD)
  (`shadder-ledger.md:220-224`, `state/shadder-pair-matched.ps1`, `method-matched-ruler.md`).
  Limits: cannot fix order/slot bias, cannot create samples, never pool noise across workload modes.
- **Version skew.** The installed `shadder-v11-engine.exe` (`CC77F37E`) is the release build of an
  OLDER commit than the source tree - line tables differ in ~11 files (host.rs 17485 vs 17375,
  tablefill.rs 789 vs 580). Exe-vs-exe pairs (`3A683AF2` vs `CC77F37E`) are cross-revision and
  INVALID; discard them. Same-exe knob pairs are unaffected (both legs are one binary), but they are
  baseline-relative to that older exe. Fix: rebuild both sides from one commit with the same
  profile/flags and verify line tables match before measuring (`shadder-ledger.md:213-218`).
- Under that rule **both knobs below grade HOLD** - the VIEW_MIRROR default flip is kept because it is
  reversible (`LARP_OPT_VIEW_MIRROR=0`), not because the evidence is stronger than HOLD. The in-window
  draws drift (47-179% in the saved runs) must be fixed before any ~3% effect is trusted.

## Open blockers

- **Disk headroom - gates every in-game check below**: C: was at ~1.08 GB free at round 8, was
  reclaimed to **~16.8 GB** (`savant-log.md:352` - cargo registry+git, pip cache, stale audit
  dirs, `target\debug\incremental` 7.9 GB, compiled deps kept), then to **18.6 GB** by the
  approved cleanup on 2026-12-23 - `target` and the capture removed, **every shader cache kept by
  request** (`savant-log.md:398`, `:407`), then **~9.6 GB** after the five builds (`Get-Volume`:
  9,562,877,952 B) - and now reads **~4.3 GB free** (`Get-Volume` this tick: 4,614,078,464 B
  remaining of 510,945,914,880): the wave-1 and blackwall builds consumed it again. The pagefile is fixed at 16 GB, so free disk directly caps commit headroom
  (`angle-disk-pressure.md:8`, `:26-34`). Disk-full is a proven failure cause, not a flake:
  `pipeline::created` failed 10/10 with `Os error 112 StorageFull` at 0 GB and passed 0/10 after
  reclaim (`shadder-ledger.md:242-246`); failed legs also collapsed to ~29 MB free, and
  DXCache+D3DSCache (9.1 GB) were cleared at 28 MB (`shadder-ledger.md:313`, `savant-log.md:340`).
  What grows is attributed in `stab-disk-growth.md`: driver caches (not ours - they spiked then
  self-pruned), `shadder-src\target` ~14.8 GB, run caches 3.26 GB, and the previously unbounded
  blob stores - now bounded by `bfcb7d7` (2048/4096 MB defaults) plus `LARP_DSTORAGE_CACHE_GB`
  for dstorage. Still below the runbook's 45 GB full-run floor (`method-steady-gate.md:59-61`),
  so no build or in-game A/B is trusted yet.
- **Blackwall (title bring-up / shader path) - checkpoint**: the **OOM storm is solved** - run 8
  had 0 `0x8007000e` events (was 326), the PSO packfile is capped (512 MiB default, LRU, duplicate
  keys replaced), and the pre-content key produced zero hits so it stays OFF
  (`bw6-oom-class.md`, `bw6-packfile-cap.md`, `bw8-early-key.md`, `bw8-invalid-desc.md` in
  `savant-log.md`). It is now **blocked at the title's watchdog** - verdict **SLOW**, not a
  dependency stall: the deliberate trap fires while PSO creation keeps succeeding at ~3.91 ms/record
  (`bw6-watchdog.md`). The **deep wall is upstream issue #421's dependency workstream**,
  months-scale RE. Separately, the driver AV at `nvwgf2umx+0x123E3EE` is an unproven lifetime/layout
  defect, and upstream-latest (`27cf9bf`) was chosen over our patch set on the old base (patches saved
  as `blackwall-patches-wave1-3.patch`).
- **Aside heap pass** (`d0a257a`, `impl-aside-heap.md` §5): device work could run in the worker
  (`buffer_copy_watched` -> `shadow::found` -> `lookup` may create heaps/resources and queue uploads;
  `shadow.rs:5744`, `:5787`, `:4467-4514`); raw heap lifetimes vs `Heap::drop` (`descriptor.rs:350-360`);
  `HEAP_PICKS` vs `forget_heap` (`draw.rs:2363-2372`); the frame `MutexGuard` (`draw.rs:4666`);
  `Deferred::refreshed` / `owned_use` ordering (`host.rs:4345-4351`, `draw.rs:4884-4890`).
  The 12-17 ms payoff estimate is unmeasured and not claimed.
- **fast-bcpack in-game A/B** (`78a01d2`): pending - confirm with `LARP_CARD_TIMES`
  (`Phase::Unpack`, us/draw) and one `LARP_DSTORAGE_CACHE_CHECK=1` session
  (`impl-fast-bcpack.md` §4.6, §5.6).
- **Shader cache switch** (`dd3a97d`, `9074d8b`): pending - the live consumer is still the directory
  cache (`larp-gpu/src/shader_cache.rs`, `static CACHE` at `:27`); the store is selectable via
  `LARP_SHADER_CACHE_PACK` but default off (rollback = unset). Switch diff and rollback in
  `impl-shader-cache.md` §5, `impl-packcache-switch.md`; the offline benchmark is still to do.
- **RANGED shard saving** (`11fd25d`): reasoned, not measured. Needs an in-game A/B read from the
  `Looked`/`Searched`/`MetWhileMade` counters; the red control is `RANGED_SHARDS=1`.
- **Cardmem ledger** (`dfb8699`): in-game check pending - must show lower card_mb with refused/no_room
  not rising and flat paging waits. No `Evict` path exists in `cardmem.rs` yet, so the ledger alone
  cannot free memory.
- **Lowering hot spot** (`9dd6d84`): lowering plus its optimiser is ~78% of a translation (lower
  ~52%, bitcode ~26%, structure ~13%); the heaviest lowering stage is the next target and is still
  under investigation. The earlier 51 ms/program does not reproduce today (74.6 ms/container stock).
- **Blobs flake**: `pipeline::blobs::tests::flush_waits_for_writes_on_every_shard` fails
  intermittently, also in isolation - a real intermittent failure under investigation, not a retry
  (`savant-log.md:181`).
- **BCPack test-encoder interop** (`impl-fast-bcpack.md` §2b): the two synthetic encoders disagree on
  terminal rANS state/padding, so Shadder's test stream generator cannot validate fast-bcpack (and vice
  versa); the old unit tests must keep running on `decode_impl`. This is not evidence about title data -
  the 48-stream HolyRoses corpus passes with Shadder's table file against GDK-validated expectations.
  Cleanup of the test encoders waits for the in-game A/B of `78a01d2`.
- **Ray reconstruction**: `ray_reconstruction = on` rendered the world pure white (ledger 09:52,
  `screen-white.png`); off rendered correctly at 23.8 fps / 18.85 ms prep / 4000 draws. In-world numbers
  taken with RR on are invalid for comparison; the "RR on" kept-config line above is unresolved.
- **Loader TLS survey** (`survey-loader-tls.md`): port in increments, not whole - increments 1
  (rewrite log) and 2 (transactional page commit) are safe ports, increment 3 (guard elision,
  `LARP_TLS_ELIDE` default OFF) needs the game, increment 4 (keep-index, ~1700 lines of whole-section
  dataflow) should not be ported yet (`survey-loader-tls.md:271-272`).
- **Sync recomp survey** (`survey-sync-recomp.md`): do not port kestrel's sync detours wholesale -
  `MpmcPriorityPop` stays native for now, the other primitives need measurement; first step is
  counter-only detours on `CriticalSectionLock`/`CriticalSectionLockFast` that call the original,
  because kestrel cites hotness but no measured speedup (`survey-sync-recomp.md:150-170`).
- **Persistent-TLAS decision layer** (`5aade71`, `6a5be5c`, `704fe27`): the build path consults it,
  and `704fe27` now builds a device-owned inert BLAS in `make_ready` when `LARP_PTLAS=1`
  (`ptlas_inert_blas_gpu` `rt.rs:3693-3694`, used `:3954`; it degrades to `Rejected` on any failure
  so activation fails closed). The **instance-pass swap is still deferred**, so `LARP_PTLAS` stays
  OFF in-game, and the hardware tests are still deferred (`allow(dead_code)` in `rt/ptlas.rs`). No
  in-game claim (`wire-ptlas.md`, `impl-ptlas-device.md`).
- **Frame pacing** (`9b495eb`, `8b30794`): wired into the blocking flip's wait behind
  `LARP_FRAME_PACING`, default OFF. In-game A/B pending - 120 s heavy scene, both arms, p99 frame time
  and p95 jitter (`wire-framepace.md`); the per-flag harness is `state/validate-flag.ps1`.
  A challenger on saved vodka 0.9.0 logs (`challenge-pacer-idle.md`) **CONFIRMED** the 16-23%
  adaptive-wait share (22.68% clean / 16.28% warm under the harness window) but **FALSIFIED**
  "it is vsync" (tearing on, vsync off, presents ~45 ms = 2.7x the 60 Hz interval) and "it is GPU
  work" (GPU active 38-54%, graphics queue starved 15-32 ms/frame, `gpu_wait_ms=0` in every
  in-window hitch); whether the idle is voluntary is **NOT DECIDABLE from logs** - the settling
  check is `LARP_FRAME_PACING=0` vs `1`, both orders, reading p99 present interval plus the
  adaptive-wait share (`challenge-pacer-idle.md:91-106`).
- **Draw excursion after world start** (challenger, saved logs only): the ledger's 2.0-2.9x draw
  step-up (+2-4 ms prep) is **CONFIRMED** (median 2.17x, +2.75 ms), and the anchor to early
  gameplay is confirmed in direction but **NARROWED** in value - median ~67-72 s, not ~80 s
  (`challenge-excursion-transient.md:44-60`; full-log onsets all within world+90 s, max 89.1 s,
  n=49, logs running up to 8148 s). "41/64 return (transient)" is **FALSIFIED as stated**: with a
  sustained definition (>=10 s high, >=10 s low) only 12/49 return, 14/30 in-window are
  undecidable because the log ends, and 4 persist (`:68-85`). "Camera-like" is **NOT DECIDABLE** -
  no saved log records camera or input (`:100-103`). No code change.
- **Framewarp margin** (`482e1df`): on by default when Frame Warp runs (96 px per edge;
  `LARP_FRAME_WARP_EDGE_PAD=0` disables), unit-tested only. Needs an in-game visual check at the edges
  when turning past the rendered FOV and a perf read; `field.rs` was unported until `291ab71`
  added the `WarpPath::RotationField` consumer (`port-framewarp-margin.md`, `impl-framewarp-field.md`).
- **Mips compaction** (`6545bd8`, `9128fed`): the shim now exports sparse page and per-pool
  revisions (`shim.cpp:487`, `:500`), and `mips.rs` wires them by rank with
  `cardmem::pressure_level()` for level (falling back to page-0/revision-0 when the shim reports
  nothing). In-game check still pending: needs a card_mb and paging-wait A/B (`survey-mips.md`,
  `impl-mips-resume.md`, `impl-shim-mipstats.md`).
- **Mips content index** (scout round 8, rank 2; `scout-round8.md:68-83`): upstream LarpCity
  `576de5a` retires coarser kept mip sets first when the store is short of room (`ContentIndex`,
  `has_finer`, `short_of_room`, `drop_coarser_kept`, `COARSER_RETIRED`). **Steps 1-6 are ported** -
  `aebe2e1` (Store + `ContentIndex`), `fd50b11` (`short_of_room` variant 3a, `has_usable_finer`,
  `drop_coarser_kept`, `enter_at`/`release_at`), `3e51f96` (`COARSER_RETIRED = 55`, `COUNTS = 56`,
  `mips.rs:3874-3875`, remaining tests). The audit (`challenge-mips-port.md`) finds the port
  **faithful** to `576de5a`: `has_usable_finer`, `drop_coarser_kept`, `release_at`, `enter_at`,
  `ContentIndex` and `remove_entry` are line-for-line equivalent apart from the dropped `deferred`
  push (`:18-31`, `:49-59`). Still open:
  (a) the **in-game corruption + VRAM check** - unit tests cannot see a wrongly retired mip; watch
  `kept_bytes`, the cardmem VRAM line and visible corruption on the fast-drive scene (`:65-88`);
  (b) four upstream index-sync tests are absent (T2-T5, `:38-41`) - SUSPECT, undocumented, so an
  index desync in the replacement/eviction/handle-mismatch/unmade paths would only show in-game as
  a missed retirement (VRAM), not corruption;
  (c) `trim` keeps a stale `limit` while nothing is kept (P13, pre-existing `e138276`, `:30`);
  (d) `drop_named` pushes `going` without upstream's `leaving()` guard (P12, pre-existing
  `e138276`, `:29`) - it weakens VRAM accounting, so a VRAM delta cannot be attributed to #421
  alone;
  (e) `COARSER_RETIRED` reads 0 in a default build - the counter needs the `diagnostics` feature
  (`:47`).
  This lineage has no `pressure_need`/`Room`/`drop_reason`, so only variant 3a exists and its cost
  is less eager retirement under card pressure only (`impl-mips-content-index-2.md`).
- **D3D12MA retiring-block priority** (scout round 8, rank 3; `scout-round8.md:85-96`): upstream
  LarpCity `7d35287` makes `BlockVector::AllocatePage` scan by priority (3 draining, 1 wholly
  retiring, 2 empty, 0 ordinary) so a wholly retiring block is not refilled ahead of an occupied
  one. Our vendored `d3d12ma/D3D12MemAlloc.cpp` has no `priority`/`remaining`/`m_LarpRetiring` -
  not ported.
- **Copy-queue stall experiment** (`5504ea1`): counters are default OFF (`LARP_STAB_COUNTERS=1`);
  the in-game A/B is specified, not run - Control vs `LARP_COMPACT_TEXTURES=0` (H2) vs
  `--card-budget 5200` (H1), both orders, matched ruler (`stab-copyqueue-experiment.md:121-175`).
- **Framewarp DLSS-G field** (`291ab71`): `LARP_FRAME_WARP_FG_FIELD` is on by default; in-game
  validation pending - DLSS-G on, rotate at the 1.9 degree clamp, field on vs off
  (`impl-framewarp-field.md`).
- **Screen-pass split** (`13ef259`): `LARP_SPLIT_SCREEN_PASSES` is default OFF; in-game A/B pending
  (`patch-unread-indirect.md`).
- **Backlog plan** (`plan-backlog.md`): the master dependency-ordered plan, five phases - Phase 0
  verifies what already landed (mips 0.1, RR 0.2-0.3, mips 0.4, PTLAS 0.5, flakes 0.6; `:45-78`),
  Phase 1 correctness (D16, verifier; `:82-93`), Phase 2 cheap high-value (`:97-143`), Phase 3
  architectural tracks A-E (`:147-234`), Phase 4 in-game only G1-G9 (`:238-257`). Its first five
  handoffs - D16, verifier, crash dump, ownerless views, buffered opens - are all landed
  (`cbdeaba`, `8fc888c`, `e9882eb`, `70fbe74`, `e6e9d6a`); the next planned batch is the audio
  cluster (2.6), stall watchdog (2.9), pipeline-wait/heap-table/list-recycle (2.7), texture-at
  cache + copy memo (2.8), then descriptor `v2_fast` (A1) (`:274`). Every fps/prep number in
  Phase 3 is an estimate from code reading unless tagged measured (`:318`).
- **Vodka 0.9.0 submission work** (`plan-vodka-submission.md`): `ReleaseQueue` is the best
  candidate (bounded backlog + `larp-release` thread; our `drop_retired` destroys COM objects
  inline on the calling thread, `host.rs:1112-1123`; `:178-193`); `EarlyLarge` is portable in a
  reduced chunk-granular form (`:40-67`); `AdaptiveShed`, `TailBoost`, `priority_hold` and the
  background phase are blocked on vodka-only infrastructure (StreamPressure bus, worker cap,
  priority donation, LPT exec hook; `:69-135`).
- **Two-way take/give matrices**: `takegive-lmb.md` (lmb v0.8.1), `takegive-vodka.md` (vodka
  v0.9.0), `takegive-larpcity.md` (LarpCity `6cc38b1`, a day-old snapshot). They feed the
  backlog, not new commitments. Highest-ranked TAKEs still open: lmb - TLS guard elision,
  descriptor `v2_fast`, mip level-set recovery (`takegive-lmb.md:62-77`); vodka - adaptive
  submission, upload prelude/parking/release queue, sharded heapfeed stripes
  (`takegive-vodka.md:134-138`); LarpCity - `mvfg.rs`+`mfg.rs`, `bink.rs`, `frame_batch_take.rs`
  (its rank 1, `crash_dump.rs`, is now `e9882eb`; `takegive-larpcity.md:234-246`).
- **In-game checks added this round (none run - disk is the gate)**: D16 night headlight shadow
  edges (`cbdeaba`); buffered opens with and without `LARP_FILES_BUFFERED` (`e6e9d6a`); ownerless
  views over a long session (`70fbe74`); a real crash producing a small dump (`e9882eb`); mips
  corruption/VRAM (`3e51f96`, `challenge-mips-port.md`). The verifier (`8fc888c`) is default off
  (`LARP_VERIFY`) and is a test-time net, not an in-game knob.
- **TTPF recompression** (`ttpf-compression-study.md`): research only - no file in the install was
  opened for writing and no build was run. The 57 `.ttpf` files (57.9 GiB) are already BCn-compressed
  mips in per-mip zlib streams; Rockstar's streams are ~2% tighter than stock zlib 9, and Zopfli
  recovers only ~0.3% (~100-150 MB of 48.7 GB) at enormous CPU cost (`:93-110`). **Verdict: no
  gain - do not modify the install**; a real shrink needs lossy format/mip changes the tool cannot do
  (`:165-173`).
- **Steady gate** (`method-steady-gate.md`): `state/steady-gate.ps1` is a read-only pre-flight -
  engine-absent, disk-free, cpu-idle, ram-free - printing PASS/FAIL per check then `GATE=PASS|FAIL`
  and exiting 0/1. Live-verified `GATE=PASS` at 16.70 GB free, and the fail path really exits 1
  (`-MinDiskGB 1000`). Thresholds are floors to override, not measurements (10 GB disk / 4 GB RAM /
  10% CPU); the normal runbook uses `-MinDiskGB 45`, which this box would fail today.
- **Vodka 0.9.0 comparison**: fps is **NOT DECIDABLE**, prep/us-draw is **ADOPT** (-10.4%); the
  settling A/B is 4 adjacent legs `V S S V`, both engines built from one commit each, shader
  replacements off for both arms (`challenge-vodka-verdict.md:119-144`).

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

SHADDER source build (fat LTO, CGU=1, mimalloc, unwind), `LARP_IN_WORLD_PIPELINE_WORKERS=12`
(favored over 8 in both orders; the combination run is pending), `LARP_DEFER_LISTS=0` (prep -26% in
both orders; fps unconfirmed),
DLSS ultra performance, ray reconstruction on, crowd/traffic 0%, texture detail one step down,
`small_cull_threshold 2`, frame gen off, Reflex on, tearing on. The A/B script sets
`frame_rate = 60` for measurement and restores `settings.ini` afterwards.
View mirror is on by default since `9b7b954`; `LARP_OPT_RELEASE_HELD` stays opt-in (rejected).

## Rejected knobs (all measured, but several against a now-dead reference)

The challenger audit found several verdicts were anchored to the dead 28.15 reference. Re-tested:
`DEFER_LISTS=0` (prep -26% in both orders - keep for prep, no fps claim) and in-world workers 12
(favored over 8 in both orders). Both are now kept-config candidates; subrender and cull re-tests
are still queued.

| knob | fps |
|---|---|
| `LARP_THIN_CORES=1` | 21.35 |
| `lod_scale` 0.25 | 21.5 |
| `LARP_DEFER_LISTS=0` | 26.2 then 24.9 (re-tested: prep -26% in both orders, keep for prep) |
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
| `feat/insertq-thunk` | `e356e95` | native SSE2 thunk for `INSERTQ`/`EXTRQ` faults instead of an exception-handler round trip per instruction; CAS-guarded patch with emulation fallback. A/B: 22.1 @ 6,447 draws (3.00 us/draw) vs 23.8 @ 3,960 (4.34) - inconclusive on fps, kept on per-draw evidence |
| `feat/stream-budget-cap` | `4ea6352` | cap an *asked* stream budget at a third of a small card's budget (port of port-gellhorn `fc1aaca`); the 8 GB launcher's 3,200 MB ask becomes ~2,150-2,450 MB. A/B with `--stream-budget 3200`: 25.75 @ 5,135 (3.28 us/draw) vs 26.6 @ 3,934 (4.22) - per-draw favors the cap, no fps claim |
| `perf/translator-locks` | `7d04611` | keep driver work off translating threads (the base of the two above) |

## The Savant loop

A scheduled job runs every 2 hours in the lead session: it reads the queue and log, launches up to
10 subagents on the highest-payoff open items (patch audits, a challenger that tries to falsify old
conclusions, an outside-the-box angle, ecosystem scouting, measurement methodology, shaders,
stability, docs), re-ranks the queue as results land, applies proven patches red-first, and pushes
them here. Queue: `state/savant-queue.md`, log: `state/savant-log.md` (outside the repo, in the
OpenCode temp directory).
