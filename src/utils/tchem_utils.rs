//! Chemistry auto-detection via the `tussl-chemistry` crate.
//!
//! Manages `$ALEVIN_FRY_HOME/tchem_whitelists/` (symlinking already-cached 10x
//! permit lists from `$ALEVIN_FRY_HOME/plist/` to avoid re-downloading ~329 MB,
//! fetching the small vendor lists on demand, and packing them once so later
//! loads take milliseconds) and maps every `tussl-chemistry` layout verdict to
//! a `simpleaf` chemistry name and execution route (`direct` vs `seqproc`).

use crate::core::io::write_atomic;
use crate::utils::af_utils::create_dir_if_absent;
use crate::utils::prog_utils::download_to_file;
use crate::utils::seqproc_utils::{normalize_vendor_whitelist, sha256_hex};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::Path;
use tracing::{info, warn};
use tussl_chemistry::{
    Confidence, LibraryType, ReadKind, Reads, Strand, Verdict, Whitelists, detect,
};

/// Metadata for a single `tussl-chemistry` whitelist file (mirrors
/// `TusslChemistry/data/lists.tsv`).
pub struct TchemListEntry {
    pub file: &'static str,
    pub sha256: &'static str,
    pub recipe: &'static str,
    pub source: &'static str,
    pub fallback: Option<&'static str>,
    /// Optional matching blake3 filename in `$ALEVIN_FRY_HOME/plist/` that holds
    /// the exact same uncompressed barcode list.
    pub simpleaf_plist_name: Option<&'static str>,
    /// Whether `tussl-chemistry` marks this list optional (skipped if absent).
    pub optional: bool,
}

/// All 24 whitelist files recognized by `tussl-chemistry 0.1.0`.
pub const TCHEM_LISTS: &[TchemListEntry] = &[
    TchemListEntry {
        file: "10x_v2_permit.txt",
        sha256: "b0dda4b114d8fc7ea8def94fb472e6205c1831a72e3ac245ed13cc332d9f20d1",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/10X-Genomics/737K-august-2016.txt.gz",
        fallback: Some("https://umd.box.com/shared/static/jbs2wszgbj7k4ic2hass9ts6nhqkwq1p"),
        simpleaf_plist_name: Some(
            "dda0309f511ded5d801081a55c66b9a44cab4edbf0e07a9223f539e248d8e090",
        ),
        optional: false,
    },
    TchemListEntry {
        file: "10x_v3_permit.txt",
        sha256: "843a6f7038db8cb3c06f3dc21cc69d04139ffa10689780518d7a9e42dc2e819b",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/10X-Genomics/3M-february-2018.txt.gz",
        fallback: Some("https://umd.box.com/shared/static/vc9zd4qyjj581gvtolw5kj638wmg4f3s"),
        simpleaf_plist_name: Some(
            "2c9dfb98babe5a57ae763778adb9ebb7bfa531e105823bc26163892089333f8c",
        ),
        optional: false,
    },
    TchemListEntry {
        file: "10x_v4_3p_permit.txt",
        sha256: "62df04844ed0d1281b302f862ec0d005d3298fc169f507f68dd6e8d4cb5ccccd",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/10X-Genomics/3M-3pgex-may-2023.txt.gz",
        fallback: Some("https://umd.box.com/shared/static/4a2q2lxngogaq4vkniptpu2gts5a38fb.txt"),
        simpleaf_plist_name: Some(
            "0bfa4a0bea1d636e7ec1908aabb94307c53778185c12fc164da32dd085848131",
        ),
        optional: false,
    },
    TchemListEntry {
        file: "10x_v3_5p_permit.txt",
        sha256: "b402db8acbcd3a076bf50991538d6c08464ddb137e0b81916a9fa92cf222dd0d",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/10X-Genomics/3M-5pgex-jan-2023.txt.gz",
        fallback: Some("https://umd.box.com/shared/static/cbpv1c4zi6ty81nvcgy3pyta2oj7vea1.txt"),
        simpleaf_plist_name: Some(
            "0acedbe7ef38360c3731dbda78043b7bacbd75a0bb4e7e749e4fefa70e76a537",
        ),
        optional: false,
    },
    TchemListEntry {
        file: "bd_cls1.txt",
        sha256: "71bc753f8bcbbe7e46e26a55f93df8da23efb7ccd6a6c7033e26d082e28fe0bc",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/BD/BD_CLS1.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "bd_cls2.txt",
        sha256: "e97b234f42aded8a435c629823971c8cd3e29147132bc70dd5d316654075cef5",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/BD/BD_CLS2.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "bd_cls3.txt",
        sha256: "2a27c1093694a5d58cedec670e4f1c4ef97da6a54793913187c8eb2cc072386b",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/BD/BD_CLS3.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "splitseq_round1.txt",
        sha256: "8c100ab73ceb375eeeca5994cf811899a6c058bf653388f291500f0464ef5096",
        recipe: "csv-column-2",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/SPLiT-seq/SPLiT-seq_Round1_bc.csv",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "splitseq_round2.txt",
        sha256: "8c100ab73ceb375eeeca5994cf811899a6c058bf653388f291500f0464ef5096",
        recipe: "csv-column-2",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/SPLiT-seq/SPLiT-seq_Round2_bc.csv",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "splitseq_round3.txt",
        sha256: "8c100ab73ceb375eeeca5994cf811899a6c058bf653388f291500f0464ef5096",
        recipe: "csv-column-2",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/SPLiT-seq/SPLiT-seq_Round3_bc.csv",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "singleron_v1_bc.txt",
        sha256: "346ecc6bf50e72c91e0ec115ca22918abbfa8d3dae7be0dab9e602a1564de199",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/singleron-RD/CeleScope/851c7b891a747a31d4271f51571b09d02a64f633/celescope/data/chemistry/GEXSCOPE-V1/bc.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "singleron_bc1.txt",
        sha256: "d8c09192245ea1e80cddc46cc2235cd9e4b1a936a4db6ab384d097ecc8307d19",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/singleron-RD/CeleScope/851c7b891a747a31d4271f51571b09d02a64f633/celescope/data/chemistry/GEXSCOPE-V2/bc1.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "singleron_bc2.txt",
        sha256: "0529f87f57cc0b9623be4a497fbb97322214b4a44a572942306d42a23f8967f2",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/singleron-RD/CeleScope/851c7b891a747a31d4271f51571b09d02a64f633/celescope/data/chemistry/GEXSCOPE-V2/bc2.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "singleron_bc3.txt",
        sha256: "fb643607c4897464bdf5ea4c181ac5cd1f57c4eee16272477ae1e8a916a4adb2",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/singleron-RD/CeleScope/851c7b891a747a31d4271f51571b09d02a64f633/celescope/data/chemistry/GEXSCOPE-V2/bc3.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "10x_arc_v1_gex_permit.txt",
        sha256: "23ea010e4854aa5097f213719a86479e47ff3b33b6541478cbe0c84c6e3818b5",
        recipe: "lines",
        source: "https://raw.githubusercontent.com/Teichlab/scg_lib_structs/3b61a870094889ece95a4daee3314b5186e849a5/data/10X-Genomics/gex_737K-arc-v1.txt.gz",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "10x_flex_v1_permit.txt",
        sha256: "74c2c9d186f4ffb3ea86fcb35d0f7a0de91bc0aee3b88e35d84bad89bbf7f25f",
        recipe: "lines",
        source: "",
        fallback: None,
        simpleaf_plist_name: Some(
            "9fe0cbace5ad3cf83679a7b082b99df879d3d4c069d68da313b6650dd18fc803",
        ),
        optional: true,
    },
    TchemListEntry {
        file: "parse_v3_rounds23.txt",
        sha256: "42422e1c25b76ec7f934f7e6959f136cf5032689632aa3848b09911ad0fdd81f",
        recipe: "csv-column-2",
        source: "https://raw.githubusercontent.com/mortazavilab/parse_pipeline/b156bbd63fb21acfb8e1c65c51f14e0ab49a6b78/barcodes/bc_data_R3_v3.csv",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "parse_v3_round1.txt",
        sha256: "b1e3e31671b6326c7240a6b4a45c03e5f7745d7438db6aeab079781c21a46cf0",
        recipe: "csv-column-2",
        source: "https://raw.githubusercontent.com/mortazavilab/parse_pipeline/b156bbd63fb21acfb8e1c65c51f14e0ab49a6b78/barcodes/bc_data_n208_R1_v3_3.csv",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "mgi_c_series_bc.txt",
        sha256: "9b67b81a65056a8b1c6cecccd8d388cf214bf87942df59466530b0b82aa30315",
        recipe: "quoted",
        source: "https://raw.githubusercontent.com/MGI-tech-bioinformatics/DNBelab_C_Series_scRNA-analysis-software/2b5c226c189ae24c1dc3ebab242e8cdd65a112f9/config/DNBelabC4_scRNA_readStructure.json",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "bd_v2_cls1.txt",
        sha256: "d23b8d87221530ba282a888345e3044cc0f33907a44e22f274f3802fbc2a60b3",
        recipe: "quoted:B384_cell_key1",
        source: "https://bd-rhapsody-public.s3.amazonaws.com/CellLabel/rhapsody_cell_label.py.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "bd_v2_cls2.txt",
        sha256: "9569286961eefeb0227affe598f4f054963978e5462b9296b79237ebd231fc29",
        recipe: "quoted:B384_cell_key2",
        source: "https://bd-rhapsody-public.s3.amazonaws.com/CellLabel/rhapsody_cell_label.py.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "bd_v2_cls3.txt",
        sha256: "d33fdcdeb4f4b404d20eb979ce294dfc615d72a00ef5b6d8ffa48643a4b0d8a1",
        recipe: "quoted:B384_cell_key3",
        source: "https://bd-rhapsody-public.s3.amazonaws.com/CellLabel/rhapsody_cell_label.py.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "scale_quantum_rt.txt",
        sha256: "3eb70409468fdb8f80d8bb3d107d55bae36bc59fec9a63af165ef795c8913106",
        recipe: "tsv-column-2",
        source: "https://raw.githubusercontent.com/ScaleBio/ScaleRna/32fac729093130ab70c47a987c10daf55063b99b/references/quantum_rt.txt",
        fallback: None,
        simpleaf_plist_name: None,
        optional: false,
    },
    TchemListEntry {
        file: "seekgene_p3cb_part2.txt",
        sha256: "93e422e68c1f5eaa1f6b4ede79ba5a1e55769c4d6e43d3581bd462e25e63f0db",
        recipe: "slice:7:10",
        source: "https://raw.githubusercontent.com/seekgenebio/seeksoultools/a9a508ea75e9dc41d7821f47f7475ffbfc0ab74a/src/seeksoultools/utils/barcode/P3CBGB/P3CB.barcode.txt.gz",
        fallback: Some(
            "https://raw.githubusercontent.com/seekgene/SeekArcTools/a49e76b0f443b1fd9568381ee56806d19873f51f/src/seekarctools/utils/barcode/P3CBGB/P3CB.barcode.txt.gz",
        ),
        simpleaf_plist_name: None,
        optional: false,
    },
];

/// How a `tussl-chemistry` detected layout maps onto `simpleaf quant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedRoute {
    /// Routed directly into `simpleaf quant` (either direct `piscem` fast path
    /// or `piscem --seqproc-geom`).
    Supported {
        simpleaf_name: &'static str,
        uses_seqproc: bool,
    },
    /// Detected cleanly, but not supported by standard 2-lane `simpleaf quant`.
    Unsupported { guidance: &'static str },
}

/// Map a `tussl-chemistry` layout name to its `simpleaf` chemistry name and route.
pub fn map_tchem_layout(layout_name: &str) -> DetectedRoute {
    match layout_name {
        // Direct 10x / single-list chemistries (zero-overhead direct piscem path)
        "10x 3' v2" => DetectedRoute::Supported {
            simpleaf_name: "10xv2",
            uses_seqproc: false,
        },
        "10x 5' v1/v2" => DetectedRoute::Supported {
            simpleaf_name: "10xv2-5p",
            uses_seqproc: false,
        },
        "10x 3' v3/v3.1" => DetectedRoute::Supported {
            simpleaf_name: "10xv3",
            uses_seqproc: false,
        },
        "10x 3' v4 (GEM-X)" => DetectedRoute::Supported {
            simpleaf_name: "10xv4-3p",
            uses_seqproc: false,
        },
        "10x 5' v3 (GEM-X)" => DetectedRoute::Supported {
            simpleaf_name: "10xv3-5p",
            uses_seqproc: false,
        },
        "10x Multiome GEX" => DetectedRoute::Supported {
            simpleaf_name: "10x-multiome-gex",
            uses_seqproc: false,
        },
        "Drop-seq" => DetectedRoute::Supported {
            simpleaf_name: "dropseq",
            uses_seqproc: false,
        },
        "SeekGene SeekOne DD 3'" => DetectedRoute::Supported {
            simpleaf_name: "seekgene-dd-3p",
            uses_seqproc: false,
        },
        "SeekGene SeekOne DD 5'" => DetectedRoute::Supported {
            simpleaf_name: "seekgene-dd-5p",
            uses_seqproc: false,
        },

        // Complex chemistries routed through in-memory `piscem map-sc --seqproc-geom`
        "SPLiT-seq (Rosenberg 2018)" => DetectedRoute::Supported {
            simpleaf_name: "splitseq",
            uses_seqproc: true,
        },
        "Parse Evercode WT v3" => DetectedRoute::Supported {
            simpleaf_name: "parse-wt-v3",
            uses_seqproc: true,
        },
        "BD Rhapsody (original V1 beads)" => DetectedRoute::Supported {
            simpleaf_name: "bd-rhapsody-v1",
            uses_seqproc: true,
        },
        "BD Rhapsody (Enhanced Beads)" => DetectedRoute::Supported {
            simpleaf_name: "bd-rhapsody-enhanced",
            uses_seqproc: true,
        },
        "BD Rhapsody (Enhanced V2/V3 beads)" => DetectedRoute::Supported {
            simpleaf_name: "bd-rhapsody-v2",
            uses_seqproc: true,
        },
        "Singleron GEXSCOPE V1" => DetectedRoute::Supported {
            simpleaf_name: "singleron-v1",
            uses_seqproc: true,
        },
        "Singleron GEXSCOPE V2" => DetectedRoute::Supported {
            simpleaf_name: "singleron-v2",
            uses_seqproc: true,
        },
        "Singleron GEXSCOPE V3" => DetectedRoute::Supported {
            simpleaf_name: "singleron-v3",
            uses_seqproc: true,
        },
        "inDrops" => DetectedRoute::Supported {
            simpleaf_name: "indrops-v2",
            uses_seqproc: true,
        },
        "ScaleBio RNA" => DetectedRoute::Supported {
            simpleaf_name: "scalebio-rna",
            uses_seqproc: true,
        },
        "Illumina Single Cell 3' / PIPseq v3-v4" => DetectedRoute::Supported {
            simpleaf_name: "pipseq-v3-v4",
            uses_seqproc: true,
        },

        // Special / unsupported layouts with explicit guidance
        "Parse Evercode WT" => DetectedRoute::Unsupported {
            guidance: "Detected Parse Evercode WT (v1/v2). Its Round 1 oligo-dT and random-hexamer well-pairing table is not public, so `simpleaf quant -c auto` cannot merge paired primers from the same cell (processing without that map would split each cell into two barcodes). Use Parse's `split-pipe` or register a custom seqproc `.geom` with your Round 1 well-mapping table.",
        },
        "MGI DNBelab C4 / C-series HT" => DetectedRoute::Unsupported {
            guidance: "Detected MGI DNBelab C4 / C-series HT. True cell-level quantification requires merging multiple beads per droplet using the companion oligo library (e.g. via `dnbc4tools`). If you intentionally want unmerged bead-level quantification, pass `-c mgi-c4` explicitly.",
        },
        "10x Flex v1" => DetectedRoute::Unsupported {
            guidance: "Detected 10x Flex v1 (probe-based Fixed RNA Profiling). Use `simpleaf multiplex-quant --chemistry 10x-flexv1-gex-3p` with the Flex probe set index instead of `simpleaf quant`.",
        },
        "Illumina Single Cell 3' RNA Prep / PIPseq V" => DetectedRoute::Unsupported {
            guidance: "Detected Illumina Single Cell 3' RNA Prep / PIPseq V, which replaces the UMI with a 3-base binning index and counts molecules by R2 start bin. Standard UMI-based `simpleaf quant` does not support PIPseq V.",
        },
        "ScaleBio QuantumScale RNA" => DetectedRoute::Unsupported {
            guidance: "Detected ScaleBio QuantumScale RNA, whose cell barcodes span R2 plus I1 and I2 index reads. Standard two-lane `simpleaf quant` does not ingest I1/I2 index reads.",
        },
        _ => DetectedRoute::Unsupported {
            guidance: "Detected a chemistry layout that does not yet have a registered `simpleaf` mapping. Specify `-c <geometry>` explicitly or register it with `simpleaf chemistry add`.",
        },
    }
}

/// Ensure all required `tussl-chemistry` whitelists are available and packed.
///
/// When `explicit_dir` is `Some`, loads from that directory without downloading
/// or modifying files. Otherwise manages `$ALEVIN_FRY_HOME/tchem_whitelists/`,
/// symlinking any already-cached 10x permit lists from `$ALEVIN_FRY_HOME/plist/`
/// to avoid redundant downloads, fetching missing vendor lists with SHA-256
/// verification, and packing them once so subsequent loads take milliseconds.
pub fn load_or_prepare_whitelists(
    af_home: &Path,
    explicit_dir: Option<&Path>,
) -> Result<Whitelists> {
    if let Some(dir) = explicit_dir {
        return Whitelists::load(dir).map_err(|e| {
            anyhow::anyhow!(
                "failed to load tussl-chemistry whitelists from {}: {e}",
                dir.display()
            )
        });
    }

    let wl_dir = af_home.join("tchem_whitelists");
    create_dir_if_absent(&wl_dir)?;

    // Fast path: if all required lists are already present and packed, load immediately.
    let all_packed = TCHEM_LISTS.iter().all(|entry| {
        if entry.optional {
            return true;
        }
        let txt = wl_dir.join(entry.file);
        txt.exists() && tussl_chemistry::packed_path(&txt).exists()
    });
    if all_packed {
        match Whitelists::load(&wl_dir) {
            Ok(wls) => return Ok(wls),
            Err(e) => {
                warn!(
                    "Cached tussl-chemistry whitelists in {} failed to load ({e}); refreshing.",
                    wl_dir.display()
                );
            }
        }
    }

    let plist_dir = af_home.join("plist");
    let mut fetched_any = false;

    for entry in TCHEM_LISTS {
        let dest = wl_dir.join(entry.file);
        if dest.exists() {
            continue;
        }

        // Reuse already-cached simpleaf permit list if present and matching sha256.
        if let Some(pl_name) = entry.simpleaf_plist_name {
            let cached = plist_dir.join(pl_name);
            if cached.is_file() {
                if let Ok(bytes) = std::fs::read(&cached)
                    && sha256_hex(&bytes) == entry.sha256
                {
                    link_or_copy(&cached, &dest).with_context(|| {
                        format!(
                            "failed to link cached permit list {} to {}",
                            cached.display(),
                            dest.display()
                        )
                    })?;
                    info!(
                        "Reused cached permit list {} for chemistry detection ({})",
                        pl_name, entry.file
                    );
                    fetched_any = true;
                    continue;
                }
            }
        }

        if entry.optional || entry.source.is_empty() {
            continue;
        }

        // Download from primary source, falling back if configured.
        let mut urls = vec![entry.source];
        if let Some(fb) = entry.fallback {
            urls.push(fb);
        }
        let tmp_dir = tempfile::tempdir_in(&wl_dir)
            .context("failed to create temporary directory in tchem_whitelists")?;
        let raw_path = tmp_dir.path().join("raw.download");
        let mut last_err = None;
        let mut ok = false;
        for url in urls {
            match download_to_file(url, &raw_path).and_then(|()| {
                let raw = std::fs::read(&raw_path)?;
                let norm = normalize_vendor_whitelist(&raw, entry.recipe)?;
                let got = sha256_hex(&norm);
                if got != entry.sha256 {
                    bail!(
                        "sha256 mismatch for {} from {}: expected {}, got {}",
                        entry.file,
                        url,
                        entry.sha256,
                        got
                    );
                }
                write_atomic(&dest, &norm)?;
                Ok(())
            }) {
                Ok(()) => {
                    info!("Fetched detection whitelist {} from {}", entry.file, url);
                    fetched_any = true;
                    ok = true;
                    break;
                }
                Err(e) => {
                    warn!("Failed to fetch {} from {}: {e}", entry.file, url);
                    last_err = Some(e);
                }
            }
        }
        if !ok {
            return Err(last_err
                .unwrap_or_else(|| anyhow::anyhow!("could not fetch whitelist {}", entry.file)));
        }
    }

    if fetched_any || !all_packed {
        info!(
            "Packing chemistry detection whitelists in {} (one-time setup)...",
            wl_dir.display()
        );
        Whitelists::pack(&wl_dir).map_err(|e| {
            anyhow::anyhow!(
                "failed to pack tussl-chemistry whitelists in {}: {e}",
                wl_dir.display()
            )
        })
    } else {
        Whitelists::load(&wl_dir).map_err(|e| {
            anyhow::anyhow!(
                "failed to load tussl-chemistry whitelists in {}: {e}",
                wl_dir.display()
            )
        })
    }
}

fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dst).is_ok() {
            return Ok(());
        }
    }
    std::fs::copy(src, dst).map(|_| ())
}

/// Structured provenance of a `simpleaf` auto-detection call, suitable for
/// printing as JSON (`simpleaf chemistry detect --json`) and recording in
/// `simpleaf_quant_log.json`.
#[derive(Debug, Clone, Serialize)]
pub struct AutoDetectSummary {
    pub verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_layout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simpleaf_chemistry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    pub swapped: bool,
    pub read_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdna_strand: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    pub sample_reads: usize,
}

/// Full outcome of running `tussl-chemistry` on a read pair (or single read).
pub struct DetectionOutcome {
    pub report: tussl_chemistry::Report,
    pub summary: AutoDetectSummary,
    pub route: Option<DetectedRoute>,
    pub confidence: Option<Confidence>,
}

/// Run `tussl-chemistry` detection on `r1` (and optional `r2`).
pub fn detect_from_fastqs(
    af_home: &Path,
    whitelist_dir: Option<&Path>,
    r1: &Path,
    r2: Option<&Path>,
    sample_reads: usize,
) -> Result<DetectionOutcome> {
    let sample_reads = sample_reads.clamp(1, tussl_chemistry::SAMPLE_READS_MAX);
    let whitelists = load_or_prepare_whitelists(af_home, whitelist_dir)?;

    let reads1 = Reads::from_file(r1, sample_reads)
        .map_err(|e| anyhow::anyhow!("failed to sample reads from {}: {e}", r1.display()))?;
    let reads2 = match r2 {
        Some(p) => Some(
            Reads::from_file(p, sample_reads)
                .map_err(|e| anyhow::anyhow!("failed to sample reads from {}: {e}", p.display()))?,
        ),
        None => None,
    };

    let report = detect(&reads1, reads2.as_ref(), &whitelists)
        .map_err(|e| anyhow::anyhow!("chemistry detection failed: {e}"))?;

    let swapped = report.swapped();
    let read_kind = match report.read_kind() {
        ReadKind::Short => "short".to_string(),
        ReadKind::Long => "long".to_string(),
        _ => "unknown".to_string(),
    };
    let cdna_strand = report.cdna_strand().map(|s| match s {
        Strand::Forward => "forward".to_string(),
        Strand::Reverse => "reverse".to_string(),
        _ => "unknown".to_string(),
    });
    let library_type = report.library().map(|l| format!("{l:?}"));

    let (summary, route, confidence) = match report.verdict() {
        Verdict::Match { layout, confidence } => {
            let route = map_tchem_layout(layout.name);
            let conf_str = format!("{confidence:?}");
            let (simpleaf_chemistry, route_str, guidance) = match &route {
                DetectedRoute::Supported {
                    simpleaf_name,
                    uses_seqproc,
                } => (
                    Some((*simpleaf_name).to_string()),
                    Some(if *uses_seqproc { "seqproc" } else { "direct" }.to_string()),
                    None,
                ),
                DetectedRoute::Unsupported { guidance } => (
                    None,
                    Some("unsupported".to_string()),
                    Some((*guidance).to_string()),
                ),
            };
            let note = if layout.note.is_empty() {
                None
            } else {
                Some(layout.note.to_string())
            };
            (
                AutoDetectSummary {
                    verdict: "match".to_string(),
                    detected_layout: Some(layout.name.to_string()),
                    confidence: Some(conf_str),
                    simpleaf_chemistry,
                    route: route_str,
                    swapped,
                    read_kind,
                    cdna_strand,
                    library_type,
                    note,
                    guidance,
                    candidates: Vec::new(),
                    sample_reads,
                },
                Some(route),
                Some(confidence),
            )
        }
        Verdict::Ambiguous { candidates, reason } => (
            AutoDetectSummary {
                verdict: "ambiguous".to_string(),
                detected_layout: None,
                confidence: None,
                simpleaf_chemistry: None,
                route: None,
                swapped,
                read_kind,
                cdna_strand,
                library_type,
                note: None,
                guidance: Some(reason),
                candidates: candidates.into_iter().map(str::to_string).collect(),
                sample_reads,
            },
            None,
            None,
        ),
        Verdict::NoMatch { hint } => (
            AutoDetectSummary {
                verdict: "no_match".to_string(),
                detected_layout: None,
                confidence: None,
                simpleaf_chemistry: None,
                route: None,
                swapped,
                read_kind,
                cdna_strand,
                library_type,
                note: None,
                guidance: hint,
                candidates: Vec::new(),
                sample_reads,
            },
            None,
            None,
        ),
        _ => (
            AutoDetectSummary {
                verdict: "unknown".to_string(),
                detected_layout: None,
                confidence: None,
                simpleaf_chemistry: None,
                route: None,
                swapped,
                read_kind,
                cdna_strand,
                library_type,
                note: None,
                guidance: None,
                candidates: Vec::new(),
                sample_reads,
            },
            None,
            None,
        ),
    };

    Ok(DetectionOutcome {
        report,
        summary,
        route,
        confidence,
    })
}

/// Resolution result for `simpleaf quant --chemistry auto`.
pub struct AutoQuantResolution {
    pub simpleaf_chemistry: String,
    pub swapped: bool,
    pub summary: AutoDetectSummary,
}

/// Run chemistry auto-detection for `simpleaf quant -c auto` and enforce
/// confidence/support gating.
pub fn resolve_auto_for_quant(
    af_home: &Path,
    whitelist_dir: Option<&Path>,
    r1: &Path,
    r2: &Path,
    sample_reads: usize,
    allow_medium: bool,
) -> Result<AutoQuantResolution> {
    let outcome = detect_from_fastqs(af_home, whitelist_dir, r1, Some(r2), sample_reads)?;

    if matches!(outcome.report.read_kind(), ReadKind::Long) {
        bail!(
            "Auto-detection classified these inputs as long reads (layout: {:?}). \
             `simpleaf quant` currently supports short-read paired-end libraries only.",
            outcome.summary.detected_layout
        );
    }

    if let Some(lib_type) = outcome.report.library() {
        match lib_type {
            LibraryType::GeneExpression => {}
            LibraryType::Vdj => {
                bail!(
                    "Auto-detection classified these reads as an immune receptor (V(D)J: TCR/BCR) \
                     library (layout: {:?}) rather than whole-transcriptome gene expression. \
                     `simpleaf quant` does not perform V(D)J receptor assembly.",
                    outcome.summary.detected_layout
                );
            }
            LibraryType::CrisprGuide | LibraryType::FeatureTag => {
                bail!(
                    "Auto-detection classified these reads as {} (layout: {:?}) rather than \
                     whole-transcriptome gene expression. If you are intentionally quantifying \
                     against a feature-barcoding / CRISPR index, pass `-c <chemistry>` explicitly \
                     instead of `-c auto`.",
                    lib_type.label(),
                    outcome.summary.detected_layout
                );
            }
            other => {
                bail!(
                    "Auto-detection classified these reads as non-gene-expression library type \
                     `{other:?}` (layout: {:?}). Pass `-c <chemistry>` explicitly if you intend to \
                     quantify this library.",
                    outcome.summary.detected_layout
                );
            }
        }
    }

    match (outcome.route, outcome.confidence) {
        (
            Some(DetectedRoute::Supported {
                simpleaf_name,
                uses_seqproc,
            }),
            Some(conf),
        ) => {
            let accepted = match conf {
                Confidence::High => true,
                Confidence::Medium => allow_medium,
                _ => false,
            };
            if !accepted {
                let layout = outcome
                    .summary
                    .detected_layout
                    .as_deref()
                    .unwrap_or("unknown");
                bail!(
                    "Chemistry auto-detection matched '{layout}' -> '{simpleaf_name}' only with {conf:?} confidence. \
                     Refusing to guess silently. Inspect with `simpleaf chemistry detect -1 {} -2 {}`, \
                     pass `-c {simpleaf_name}` explicitly, or pass `--auto-allow-medium` if Medium confidence is acceptable.",
                    r1.display(),
                    r2.display()
                );
            }
            let route_label = if uses_seqproc {
                "in-memory seqproc"
            } else {
                "direct piscem"
            };
            info!(
                "Auto-detected chemistry '{}' -> simpleaf '{}' (confidence: {:?}, route: {}, swapped: {})",
                outcome
                    .summary
                    .detected_layout
                    .as_deref()
                    .unwrap_or(simpleaf_name),
                simpleaf_name,
                conf,
                route_label,
                outcome.summary.swapped
            );
            if let Some(note) = &outcome.summary.note {
                info!("Chemistry note: {note}");
            }
            if outcome.summary.swapped {
                warn!(
                    "Detected swapped mate order relative to '{}'; swapping R1 and R2 inputs for mapping.",
                    simpleaf_name
                );
            }
            Ok(AutoQuantResolution {
                simpleaf_chemistry: simpleaf_name.to_string(),
                swapped: outcome.summary.swapped,
                summary: outcome.summary,
            })
        }
        (Some(DetectedRoute::Unsupported { guidance }), _) => {
            bail!("{guidance}");
        }
        _ => {
            let detail = outcome
                .summary
                .guidance
                .as_deref()
                .unwrap_or("no matching chemistry");
            if !outcome.summary.candidates.is_empty() {
                bail!(
                    "Chemistry auto-detection was ambiguous among [{}]: {}. \
                     Run `simpleaf chemistry detect -1 {} -2 {}` for details and pass `-c <chemistry>` explicitly.",
                    outcome.summary.candidates.join(", "),
                    detail,
                    r1.display(),
                    r2.display()
                );
            } else {
                bail!(
                    "Chemistry auto-detection could not identify the library: {}. \
                     Run `simpleaf chemistry detect -1 {} -2 {}` for details and pass `-c <chemistry>` explicitly.",
                    detail,
                    r1.display(),
                    r2.display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_tussl_layout_maps_explicitly() {
        let direct = [
            ("10x 3' v2", "10xv2"),
            ("10x 5' v1/v2", "10xv2-5p"),
            ("10x 3' v3/v3.1", "10xv3"),
            ("10x 3' v4 (GEM-X)", "10xv4-3p"),
            ("10x 5' v3 (GEM-X)", "10xv3-5p"),
            ("10x Multiome GEX", "10x-multiome-gex"),
            ("Drop-seq", "dropseq"),
            ("SeekGene SeekOne DD 3'", "seekgene-dd-3p"),
            ("SeekGene SeekOne DD 5'", "seekgene-dd-5p"),
        ];
        for (layout, expected) in direct {
            assert_eq!(
                map_tchem_layout(layout),
                DetectedRoute::Supported {
                    simpleaf_name: expected,
                    uses_seqproc: false,
                },
                "direct layout {layout}"
            );
        }

        let seqproc_layouts = [
            ("SPLiT-seq (Rosenberg 2018)", "splitseq"),
            ("Parse Evercode WT v3", "parse-wt-v3"),
            ("BD Rhapsody (original V1 beads)", "bd-rhapsody-v1"),
            ("BD Rhapsody (Enhanced Beads)", "bd-rhapsody-enhanced"),
            ("BD Rhapsody (Enhanced V2/V3 beads)", "bd-rhapsody-v2"),
            ("Singleron GEXSCOPE V1", "singleron-v1"),
            ("Singleron GEXSCOPE V2", "singleron-v2"),
            ("Singleron GEXSCOPE V3", "singleron-v3"),
            ("inDrops", "indrops-v2"),
            ("ScaleBio RNA", "scalebio-rna"),
            ("Illumina Single Cell 3' / PIPseq v3-v4", "pipseq-v3-v4"),
        ];
        for (layout, expected) in seqproc_layouts {
            assert_eq!(
                map_tchem_layout(layout),
                DetectedRoute::Supported {
                    simpleaf_name: expected,
                    uses_seqproc: true,
                },
                "seqproc layout {layout}"
            );
        }

        for unsupported in [
            "Parse Evercode WT",
            "MGI DNBelab C4 / C-series HT",
            "10x Flex v1",
            "Illumina Single Cell 3' RNA Prep / PIPseq V",
            "ScaleBio QuantumScale RNA",
        ] {
            assert!(
                matches!(
                    map_tchem_layout(unsupported),
                    DetectedRoute::Unsupported { .. }
                ),
                "expected unsupported guidance for {unsupported}"
            );
        }
    }

    #[test]
    fn tchem_lists_table_has_24_valid_entries() {
        assert_eq!(TCHEM_LISTS.len(), 24);
        for entry in TCHEM_LISTS {
            assert_eq!(entry.sha256.len(), 64, "bad sha256 len for {}", entry.file);
            assert!(
                entry.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "bad sha256 hex for {}",
                entry.file
            );
        }
    }

    #[test]
    fn resolved_chemistries_keep_registry_first_expected_ori() {
        use crate::utils::af_utils::{Chemistry, IndexType};
        use crate::utils::chem_utils::ExpectedOri;

        let td = tempfile::tempdir().unwrap();
        let chem_p = td.path().join("chemistries.json");
        std::fs::write(&chem_p, "{}").unwrap();
        let idx = IndexType::Piscem(td.path().to_path_buf());

        // Critical: 10x 5' kits map to piscem paired-end protocols which require
        // `--expected-ori fw`, NOT reverse (even though tussl-chemistry reports
        // cdna_strand = reverse).
        for five_prime in ["10x 5' v1/v2", "10x 5' v3 (GEM-X)"] {
            let DetectedRoute::Supported { simpleaf_name, .. } = map_tchem_layout(five_prime)
            else {
                panic!("expected supported route for {five_prime}");
            };
            let chem = Chemistry::from_str(&idx, &chem_p, simpleaf_name).unwrap();
            assert_eq!(
                chem.expected_ori(),
                ExpectedOri::Forward,
                "{five_prime} ({simpleaf_name}) must keep ExpectedOri::Forward"
            );
        }

        // Every supported seqproc layout resolves from bundled chemistries.json
        // without requiring a prior `simpleaf chemistry refresh`.
        for layout in [
            "SPLiT-seq (Rosenberg 2018)",
            "Parse Evercode WT v3",
            "BD Rhapsody (original V1 beads)",
            "BD Rhapsody (Enhanced Beads)",
            "BD Rhapsody (Enhanced V2/V3 beads)",
            "Singleron GEXSCOPE V1",
            "Singleron GEXSCOPE V2",
            "Singleron GEXSCOPE V3",
            "inDrops",
            "ScaleBio RNA",
            "Illumina Single Cell 3' / PIPseq v3-v4",
        ] {
            let DetectedRoute::Supported {
                simpleaf_name,
                uses_seqproc,
            } = map_tchem_layout(layout)
            else {
                panic!("expected supported route for {layout}");
            };
            assert!(uses_seqproc);
            let chem = Chemistry::from_str(&idx, &chem_p, simpleaf_name)
                .unwrap_or_else(|e| panic!("failed resolving {simpleaf_name}: {e}"));
            assert!(
                chem.is_seqproc(),
                "{simpleaf_name} should be seqproc-backed"
            );
        }
    }
}
