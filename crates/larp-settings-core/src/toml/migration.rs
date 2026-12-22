use super::{LmbDoc, LmbValue, parse_tolerant_bool};
use crate::registry::{Backend, BlockKind, Kind, RAW_BLOCK_REGISTRY, REGISTRY, SettingDef};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub moved_keys: Vec<String>,
    pub removed_duplicates: Vec<String>,
    pub removed_retired: Vec<String>,
    /// Legacy choices with no corresponding setting are kept verbatim.
    pub unmapped_keys: Vec<String>,
}

impl MigrationReport {
    fn move_key(&mut self, doc: &mut LmbDoc, source: (&str, &str), dest: (&str, &str)) {
        if source == dest {
            return;
        }
        if let Some(value) = doc.remove(source.0, source.1) {
            let location = format!("{}.{}", source.0, source.1);
            if doc.get(dest.0, dest.1).is_some() {
                self.removed_duplicates.push(location);
            } else {
                doc.set(dest.0, dest.1, value);
                self.moved_keys.push(location);
            }
        }
    }
}

const GRAPHICS: &str = "graphics";
const LEGACY_GAME: &str = "graphics.game";
const RAW_BLOCK: &str = "raw_block";

const ALIASES: &[(&str, &str, &str, &str)] = &[
    ("graphics", "graphics_preset", "meta", "profile"),
    ("graphics", "upscaler_sharpening", "graphics", "sharpening"),
    (
        "graphics",
        "shadow_soft_shadows",
        "graphics",
        "soft_shadows",
    ),
    (
        "graphics",
        "tree_tessellation_enabled",
        "graphics",
        "tree_tessellation",
    ),
    ("controls", "control_preset", "controls", "preset"),
    ("display", "hdr_game_nits", "display", "hdr_paper_white"),
    ("display", "display_mode", "display", "window_mode"),
    ("ui", "overlay_pad_chord", "ui", "pad_chord"),
    ("ui", "check_updates", "updates", "check_on_startup"),
    ("updates", "check_updates", "updates", "check_on_startup"),
    ("updates", "update_channel", "updates", "channel"),
    (
        "achievements",
        "achievements_enabled",
        "achievements",
        "enabled",
    ),
];

fn text(doc: &LmbDoc, section: &str, key: &str) -> Option<String> {
    doc.get(section, key)?
        .scalar_text()
        .map(|value| value.trim().to_ascii_lowercase())
}

pub fn migrate_in_place(doc: &mut LmbDoc) -> MigrationReport {
    let mut report = MigrationReport::default();
    let legacy_graphics = [
        "frame_generator",
        "frame_generation",
        "streamline",
        "xess_fg",
        "reflex",
        "frame_warp",
    ];
    let legacy = doc.section(LEGACY_GAME).next().is_some()
        || legacy_graphics
            .iter()
            .any(|key| doc.get(GRAPHICS, key).is_some())
        || text(doc, "meta", "profile").is_some_and(|value| value.contains('-'));
    let canonical_graphics = [
        "ray_reconstruction",
        "fg_backend",
        "fg_multiplier",
        "latency_mode",
    ];
    let has_canonical_graphics = canonical_graphics
        .iter()
        .any(|key| doc.get(GRAPHICS, key).is_some());

    for section in ["ui", LEGACY_GAME] {
        if doc.remove(section, "overlay_style").is_some() {
            report
                .removed_retired
                .push(format!("{section}.overlay_style"));
            doc.remove_empty_section(section);
        }
    }

    // The canonical section wins, followed by a flat legacy alias, then the game table.
    for &(section, key, target_section, target_key) in ALIASES {
        report.move_key(doc, (section, key), (target_section, target_key));
    }
    if doc.section(LEGACY_GAME).next().is_some() {
        for def in REGISTRY {
            report.move_key(doc, (LEGACY_GAME, def.key), (def.section, def.key));
        }
        for &(_, alias, section, key) in ALIASES {
            report.move_key(doc, (LEGACY_GAME, alias), (section, key));
        }
        for raw in RAW_BLOCK_REGISTRY {
            report.move_key(doc, (LEGACY_GAME, raw.key), ("raw_block", raw.key));
        }
        for key in legacy_graphics {
            report.move_key(doc, (LEGACY_GAME, key), (GRAPHICS, key));
        }
        report.move_key(doc, (LEGACY_GAME, "fg_backend"), (GRAPHICS, "fg_backend"));
        doc.remove_empty_section(LEGACY_GAME);
    }
    rehome_misplaced_raw_block_keys(doc, &mut report);

    if let Some(upscaler) = text(doc, GRAPHICS, "upscaler") {
        if upscaler == "dlss-rr" || upscaler == "dlss_rr" {
            doc.set(GRAPHICS, "upscaler", "dlss");
            if doc.get(GRAPHICS, "ray_reconstruction").is_none() {
                doc.set(GRAPHICS, "ray_reconstruction", LmbValue::Bool(true));
            }
            report.moved_keys.push("graphics.upscaler (DLSS RR)".into());
        } else if (legacy || !has_canonical_graphics)
            && doc.get(GRAPHICS, "ray_reconstruction").is_none()
        {
            doc.set(GRAPHICS, "ray_reconstruction", LmbValue::Bool(false));
        }
    }
    migrate_backend(doc, &mut report);
    if doc.get(GRAPHICS, "latency_mode").is_none() {
        let warp = text(doc, GRAPHICS, "frame_warp")
            .is_some_and(|value| parse_tolerant_bool(&value) == Some(true));
        let reflex = text(doc, GRAPHICS, "reflex");
        let latency = if warp {
            Some("frame_warp")
        } else {
            match reflex.as_deref() {
                Some("on" | "1" | "true" | "reflex") => Some("reflex"),
                Some("boost" | "2" | "reflex_boost") => Some("reflex_boost"),
                Some("off" | "0" | "false") => Some("off"),
                _ => None,
            }
        };
        if let Some(latency) = latency {
            doc.set(GRAPHICS, "latency_mode", latency);
        }
    }
    if doc.get(GRAPHICS, "latency_mode").is_some() {
        for key in ["reflex", "frame_warp"] {
            remove_legacy(doc, &mut report, key);
        }
    }

    for def in REGISTRY {
        if let Some(value) = doc
            .get(def.section, def.key)
            .and_then(|value| canonical_value(def, value))
            && doc.get(def.section, def.key) != Some(&value)
        {
            doc.set(def.section, def.key, value);
        }
    }

    // `display.sync_interval = 0` means "follow VSync"; leaving an explicit 0
    // on disk used to poison DXGI SyncInterval and force tearing when VSync was on.
    if text(doc, "display", "sync_interval").is_some_and(|value| value == "0" || value == "auto") {
        doc.remove("display", "sync_interval");
        doc.remove_empty_section("display");
        report.removed_retired.push("display.sync_interval".into());
    }

    // Normalize string/integer booleans in [raw_block] for BlockKind::Bool rows
    // into native TOML booleans so engine and launcher always see one type.
    for raw in RAW_BLOCK_REGISTRY
        .iter()
        .filter(|raw| raw.kind == BlockKind::Bool)
    {
        if let Some(value) = doc.get("raw_block", raw.key)
            && !matches!(value, LmbValue::Bool(_))
            && let Some(on) = value.as_bool()
        {
            doc.set("raw_block", raw.key, LmbValue::Bool(on));
        }
    }

    report
}

fn rehome_misplaced_raw_block_keys(doc: &mut LmbDoc, report: &mut MigrationReport) {
    let misplaced = REGISTRY.iter().filter(|def| {
        matches!(def.backend, Backend::GameBlock { .. })
            && !RAW_BLOCK_REGISTRY.iter().any(|raw| raw.key == def.key)
    });
    let mut moved = false;
    for def in misplaced {
        if doc.get(RAW_BLOCK, def.key).is_some() {
            report.move_key(doc, (RAW_BLOCK, def.key), (def.section, def.key));
            moved = true;
        }
    }
    if moved {
        doc.remove_empty_section(RAW_BLOCK);
    }
}

fn remove_legacy(doc: &mut LmbDoc, report: &mut MigrationReport, key: &str) {
    if doc.remove(GRAPHICS, key).is_some() {
        report.moved_keys.push(format!("{GRAPHICS}.{key}"));
    }
}

fn multiplier(raw: &str) -> Option<&'static str> {
    match raw {
        "off" | "false" | "0" => Some("off"),
        "on" | "true" | "1" | "2" | "2x" => Some("2x"),
        "3" | "3x" => Some("3x"),
        "4" | "4x" => Some("4x"),
        "5" | "5x" => Some("5x"),
        "6" | "6x" => Some("6x"),
        _ => None,
    }
}

fn migrate_backend(doc: &mut LmbDoc, report: &mut MigrationReport) {
    let generator = text(doc, GRAPHICS, "frame_generator");
    let streamline = text(doc, GRAPHICS, "streamline");
    let xess = text(doc, GRAPHICS, "xess_fg");
    let current = text(doc, GRAPHICS, "fg_backend");
    let existing_mult = text(doc, GRAPHICS, "fg_multiplier");
    let old_mult = text(doc, GRAPHICS, "frame_generation");
    let legacy_mult = old_mult.as_deref().and_then(multiplier);

    let xess_explicit = matches!(
        xess.as_deref(),
        Some("on" | "true" | "1" | "2" | "2x" | "3" | "3x" | "4" | "4x")
    );
    let xess_off = xess.as_deref().and_then(parse_tolerant_bool) == Some(false);
    let old_backend = match generator.as_deref() {
        Some("skodar") => Some("dlss_streamline"),
        Some("mvfg") => Some("mvfg"),
        _ if xess_explicit => Some("xess"),
        Some("fsr") => Some("fsr"),
        Some("xess") if xess_off => Some("off"),
        Some("xess") => Some("xess"),
        Some("off") => Some("off"),
        Some("dlss" | "auto") | None => match streamline.as_deref() {
            Some("off" | "false" | "0" | "ngx") => Some("dlss_ngx"),
            Some("on" | "true" | "1" | "streamline" | "skodar") => Some("dlss_streamline"),
            _ if generator.is_some() || streamline.is_some() => Some("auto"),
            _ => None,
        },
        _ => None,
    };

    let chosen = match current.as_deref() {
        Some("streamline" | "on" | "skodar") => Some("dlss_streamline"),
        Some("ngx") => Some("dlss_ngx"),
        // Older documents used fg_backend as an alias for the Streamline switch.
        Some("off")
            if existing_mult.is_none()
                && generator.as_deref() == Some("dlss")
                && streamline.is_none() =>
        {
            Some("dlss_ngx")
        }
        Some(value) => Some(value),
        None => old_backend,
    };
    if let Some(backend) = chosen {
        doc.set(GRAPHICS, "fg_backend", backend);
        for key in ["frame_generator", "streamline", "xess_fg"] {
            remove_legacy(doc, report, key);
        }
    } else if generator.is_some() {
        report.unmapped_keys.push("graphics.frame_generator".into());
        return;
    }

    if existing_mult.is_none() {
        let selected = match chosen {
            Some("xess") if legacy_mult != Some("off") => match xess.as_deref() {
                Some(value @ ("2" | "2x" | "3" | "3x" | "4" | "4x")) => multiplier(value),
                _ => legacy_mult.or(Some("2x")),
            },
            Some("off") if xess_off && generator.as_deref() == Some("xess") => Some("off"),
            _ => legacy_mult,
        };
        if let Some(mult) = selected {
            doc.set(GRAPHICS, "fg_multiplier", mult);
        }
    }
    if doc.get(GRAPHICS, "fg_multiplier").is_some() {
        remove_legacy(doc, report, "frame_generation");
    }
}

/// Normalize a supported scalar to its on-disk encoding. Presets use the same
/// conversion so legacy string and modern numeric forms compare consistently.
pub(crate) fn canonical_value(def: &SettingDef, value: &LmbValue) -> Option<LmbValue> {
    if def.kind == Kind::Text {
        return match value {
            LmbValue::Str(_) => Some(value.clone()),
            LmbValue::Array(items)
                if def.key == "extra_ids" && items.iter().all(|item| item.as_str().is_some()) =>
            {
                Some(value.clone())
            }
            _ => None,
        };
    }
    let scalar = value.scalar_text()?;
    let lowercase = scalar.trim().to_ascii_lowercase();
    let token = match (def.section, def.key, lowercase.as_str()) {
        ("meta", "profile", "ps5-pro") => "ps5_pro",
        ("meta", "profile", "series-x") => "series_x",
        ("meta", "profile", "series-s") => "series_s",
        ("meta", "profile", "low-spec") => "low_spec_8gb",
        ("meta", "profile", "high-end" | "ultra") => "high_end_pc",
        ("graphics", "fg_backend", "skodar" | "streamline" | "on" | "sl") => "dlss_streamline",
        ("graphics", "fg_backend", "ngx" | "native") => "dlss_ngx",
        ("graphics", "mfg_unlocker", "on" | "true" | "1" | "yes") => "auto",
        ("graphics", "mfg_unlocker", "false" | "0" | "no") => "off",
        ("graphics", "upscaler_mode" | "rr_mode", "performance") => "perf",
        ("graphics", "upscaler_mode" | "rr_mode", "ultra performance" | "ultra-performance") => {
            "ultra-perf"
        }
        ("graphics", "upscaler_mode", "ultra quality") => "ultra-quality",
        ("graphics", "rr_mode" | "dlss_preset", "auto" | "0") => "default",
        ("graphics", "sharpening", "off") => "0",
        ("graphics", "rr_rt_blend", _) => "off",
        ("graphics", "ui_half", "half" | "on" | "1") => "default",
        ("graphics", "ui_half", "0") => "off",
        ("graphics", "vram_limit", value) => value.trim_end_matches('%'),
        ("graphics", "dlss_nr_build", "standard") => "fp16",
        ("graphics", "fg_multiplier", value) => multiplier(value)?,
        ("display", "resolution", "default" | "monitor") => "match_monitor",
        ("display", "frame_rate", "off" | "unlimited") => "0",
        ("display", "frame_pacing", "auto") => "auto_vrr",
        ("display", "hdr_peak_nits", "auto" | "display") => "0",
        ("display", "hdr_tonemap", "game") => "vanilla",
        ("controls", "first_person_fov", "default" | "59") => "0",
        ("ui", "perf_overlay", "0" | "false") => "off",
        ("ui", "perf_overlay", "1" | "true") => "medium",
        (_, _, value) => value,
    };
    if !def.accepts(token) {
        return None;
    }
    match def.kind {
        Kind::Bool => parse_tolerant_bool(token).map(LmbValue::Bool),
        Kind::IntRange { .. } => token.parse().ok().map(LmbValue::Int),
        Kind::FloatStep { .. } => token.parse().ok().map(LmbValue::Float),
        Kind::Enum(choices) => {
            let token = choices
                .iter()
                .find(|choice| choice.text == token)
                .or_else(|| {
                    let number = token.parse::<f64>().ok()?;
                    choices
                        .iter()
                        .find(|choice| choice.text.parse::<f64>().ok() == Some(number))
                })?
                .text;
            Some(LmbValue::from(token))
        }
        Kind::Text => unreachable!("handled before scalar conversion"),
    }
}
