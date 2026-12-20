//! Compile-check and schema validation tests for all bundled `seqproc` `.geom`
//! scripts and `resources/chemistries.json`.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Mirrors the `CustomChemistry` schema of unmodified `simpleaf v0.32.0`
/// (before `seqproc` support existed). Every entry in `resources/chemistries.json`
/// MUST remain deserializable and pass `validate_geometry` on older binaries.
#[derive(Deserialize)]
#[allow(dead_code)]
struct LegacyCustomChemistry {
    geometry: String,
    #[serde(default)]
    expected_ori: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    plist_name: Option<String>,
    #[serde(default, rename = "remote_url")]
    remote_pl_url: Option<String>,
}

fn legacy_validate_geometry(geo: &str) -> Result<(), String> {
    if geo.starts_with("__") {
        return Ok(());
    }
    let fg = seq_geom_parser::parse_geometry(geo)
        .map_err(|e| seq_geom_parser::format_errors(geo, &e))?;
    seq_geom_parser::validate_geometry(&fg).map_err(|e| e.to_string())
}

#[test]
fn chemistries_json_is_backward_compatible_with_v0_32() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let json_text =
        std::fs::read_to_string(manifest_dir.join("resources/chemistries.json")).unwrap();
    let entries: BTreeMap<String, LegacyCustomChemistry> =
        serde_json::from_str(&json_text).expect("v0.32 schema must parse chemistries.json");

    assert!(entries.contains_key("10xv3"));
    assert!(entries.contains_key("10x-multiome-gex"));
    assert!(entries.contains_key("splitseq"));

    for (name, entry) in &entries {
        legacy_validate_geometry(&entry.geometry)
            .unwrap_or_else(|e| panic!("legacy validate_geometry failed for {name}: {e}"));
    }
}

#[test]
fn all_seqproc_chemistries_and_bundled_geoms_compile_and_match_resources() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let json_text =
        std::fs::read_to_string(manifest_dir.join("resources/chemistries.json")).unwrap();
    let root: BTreeMap<String, serde_json::Value> = serde_json::from_str(&json_text).unwrap();

    let seqproc_dir = manifest_dir.join("resources/seqproc");
    let mut referenced_geoms = BTreeSet::new();

    for (chem_name, val) in &root {
        let Some(sp) = val.get("seqproc") else {
            continue;
        };
        assert_eq!(
            val.get("geometry").and_then(|v| v.as_str()),
            Some("__seqproc"),
            "{chem_name} must use geometry=\"__seqproc\" for backward compatibility"
        );

        let output_geom = sp["output_geometry"]
            .as_str()
            .unwrap_or_else(|| panic!("{chem_name}: missing seqproc.output_geometry"));
        legacy_validate_geometry(output_geom).unwrap_or_else(|e| {
            panic!("{chem_name}: invalid seqproc.output_geometry '{output_geom}': {e}")
        });

        let geom_file = sp["geom_file"]
            .as_str()
            .unwrap_or_else(|| panic!("{chem_name}: missing seqproc.geom_file"));
        referenced_geoms.insert(geom_file.to_string());

        let geom_path = seqproc_dir.join(geom_file);
        let geom_src = std::fs::read_to_string(&geom_path)
            .unwrap_or_else(|e| panic!("{chem_name}: failed reading {}: {e}", geom_path.display()));
        let compiled = seqproc::execute::compile_geom_typed(&geom_src)
            .unwrap_or_else(|e| panic!("{chem_name}: seqproc failed to compile {geom_file}: {e}"));
        assert_eq!(
            compiled.geometry.len(),
            2,
            "{chem_name} ({geom_file}) must accept 2 paired input lanes"
        );
        let output_arity = compiled
            .transformation
            .as_ref()
            .map_or(compiled.geometry.len(), Vec::len);
        assert_eq!(
            output_arity, 2,
            "{chem_name} ({geom_file}) must emit 2 paired output lanes"
        );

        let declared_resources: BTreeSet<String> = compiled
            .resource_declarations
            .iter()
            .map(|decl| decl.name.0.clone())
            .collect();
        let configured_resources: BTreeSet<String> = sp
            .get("resources")
            .and_then(|r| r.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        assert_eq!(
            declared_resources, configured_resources,
            "{chem_name} ({geom_file}): declared resources in .geom must match chemistries.json seqproc.resources"
        );
    }

    // Ensure every .geom file shipped under resources/seqproc/ is referenced in chemistries.json.
    let on_disk: BTreeSet<String> = std::fs::read_dir(&seqproc_dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|x| x.to_str()) == Some("geom"))
                .then(|| p.file_name().unwrap().to_string_lossy().into_owned())
        })
        .collect();
    assert_eq!(
        on_disk, referenced_geoms,
        "every bundled .geom file should be referenced in chemistries.json"
    );
    assert_eq!(on_disk.len(), 14);
}
