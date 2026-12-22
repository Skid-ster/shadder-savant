//! Offline conversion of the user's game data into host formats.
//!
//! Everything here runs on the user's machine, reads the user's files and
//! writes into the user's cache. Nothing produced here is ever committed:
//! derived data is still game data.
//!
//! The unit of work is a [`Converter`]: bytes in, bytes out, deterministic.
//! Results are stored in a content-addressed [`Cache`] keyed by converter
//! id, converter version and input bytes, so re-running the pipeline after
//! a game update or a converter fix only redoes what changed.

mod cache;
mod cache_pack;
mod prune;

pub use cache::{Cache, CacheKey};
pub use cache_pack::{HEADER_LEN, PackCache, PackLock, RECORD_HEADER_LEN};
pub use prune::{
    DEFAULT_PIPELINE_CACHE_MB, DEFAULT_SHADER_CACHE_MB, Entry, PIPELINE_CACHE_MB, Pruned, SHADER_CACHE_MB,
    cap_bytes, cap_from_env, plan, prune, run_start,
};

/// A deterministic transformation of one input into one output.
pub trait Converter: Send + Sync {
    /// Stable identifier, e.g. `"texture.detile"`. Part of the cache key.
    fn id(&self) -> &'static str;
    /// Bump whenever the output for a given input changes.
    fn version(&self) -> u32;
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>>;
}
