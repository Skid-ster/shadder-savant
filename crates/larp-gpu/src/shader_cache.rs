//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`larp_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. The screen effects the screen effect
//! options leave out of a program are part of its key too, and only of the
//! keys of the programs they change ([`postfx_key`]). Entries go through
//! `larp-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//! With `LARP_SHADER_CACHE_PACK=1` they live in one packed file instead
//! (`larp_pipeline::PackCache`), which still reads the one-per-entry
//! directory; off, the directory cache serves as before.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).
//!
//! With `LARP_SHADER_CACHE_TRACE=1` an entry also records the dependency
//! trace it was made under ([`dependencies`], [`dep_trace`]): the translator
//! sources and settings as named units, so a hit can prove that none of them
//! changed. Such entries are written in a payload format of their own
//! ([`MAGIC_TRACED`]); entries without a trace ([`MAGIC`]) still read back,
//! and an entry whose trace no longer matches is translated again.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use larp_pipeline::{Cache, CacheKey, Converter, PackCache};
use larp_shader::emit::{HostShader, StaticSampler, Strips, UserData};
use larp_shader::resource::RootIndexedView;
use larp_shader::{HwStage, RootType};

mod dep_trace;
use dep_trace::Trace;

static CACHE: OnceLock<Store> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Counts, on this thread, the container key work done: each look-up of the screen effects
/// ([`postfx_strips`]) and each rules digest ([`rules`]). Tests only, to prove a `Shader`
/// does each once.
#[cfg(test)]
thread_local! {
    static POSTFX_LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RULE_LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_looks() {
    POSTFX_LOOKS.with(|c| c.set(0));
    RULE_LOOKS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn looks() -> (usize, usize) {
    (POSTFX_LOOKS.with(std::cell::Cell::get), RULE_LOOKS.with(std::cell::Cell::get))
}

/// The switch that keeps the cache's entries in one packed file
/// ([`PackCache`]) instead of one file per entry: `LARP_SHADER_CACHE_PACK=1`.
/// Off unless asked: the directory cache is what every earlier run wrote, and
/// the packed store has no in-game A/B yet.
const PACK_SWITCH: &str = "LARP_SHADER_CACHE_PACK";

fn pack_enabled() -> bool {
    pack_from_env(std::env::var_os(PACK_SWITCH).as_deref())
}

/// Whether `value` asks for the packed store: only `1` does, so an unset,
/// empty or misspelled value keeps the directory cache.
fn pack_from_env(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// The switch that has each entry record the dependency trace it was made
/// under: `LARP_SHADER_CACHE_TRACE=1`. Off unless asked, as it changes the
/// payload format ([`MAGIC_TRACED`]): entries written without it read back as
/// before, and entries written with it still read when it is off.
const TRACE_SWITCH: &str = "LARP_SHADER_CACHE_TRACE";

fn trace_enabled() -> bool {
    trace_from_env(std::env::var_os(TRACE_SWITCH).as_deref())
}

/// Whether `value` asks for the trace: only `1` does, as [`pack_from_env`].
fn trace_from_env(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// Where translated shaders are kept: one file per entry ([`Cache`]), or one
/// packed file ([`PackCache`]) that still reads the directory's entries.
enum Store {
    Files(Cache),
    Pack(PackCache),
}

impl Store {
    /// Opens the cache at `dir`. Packed, entries live in `dir/shaders.pack`
    /// and the directory is a read-only fallback (nothing writes to it).
    /// Either way the folder is first pruned to `LARP_SHADER_CACHE_MB`
    /// ([`prune_dir`]).
    fn open(dir: &Path, pack: bool) -> anyhow::Result<Store> {
        prune_dir(dir);
        if pack {
            Ok(Store::Pack(PackCache::open_with_legacy(
                dir.join("shaders.pack"),
                dir.to_path_buf(),
            )?))
        } else {
            Ok(Store::Files(Cache::open(dir)?))
        }
    }

    /// The entry's bytes for `input`, converting and storing them on a miss;
    /// `None` when a stored entry cannot be read back.
    fn get_or_convert(
        &self,
        converter: &dyn Converter,
        input: &[u8],
    ) -> anyhow::Result<Option<Vec<u8>>> {
        match self {
            Store::Files(cache) => {
                let path = cache.get_or_convert(converter, input)?;
                let _zone = larp_tracy::zone!("shader cache: read");
                Ok(std::fs::read(&path).ok())
            }
            Store::Pack(pack) => pack.get_or_convert(converter, input).map(Some),
        }
    }

    /// Drops the entry for `input` that did not read back, so the next ask
    /// translates it again.
    fn forget(&self, converter: &dyn Converter, input: &[u8]) {
        let key = CacheKey::new(converter, input);
        match self {
            Store::Files(cache) => {
                let _ = std::fs::remove_file(cache.path_for(&key));
            }
            // Records are append-only: the index forgets it and the next put
            // appends a fresh one; compaction reclaims the old.
            Store::Pack(pack) => {
                pack.remove(key.as_bytes());
            }
        }
    }
}

/// Prunes the shader cache folder to `LARP_SHADER_CACHE_MB` ([`prune_dir_to`]).
fn prune_dir(dir: &Path) {
    let cap = larp_pipeline::cap_from_env(
        larp_pipeline::SHADER_CACHE_MB,
        larp_pipeline::DEFAULT_SHADER_CACHE_MB,
    );
    prune_dir_to(dir, cap);
}

/// Prunes `dir` to `cap` bytes ([`larp_pipeline::prune`]): entries older
/// than this run, oldest first. Nothing of this run is taken (entries
/// modified since [`larp_pipeline::run_start`] are protected), and a file
/// another process holds cannot be removed on Windows anyway; one removed
/// under it on Unix is only translated again. A failure is said and does
/// not stop the run.
fn prune_dir_to(dir: &Path, cap: u64) {
    match larp_pipeline::prune(dir, cap, larp_pipeline::run_start(), &|_| false) {
        Ok(done) if done.removed > 0 => tracing::info!(
            removed = done.removed,
            kept = done.kept,
            before_mb = done.before / (1 << 20),
            after_mb = done.after / (1 << 20),
            cap_mb = cap / (1 << 20),
            "shader cache: pruned to its cap"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "shader cache: could not be pruned"),
    }
}

/// Keeps translated shaders in `dir` from now on: in one packed file when
/// `LARP_SHADER_CACHE_PACK=1`, else one file per entry.
pub fn use_shader_cache(dir: PathBuf) {
    match Store::open(&dir, pack_enabled()) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// Probes the host D3D12 device so view-heap limits and host wave width
/// match `larp run` before offline cache warming (`prepare-shaders`).
pub fn prepare_host_for_cache() {
    let _ = crate::host::offline_host();
    crate::descriptor::host::probe_view_limit();
}

/// Offline pipeline compilation must use the same adapter and translation
/// settings as gameplay, including on hybrid laptops. WARP remains an
/// explicit option for offline validation only.
pub fn pipeline_host() -> Result<larp_shader::emit::host::Host, String> {
    if std::env::var_os("LARP_WARP").is_some_and(|v| v == "1") {
        return larp_shader::emit::host::Host::new();
    }
    let host = crate::host::offline_host().ok_or("no compatible D3D12 hardware adapter")?;
    crate::descriptor::host::probe_view_limit();
    // SAFETY: the offline creator synchronously submits the supplied
    // descriptor to its own device, just like the runtime creator.
    Ok(unsafe {
        larp_shader::emit::host::Host::with_creator(
            host.device.clone(),
            crate::pipeline::host::compiler_guard::offline,
        )
    })
}

/// Translates `container` through the disk shader cache using the exact same
/// cache key as `larp run`.
pub fn warm_container(container: &[u8]) -> Result<HostShader, String> {
    host_shader(container)
}

/// Shaders found in the disk cache and newly translated during this process.
pub fn stats() -> (u64, u64) {
    counts()
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`larp_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`cached`]), of this file (the entries' encoding), of
/// the package version, and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `LARP_` switch a translation reads, `larp_shader::SWITCHES`).
/// Feeds a Rust source file into `hash` with comments (`//...`, `/*...*/`) and
/// inconsequential whitespace stripped so comment-only edits never invalidate
/// the translated shader cache.
fn hash_source_normalized(hash: &mut blake3::Hasher, source: &str) {
    let bytes = source.as_bytes();
    let mut norm = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_str = false;
    let mut in_char = false;
    let mut block_depth = 0usize;
    let mut last_ws = true;
    while i < bytes.len() {
        let b = bytes[i];
        if block_depth > 0 {
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                if block_depth == 0 && !last_ws {
                    norm.push(b' ');
                    last_ws = true;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            norm.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                norm.push(bytes[i + 1]);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            last_ws = false;
            i += 1;
            continue;
        }
        if in_char {
            norm.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                norm.push(bytes[i + 1]);
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_char = false;
            }
            last_ws = false;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if b.is_ascii_whitespace() {
            if !last_ws {
                norm.push(b' ');
                last_ws = true;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
        } else if b == b'\'' && i + 2 < bytes.len() && (bytes[i + 1] == b'\\' || bytes[i + 2] == b'\'') {
            in_char = true;
        }
        norm.push(b);
        last_ws = false;
        i += 1;
    }
    while norm.last() == Some(&b' ') {
        norm.pop();
    }
    hash.update(&(norm.len() as u64).to_le_bytes());
    hash.update(&norm);
}

// Shared by the translation cache and the warm pipeline manifest.
// Include the *effective* kill policy, which varies by Radeon generation
// even when the environment is identical (vodka-rdna 48f5910).
pub(crate) fn hash_amd_settings(hash: &mut blake3::Hasher) {
    if larp_shader::emit::host_is_amd() {
        hash.update(b"amd");
        if let Some(value) = larp_shader::emit::kills_go_on_key() {
            hash.update(b"LARP_KILLS_GO_ON=");
            hash.update(value.as_bytes());
            hash.update(&[0]);
        }
    }
}

/// The translator's inputs, computed once: the key [`build`] and the same
/// inputs as named units [`dependencies`], so both read the sources once.
struct Build {
    key: [u8; 32],
    deps: Trace,
}

fn build_artifacts() -> &'static Build {
    static BUILD: OnceLock<Build> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = larp_shader::emit::loop_limit();
        if limit != larp_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "LARP_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        let mut deps = Trace::new();
        for (i, source) in larp_shader::sources().iter().copied().enumerate() {
            feed_source(&mut hash, &mut deps, &format!("sources[{i}]"), source);
        }
        for (name, source) in [
            ("shader_cache.rs", include_str!("shader_cache.rs")),
            ("shader_cache/dep_trace.rs", include_str!("shader_cache/dep_trace.rs")),
        ] {
            feed_source(&mut hash, &mut deps, name, source);
        }
        hash.update(&limit.to_le_bytes());
        deps.add("translator-setting", "loop_limit", &limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        let (heap, title) = (
            larp_shader::emit::view_heap_limit(),
            larp_shader::emit::view_title_limit(),
        );
        hash.update(&heap.to_le_bytes());
        hash.update(&title.to_le_bytes());
        deps.add("translator-setting", "view_heap_limit", &heap.to_le_bytes());
        deps.add("translator-setting", "view_title_limit", &title.to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then) plus its reported max wave size for wave-bound folds:
        // known once the host is made, as it is now.
        let wave32 = larp_shader::emit::host_uses_wave32();
        let max_wave = larp_shader::emit::host_max_wave();
        let float_bits = larp_shader::emit::host_float_bits();
        hash.update(&[u8::from(wave32)]);
        hash.update(&max_wave.to_le_bytes());
        hash.update(&float_bits.to_le_bytes());
        deps.add("translator-setting", "wave32", &[u8::from(wave32)]);
        deps.add("translator-setting", "max_wave", &max_wave.to_le_bytes());
        deps.add("translator-setting", "float_bits", &float_bits.to_le_bytes());
        hash_amd_settings(&mut hash);
        let amd = larp_shader::emit::host_is_amd();
        deps.add("translator-host", "amd", &[u8::from(amd)]);
        if let Some(value) = larp_shader::emit::kills_go_on_key() {
            deps.add("translator-host", "kills_go_on_key", value.as_bytes());
        }
        // And whether the host is NVIDIA's, whose graphics stages read user
        // data at rows the driver cannot know (`larp_shader::emit::USER_ZERO`).
        let nvidia = larp_shader::emit::host_nvidia();
        hash.update(&[u8::from(nvidia)]);
        deps.add("translator-host", "nvidia", &[u8::from(nvidia)]);
        // So are the switches a translation reads: without them here a
        // run with a translator switch set is served the translations an
        // earlier run of the same executable cached with the switch unset.
        for name in larp_shader::SWITCHES {
            hash.update(name.as_bytes());
            hash.update(b"=");
            let value = std::env::var_os(name);
            if let Some(value) = value.as_deref() {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
            let mut unit = vec![u8::from(value.is_some())];
            if let Some(value) = value.as_deref() {
                unit.extend(value.as_encoded_bytes());
            }
            deps.add("translator-switch", name, &unit);
        }
        // And which clean-up passes ran over the translated code.
        let opt = larp_shader::emit::shader_opt();
        hash.update(&opt.to_le_bytes());
        deps.add("translator-setting", "shader_opt", &opt.to_le_bytes());
        Build {
            key: *hash.finalize().as_bytes(),
            deps,
        }
    })
}

/// Mixes one translator source into the key and records it as a unit: the
/// key keeps [`hash_source_normalized`]'s answer, the unit is the same
/// digest, so a changed source changes both by the same amount.
fn feed_source(hash: &mut blake3::Hasher, deps: &mut Trace, name: &str, source: &str) {
    hash_source_normalized(hash, source);
    let mut unit = blake3::Hasher::new();
    hash_source_normalized(&mut unit, source);
    deps.add_hashed("translator-source", name, *unit.finalize().as_bytes());
}

fn build() -> &'static [u8; 32] {
    &build_artifacts().key
}

/// The translator's inputs as named units: what a cached entry's trace is
/// checked against.
fn dependencies() -> &'static Trace {
    &build_artifacts().deps
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    host_shader_with(container, postfx_strips(container), rules(container))
}

/// [`host_shader`] with the container's key work already done: the screen
/// effects left out of it ([`postfx_strips`]) and its rules digest ([`rules`]),
/// as a `Shader` keeps them.
pub(crate) fn host_shader_with(container: &[u8], strips: Strips, rules: [u8; 32]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate(c).map_err(|e| e.to_string());
    translation(container, "shader.dxil", translate, strips, rules)
}

/// The quad mask variant of a pixel program's translation
/// (`larp_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation, with the
/// container's key work already done ([`host_shader_with`]).
pub(crate) fn host_shader_quad_masked_with(
    container: &[u8],
    strips: Strips,
    rules: [u8; 32],
) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    translation(container, "shader-quad-mask.dxil", translate, strips, rules)
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
    strips: Strips,
    rules: [u8; 32],
) -> Result<HostShader, String> {
    // The screen effects left out of this program ([`postfx_strips`]): set around the
    // translation itself, so every way to it (a cache miss, the retry of an entry that does
    // not read back, no cache) on whatever thread asks for it (a pipeline worker, the prewarm
    // of earlier runs' pipelines, a title thread) translates with them; and part of the key
    // of this program's entry alone ([`postfx_key`]).
    let translate = |c: &[u8]| larp_shader::emit::with_postfx_strips(strips, || translate(c));
    let out = match CACHE.get() {
        Some(store) => cached(
            store,
            id,
            build(),
            larp_shader::emit::host_uses_wave32(),
            larp_shader::emit::differs_by_diagnostics(container),
            &postfx_key(rules, strips),
            container,
            translate,
            dependencies(),
        ),
        None => translate(container),
    };
    if strips.any() {
        stripped(container, id, strips, &out);
    }
    out
}

/// Whether each screen effect is kept, as the settings asked ([`ask_depth_of_field`],
/// [`ask_vignette`], [`ask_dark_edges`], [`ask_heat_haze`]); kept unless asked otherwise.
static KEEP_DEPTH_OF_FIELD: AtomicBool = AtomicBool::new(true);
static KEEP_VIGNETTE: AtomicBool = AtomicBool::new(true);
static KEEP_DARK_EDGES: AtomicBool = AtomicBool::new(true);
static KEEP_HEAT_HAZE: AtomicBool = AtomicBool::new(true);

/// The screen effects left out, as they were asked at the first translation ([`postfx_asked`]).
static ASKED: OnceLock<Strips> = OnceLock::new();

/// Keeps the title's depth of field (`kept`) or leaves it out of the programs that work out a
/// circle of confusion (the `F10` `depth_of_field` row, `LARP_DEPTH_OF_FIELD`). Given by
/// `larp_hle::settings` when it loads, before the title runs: read once, at the first
/// translation, so a later ask changes nothing until the next start.
pub fn ask_depth_of_field(kept: bool) {
    ask(&KEEP_DEPTH_OF_FIELD, kept, "depth_of_field", |s| s.dof);
}

/// Keeps the vignette of the title's final composite (`kept`) or leaves it out (the `F10`
/// `vignette` row, `LARP_VIGNETTE`); as [`ask_depth_of_field`].
pub fn ask_vignette(kept: bool) {
    ask(&KEEP_VIGNETTE, kept, "vignette", |s| s.vignette);
}

/// Keeps the screen gradient behind the dark screen edges (`kept`) or leaves it out of the
/// composite and of the local-exposure grid together (the `F10` `dark_edges` row,
/// `LARP_DARK_EDGES`); as [`ask_depth_of_field`].
pub fn ask_dark_edges(kept: bool) {
    ask(&KEEP_DARK_EDGES, kept, "dark_edges", |s| s.gradient);
}

/// Keeps the heat-haze shimmer distortion (`kept`) or takes the built-in zero-heat-haze skip
/// path in `PS_EarlyComposite_HeatHaze_*` and `CS_*ApplyDiffusionInScattering_HeatHaze` (the
/// `F10` `heat_haze` row, `LARP_HEAT_HAZE`); as [`ask_depth_of_field`].
pub fn ask_heat_haze(kept: bool) {
    ask(&KEEP_HEAT_HAZE, kept, "heat_haze", |s| s.heat_haze);
}

fn ask(keep: &AtomicBool, kept: bool, row: &str, left_out: fn(Strips) -> bool) {
    keep.store(kept, Ordering::Relaxed);
    if let Some(&asked) = ASKED.get()
        && left_out(asked) == kept
    {
        tracing::warn!(
            row,
            kept,
            "screen effects: asked after the first translation, it takes effect at the next start"
        );
    }
}

/// The strips for the screen effects kept or not.
fn strips_of(depth_of_field: bool, vignette: bool, dark_edges: bool, heat_haze: bool) -> Strips {
    Strips {
        vignette: !vignette,
        gradient: !dark_edges,
        dof: !depth_of_field,
        heat_haze: !heat_haze,
    }
}

/// The screen effects left out, read once at the first translation (the settings ask before
/// the title runs, [`ask_depth_of_field`]) and said then when any is. Ported from Darner's
/// `darner-gpu` `shader_cache` (GPL-3.0-or-later, release v2026.12.04.01). The translator reads
/// none of them, so they are not in `larp_shader::SWITCHES`: only the programs they change get
/// keys of their own ([`postfx_key`]).
pub(crate) fn postfx_asked() -> Strips {
    *ASKED.get_or_init(|| {
        let asked = strips_of(
            KEEP_DEPTH_OF_FIELD.load(Ordering::Relaxed),
            KEEP_VIGNETTE.load(Ordering::Relaxed),
            KEEP_DARK_EDGES.load(Ordering::Relaxed),
            KEEP_HEAT_HAZE.load(Ordering::Relaxed),
        );
        if asked.any() {
            tracing::info!(
                depth_of_field = !asked.dof,
                vignette = !asked.vignette,
                dark_edges = !asked.gradient,
                heat_haze = !asked.heat_haze,
                "screen effects left out (F10 depth_of_field / vignette / dark_edges / heat_haze, \
                 LARP_DEPTH_OF_FIELD / LARP_VIGNETTE / LARP_DARK_EDGES / LARP_HEAT_HAZE = 0): \
                 the programs they change are translated without them"
            );
        }
        asked
    })
}

/// Which of the screen effects asked to be left out ([`postfx_asked`]) change the program of
/// `container` (`larp_shader::emit::postfx_strips_for`: only a program of exactly the shape
/// looked for); none when none is asked, without a look at the container.
pub(crate) fn postfx_strips(container: &[u8]) -> Strips {
    #[cfg(test)]
    POSTFX_LOOKS.with(|c| c.set(c.get() + 1));
    let asked = postfx_asked();
    if !asked.any() {
        return Strips::default();
    }
    larp_shader::emit::postfx_strips_for(container, asked)
}

/// The rules by hash that apply to `container`, as one digest
/// (`larp_shader::emit::rules_for`), counted in tests.
pub(crate) fn rules(container: &[u8]) -> [u8; 32] {
    #[cfg(test)]
    RULE_LOOKS.with(|c| c.set(c.get() + 1));
    larp_shader::emit::rules_for(container)
}

/// The key part of a program's rules by hash (`larp_shader::emit::rules_for`), with the screen
/// effects left out of it: `rules` unchanged when none is, so every other program keeps its
/// entry, whatever the options; else a digest of its own for each set of them, so a
/// translation is never served to a run that leaves out other effects.
fn postfx_key(rules: [u8; 32], strips: Strips) -> [u8; 32] {
    if !strips.any() {
        return rules;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&rules);
    hasher.update(b"postfx strips");
    hasher.update(&[
        u8::from(strips.vignette),
        u8::from(strips.gradient),
        u8::from(strips.dof),
        u8::from(strips.heat_haze),
    ]);
    *hasher.finalize().as_bytes()
}

/// Says that a program was given out with screen effects left out: a warning when it does not
/// translate without them.
fn stripped(container: &[u8], id: &'static str, strips: Strips, out: &Result<HostShader, String>) {
    let hash = blake3::hash(container).to_hex();
    let hash = &hash[..16];
    match out {
        Err(e) => tracing::warn!(
            hash,
            entry = id,
            ?strips,
            error = %e,
            "screen effects left out: the program does not translate without them"
        ),
        Ok(_) => tracing::debug!(hash, entry = id, ?strips, "screen effects left out of this program"),
    }
}

/// The cache entry's converter: the build, host wave mode, diagnostics mark,
/// rules and container in ([`KEYED`] bytes before the container), the encoded
/// translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    /// The converter's name: the translation or its quad mask variant.
    id: &'static str,
    translate: F,
    /// The dependency trace to record with the entry, when asked
    /// ([`TRACE_SWITCH`]).
    trace: Option<Trace>,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn version(&self) -> u32 {
        // Version 1 did not distinguish translations made for 32-lane hosts.
        2
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[KEYED..]).map_err(anyhow::Error::msg)?;
        let _zone = larp_tracy::zone!("shader cache: encode");
        Ok(encode(&shader, self.trace.as_ref()))
    }
}

/// The key's bytes before the container: the build, the host wave mode, the
/// diagnostics mark and the rules.
const KEYED: usize = 32 + 1 + 1 + 32;

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`larp_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`larp_shader::emit::rules_for`).
fn cached(
    store: &Store,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
    deps: &Trace,
) -> Result<HostShader, String> {
    let input = [&build[..], &[u8::from(wave32)], &[u8::from(diagnostics)], &rules[..], container].concat();
    debug_assert_eq!(input.len(), KEYED + container.len());
    let converter = Translate {
        id,
        translate,
        trace: trace_enabled().then(|| deps.clone()),
        ran: AtomicBool::new(false),
    };
    for _ in 0..2 {
        let read = store
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?
            .and_then(|b| decode(&b));
        // An entry without a trace (the older payload format) is trusted as
        // before: its key already holds the translator's inputs. One with a
        // trace is served only when it still proves the same dependencies.
        let served = match read {
            Some(entry) => match &entry.trace {
                None => Some(entry.shader),
                Some(trace) if trace.matches(deps) => Some(entry.shader),
                Some(trace) => {
                    tracing::debug!(
                        entry = id,
                        changed = trace.differences(deps).len(),
                        "shader cache: translation dependencies changed, translated again"
                    );
                    None
                }
            },
            None => {
                tracing::debug!(entry = id, "shader cache: entry unreadable, translated again");
                None
            }
        };
        if let Some(shader) = served {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(entry = id, "shader cache: {what}");
            return Ok(shader);
        }
        store.forget(&converter, &input);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

/// The payload without a dependency trace.
const MAGIC: &[u8; 4] = b"VSH1";
/// The payload with one ([`dep_trace`]): a length-prefixed trace after the
/// magic, then the fields of [`MAGIC`].
const MAGIC_TRACED: &[u8; 4] = b"VSH2";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists. `trace` is recorded after
/// the magic when given, in the [`MAGIC_TRACED`] format.
fn encode(s: &HostShader, trace: Option<&Trace>) -> Vec<u8> {
    let mut out = match trace {
        Some(_) => MAGIC_TRACED.to_vec(),
        None => MAGIC.to_vec(),
    };
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    if let Some(trace) = trace {
        let bytes = trace.encode();
        word(&mut out, bytes.len() as u32);
        out.extend(bytes);
    }
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    out
}

/// An entry read back: its translation and, for the newer payload format, the
/// dependency trace it was made under.
struct Entry {
    shader: HostShader,
    trace: Option<Trace>,
}

fn decode(bytes: &[u8]) -> Option<Entry> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    let magic = r.take(4)?;
    let trace = if magic == MAGIC.as_slice() {
        None
    } else if magic == MAGIC_TRACED.as_slice() {
        let n = r.word()? as usize;
        Some(Trace::decode(r.take(n)?)?)
    } else {
        return None;
    };
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    r.0.is_empty().then_some(Entry {
        shader: HostShader {
            stage,
            dxil,
            user_data,
            samplers,
            static_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            root_indexed_views,
            half_views,
            half_accesses,
            lds_meetings,
            constant_reads,
            slot_views,
        },
        trace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    use larp_pipeline::{HEADER_LEN, RECORD_HEADER_LEN};

    /// A fresh directory outside the source tree, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "larp-shader-cache-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Reverses its input, counting the runs.
    struct Reverse(AtomicUsize);

    impl Reverse {
        fn new() -> Self {
            Reverse(AtomicUsize::new(0))
        }

        fn runs(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Converter for Reverse {
        fn id(&self) -> &'static str {
            "reverse"
        }

        fn version(&self) -> u32 {
            1
        }

        fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(input.iter().rev().copied().collect())
        }
    }

    /// Where the one-per-key cache puts `input`'s entry under `root`.
    fn legacy_path(root: &Path, converter: &dyn Converter, input: &[u8]) -> PathBuf {
        let hex = CacheKey::new(converter, input).to_hex();
        root.join(&hex[..2]).join(&hex[2..])
    }

    /// Writes an entry the way the one-per-key cache does.
    fn write_legacy(root: &Path, converter: &dyn Converter, input: &[u8], payload: &[u8]) {
        let path = legacy_path(root, converter, input);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, payload).unwrap();
    }

    /// Flips a byte of the first record's payload, so its CRC no longer matches.
    fn corrupt_first_record(pack: &Path) {
        let mut bytes = std::fs::read(pack).unwrap();
        let payload_at = (HEADER_LEN + RECORD_HEADER_LEN as u64) as usize;
        bytes[payload_at] ^= 0xff;
        std::fs::write(pack, &bytes).unwrap();
    }

    #[test]
    fn the_pack_switch_is_off_unless_asked() {
        assert!(!pack_from_env(None));
        for off in ["", "0", "off", "false", "yes"] {
            assert!(!pack_from_env(Some(OsStr::new(off))), "{off:?} must stay off");
        }
        assert!(pack_from_env(Some(OsStr::new("1"))));
    }

    #[test]
    fn the_store_keeps_one_file_per_entry_by_default() {
        let scratch = Scratch::new("files");
        let store = Store::open(&scratch.0, false).unwrap();
        assert!(matches!(store, Store::Files(_)));
        let reverse = Reverse::new();

        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        assert!(legacy_path(&scratch.0, &reverse, b"abc").is_file());
        assert!(!scratch.0.join("shaders.pack").exists());
    }

    #[test]
    fn the_store_keeps_entries_in_the_pack_when_asked() {
        let scratch = Scratch::new("pack");
        let store = Store::open(&scratch.0, true).unwrap();
        assert!(matches!(store, Store::Pack(_)));
        let reverse = Reverse::new();

        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        assert!(
            scratch.0.join("shaders.pack").is_file(),
            "the live entry is in the packed file"
        );
        assert_eq!(reverse.runs(), 1);
        // The second ask is served from the pack, not translated again.
        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        assert_eq!(reverse.runs(), 1);

        // An entry the one-per-key cache wrote earlier is still readable.
        write_legacy(&scratch.0, &reverse, b"old", b"legacy");
        assert_eq!(
            store.get_or_convert(&reverse, b"old").unwrap().unwrap(),
            b"legacy"
        );
        assert_eq!(reverse.runs(), 1, "the legacy file is a hit, not a miss");
    }

    #[test]
    fn a_corrupt_pack_record_is_a_miss_and_the_legacy_entry_still_serves() {
        let scratch = Scratch::new("corrupt");
        let store = Store::open(&scratch.0, true).unwrap();
        let reverse = Reverse::new();

        // The pack has a record for this input...
        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        // ...and the old directory has one too, with different bytes.
        write_legacy(&scratch.0, &reverse, b"abc", b"legacy");
        corrupt_first_record(&scratch.0.join("shaders.pack"));

        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"legacy",
            "a bad CRC is a miss, and the legacy entry answers it"
        );
        assert_eq!(reverse.runs(), 1, "nothing is translated again");
        // The bad record is not tried again by this handle either.
        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"legacy"
        );
    }

    #[test]
    fn a_corrupt_pack_record_without_a_legacy_entry_is_translated_again() {
        let scratch = Scratch::new("corrupt-again");
        let store = Store::open(&scratch.0, true).unwrap();
        let reverse = Reverse::new();
        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        corrupt_first_record(&scratch.0.join("shaders.pack"));

        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        assert_eq!(reverse.runs(), 2, "the miss is translated again");
        // And the fresh record serves the next ask.
        assert_eq!(
            store.get_or_convert(&reverse, b"abc").unwrap().unwrap(),
            b"cba"
        );
        assert_eq!(reverse.runs(), 2);
    }

    #[test]
    fn a_forgotten_pack_entry_is_a_miss_and_can_be_stored_again() {
        let scratch = Scratch::new("forget");
        let store = Store::open(&scratch.0, true).unwrap();
        let reverse = Reverse::new();
        store.get_or_convert(&reverse, b"abc").unwrap();
        store.forget(&reverse, b"abc");
        assert_eq!(reverse.runs(), 1);
        store.get_or_convert(&reverse, b"abc").unwrap();
        assert_eq!(reverse.runs(), 2);
    }

    #[test]
    fn only_a_stripped_program_gets_a_key_of_its_own() {
        let none = Strips::default();
        // Nothing left out: the key part is the rules' own, as before the strips existed.
        assert_eq!(postfx_key([7; 32], none), [7; 32]);
        assert_eq!(postfx_key([0; 32], none), [0; 32]);
        let keys = [
            postfx_key([7; 32], Strips { vignette: true, ..none }),
            postfx_key([7; 32], Strips { gradient: true, ..none }),
            postfx_key([7; 32], Strips { dof: true, ..none }),
            postfx_key([7; 32], Strips { heat_haze: true, ..none }),
            postfx_key([7; 32], Strips { vignette: true, gradient: true, ..none }),
            postfx_key([7; 32], Strips { vignette: true, gradient: true, dof: true, heat_haze: true }),
        ];
        for (n, key) in keys.iter().enumerate() {
            assert_ne!(*key, [7; 32]);
            assert!(keys[n + 1..].iter().all(|other| other != key));
        }
        // And of the rules too.
        assert_ne!(postfx_key([8; 32], Strips { vignette: true, ..none }), keys[0]);
    }

    #[test]
    fn each_effect_left_out_is_its_own_strip() {
        let none = Strips::default();
        // Every effect kept, as by default: nothing is left out.
        assert_eq!(strips_of(true, true, true, true), none);
        assert!(!strips_of(true, true, true, true).any());
        assert_eq!(strips_of(false, true, true, true), Strips { dof: true, ..none });
        assert_eq!(strips_of(true, false, true, true), Strips { vignette: true, ..none });
        assert_eq!(strips_of(true, true, false, true), Strips { gradient: true, ..none });
        assert_eq!(strips_of(true, true, true, false), Strips { heat_haze: true, ..none });
        assert_eq!(
            strips_of(false, false, false, false),
            Strips { vignette: true, gradient: true, dof: true, heat_haze: true }
        );
    }

    /// A smallest valid host shader for the payload tests.
    fn sample_shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: vec![0x44, 0x58, 0x49, 0x4c],
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    }

    /// A trace of two units.
    fn sample_trace() -> Trace {
        let mut trace = Trace::new();
        trace.add("source", "a.rs", b"one");
        trace.add("setting", "loop_limit", &7u32.to_le_bytes());
        trace
    }

    /// The key input `cached` makes for these parts.
    fn keyed_input(build: &[u8; 32], wave32: bool, diagnostics: bool, rules: &[u8; 32], container: &[u8]) -> Vec<u8> {
        [
            &build[..],
            &[u8::from(wave32)],
            &[u8::from(diagnostics)],
            &rules[..],
            container,
        ]
        .concat()
    }

    /// A converter that only stands for the key of `id`, never runs.
    fn key_only(id: &'static str) -> Translate<impl Fn(&[u8]) -> Result<HostShader, String>> {
        Translate {
            id,
            translate: |_: &[u8]| -> Result<HostShader, String> { unreachable!("only the key is asked") },
            trace: None,
            ran: AtomicBool::new(false),
        }
    }

    #[test]
    fn a_trace_round_trips_and_proves_its_dependencies() {
        let trace = sample_trace();
        let read = Trace::decode(&trace.encode()).expect("a trace reads back");
        assert!(read.matches(&trace));
        assert_eq!(read.len(), 2, "one unit per dependency, not per byte");
        // A changed value is a difference.
        let mut changed = sample_trace();
        changed.add("source", "a.rs", b"two");
        assert!(!trace.matches(&changed));
        assert_eq!(trace.differences(&changed).len(), 1);
        // A unit the entry did not record (added since) is a difference too.
        let mut added = sample_trace();
        added.add("source", "b.rs", b"new");
        assert!(!trace.matches(&added));
        // So is one it recorded that is gone.
        assert!(!added.matches(&trace));
    }

    #[test]
    fn an_unknown_or_truncated_trace_is_ignored() {
        let trace = sample_trace();
        let mut bytes = trace.encode();
        bytes[0] = bytes[0].wrapping_add(1);
        assert!(Trace::decode(&bytes).is_none(), "an unknown format is ignored");
        let mut short = trace.encode();
        short.pop();
        assert!(Trace::decode(&short).is_none(), "a truncated trace is ignored");
    }

    #[test]
    fn the_trace_switch_is_off_unless_asked() {
        assert!(!trace_from_env(None));
        for off in ["", "0", "off", "false", "yes"] {
            assert!(!trace_from_env(Some(OsStr::new(off))), "{off:?} must stay off");
        }
        assert!(trace_from_env(Some(OsStr::new("1"))));
    }

    #[test]
    fn a_traced_entry_whose_dependencies_match_is_served() {
        let scratch = Scratch::new("traced-hit");
        let store = Store::open(&scratch.0, false).unwrap();
        let deps = sample_trace();
        let shader = sample_shader();
        let (container, rules, build) = (&b"program"[..], [3u8; 32], [7u8; 32]);
        write_legacy(
            &scratch.0,
            &key_only("shader.dxil"),
            &keyed_input(&build, false, false, &rules, container),
            &encode(&shader, Some(&deps)),
        );

        let runs = AtomicUsize::new(0);
        let out = cached(
            &store,
            "shader.dxil",
            &build,
            false,
            false,
            &rules,
            container,
            |_| {
                runs.fetch_add(1, Ordering::Relaxed);
                Ok(shader.clone())
            },
            &deps,
        )
        .unwrap();
        assert_eq!(out, shader);
        assert_eq!(runs.load(Ordering::Relaxed), 0, "a matching trace is a hit");
    }

    #[test]
    fn a_traced_entry_whose_dependencies_changed_is_translated_again() {
        let scratch = Scratch::new("traced-miss");
        let store = Store::open(&scratch.0, false).unwrap();
        let written = sample_trace();
        let mut now = sample_trace();
        now.add("source", "a.rs", b"edited");
        let shader = sample_shader();
        let (container, rules, build) = (&b"program"[..], [3u8; 32], [7u8; 32]);
        write_legacy(
            &scratch.0,
            &key_only("shader.dxil"),
            &keyed_input(&build, false, false, &rules, container),
            &encode(&shader, Some(&written)),
        );

        let runs = AtomicUsize::new(0);
        cached(&store, "shader.dxil", &build, false, false, &rules, container, |_| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader.clone())
        }, &now)
        .unwrap();
        assert_eq!(runs.load(Ordering::Relaxed), 1, "a changed dependency is a miss");
        // The entry written again serves the next ask.
        cached(&store, "shader.dxil", &build, false, false, &rules, container, |_| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader.clone())
        }, &now)
        .unwrap();
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the rewritten entry is a hit");
    }

    #[test]
    fn a_legacy_entry_without_a_trace_is_still_served() {
        let scratch = Scratch::new("legacy-hit");
        let store = Store::open(&scratch.0, false).unwrap();
        let shader = sample_shader();
        let (container, rules, build) = (&b"program"[..], [3u8; 32], [7u8; 32]);
        write_legacy(
            &scratch.0,
            &key_only("shader.dxil"),
            &keyed_input(&build, false, false, &rules, container),
            &encode(&shader, None),
        );

        let runs = AtomicUsize::new(0);
        let out = cached(
            &store,
            "shader.dxil",
            &build,
            false,
            false,
            &rules,
            container,
            |_| {
                runs.fetch_add(1, Ordering::Relaxed);
                Ok(shader.clone())
            },
            &sample_trace(),
        )
        .unwrap();
        assert_eq!(out, shader);
        assert_eq!(runs.load(Ordering::Relaxed), 0, "an entry of the older payload format still serves");
    }

    #[test]
    fn a_shader_cache_folder_is_pruned_to_its_cap_keeping_the_newest() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
        let write_at = |path: &std::path::Path, bytes: &[u8], when: std::time::SystemTime| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        let scratch = Scratch::new("prune");
        write_at(&scratch.0.join("aa").join("old"), &[0u8; 40], at(10));
        write_at(&scratch.0.join("bb").join("new"), &[0u8; 40], at(20));

        prune_dir_to(&scratch.0, 40);
        assert!(!scratch.0.join("aa").join("old").exists(), "the oldest entry went");
        assert!(scratch.0.join("bb").join("new").exists(), "the newest stays");
        // Under the cap: the next prune takes nothing.
        prune_dir_to(&scratch.0, 40);
        assert!(scratch.0.join("bb").join("new").exists());
    }
}
