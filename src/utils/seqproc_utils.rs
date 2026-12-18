//! Helpers for managing bundled/cached `seqproc` `.geom` scripts and named
//! resource bindings (`--seqproc-bind NAME=PATH`) passed to `piscem map-sc`.

use crate::core::io::write_atomic;
use crate::utils::af_utils::create_dir_if_absent;
use crate::utils::chem_utils::{SeqprocConfig, SeqprocResource};
use crate::utils::prog_utils::download_to_file;

use anyhow::{Context, Result, anyhow, bail};
use flate2::read::MultiGzDecoder;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// All `.geom` scripts bundled directly inside the `simpleaf` binary.
pub const BUNDLED_GEOM_FILES: &[(&str, &str)] = &[
    (
        "splitseq.geom",
        include_str!("../../resources/seqproc/splitseq.geom"),
    ),
    (
        "parse_wt.geom",
        include_str!("../../resources/seqproc/parse_wt.geom"),
    ),
    (
        "parse_wt_v3.geom",
        include_str!("../../resources/seqproc/parse_wt_v3.geom"),
    ),
    (
        "bd_rhapsody_v1.geom",
        include_str!("../../resources/seqproc/bd_rhapsody_v1.geom"),
    ),
    (
        "bd_rhapsody_enhanced.geom",
        include_str!("../../resources/seqproc/bd_rhapsody_enhanced.geom"),
    ),
    (
        "bd_rhapsody_v2.geom",
        include_str!("../../resources/seqproc/bd_rhapsody_v2.geom"),
    ),
    (
        "singleron_v1.geom",
        include_str!("../../resources/seqproc/singleron_v1.geom"),
    ),
    (
        "singleron_v2.geom",
        include_str!("../../resources/seqproc/singleron_v2.geom"),
    ),
    (
        "singleron_v3.geom",
        include_str!("../../resources/seqproc/singleron_v3.geom"),
    ),
    (
        "indrops_v2.geom",
        include_str!("../../resources/seqproc/indrops_v2.geom"),
    ),
    (
        "scalebio_rna.geom",
        include_str!("../../resources/seqproc/scalebio_rna.geom"),
    ),
    (
        "mgi_c4.geom",
        include_str!("../../resources/seqproc/mgi_c4.geom"),
    ),
    (
        "pipseq_v3_v4.geom",
        include_str!("../../resources/seqproc/pipseq_v3_v4.geom"),
    ),
    (
        "sci_rna_seq3.geom",
        include_str!("../../resources/seqproc/sci_rna_seq3.geom"),
    ),
];

/// Look up a bundled `.geom` script by its relative filename.
pub fn bundled_geom_script(name: &str) -> Option<&'static str> {
    BUNDLED_GEOM_FILES
        .iter()
        .find(|(file, _)| *file == name)
        .map(|(_, content)| *content)
}

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Lowercase hex BLAKE3 digest of `bytes`.
pub fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Decompress `raw` if it starts with the gzip magic header (`1f 8b`).
fn maybe_gunzip(raw: &[u8]) -> Result<Vec<u8>> {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = MultiGzDecoder::new(raw);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .context("failed to gunzip downloaded whitelist resource")?;
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

/// Normalize an upstream vendor whitelist file using the same recipes as
/// `TusslChemistry`'s `data/lists.tsv` (`lines`, `csv-column-2`,
/// `tsv-column-2`, `quoted`, `quoted:<block>`, `slice:<start>:<len>`).
pub fn normalize_vendor_whitelist(raw: &[u8], recipe: &str) -> Result<Vec<u8>> {
    let plain_bytes = maybe_gunzip(raw)?;
    let plain = String::from_utf8(plain_bytes)
        .context("downloaded vendor whitelist file is not valid UTF-8")?;
    let cleaned = plain.replace('\r', "");

    let mut out = String::new();
    match recipe {
        "lines" => {
            for line in cleaned.lines() {
                if !line.is_empty() {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        "csv-column-2" => {
            let mut set = BTreeSet::new();
            for line in cleaned.lines().skip(1) {
                if let Some(col) = line.split(',').nth(1)
                    && !col.is_empty()
                {
                    set.insert(col);
                }
            }
            for item in set {
                out.push_str(item);
                out.push('\n');
            }
        }
        "tsv-column-2" => {
            let mut set = BTreeSet::new();
            for line in cleaned.lines() {
                if let Some(col) = line.split('\t').nth(1)
                    && !col.is_empty()
                {
                    set.insert(col);
                }
            }
            for item in set {
                out.push_str(item);
                out.push('\n');
            }
        }
        "quoted" => {
            let re = Regex::new(r#""([ACGT]+)""#).expect("valid regex");
            let mut set = BTreeSet::new();
            for caps in re.captures_iter(&cleaned) {
                set.insert(caps.get(1).unwrap().as_str());
            }
            for item in set {
                out.push_str(item);
                out.push('\n');
            }
        }
        r if r.starts_with("quoted:") => {
            let block_name = r.strip_prefix("quoted:").unwrap();
            let start_re = Regex::new(&format!(r#"^{} *= *[\[\({{]"#, regex::escape(block_name)))
                .context("compiling quoted block regex")?;
            let close_re = Regex::new(r#"[\]\)\}]"#).expect("valid regex");
            let quote_re = Regex::new(r#""([ACGT]+)""#).expect("valid regex");
            let mut in_block = false;
            let mut set = BTreeSet::new();
            for line in cleaned.lines() {
                if start_re.is_match(line) {
                    in_block = true;
                }
                if in_block {
                    for caps in quote_re.captures_iter(line) {
                        set.insert(caps.get(1).unwrap().as_str());
                    }
                    if close_re.is_match(line) {
                        break;
                    }
                }
            }
            for item in set {
                out.push_str(item);
                out.push('\n');
            }
        }
        r if r.starts_with("slice:") => {
            let spec = r.strip_prefix("slice:").unwrap();
            let (start_s, len_s) = spec
                .split_once(':')
                .ok_or_else(|| anyhow!("malformed slice recipe '{recipe}'"))?;
            let start: usize = start_s
                .parse()
                .with_context(|| format!("invalid slice start in '{recipe}'"))?;
            let len: usize = len_s
                .parse()
                .with_context(|| format!("invalid slice len in '{recipe}'"))?;
            let mut set = BTreeSet::new();
            for line in cleaned.lines() {
                if !line.is_empty() && line.len() >= start + len {
                    set.insert(&line[start..start + len]);
                }
            }
            for item in set {
                out.push_str(item);
                out.push('\n');
            }
        }
        "parse-v3-r1-well-map" => {
            // `bc_data_n208_R1_v3_3.csv`: columns `bci,sequence,uid,well,stype`.
            // Map every oligo-dT (`T`), random-hexamer (`R`), and extra (`X`)
            // barcode to the canonical oligo-dT (`T`) barcode of the same well
            // so oligo-dT and random-hexamer reads from the same cell merge.
            let mut well_to_t = std::collections::BTreeMap::new();
            let mut rows = Vec::new();
            for line in cleaned.lines().skip(1) {
                let cols: Vec<&str> = line.split(',').collect();
                if cols.len() >= 5 && !cols[1].is_empty() && !cols[3].is_empty() {
                    let seq = cols[1];
                    let well = cols[3];
                    let stype = cols[4];
                    if stype == "T" {
                        well_to_t.insert(well, seq);
                    }
                    rows.push((seq, well));
                }
            }
            let mut pairs = BTreeSet::new();
            for (seq, well) in rows {
                let canonical = well_to_t.get(well).ok_or_else(|| {
                    anyhow!("parse-v3-r1-well-map: missing canonical 'T' barcode for well '{well}'")
                })?;
                pairs.insert((seq, *canonical));
            }
            for (src, dst) in pairs {
                out.push_str(src);
                out.push('\t');
                out.push_str(dst);
                out.push('\n');
            }
        }
        "splitseq-r1-well-map" => {
            // `SPLiT-seq_Round1_bc.csv` (Rosenberg et al. 2018): 96 rows in
            // plate order where rows 0..48 are oligo-dT primers and rows 48..96
            // are random-hexamer primers for the same 48 wells. Map each
            // random-hexamer barcode to its paired oligo-dT well barcode.
            let seqs: Vec<&str> = cleaned
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let col = line.split(',').nth(1)?;
                    (!col.is_empty()).then_some(col)
                })
                .collect();
            if seqs.len() != 96 {
                bail!(
                    "splitseq-r1-well-map: expected 96 Round 1 barcodes, found {}",
                    seqs.len()
                );
            }
            let mut pairs = BTreeSet::new();
            for (i, &src) in seqs.iter().enumerate() {
                let dst = seqs[i % 48];
                pairs.insert((src, dst));
            }
            for (src, dst) in pairs {
                out.push_str(src);
                out.push('\t');
                out.push_str(dst);
                out.push('\n');
            }
        }
        other => bail!("unknown whitelist normalization recipe '{other}'"),
    }

    Ok(out.into_bytes())
}

/// Convert a one-barcode-per-line list into a two-column `<bc>\t<bc>` TSV map
/// suitable for `seqproc`'s `map_with_mismatch`.
pub fn format_identity_map(list_bytes: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(list_bytes).context("barcode list is not valid UTF-8")?;
    let mut out = Vec::with_capacity(list_bytes.len() * 2);
    for line in text.lines() {
        let bc = line.trim();
        if !bc.is_empty() {
            out.extend_from_slice(bc.as_bytes());
            out.push(b'\t');
            out.extend_from_slice(bc.as_bytes());
            out.push(b'\n');
        }
    }
    Ok(out)
}

/// Materialized `.geom` script and bound resource paths ready to pass to
/// `piscem map-sc --seqproc-geom ... --seqproc-bind ...`.
#[derive(Debug, Clone)]
pub struct PreparedSeqprocRun {
    pub geom_path: PathBuf,
    pub output_geometry: String,
    pub binds: Vec<(String, PathBuf)>,
}

/// Ensure a `.geom` script is present at `$ALEVIN_FRY_HOME/seqproc/<geom_file>`.
pub fn materialize_geom_file(
    af_home: &Path,
    chem_name: &str,
    cfg: &SeqprocConfig,
    dry_run: bool,
) -> Result<PathBuf> {
    let seqproc_dir = af_home.join("seqproc");
    if !dry_run {
        create_dir_if_absent(&seqproc_dir)?;
    }
    let dest = seqproc_dir.join(&cfg.geom_file);

    // Reuse cached file if present and digest matches (when a digest is pinned).
    if dest.is_file() {
        if let Some(expected) = &cfg.geom_blake3 {
            let bytes = std::fs::read(&dest)
                .with_context(|| format!("failed to read cached geom file {}", dest.display()))?;
            if blake3_hex(&bytes) == *expected {
                return Ok(dest);
            }
            info!(
                "Cached geom file {} for {} differs from expected digest; refreshing.",
                dest.display(),
                chem_name
            );
        } else {
            return Ok(dest);
        }
    }

    // Check bundled scripts first (works offline with zero network calls).
    if let Some(bundled) = bundled_geom_script(&cfg.geom_file) {
        let digest_ok = cfg
            .geom_blake3
            .as_deref()
            .is_none_or(|exp| blake3_hex(bundled.as_bytes()) == exp);
        if digest_ok {
            if dry_run {
                info!(
                    "[dry_run] : Would materialize bundled geom {} for {} to {}",
                    cfg.geom_file,
                    chem_name,
                    dest.display()
                );
            } else {
                write_atomic(&dest, bundled.as_bytes()).with_context(|| {
                    format!("failed to materialize geom file {}", dest.display())
                })?;
            }
            return Ok(dest);
        }
    }

    // Fall back to remote URL if configured.
    if let Some(url) = &cfg.geom_url {
        if dry_run {
            info!(
                "[dry_run] : Would download geom {} for {} from {}",
                cfg.geom_file, chem_name, url
            );
            return Ok(dest);
        }
        download_to_file(url, &dest).with_context(|| {
            format!(
                "failed to download seqproc geom {} for {} from {}",
                cfg.geom_file, chem_name, url
            )
        })?;
        if let Some(expected) = &cfg.geom_blake3 {
            let bytes = std::fs::read(&dest)?;
            let observed = blake3_hex(&bytes);
            if observed != *expected {
                warn!(
                    "Downloaded geom {} for {} has blake3 {}, expected {}",
                    cfg.geom_file, chem_name, observed, expected
                );
            }
        }
        return Ok(dest);
    }

    bail!(
        "Could not locate seqproc geometry file '{}' for chemistry '{}' (not cached at {}, not bundled, and no geom_url provided).",
        cfg.geom_file,
        chem_name,
        dest.display()
    );
}

/// Cache key filename under `$ALEVIN_FRY_HOME/plist/` for a `SeqprocResource`.
pub fn resource_cache_filename(chem_name: &str, bind_name: &str, res: &SeqprocResource) -> String {
    if let Some(name) = &res.plist_name {
        return name.clone();
    }
    if let Some(sha) = &res.sha256 {
        let suffix = if res.identity_map {
            "_idmap.tsv"
        } else {
            ".txt"
        };
        return format!("seqproc_{sha}{suffix}");
    }
    let suffix = if res.identity_map {
        "_idmap.tsv"
    } else {
        ".txt"
    };
    format!("seqproc_{chem_name}_{bind_name}{suffix}")
}

/// Materialize a single named `seqproc` resource file into `$ALEVIN_FRY_HOME/plist/`.
pub fn materialize_seqproc_resource(
    af_home: &Path,
    chem_name: &str,
    bind_name: &str,
    res: &SeqprocResource,
    dry_run: bool,
) -> Result<PathBuf> {
    let plist_dir = af_home.join("plist");
    if !dry_run {
        create_dir_if_absent(&plist_dir)?;
    }
    let cache_name = resource_cache_filename(chem_name, bind_name, res);
    let dest = plist_dir.join(&cache_name);
    if dest.is_file() {
        return Ok(dest);
    }

    // Reuse an already-fetched TusslChemistry whitelist file if available locally
    // (avoids re-downloading the exact same vendor list).
    if let Some(tchem_file) = &res.tchem_file {
        let tchem_path = af_home.join("tchem_whitelists").join(tchem_file);
        if tchem_path.is_file() {
            let list_bytes = std::fs::read(&tchem_path).with_context(|| {
                format!("failed to read local whitelist {}", tchem_path.display())
            })?;
            let sha_ok = res
                .sha256
                .as_deref()
                .is_none_or(|exp| sha256_hex(&list_bytes) == exp);
            if sha_ok {
                if dry_run {
                    info!(
                        "[dry_run] : Would build seqproc resource {} for {} from cached {}",
                        bind_name,
                        chem_name,
                        tchem_path.display()
                    );
                    return Ok(dest);
                }
                let final_bytes = if res.identity_map {
                    format_identity_map(&list_bytes)?
                } else {
                    list_bytes
                };
                write_atomic(&dest, &final_bytes).with_context(|| {
                    format!("failed to write seqproc resource {}", dest.display())
                })?;
                return Ok(dest);
            }
        }
    }

    let Some(url) = &res.remote_url else {
        bail!(
            "Seqproc resource '{}' for chemistry '{}' is missing at {} and has no remote_url.",
            bind_name,
            chem_name,
            dest.display()
        );
    };

    if dry_run {
        info!(
            "[dry_run] : Would download seqproc resource '{}' for {} from {} to {}",
            bind_name,
            chem_name,
            url,
            dest.display()
        );
        return Ok(dest);
    }

    let tmp_dir = tempfile::tempdir_in(&plist_dir)
        .context("failed to create temporary directory in plist cache")?;
    let raw_path = tmp_dir.path().join("download.raw");
    download_to_file(url, &raw_path).with_context(|| {
        format!(
            "failed to download seqproc resource '{}' for {} from {}",
            bind_name, chem_name, url
        )
    })?;
    let raw_bytes = std::fs::read(&raw_path)?;

    let extracted = if let Some(recipe) = &res.recipe {
        normalize_vendor_whitelist(&raw_bytes, recipe).with_context(|| {
            format!(
                "failed to normalize seqproc resource '{}' for {} with recipe '{}'",
                bind_name, chem_name, recipe
            )
        })?
    } else {
        raw_bytes
    };

    if let Some(expected_sha) = &res.sha256 {
        let observed = sha256_hex(&extracted);
        if observed != *expected_sha {
            bail!(
                "SHA-256 mismatch for seqproc resource '{}' of chemistry '{}' (from {}): expected {}, got {}",
                bind_name,
                chem_name,
                url,
                expected_sha,
                observed
            );
        }
    }

    let final_bytes = if res.identity_map {
        format_identity_map(&extracted)?
    } else {
        extracted
    };

    write_atomic(&dest, &final_bytes).with_context(|| {
        format!(
            "failed to cache seqproc resource '{}' at {}",
            bind_name,
            dest.display()
        )
    })?;
    info!(
        "Cached seqproc resource '{}' for {} at {}",
        bind_name,
        chem_name,
        dest.display()
    );
    Ok(dest)
}

/// Materialize the `.geom` script and all bound resources for a `seqproc`
/// chemistry before invoking `piscem map-sc`.
pub fn prepare_seqproc_run(
    af_home: &Path,
    chem_name: &str,
    cfg: &SeqprocConfig,
) -> Result<PreparedSeqprocRun> {
    let geom_path = materialize_geom_file(af_home, chem_name, cfg, false)?;
    let mut binds = Vec::with_capacity(cfg.resources.len());
    for (bind_name, res) in &cfg.resources {
        let path = materialize_seqproc_resource(af_home, chem_name, bind_name, res, false)?;
        binds.push((bind_name.clone(), path));
    }
    Ok(PreparedSeqprocRun {
        geom_path,
        output_geometry: cfg.output_geometry.clone(),
        binds,
    })
}

/// Fetch/materialize all `.geom` and resource files for a chemistry during
/// `simpleaf chemistry fetch`.
pub fn fetch_seqproc_assets(
    af_home: &Path,
    chem_name: &str,
    cfg: &SeqprocConfig,
    dry_run: bool,
) -> Result<()> {
    materialize_geom_file(af_home, chem_name, cfg, dry_run)?;
    for (bind_name, res) in &cfg.resources {
        materialize_seqproc_resource(af_home, chem_name, bind_name, res, dry_run)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipes_match_tussl_chemistry_conventions() {
        // lines with CRLF + empty lines
        assert_eq!(
            normalize_vendor_whitelist(b"AAAA\r\n\r\nCCCC\n", "lines").unwrap(),
            b"AAAA\nCCCC\n"
        );

        // csv-column-2 skips header, sorts and deduplicates
        let csv = b"well,sequence,extra\nA1,GGGG,1\nA2,AAAA,2\nA3,GGGG,3\n";
        assert_eq!(
            normalize_vendor_whitelist(csv, "csv-column-2").unwrap(),
            b"AAAA\nGGGG\n"
        );

        // tsv-column-2 has no header, sorts and deduplicates
        let tsv = b"w1\tTTTT\nw2\tCCCC\nw3\tTTTT\n";
        assert_eq!(
            normalize_vendor_whitelist(tsv, "tsv-column-2").unwrap(),
            b"CCCC\nTTTT\n"
        );

        // quoted extracts all double-quoted ACGT strings
        let json = br#"{"a": ["GGTT", "AACC", "NOTACGT", "GGTT"]}"#;
        assert_eq!(
            normalize_vendor_whitelist(json, "quoted").unwrap(),
            b"AACC\nGGTT\n"
        );

        // quoted:NAME extracts only inside that block
        let py = b"OTHER = [\"TTTT\"]\nB384_cell_key1 = [\n  \"CCCC\",\n  \"AAAA\"\n]\nB384_cell_key2 = [\"GGGG\"]\n";
        assert_eq!(
            normalize_vendor_whitelist(py, "quoted:B384_cell_key1").unwrap(),
            b"AAAA\nCCCC\n"
        );

        // slice:start:len extracts distinct substrings
        let sliced = b"NNNNNNNCCCCCCCCCC\nNNNNNNNAAAAAAAAAA\nMMMMMMMCCCCCCCCCC\n";
        assert_eq!(
            normalize_vendor_whitelist(sliced, "slice:7:10").unwrap(),
            b"AAAAAAAAAA\nCCCCCCCCCC\n"
        );

        // parse-v3-r1-well-map maps R and X barcodes onto canonical T well barcode
        let parse_csv = concat!(
            "bci,sequence,uid,well,stype\n",
            "1,CATTCCTA,u1,A1,T\n",
            "2,CTTCATCA,u2,A2,T\n",
            "97,CATCATCC,u3,A1,R\n",
            "98,CTGCTTTG,u4,A2,R\n",
            "195,TCATTCGC,u5,A1,X\n",
        );
        assert_eq!(
            normalize_vendor_whitelist(parse_csv.as_bytes(), "parse-v3-r1-well-map").unwrap(),
            b"CATCATCC\tCATTCCTA\nCATTCCTA\tCATTCCTA\nCTGCTTTG\tCTTCATCA\nCTTCATCA\tCTTCATCA\nTCATTCGC\tCATTCCTA\n"
        );

        // splitseq-r1-well-map maps rows 48..96 (hexamer) onto rows 0..48 (oligo-dT)
        let mut split_csv = String::from("Name,Sequence,RC\n");
        for i in 0..96 {
            let seq = format!("B{:07}", i);
            split_csv.push_str(&format!("Round1_{:02},{seq},{seq}\n", i + 1));
        }
        let split_map = String::from_utf8(
            normalize_vendor_whitelist(split_csv.as_bytes(), "splitseq-r1-well-map").unwrap(),
        )
        .unwrap();
        let split_lines: Vec<&str> = split_map.lines().collect();
        assert_eq!(split_lines.len(), 96);
        assert!(split_lines.contains(&"B0000000\tB0000000"));
        assert!(split_lines.contains(&"B0000048\tB0000000"));
        assert!(split_lines.contains(&"B0000095\tB0000047"));
    }

    #[test]
    fn identity_map_formats_two_columns() {
        assert_eq!(
            format_identity_map(b"AAAA\nCCCC\n").unwrap(),
            b"AAAA\tAAAA\nCCCC\tCCCC\n"
        );
    }

    #[test]
    fn all_bundled_geom_files_present_and_non_empty() {
        assert_eq!(BUNDLED_GEOM_FILES.len(), 14);
        for (name, content) in BUNDLED_GEOM_FILES {
            assert!(name.ends_with(".geom"));
            assert!(
                content.contains("efgdl = 2"),
                "{name} should declare efgdl = 2"
            );
            assert_eq!(bundled_geom_script(name), Some(*content));
        }
    }
}
