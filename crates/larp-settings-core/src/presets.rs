use std::collections::BTreeSet;
use std::fmt;
use std::sync::LazyLock;

use crate::registry::{BlockKind, PresetScope, RAW_BLOCK_REGISTRY, REGISTRY, Surface};
use crate::toml::migration::canonical_value;
use crate::toml::{LmbDoc, LmbValue, ParseIssue, migrate_in_place, parse_tolerant_bool};

#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub name: String,
    pub settings: LmbDoc,
    inherit: BTreeSet<(&'static str, &'static str)>,
}

impl Preset {
    pub fn new(name: impl Into<String>, settings: LmbDoc) -> Self {
        Self {
            name: name.into(),
            settings,
            inherit: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportedPreset {
    pub preset: Preset,
    pub stripped_keys: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PresetError {
    Parse(Vec<ParseIssue>),
    InvalidValue { section: String, key: String },
    Empty,
}

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(issues) => match issues.first() {
                Some(issue) => write!(f, "{} on line {}", issue.message, issue.line),
                None => f.write_str("Invalid preset TOML"),
            },
            Self::InvalidValue { section, key } => write!(f, "Invalid value for [{section}] {key}"),
            Self::Empty => f.write_str("Preset contains no portable settings"),
        }
    }
}

impl std::error::Error for PresetError {}

pub static BUILTIN_PRESETS: LazyLock<[Preset; 5]> = LazyLock::new(|| {
    [
        builtin("ps5_pro", "series-x", "balanced", true, true, PS5_PRO_GAME),
        builtin("series_x", "series-x", "quality", false, true, &[]),
        builtin("series_s", "series-s", "balanced", false, false, &[]),
        builtin("low_spec_8gb", "series-s", "quality", false, false, &[]),
        builtin(
            "high_end_pc",
            "series-x",
            "balanced",
            true,
            true,
            HIGH_END_GAME,
        ),
    ]
});

/// Every setting key owned by built-in graphics presets: every `PresetScope::Quality`
/// row in `REGISTRY` plus all 73 `RAW_BLOCK_REGISTRY` keys.
fn all_quality_keys() -> BTreeSet<(&'static str, &'static str)> {
    let mut keys = BTreeSet::new();
    for def in REGISTRY {
        if def.preset_scope == PresetScope::Quality {
            keys.insert((def.section, def.key));
        }
    }
    for raw in RAW_BLOCK_REGISTRY {
        keys.insert(("raw_block", raw.key));
    }
    keys
}

fn builtin(
    name: &str,
    console: &str,
    mode: &str,
    rr: bool,
    boost: bool,
    game: &[(&'static str, &str)],
) -> Preset {
    let mut doc = LmbDoc::new();
    let low_spec = name == "low_spec_8gb";
    let beer_rr = matches!(name, "ps5_pro" | "high_end_pc");
    doc.set("meta", "console", console);
    for (key, value) in [
        ("upscaler", "dlss"),
        ("upscaler_mode", mode),
        ("rr_mode", "default"),
        ("fg_backend", "auto"),
        ("fg_multiplier", "2x"),
        (
            "latency_mode",
            if boost { "reflex_boost" } else { "reflex" },
        ),
        ("low_memory", if low_spec { "on" } else { "auto" }),
        ("ui_half", "default"),
        ("vram_limit", if low_spec { "85" } else { "off" }),
        ("rr_rt_blend", "off"),
        ("rt_ultra", if beer_rr { "crisp" } else { "off" }),
        ("dlss_preset", "default"),
    ] {
        doc.set("graphics", key, value);
    }
    for (key, value) in [
        ("ray_reconstruction", rr),
        ("tree_tessellation", false),
        ("rt_gi_ultra", false),
        ("hair_tile_shadows", true),
        ("aniso_16", true),
        ("weather_fix", true),
        ("rain_fix", true),
        ("water_disturber_order", true),
    ] {
        doc.set("graphics", key, LmbValue::Bool(value));
    }
    doc.set(
        "graphics",
        "stream_budget",
        LmbValue::Int(if low_spec { 3600 } else { 0 }),
    );
    if beer_rr {
        doc.set("graphics", "rr_raw", LmbValue::Bool(true));
    }

    // Built-in presets own and reset EVERY PresetScope::Quality row and EVERY
    // RAW_BLOCK_REGISTRY key not explicitly stamped by this preset.
    let mut owned = all_quality_keys();
    for &(key, value) in game {
        let (section, key) = game_location(key);
        let value = validated(section, key, &LmbValue::from(value))
            .expect("shipped game setting must match the registry");
        doc.set(section, key, value);
    }
    owned.retain(|&(section, key)| doc.get(section, key).is_none());
    Preset {
        name: name.into(),
        settings: doc,
        inherit: owned,
    }
}

fn game_location(key: &'static str) -> (&'static str, &'static str) {
    let key = if key == "shadow_soft_shadows" {
        "soft_shadows"
    } else {
        key
    };
    if let Some(def) = REGISTRY
        .iter()
        .find(|def| def.section == "graphics" && def.key == key)
    {
        return (def.section, def.key);
    }
    ("raw_block", key)
}

/// Copy the template's settings. Built-in templates remove every `PresetScope::Quality`
/// and `[raw_block]` key not stamped by the template before applying its values,
/// while leaving all `PresetScope::UserPersonal` settings untouched.
pub fn apply_preset(doc: &mut LmbDoc, preset: &Preset) {
    migrate_in_place(doc);
    for &(section, key) in &preset.inherit {
        doc.remove(section, key);
        doc.remove_empty_section(section);
    }
    if owns_raw_block(preset) {
        let keys: Vec<String> = doc.section("raw_block").map(|(key, _)| key.to_owned()).collect();
        for key in keys {
            doc.remove("raw_block", &key);
        }
        doc.remove_empty_section("raw_block");
    }
    for (path, key, value) in preset.settings.entries() {
        if let [section] = path.as_slice() {
            doc.set(section, key, value.clone());
        }
    }
}

fn owns_raw_block(preset: &Preset) -> bool {
    preset.inherit.iter().any(|&(section, _)| section == "raw_block")
}

fn is_default_or_inherited(section: &str, key: &str, value: &LmbValue) -> bool {
    if value
        .as_str()
        .is_some_and(|text| text.eq_ignore_ascii_case("default"))
    {
        return true;
    }
    if section == "raw_block" {
        return false;
    }
    let Some(def) = REGISTRY
        .iter()
        .find(|def| def.section == section && def.key == key)
    else {
        return false;
    };
    let expected = canonical_value(def, &LmbValue::from(def.default));
    expected.is_some() && canonical_value(def, value) == expected
}

/// Compare template-owned values, independent of the previous preset label.
pub fn detect_active_preset<'a>(doc: &LmbDoc, presets: &'a [Preset]) -> &'a str {
    presets
        .iter()
        .find(|preset| {
            let entries = preset.settings.entries();
            !entries.is_empty()
                && entries.into_iter().all(|(path, key, expected)| {
                    let [section] = path.as_slice() else {
                        return false;
                    };
                    let actual = doc.get(section, key);
                    actual == Some(expected)
                        || actual.is_some_and(|actual| {
                            let expected = validated(section, key, expected);
                            expected.is_some() && validated(section, key, actual) == expected
                        })
                })
                && preset.inherit.iter().all(|&(section, key)| {
                    doc.get(section, key)
                        .is_none_or(|value| is_default_or_inherited(section, key, value))
                })
        })
        .map_or("Custom", |preset| preset.name.as_str())
}

/// Export a partial TOML file with only values on the portable settings allowlist.
pub fn export_preset(doc: &LmbDoc, name: &str) -> String {
    let mut portable = portable_settings(doc, false)
        .expect("export skips invalid values")
        .0;
    portable.set("meta", "name", name);
    portable.to_toml()
}

/// Import leaves the caller's configuration untouched until it applies the returned preset.
pub fn import_preset(text: &str) -> Result<ImportedPreset, PresetError> {
    let (doc, issues) = LmbDoc::parse_with_issues(text);
    if !issues.is_empty() {
        return Err(PresetError::Parse(issues));
    }
    let name = doc
        .get("meta", "name")
        .and_then(LmbValue::as_str)
        .unwrap_or("Imported")
        .to_owned();
    let (settings, stripped_keys) = portable_settings(&doc, true)?;
    if settings.entries().is_empty() {
        return Err(PresetError::Empty);
    }
    Ok(ImportedPreset {
        preset: Preset::new(name, settings),
        stripped_keys,
    })
}

fn portable_settings(doc: &LmbDoc, strict: bool) -> Result<(LmbDoc, Vec<String>), PresetError> {
    let mut doc = doc.clone();
    migrate_in_place(&mut doc);
    let mut portable = LmbDoc::new();
    let mut stripped_keys = BTreeSet::new();
    for (path, key, value) in doc.entries() {
        let section = path.join(".");
        if path.len() == 1 && section == "meta" && key == "name" {
            continue;
        }
        let direct = path.len() == 1;
        let allowed = direct
            && (REGISTRY.iter().any(|def| {
                def.section == section
                    && def.key == key
                    && (def.surface == Surface::Both || def.preset_scope == PresetScope::Quality)
                    && def.kind != crate::registry::Kind::Text
                    && !matches!(key, "card_budget" | "profile")
            }) || (section == "raw_block"
                && RAW_BLOCK_REGISTRY.iter().any(|raw| raw.key == key)));
        if !allowed || value.as_str().is_some_and(looks_like_path) {
            stripped_keys.insert(format!("{section}.{key}"));
            continue;
        }
        match validated(&section, key, value) {
            Some(value) => portable.set(&section, key, value),
            None if strict => {
                return Err(PresetError::InvalidValue {
                    section,
                    key: key.into(),
                });
            }
            None => {}
        }
    }
    Ok((portable, stripped_keys.into_iter().collect()))
}

fn looks_like_path(value: &str) -> bool {
    value.contains('\\')
        || value.starts_with(['/', '~'])
        || value.contains("://")
        || (value.as_bytes().get(1) == Some(&b':') && value.as_bytes()[0].is_ascii_alphabetic())
        || (value.contains('/')
            && !value
                .split('/')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
}

fn validated(section: &str, key: &str, value: &LmbValue) -> Option<LmbValue> {
    if section == "raw_block" {
        let raw = RAW_BLOCK_REGISTRY.iter().find(|raw| raw.key == key)?;
        let token = value.scalar_text()?;
        if !raw.accepts(&token) {
            return None;
        }
        if raw.kind == BlockKind::Bool {
            return parse_tolerant_bool(&token).map(LmbValue::Bool);
        }
        let token = raw
            .choices
            .iter()
            .find(|choice| {
                choice.text.eq_ignore_ascii_case(&token)
                    || choice
                        .text
                        .parse::<f64>()
                        .ok()
                        .is_some_and(|choice| token.parse::<f64>().ok() == Some(choice))
            })?
            .text;
        return Some(LmbValue::from(token));
    }
    let def = REGISTRY
        .iter()
        .find(|def| def.section == section && def.key == key)?;
    canonical_value(def, value)
}

const HIGH_END_GAME: &[(&str, &str)] = &[
    ("lighting_quality", "ultra"),
    ("particle_quality", "ultra"),
    ("subsurface_scatter_quality", "ultra"),
    ("tessellation", "ultra"),
    ("texture_quality", "ultra"),
    ("volumetrics_quality", "ultra"),
    ("water_quality", "high"),
    ("async_compute_enabled", "off"),
    ("damage_models_enabled", "on"),
    ("decal_quality", "ultra"),
    ("decoration_resolution_shift", "0"),
    ("deepsurface_quality", "high"),
    ("fur_display_quality", "ultra"),
    ("hair_gpu_memory_budget", "ultra"),
    ("hair_simulation_quality", "ultra"),
    ("tex_lod_scale_global", "4"),
    ("tex_lod_scale_mat_high", "1"),
    ("tex_lod_scale_mat_med", "2"),
    ("tex_lod_scale_mat_low", "2"),
    ("tex_lod_scale_buildings", "2"),
    ("tex_lod_scale_objects", "2"),
    ("tex_lod_scale_hd", "4"),
    ("tex_lod_scale_orphan_hd", "4"),
    ("tex_lod_scale_lod", "8"),
    ("tex_lod_scale_slod1", "16"),
    ("tex_lod_scale_slod2", "32"),
    ("tex_lod_scale_slod3", "64"),
    ("tex_lod_scale_slod4", "128"),
    ("small_cull_threshold", "4"),
    ("max_tex_upgrades_per_frame", "40"),
    ("texture_streaming_quality", "ultra"),
    ("ped_max_texture_quality", "ultra"),
    ("ped_prop_max_texture_quality", "ultra"),
    ("pom_quality", "ultra"),
    ("shadow_alpha_shadow_quality", "high"),
    ("shadow_alpha_tinted_shadows", "on"),
    ("shadow_grass_shadows", "ultra"),
    ("shadow_long_shadows", "on"),
    ("shadow_particle_shadows", "on"),
    ("ssro_sample_count", "8"),
    ("vehicle_lod_bias", "-0.5"),
    ("vehicle_max_texture_quality", "ultra"),
    ("vehicle_hd_count", "8"),
    ("volumetrics_lighting_quality", "ultra"),
    ("volumetrics_raymarch_resolution_unclamped", "on"),
    ("water_lighting_quality", "ultra"),
    ("water_simulation_quality", "ultra"),
    ("water_surface_wave_sim_quality", "ultra"),
    ("water_tessellation_quality", "ultra"),
    ("weapon_max_texture_quality", "ultra"),
    ("map_msaa", "on"),
    ("vrs_enabled", "off"),
    ("timecycle_quality", "ultra"),
    ("manual_mip_bias", "0"),
    ("bvh_quality", "ultra+"),
    ("rt_directional_shadows", "low"),
    ("rt_lod_light_shadows", "on"),
    ("rt_dynamic_shadows", "on"),
    ("global_illumination_quality", "high"),
    ("reflection_quality", "ultra"),
    ("mirror_quality", "ultra"),
    ("directional_shadow_quality", "ultra"),
    ("local_shadow_quality", "ultra"),
    ("shadow_soft_shadows", "ultra"),
    ("directional_screen_space_shadow_quality", "3"),
];

const PS5_PRO_GAME: &[(&str, &str)] = &[
    ("lighting_quality", "high"),
    ("particle_quality", "high"),
    ("subsurface_scatter_quality", "high"),
    ("tessellation", "high"),
    ("texture_quality", "high"),
    ("volumetrics_quality", "high"),
    ("water_quality", "high"),
    ("async_compute_enabled", "off"),
    ("damage_models_enabled", "on"),
    ("decal_quality", "high"),
    ("decoration_resolution_shift", "0"),
    ("deepsurface_quality", "high"),
    ("fur_display_quality", "high"),
    ("hair_gpu_memory_budget", "high"),
    ("hair_simulation_quality", "high"),
    ("max_tex_upgrades_per_frame", "20"),
    ("texture_streaming_quality", "high"),
    ("ped_max_texture_quality", "ultra"),
    ("ped_prop_max_texture_quality", "ultra"),
    ("pom_quality", "high"),
    ("shadow_alpha_shadow_quality", "high"),
    ("shadow_alpha_tinted_shadows", "on"),
    ("shadow_grass_shadows", "high"),
    ("shadow_long_shadows", "on"),
    ("shadow_particle_shadows", "on"),
    ("vehicle_max_texture_quality", "ultra"),
    ("vehicle_hd_count", "2"),
    ("volumetrics_lighting_quality", "medium"),
    ("volumetrics_raymarch_resolution_unclamped", "on"),
    ("water_lighting_quality", "high"),
    ("water_simulation_quality", "high"),
    ("water_surface_wave_sim_quality", "high"),
    ("weapon_max_texture_quality", "high"),
    ("map_msaa", "on"),
    ("vrs_enabled", "off"),
    ("timecycle_quality", "medium"),
    ("bvh_quality", "ultra"),
    ("rt_directional_shadows", "low"),
    ("rt_lod_light_shadows", "on"),
    ("rt_dynamic_shadows", "on"),
    ("global_illumination_quality", "high"),
    ("reflection_quality", "high"),
    ("mirror_quality", "high"),
    ("directional_shadow_quality", "high"),
    ("local_shadow_quality", "medium"),
    ("shadow_soft_shadows", "high"),
    ("directional_screen_space_shadow_quality", "2"),
];
