use crate::utils::af_utils::*;

use crate::core::{context, exec, index_meta, io, runtime};
use crate::utils::probe_utils;
use crate::utils::prog_parsing_utils;
use crate::utils::prog_utils;
use crate::utils::prog_utils::ReqProgs;
use crate::utils::seqproc_utils::{self, PreparedSeqprocRun};
use crate::utils::tchem_utils::{self, AutoDetectSummary};

use anyhow::{Context, bail};
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use super::MapQuantOpts;
use super::call_cells::{self, CallCellsStageOutput};
use crate::utils::chem_utils::ExpectedOri;
use crate::utils::constants::{CHEMISTRIES_PATH, NUM_SAMPLE_LINES};

/// Open a permit-list file with transparent compression handling and return a
/// buffered reader over the resulting stream.
fn get_generic_buf_reader(ipath: &Path) -> anyhow::Result<BufReader<Box<dyn Read>>> {
    let (reader, compression) = niffler::from_path(ipath)
        .with_context(|| format!("Could not open requsted file {}", ipath.display()))?;
    match compression {
        niffler::compression::Format::No => info!("found uncompressed file"),
        f => info!("found file compressed using {:?}", f),
    }
    Ok(BufReader::new(reader))
}

struct CBListInfo {
    pub init_file: PathBuf,
    pub final_file: PathBuf,
    pub is_single_column: bool,
}

impl CBListInfo {
    fn new() -> Self {
        CBListInfo {
            init_file: PathBuf::new(),
            final_file: PathBuf::new(),
            is_single_column: true,
        }
    }
    // we iterate the file to see if it only has cb or with affiliated info (by separator \t).
    fn init(&mut self, pl_file: &Path, output: &Path) -> anyhow::Result<()> {
        // open pl_file
        let br = get_generic_buf_reader(pl_file)
            .with_context(|| "failed to successfully open permit-list file.")?;

        // find if there is any "\t"
        let is_single_column = br
            .lines()
            .take(NUM_SAMPLE_LINES) // don't read the whole file in the single-coumn case
            .map(|l| {
                l.with_context(|| format!("Could not open permitlist file {}", pl_file.display()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .any(|l| !l.contains('\t'));

        // if single column, we are good. Otherwise, we need to write the first column to the final file
        let final_file: PathBuf;
        if is_single_column {
            final_file = pl_file.to_path_buf();
        } else {
            info!(
                "found multiple columns in the barcode list tsv file, use the first column as the barcodes."
            );

            // create output dir if doesn't exist
            if !output.exists() {
                std::fs::create_dir_all(output)?;
            }
            // define final_cb file and open a buffer writer for it
            final_file = output.join("cb_list.txt");
            let final_f = std::fs::File::create(&final_file).with_context({
                || format!("Could not create final cb file {}", final_file.display())
            })?;
            let mut final_bw = BufWriter::new(final_f);

            // reinitialize the reader
            let br = get_generic_buf_reader(pl_file)
                .with_context(|| "failed to successfully re-open permit-list file.")?;

            // TODO: consider using byte_lines (from bytelines crate) here instead
            for l in br.lines() {
                // find the tab and write the first column to the final file
                writeln!(
                    final_bw,
                    "{}",
                    l?.split('\t').next().with_context({
                        || format!("Could not parse pl file {}", pl_file.display())
                    })?
                )?
            }
        }

        self.init_file = pl_file.to_path_buf();
        self.final_file = final_file;
        self.is_single_column = is_single_column;
        Ok(())
    }

    fn update_af_quant_barcodes_tsv(&self, barcode_tsv: &PathBuf) -> anyhow::Result<()> {
        // if the permit list was single column, then we don't need to do anything
        // if the permit list was not single column, then we need to add the extra columns into the alevin-fry quants_mat_rows.txt file.
        if self.is_single_column {
            return Ok(());
        }

        // if we are here but the init file doesn't exist, then we have a problem
        if !self.init_file.exists() {
            bail!(
                "The CBListInfo struct was not properly initialized. Please report this issue on GitHub."
            );
        }

        // if we cannot find the count matrix column files, then complain
        if !barcode_tsv.exists() {
            bail!(
                "The barcode tsv file {} does not exist. Please report it on GitHub",
                barcode_tsv.display()
            );
        }

        info!("Add barcode affiliate info into count matrix row file");

        // The steps are:
        // 1. read quants_mat_rows.txt as a hashmap
        // 2. Init a vector to store the final rows, which has the same length as the hashmap
        // 3. parse the original whitelist file, if we see the cb in the hashmap, then we add the line to the vector at the corresponding position
        // 4. write the vector to the quants_mat_rows.txt file

        // we read the barcode tsv file as a hashmap where the values are the order of the barcode in the quants_mat_rows.txt file
        let barcodes_br = BufReader::new(std::fs::File::open(barcode_tsv)?);
        let mut barcodes: HashMap<String, usize> = HashMap::new();
        for (lid, l) in barcodes_br.lines().enumerate() {
            let line: String = l.with_context(|| {
                format!(
                    "Could not parse the matrix rows file {}",
                    barcode_tsv.display()
                )
            })?;
            barcodes.insert(line, lid);
        }

        // Then, we update the matrix row file.
        // First, we init a vector to store the rows.
        let mut row_vec: Vec<String> = vec![String::new(); barcodes.len()];

        // read the whitelist file and parse only those in the matrix row file.
        let mut allocated_cb = 0;
        let br = get_generic_buf_reader(&self.init_file)
            .with_context(|| "failed to successfully re-open permit-list file.")?;
        for l in br.lines() {
            // identify the cb
            let line = l?;
            let cb = line.split('\t').next().with_context({
                || format!("Could not parse pl file {}", self.init_file.display())
            })?;

            // if the cb is in the quantified barcodes, then we add the line to the row_vec
            if let Some(rowid) = barcodes.get(cb) {
                row_vec[*rowid] = line;
                allocated_cb += 1;
            }
        }

        // if the number of allocated cb is less than the total number of cb in the quantified matrix, we complain
        if allocated_cb != barcodes.len() {
            bail!(
                "Only {} out of {} quantified barcodes are found in the whitelist. Please report this issue on GitHub.",
                allocated_cb,
                barcodes.len()
            );
        }

        // create a buffer writer to overwrite the quants_mat_rows.txt file
        let mut final_barcodes_bw = BufWriter::new(std::fs::File::create(barcode_tsv)?);

        // write the row_vec to the final barcodes.tsv file
        for l in row_vec {
            writeln!(final_barcodes_bw, "{}", l)?;
        }

        // we remove the intermediate cb_list file we created
        std::fs::remove_file(&self.final_file)?;
        Ok(())
    }
}

fn push_advanced_piscem_options(
    piscem_quant_cmd: &mut std::process::Command,
    opts: &MapQuantOpts,
) -> anyhow::Result<()> {
    if opts.ignore_ambig_hits {
        piscem_quant_cmd.arg("--ignore-ambig-hits");
    } else {
        piscem_quant_cmd
            .arg("--max-ec-card")
            .arg(format!("{}", opts.max_ec_card));
    }

    if opts.no_poison {
        piscem_quant_cmd.arg("--no-poison");
    }

    piscem_quant_cmd
        .arg("--skipping-strategy")
        .arg(&opts.skipping_strategy);

    if opts.struct_constraints {
        piscem_quant_cmd.arg("--struct-constraints");
    }

    // alevin-fry resolves the positional record type from the RAD header
    // (KnownRecordType::RnaShortPos) and switches record types itself, so this
    // needs no counterpart on the generate-permit-list / collate / quant calls.
    if opts.with_position {
        piscem_quant_cmd.arg("--with-position");
    }

    piscem_quant_cmd
        .arg("--max-hit-occ")
        .arg(format!("{}", opts.max_hit_occ));

    piscem_quant_cmd
        .arg("--max-hit-occ-recover")
        .arg(format!("{}", opts.max_hit_occ_recover));

    piscem_quant_cmd
        .arg("--max-read-occ")
        .arg(format!("{}", opts.max_read_occ));

    Ok(())
}

#[derive(Debug)]
struct QuantSetup {
    rp: ReqProgs,
    index_type: IndexType,
    t2g_map_file: PathBuf,
    gene_id_to_name_opt: Option<PathBuf>,
    chem: Chemistry,
    ori: ExpectedOri,
    filter_meth: CellFilterMethod,
    threads: u32,
    seqproc_run: Option<PreparedSeqprocRun>,
    swap_mates: bool,
    auto_detect: Option<AutoDetectSummary>,
}

#[derive(Debug)]
struct MappingStageOutput {
    sc_mapper: String,
    map_cmd_string: String,
    map_output: PathBuf,
    map_duration: Duration,
}

#[derive(Debug)]
struct QuantStageOutput {
    gpl_output: PathBuf,
    gpl_cmd_string: String,
    collate_cmd_string: String,
    quant_cmd_string: String,
    gpl_duration: Duration,
    collate_duration: Duration,
    quant_duration: Duration,
}

/// Checks `--umi-edit-dist` against the t2g map quant will be given, which
/// decides USA mode, before any mapping is done.
fn check_umi_edit_dist_for_map(opts: &MapQuantOpts, t2g_map_file: &Path) -> anyhow::Result<()> {
    // Only the cr-like correction depends on the map, so only then is it read.
    let usa_mode = if crlike_umi_correction(&opts.resolution, opts.umi_edit_dist)
        && probe_utils::t2g_has_usa_mapping(t2g_map_file)
            .with_context(|| format!("could not read the t2g map {}", t2g_map_file.display()))?
    {
        Some(format!(
            "the t2g map {} has 3 columns (spliced/unspliced/ambiguous)",
            t2g_map_file.display()
        ))
    } else {
        None
    };
    check_umi_edit_dist(
        &opts.resolution,
        opts.umi_edit_dist,
        opts.small_thresh,
        usa_mode.as_deref(),
    )
}

fn resolve_quant_setup(
    af_home_path: &Path,
    opts: &MapQuantOpts,
) -> anyhow::Result<(QuantSetup, CBListInfo)> {
    let mut t2g_map = opts.t2g_map.clone();
    let ctx = context::load_runtime_context(af_home_path)?;
    let rp: ReqProgs = ctx.progs;
    // Fail fast on a too-old registered alevin-fry, before mapping — otherwise a
    // stale registration only surfaces deep in `collate` (e.g. `--compress`
    // needs alevin-fry >= 0.18.3).
    crate::utils::prog_utils::ensure_alevin_fry_version(&rp)?;
    // Likewise for `--dump-molecules` and `--call-cells`, which only some alevin-fry
    // builds have. The version string cannot tell those builds apart, so ask `--help`.
    if opts.call_cells.call_cells
        && !opts.call_cells.call_cells_force
        && opts.unfiltered_pl.is_none()
    {
        bail!(
            "`--call-cells` expects an unfiltered permit list (`--unfiltered-pl`) so the \
             empty-droplet tail is retained; either switch to `--unfiltered-pl` or pass \
             `--call-cells-force` to override"
        );
    }
    if opts.dump_molecules || opts.call_cells.call_cells || opts.call_cells.any_suboption_set() {
        let af_path = rp.alevin_fry.as_ref().map(|af| af.exe_path.as_path());
        let af_caps = af_path.map(prog_utils::AlevinFryCapabilities::detect);
        if opts.dump_molecules
            && let (Some(af), Some(caps)) = (af_path, af_caps.as_ref())
            && !caps.quant_dump_molecules
        {
            return Err(prog_utils::missing_alevin_fry_option(
                af,
                "quant",
                "--dump-molecules",
            ));
        }
        opts.call_cells
            .validate_and_check_capabilities(af_path, af_caps.as_ref())?;
    }

    let index_meta = index_meta::resolve_quant_index(opts.index.clone())?;
    if t2g_map.is_none()
        && let Some(t2g_loc) = index_meta.inferred_t2g.clone()
    {
        info!(
            "found local t2g file at {}, will attempt to use this since none was provided explicitly",
            t2g_loc.display()
        );
        t2g_map = Some(t2g_loc);
    }
    let index_type = index_meta.index_type;
    let gene_id_to_name_opt = index_meta.inferred_gene_id_to_name;

    let t2g_map_file = t2g_map.context(
        "A transcript-to-gene map (t2g) file was not provided via `--t2g-map`|`-m` and could \
        not be inferred from the index. Please provide a t2g map explicitly to the quant command.",
    )?;
    prog_utils::check_files_exist(std::slice::from_ref(&t2g_map_file))?;
    check_umi_edit_dist_for_map(opts, &t2g_map_file)?;

    match index_type {
        IndexType::Piscem(_) => {
            if rp.piscem.is_none() {
                bail!(
                    "A piscem index is being used, but no piscem executable is provided. Please set one with `simpleaf set-paths`."
                );
            }
            crate::utils::prog_utils::ensure_piscem_version(&rp)?;
            opts.decode.check_thread_policy()?;
        }
        IndexType::NoIndex => {}
    }

    let custom_chem_p = af_home_path.join(CHEMISTRIES_PATH);
    let (chem_str, swap_mates, auto_detect) = if opts.chemistry.eq_ignore_ascii_case("auto") {
        let r1 = opts
            .reads1
            .as_ref()
            .and_then(|v| v.first())
            .context("`--chemistry auto` requires `--reads1` (`-1`) FASTQ input.")?;
        let r2 = opts
            .reads2
            .as_ref()
            .and_then(|v| v.first())
            .context("`--chemistry auto` requires `--reads2` (`-2`) FASTQ input.")?;
        prog_utils::check_regular_files_for_auto_chemistry(&[r1.as_path(), r2.as_path()])?;
        prog_utils::check_files_exist(&[r1.clone(), r2.clone()])?;
        let resolved = tchem_utils::resolve_auto_for_quant(
            af_home_path,
            opts.tchem_whitelist_dir.as_deref(),
            r1,
            r2,
            tussl_chemistry::SAMPLE_READS_DEFAULT,
            opts.auto_allow_medium,
        )?;
        (
            resolved.simpleaf_chemistry,
            resolved.swapped,
            Some(resolved.summary),
        )
    } else {
        (opts.chemistry.clone(), false, None)
    };

    let chem = Chemistry::from_str(&index_type, &custom_chem_p, &chem_str)?;
    let ori = if let Some(o) = &opts.expected_ori {
        ExpectedOri::from_str(o).with_context(|| {
            format!(
                "Could not parse orientation {}. It must be one of the following: {:?}",
                o,
                ExpectedOri::all_to_str().join(", ")
            )
        })?
    } else {
        chem.expected_ori()
    };

    // Fail fast if a seqproc-backed chemistry is requested with a piscem build
    // that does not support `--seqproc-geom`, and materialize its `.geom` +
    // bound whitelist resources before running mapping.
    let seqproc_run = if let Some(sp_cfg) = chem.seqproc_config() {
        if let IndexType::Piscem(_) = &index_type {
            let piscem = rp
                .piscem
                .as_ref()
                .context("A piscem index is being used, but piscem program info is missing.")?;
            if !prog_utils::PiscemCapabilities::detect(&piscem.exe_path).map_sc_seqproc_geom {
                return Err(prog_utils::missing_piscem_seqproc_support(
                    &piscem.exe_path,
                    chem.as_str(),
                ));
            }
            Some(seqproc_utils::prepare_seqproc_run(
                af_home_path,
                chem.as_str(),
                sp_cfg,
            )?)
        } else {
            None
        }
    } else {
        None
    };

    let mut filter_meth_opt = None;
    let mut pl_info = CBListInfo::new();
    if let Some(ref pl_file) = opts.unfiltered_pl {
        if let Some(pl_file) = pl_file {
            if pl_file.is_file() {
                pl_info.init(pl_file, &opts.output)?;
                filter_meth_opt = Some(CellFilterMethod::UnfilteredExternalList(
                    pl_info.final_file.to_string_lossy().into_owned(),
                    opts.min_reads,
                ));
            } else {
                bail!(
                    "The provided path {} does not exist as a regular file.",
                    pl_file.display()
                );
            }
        } else {
            if let Some(sp_cfg) = chem.seqproc_config()
                && sp_cfg.barcodes_corrected_in_seqproc
                && let Chemistry::Custom(cc) = &chem
                && cc.plist_name().is_none()
            {
                bail!(
                    "Chemistry '{}' corrects cell barcodes per-segment during in-memory `seqproc` \
                     preprocessing and does not use a flat single-column unfiltered permit list \
                     (its combinatorial barcode space is multi-segment). Re-run with `--knee`, \
                     `--forced-cells <N>`, `--expect-cells <N>`, or supply an explicit whitelist \
                     file with `--explicit-pl <FILE>` (or `--unfiltered-pl <FILE>`).",
                    chem.as_str()
                );
            }
            let pl_res = get_permit_if_absent(af_home_path, &chem)?;
            match pl_res {
                PermitListResult::DownloadSuccessful(p) | PermitListResult::AlreadyPresent(p) => {
                    pl_info.init(&p, &opts.output)?;
                    filter_meth_opt = Some(CellFilterMethod::UnfilteredExternalList(
                        pl_info.final_file.to_string_lossy().into_owned(),
                        opts.min_reads,
                    ));
                }
                PermitListResult::UnregisteredChemistry => {
                    bail!(
                        "Cannot automatically obtain an unfiltered permit list for an unregistered chemistry : {}.",
                        chem.as_str()
                    );
                }
            }
        }
    } else {
        if let Some(ref filtered_path) = opts.explicit_pl {
            pl_info.init(filtered_path, &opts.output)?;
            filter_meth_opt = Some(CellFilterMethod::ExplicitList(
                pl_info.final_file.to_string_lossy().into_owned(),
            ));
        };
        if let Some(ref num_forced) = opts.forced_cells {
            filter_meth_opt = Some(CellFilterMethod::ForceCells(*num_forced));
        };
        if let Some(ref num_expected) = opts.expect_cells {
            filter_meth_opt = Some(CellFilterMethod::ExpectCells(*num_expected));
        };
    }
    if opts.knee {
        filter_meth_opt = Some(CellFilterMethod::KneeFinding);
    }

    let threads = runtime::cap_threads_warned(opts.threads);

    let setup = QuantSetup {
        rp,
        index_type,
        t2g_map_file,
        gene_id_to_name_opt,
        chem,
        ori,
        filter_meth: filter_meth_opt.context("No valid filtering strategy was provided!")?,
        threads,
        seqproc_run,
        swap_mates,
        auto_detect,
    };
    Ok((setup, pl_info))
}

fn run_mapping_stage(
    opts: &MapQuantOpts,
    setup: &QuantSetup,
) -> anyhow::Result<MappingStageOutput> {
    if opts.index.is_some() {
        let reads1 = opts.reads1.as_ref().context(
            "Mapping against an index was requested, but read1 files were not provided.",
        )?;
        let reads2 = opts.reads2.as_ref().context(
            "Mapping against an index was requested, but read2 files were not provided.",
        )?;
        if reads1.len() != reads2.len() {
            bail!(
                "{} read1 files and {} read2 files were given; Cannot proceed!",
                reads1.len(),
                reads2.len()
            );
        }

        match &setup.index_type {
            IndexType::Piscem(index_base) => {
                let piscem_prog_info =
                    setup.rp.piscem.as_ref().context(
                        "A piscem index is being used, but piscem program info is missing.",
                    )?;
                // Check the inputs before building the command: `append_to`
                // writes an inline thread policy into the output directory.
                prog_utils::check_piscem_index_files(index_base.as_path())?;
                let mut read_inputs = Vec::new();
                read_inputs.extend_from_slice(reads1);
                read_inputs.extend_from_slice(reads2);
                prog_utils::check_files_exist(&read_inputs)?;

                let mut piscem_quant_cmd =
                    std::process::Command::new(format!("{}", piscem_prog_info.exe_path.display()));
                let index_path = format!("{}", index_base.display());
                piscem_quant_cmd
                    .arg("map-sc")
                    .arg("--index")
                    .arg(index_path);

                let map_output = opts.output.join("af_map");
                piscem_quant_cmd
                    .arg("--threads")
                    .arg(format!("{}", setup.threads))
                    .arg("--dict")
                    .arg(opts.dict.as_cli())
                    .arg("-o")
                    .arg(&map_output);

                // No version gate here any more: `set-paths` and the preflight
                // in `resolve_quant_setup` refuse a piscem older than
                // `min_versions::PISCEM`, which is well past the 0.18.0 these
                // options needed, so the fallback that quietly dropped them
                // could never be reached.
                push_advanced_piscem_options(&mut piscem_quant_cmd, opts)?;
                opts.decode
                    .append_to(&mut piscem_quant_cmd, &opts.output, None)?;

                let (effective_r1, effective_r2) = if setup.swap_mates {
                    (reads2.as_slice(), reads1.as_slice())
                } else {
                    (reads1.as_slice(), reads2.as_slice())
                };

                let geometry_arg = if let Some(sp) = &setup.seqproc_run {
                    piscem_quant_cmd.arg("--seqproc-geom").arg(&sp.geom_path);
                    for (bind_name, bind_path) in &sp.binds {
                        piscem_quant_cmd
                            .arg("--seqproc-bind")
                            .arg(format!("{bind_name}={}", bind_path.display()));
                    }
                    sp.output_geometry.as_str()
                } else {
                    setup.chem.fragment_geometry_str()
                };

                add_fragment_library_to_piscem(
                    geometry_arg,
                    effective_r1,
                    effective_r2,
                    &mut piscem_quant_cmd,
                )?;

                let map_cmd_string = prog_utils::get_cmd_line_string(&piscem_quant_cmd);
                info!("piscem map-sc cmd : {}", map_cmd_string);

                let map_start = Instant::now();
                exec::run_checked(&mut piscem_quant_cmd, "piscem [mapping phase]")?;
                Ok(MappingStageOutput {
                    sc_mapper: String::from("piscem"),
                    map_cmd_string,
                    map_output,
                    map_duration: map_start.elapsed(),
                })
            }
            IndexType::NoIndex => {
                bail!("Cannot perform mapping and quantification without a known piscem index.");
            }
        }
    } else {
        Ok(MappingStageOutput {
            sc_mapper: String::new(),
            map_cmd_string: String::new(),
            map_output: opts
                .map_dir
                .clone()
                .context("map-dir must be provided, since index, read1 and read2 were not.")?,
            map_duration: Duration::new(0, 0),
        })
    }
}

/// Mapping statistics to record when mapping was skipped (`--map-dir`).
///
/// If the mapper left its `map_info.json` in the mapped directory (piscem
/// does), report those statistics, marked as `pre_mapped`. Otherwise (e.g. the
/// file is missing or unreadable) fall back to the zeroed placeholder.
fn pre_mapped_map_info(map_dir: &Path) -> serde_json::Value {
    let piscem_map_log_path = map_dir.join("map_info.json");
    if piscem_map_log_path.is_file() {
        match prog_parsing_utils::construct_json_from_piscem_log(&piscem_map_log_path) {
            Ok(mut mapping_log) => {
                mapping_log["pre_mapped"] = json!(true);
                return mapping_log;
            }
            Err(e) => {
                warn!(
                    "could not read mapping statistics from {}; recording placeholder values instead: {:#}",
                    piscem_map_log_path.display(),
                    e
                );
            }
        }
    }
    serde_json::json!({
        "mapper" : "pre_mapped",
        "num_mapped": 0,
        "num_poisoned": 0,
        "num_reads": 0,
        "percent_mapped": 0.
    })
}

fn run_quant_stage(
    opts: &MapQuantOpts,
    setup: &QuantSetup,
    mapping: &MappingStageOutput,
    pl_info: &mut CBListInfo,
) -> anyhow::Result<QuantStageOutput> {
    let gpl_output = opts.output.join("af_quant");
    std::fs::create_dir_all(&gpl_output).with_context(|| {
        format!(
            "Failed to create quantification output directory {}",
            gpl_output.display()
        )
    })?;

    let mapping_log = match &setup.index_type {
        IndexType::Piscem(_) => {
            let piscem_map_log_path = mapping.map_output.join("map_info.json");
            prog_parsing_utils::construct_json_from_piscem_log(piscem_map_log_path)?
        }
        IndexType::NoIndex => pre_mapped_map_info(&mapping.map_output),
    };
    if let Some(sp) = mapping_log.get("seqproc") {
        let total = sp["total_fragments"].as_u64().unwrap_or(0);
        let accepted = sp["accepted_fragments"].as_u64().unwrap_or(0);
        let rejected = sp["rejected_fragments"].as_u64().unwrap_or(0);
        let pct_accepted = if total > 0 {
            accepted as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        info!(
            "seqproc preprocessing summary: {accepted}/{total} fragments accepted ({pct_accepted:.1}%), {rejected} rejected"
        );
        if total > 0 && rejected * 2 > total {
            warn!(
                "More than 50% of fragments ({rejected}/{total}) were rejected during seqproc preprocessing \
                 for chemistry '{}'. Verify that the chemistry, kit version, and R1/R2 mate orientation match your data.",
                setup.chem.as_str()
            );
        }
    }
    let map_info_path = gpl_output.join("simpleaf_map_info.json");
    let map_info_file = std::fs::File::create(map_info_path)?;
    serde_json::to_writer(map_info_file, &mapping_log)?;

    let alevin_fry = setup
        .rp
        .alevin_fry
        .as_ref()
        .context("Alevin-fry program info is missing; please run `simpleaf set-paths`.")?
        .exe_path
        .clone();
    let mut alevin_gpl_cmd = std::process::Command::new(format!("{}", alevin_fry.display()));
    alevin_gpl_cmd.arg("generate-permit-list");
    alevin_gpl_cmd.arg("-i").arg(&mapping.map_output);
    alevin_gpl_cmd.arg("-d").arg(setup.ori.as_str());
    alevin_gpl_cmd.arg("-t").arg(format!("{}", setup.threads));
    setup.filter_meth.add_to_args(&mut alevin_gpl_cmd);
    alevin_gpl_cmd.arg("-o").arg(&gpl_output);
    opts.cell_correction.append_to(&mut alevin_gpl_cmd);
    let gpl_cmd_string = prog_utils::get_cmd_line_string(&alevin_gpl_cmd);
    info!("alevin-fry generate-permit-list cmd : {}", gpl_cmd_string);
    let input_files = vec![mapping.map_output.clone()];
    prog_utils::check_files_exist(&input_files)?;
    let gpl_start = Instant::now();
    exec::run_checked(&mut alevin_gpl_cmd, "[generate permit list]")?;
    let gpl_duration = gpl_start.elapsed();

    let mut alevin_collate_cmd = std::process::Command::new(format!("{}", alevin_fry.display()));
    alevin_collate_cmd.arg("collate");
    alevin_collate_cmd.arg("-i").arg(&gpl_output);
    alevin_collate_cmd.arg("-r").arg(&mapping.map_output);
    alevin_collate_cmd
        .arg("-t")
        .arg(format!("{}", setup.threads));
    opts.collation_resources.append_to(&mut alevin_collate_cmd);
    let collate_cmd_string = prog_utils::get_cmd_line_string(&alevin_collate_cmd);
    info!("alevin-fry collate cmd : {}", collate_cmd_string);
    let input_files = vec![gpl_output.clone(), mapping.map_output.clone()];
    prog_utils::check_files_exist(&input_files)?;
    let collate_start = Instant::now();
    exec::run_checked(&mut alevin_collate_cmd, "[collate]")?;
    let collate_duration = collate_start.elapsed();

    let mut alevin_quant_cmd = std::process::Command::new(format!("{}", alevin_fry.display()));
    alevin_quant_cmd
        .arg("quant")
        .arg("-i")
        .arg(&gpl_output)
        .arg("-o")
        .arg(&gpl_output);
    alevin_quant_cmd.arg("-t").arg(format!("{}", setup.threads));
    alevin_quant_cmd.arg("-m").arg(setup.t2g_map_file.clone());
    alevin_quant_cmd.arg("-r").arg(&opts.resolution);
    // Only forwarded when the user set it, so alevin-fry's own default stands
    // otherwise.
    if let Some(small_thresh) = opts.small_thresh {
        alevin_quant_cmd
            .arg("--small-thresh")
            .arg(small_thresh.to_string());
    }
    if let Some(umi_edit_dist) = opts.umi_edit_dist {
        alevin_quant_cmd
            .arg("--umi-edit-dist")
            .arg(umi_edit_dist.to_string());
    }
    // Forwarded only when requested; support was checked before any work.
    if opts.dump_molecules {
        alevin_quant_cmd.arg("--dump-molecules");
    }
    let quant_cmd_string = prog_utils::get_cmd_line_string(&alevin_quant_cmd);
    info!("cmd : {:?}", alevin_quant_cmd);
    let input_files = vec![gpl_output.clone(), setup.t2g_map_file.clone()];
    prog_utils::check_files_exist(&input_files)?;
    let quant_start = Instant::now();
    exec::run_checked(&mut alevin_quant_cmd, "[quant]")?;
    let quant_duration = quant_start.elapsed();

    if let Some(gene_name_path) = &setup.gene_id_to_name_opt {
        let target_path = gpl_output.join("gene_id_to_name.tsv");
        match std::fs::copy(gene_name_path, &target_path) {
            Ok(_) => {
                info!(
                    "successfully copied the gene_id_to_name.tsv file into the quantification directory."
                );
            }
            Err(err) => {
                warn!(
                    "could not successfully copy gene_id_to_name file from {:?} to {:?} because of {:?}",
                    gene_name_path, target_path, err
                );
            }
        }
    }

    let quants_mat_rows_p = gpl_output.join("alevin").join("quants_mat_rows.txt");
    pl_info.update_af_quant_barcodes_tsv(&quants_mat_rows_p)?;

    Ok(QuantStageOutput {
        gpl_output,
        gpl_cmd_string,
        collate_cmd_string,
        quant_cmd_string,
        gpl_duration,
        collate_duration,
        quant_duration,
    })
}

fn write_quant_log(
    opts: &MapQuantOpts,
    setup: &QuantSetup,
    mapping: &MappingStageOutput,
    quant_stage: &QuantStageOutput,
    convert_duration: Option<Duration>,
    call_cells_stage: Option<&CallCellsStageOutput>,
) -> anyhow::Result<()> {
    let af_quant_info_file = opts.output.join("simpleaf_quant_log.json");
    let mut af_quant_info = json!({
        "time_info" : {
        "map_time" : mapping.map_duration,
        "gpl_time" : quant_stage.gpl_duration,
        "collate_time" : quant_stage.collate_duration,
        "quant_time" : quant_stage.quant_duration
    },
        "cmd_info" : {
        "map_cmd" : mapping.map_cmd_string,
        "gpl_cmd" : quant_stage.gpl_cmd_string,
        "collate_cmd" : quant_stage.collate_cmd_string,
        "quant_cmd" : quant_stage.quant_cmd_string
    },
        "map_info" : {
        "mapper" : mapping.sc_mapper,
        "map_cmd" : mapping.map_cmd_string,
        "map_outdir": mapping.map_output.display().to_string()
    }
    });

    if let Some(ctime) = convert_duration {
        af_quant_info["time_info"]["conversion_time"] = json!(ctime);
    }
    if let Some(cc) = call_cells_stage {
        af_quant_info["time_info"]["call_cells_time"] = json!(cc.duration);
        if let Some(cc_conv) = cc.anndata_duration {
            af_quant_info["time_info"]["call_cells_conversion_time"] = json!(cc_conv);
        }
        af_quant_info["cmd_info"]["call_cells_cmd"] = json!(cc.cmd_string);
        af_quant_info["call_cells_info"] = json!({
            "outdir": cc.out_dir.display().to_string(),
            "anndata_path": cc.anndata_path.as_ref().map(|p| p.display().to_string()),
            "n_cells_called": cc.n_cells_called,
            "prefiltered_input_detected": cc.prefiltered_input_detected,
            "warnings": cc.warnings,
        });
    }
    if let Some(outputs) = prog_parsing_utils::requested_quant_outputs(
        &quant_stage.gpl_output,
        opts.dump_molecules,
        false,
    ) {
        af_quant_info["quant_outputs"] = outputs;
    }
    if let Some(auto_detect) = &setup.auto_detect {
        af_quant_info["auto_detect"] = json!(auto_detect);
    }

    io::write_json_pretty_atomic(&af_quant_info_file, &af_quant_info)?;
    Ok(())
}

pub fn map_and_quant(af_home_path: &Path, opts: MapQuantOpts) -> anyhow::Result<()> {
    let (setup, mut pl_info) = resolve_quant_setup(af_home_path, &opts)?;
    let mapping = run_mapping_stage(&opts, &setup)?;
    let quant_stage = run_quant_stage(&opts, &setup, &mapping, &mut pl_info)?;

    let mut convert_duration = None;
    if opts.anndata_out {
        let convert_start = Instant::now();
        let opath = quant_stage.gpl_output.join("alevin").join("quants.h5ad");
        af_anndata::convert_csr_to_anndata(&quant_stage.gpl_output, &opath)?;
        convert_duration = Some(convert_start.elapsed());
    }

    let call_cells_stage = if opts.call_cells.call_cells {
        let af_exe = setup
            .rp
            .alevin_fry
            .as_ref()
            .context("alevin-fry path missing from runtime configuration")?;
        let cc_dir = opts.output.join("af_call_cells");
        Some(call_cells::run_call_cells_stage(
            &af_exe.exe_path,
            &quant_stage.gpl_output,
            &cc_dir,
            opts.threads,
            &opts.call_cells,
            opts.anndata_out,
        )?)
    } else {
        None
    };

    write_quant_log(
        &opts,
        &setup,
        &mapping,
        &quant_stage,
        convert_duration,
        call_cells_stage.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::utils::af_utils::RnaChemistry;
    use crate::{Cli, Commands};

    use super::*;

    fn parse_quant_opts(args: &[&str]) -> MapQuantOpts {
        let mut cli_args = vec!["simpleaf"];
        cli_args.extend_from_slice(args);
        match Cli::parse_from(cli_args).command {
            Commands::Quant(opts) => opts,
            cmd => panic!("expected quant command, found {:?}", cmd),
        }
    }

    fn minimal_no_index_setup() -> QuantSetup {
        QuantSetup {
            rp: ReqProgs {
                piscem: None,
                alevin_fry: None,
                macs: None,
            },
            index_type: IndexType::NoIndex,
            t2g_map_file: PathBuf::from("/tmp/t2g.tsv"),
            gene_id_to_name_opt: None,
            chem: Chemistry::Rna(RnaChemistry::TenxV3),
            ori: ExpectedOri::Forward,
            filter_meth: CellFilterMethod::KneeFinding,
            threads: 1,
            seqproc_run: None,
            swap_mates: false,
            auto_detect: None,
        }
    }

    #[test]
    fn umi_edit_dist_is_checked_against_the_t2g_map_before_mapping() {
        let td = tempfile::tempdir().unwrap();
        let t2g2 = td.path().join("t2g.tsv");
        std::fs::write(&t2g2, "tx1\tg1\n").unwrap();
        let t2g3 = td.path().join("t2g_3col.tsv");
        std::fs::write(&t2g3, "tx1\tg1\tS\ntx1-I\tg1\tU\n").unwrap();
        let opts = |args: &[&str]| {
            let mut cli = vec!["quant", "-c", "10xv3", "-o", "/tmp/out", "--knee"];
            cli.extend_from_slice(args);
            cli.extend_from_slice(&["--map-dir", "/tmp/mapped"]);
            parse_quant_opts(&cli)
        };

        let ued1 = opts(&["-r", "cr-like", "--umi-edit-dist", "1"]);
        let err = check_umi_edit_dist_for_map(&ued1, &t2g3).expect_err("USA mode must be rejected");
        assert!(format!("{err:#}").contains("has 3 columns"), "{err:#}");
        assert!(check_umi_edit_dist_for_map(&ued1, &t2g2).is_ok());
        // Without the cr-like correction the map is not even read.
        let missing = td.path().join("missing.tsv");
        for args in [
            &["-r", "cr-like"][..],
            &["-r", "cr-like", "--umi-edit-dist", "0"],
            &["-r", "parsimony", "--umi-edit-dist", "1"],
        ] {
            assert!(check_umi_edit_dist_for_map(&opts(args), &missing).is_ok());
        }

        // Only 0 and 1 parse.
        assert_eq!(ued1.umi_edit_dist, Some(1));
        assert_eq!(opts(&["-r", "cr-like"]).umi_edit_dist, None);
        let bad = Cli::try_parse_from([
            "simpleaf",
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "--knee",
            "-r",
            "cr-like",
            "--map-dir",
            "/tmp/mapped",
            "--umi-edit-dist",
            "2",
        ]);
        assert!(bad.is_err());
    }

    #[test]
    fn mapping_stage_no_index_uses_map_dir() {
        let opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like",
            "--knee",
            "--map-dir",
            "/tmp/mapped",
        ]);
        let setup = minimal_no_index_setup();
        let stage = run_mapping_stage(&opts, &setup).expect("mapping stage should succeed");
        assert_eq!(stage.map_output, PathBuf::from("/tmp/mapped"));
        assert_eq!(stage.sc_mapper, "");
    }

    #[test]
    fn mapping_stage_no_index_fails_without_map_dir() {
        let mut opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like",
            "--knee",
            "--map-dir",
            "/tmp/mapped",
        ]);
        opts.map_dir = None;
        opts.index = None;

        let setup = minimal_no_index_setup();
        let err = run_mapping_stage(&opts, &setup).expect_err("expected missing map-dir to fail");
        assert!(
            format!("{:#}", err).contains("map-dir must be provided"),
            "unexpected error: {:#}",
            err
        );
    }

    /// The piscem passthroughs on the RNA path must reach the child command.
    ///
    /// Same rationale as the ATAC-side test: `--thr` and `--barcode-length`
    /// both rotted there by being parsed and never forwarded, which is
    /// invisible from outside when the child's default happens to match.
    #[test]
    fn advanced_piscem_options_reach_the_child_command() {
        let opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like",
            "--knee",
            "--map-dir",
            "/tmp/mapped",
            "--with-position",
            "--struct-constraints",
            "--max-hit-occ",
            "77",
        ]);
        let mut cmd = std::process::Command::new("echo");
        push_advanced_piscem_options(&mut cmd, &opts).expect("should build args");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(
            args.iter().any(|a| a == "--with-position"),
            "--with-position was never forwarded; args: {:?}",
            args
        );
        assert!(args.iter().any(|a| a == "--struct-constraints"));
        let pos = args
            .iter()
            .position(|a| a == "--max-hit-occ")
            .expect("flag");
        assert_eq!(args.get(pos + 1).map(String::as_str), Some("77"));

        // and the booleans stay off when not requested
        let opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like",
            "--knee",
            "--map-dir",
            "/tmp/mapped",
        ]);
        let mut cmd = std::process::Command::new("echo");
        push_advanced_piscem_options(&mut cmd, &opts).expect("should build args");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "--with-position"));
        assert!(!args.iter().any(|a| a == "--struct-constraints"));
    }

    #[test]
    fn barcode_and_collation_overrides_reach_their_child_arguments() {
        let opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like",
            "--knee",
            "--map-dir",
            "/tmp/mapped",
            "--cell-bc-correction",
            "frequency",
            "--cell-bc-neighborhood",
            "hamming-1",
            "--cell-bc-confidence",
            "39/40",
            "--collate-memory-limit",
            "3GiB",
        ]);

        let mut gpl = std::process::Command::new("alevin-fry");
        opts.cell_correction.append_to(&mut gpl);
        let gpl_args: Vec<_> = gpl
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            gpl_args,
            [
                "--cell-bc-correction",
                "frequency",
                "--cell-bc-neighborhood",
                "hamming-1",
                "--cell-bc-confidence",
                "39/40",
            ]
        );

        let mut collate = std::process::Command::new("alevin-fry");
        opts.collation_resources.append_to(&mut collate);
        let collate_args: Vec<_> = collate
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        // Compression is on by default (lz4), so the parsed opts forward it too.
        assert_eq!(collate_args, ["--memory-limit", "3GiB", "--compress=lz4"]);
    }

    #[test]
    fn pre_mapped_map_info_uses_map_info_json_when_present() {
        let map_dir = tempfile::tempdir().unwrap();
        // piscem-rs writes `percent_mapped` as a string; it is kept as is.
        std::fs::write(
            map_dir.path().join("map_info.json"),
            r#"{"num_mapped": 569358, "num_poisoned": 0, "num_reads": 1000000, "percent_mapped": "56.94"}"#,
        )
        .unwrap();

        let info = pre_mapped_map_info(map_dir.path());
        assert_eq!(
            info,
            json!({
                "mapper": "piscem",
                "pre_mapped": true,
                "num_mapped": 569358,
                "num_poisoned": 0,
                "num_reads": 1000000,
                "percent_mapped": "56.94"
            })
        );
    }

    #[test]
    fn pre_mapped_map_info_falls_back_to_placeholder() {
        let placeholder = json!({
            "mapper": "pre_mapped",
            "num_mapped": 0,
            "num_poisoned": 0,
            "num_reads": 0,
            "percent_mapped": 0.0
        });

        let map_dir = tempfile::tempdir().unwrap();
        assert_eq!(pre_mapped_map_info(map_dir.path()), placeholder);

        std::fs::write(map_dir.path().join("map_info.json"), "not json").unwrap();
        assert_eq!(pre_mapped_map_info(map_dir.path()), placeholder);
    }

    #[test]
    fn call_cells_cli_options_parse_and_forward_cleanly() {
        let opts = parse_quant_opts(&[
            "quant",
            "-c",
            "10xv3",
            "-o",
            "/tmp/out",
            "-r",
            "cr-like-em",
            "-u",
            "--map-dir",
            "/tmp/mapped",
            "--call-cells",
            "--call-cells-method",
            "joint",
            "--call-cells-use-nuclear-fraction",
            "--call-cells-fdr",
            "0.005",
            "--call-cells-min-rescue-umis",
            "30",
            "--call-cells-min-rescue-h2",
            "0.2",
            "--call-cells-no-per-sample",
            "--call-cells-force",
            "--anndata-out",
        ]);
        assert!(opts.call_cells.call_cells);
        assert!(opts.call_cells.call_cells_use_nuclear_fraction);
        let mut cmd = std::process::Command::new("alevin-fry");
        opts.call_cells.append_to(&mut cmd, opts.anndata_out);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--method",
                "joint",
                "--fdr",
                "0.005",
                "--min-rescue-umis",
                "30",
                "--min-rescue-h2",
                "0.2",
                "--use-nuclear-fraction",
                "--no-per-sample",
                "--force",
                "--write-filtered-mtx",
            ]
        );
    }
}
