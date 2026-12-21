use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::core::exec;
use crate::simpleaf_commands::CallCellsOpts;
use crate::utils::prog_utils;

pub(crate) struct CallCellsStageOutput {
    pub out_dir: PathBuf,
    pub cmd_string: String,
    pub duration: Duration,
    pub anndata_path: Option<PathBuf>,
    pub anndata_duration: Option<Duration>,
    pub n_cells_called: Option<usize>,
    pub prefiltered_input_detected: bool,
    pub warnings: Vec<String>,
}

/// Filter `quant_dir/featureDump.txt` to retain only rows whose corresponding
/// `cell_calls.tsv` entry has `IsCell == "1"` (preserving exact row order,
/// including multi-sample matrices where identical cell barcodes appear across
/// multiple samples).
pub(crate) fn filter_feature_dump_by_cell_calls(
    src_feature_dump: &Path,
    cell_calls_tsv: &Path,
    dst_feature_dump: &Path,
) -> Result<usize> {
    let calls_file = File::open(cell_calls_tsv)
        .with_context(|| format!("could not open {}", cell_calls_tsv.display()))?;
    let mut calls_reader = BufReader::new(calls_file);
    let mut calls_header = String::new();
    if calls_reader.read_line(&mut calls_header)? == 0 {
        bail!("{} is empty", cell_calls_tsv.display());
    }
    let is_cell_col = calls_header
        .trim_end()
        .split('\t')
        .position(|c| c == "IsCell")
        .with_context(|| format!("{} is missing `IsCell` column", cell_calls_tsv.display()))?;

    let mut keep_mask = Vec::new();
    let mut line = String::new();
    while calls_reader.read_line(&mut line)? > 0 {
        let trimmed = line.trim_end();
        if !trimmed.is_empty() {
            let is_cell = trimmed.split('\t').nth(is_cell_col) == Some("1");
            keep_mask.push(is_cell);
        }
        line.clear();
    }

    let fd_file = File::open(src_feature_dump)
        .with_context(|| format!("could not open {}", src_feature_dump.display()))?;
    let mut fd_reader = BufReader::new(fd_file);
    let mut out = BufWriter::new(
        File::create(dst_feature_dump)
            .with_context(|| format!("could not create {}", dst_feature_dump.display()))?,
    );

    let mut fd_header = String::new();
    if fd_reader.read_line(&mut fd_header)? == 0 {
        bail!("{} is empty", src_feature_dump.display());
    }
    out.write_all(fd_header.as_bytes())?;

    let mut row_idx = 0usize;
    let mut kept = 0usize;
    line.clear();
    while fd_reader.read_line(&mut line)? > 0 {
        if line.trim().is_empty() {
            line.clear();
            continue;
        }
        if row_idx < keep_mask.len() && keep_mask[row_idx] {
            out.write_all(line.as_bytes())?;
            kept += 1;
        }
        row_idx += 1;
        line.clear();
    }
    if row_idx != keep_mask.len() {
        bail!(
            "row count mismatch between {} ({} rows) and {} ({} rows)",
            src_feature_dump.display(),
            row_idx,
            cell_calls_tsv.display(),
            keep_mask.len()
        );
    }
    out.flush()?;
    Ok(kept)
}

/// Stage the companion metadata files `af-anndata` expects alongside a filtered
/// `call-cells` MTX directory so `af_anndata::convert_csr_to_anndata` can convert
/// `<out_dir>/alevin/quants_mat.mtx` into `<out_dir>/alevin/quants.h5ad`.
fn stage_call_cells_anndata_metadata(quant_dir: &Path, call_cells_dir: &Path) -> Result<()> {
    for fname in [
        "generate_permit_list.json",
        "collate.json",
        "quant.json",
        "gene_id_to_name.tsv",
        "simpleaf_map_info.json",
        "simpleaf_multiplex_quant_info.json",
        "sample_info.json",
    ] {
        let src = quant_dir.join(fname);
        if src.is_file() {
            let dst = call_cells_dir.join(fname);
            fs::copy(&src, &dst).with_context(|| {
                format!(
                    "could not copy {} to {} for filtered AnnData conversion",
                    src.display(),
                    dst.display()
                )
            })?;
        }
    }

    let src_fd = quant_dir.join("featureDump.txt");
    if src_fd.is_file() {
        filter_feature_dump_by_cell_calls(
            &src_fd,
            &call_cells_dir.join("cell_calls.tsv"),
            &call_cells_dir.join("featureDump.txt"),
        )?;
    }
    Ok(())
}

/// Execute `alevin-fry call-cells` on `quant_dir`, writing results into `out_dir`,
/// and optionally convert the called-cell filtered matrix into AnnData (`.h5ad`)
/// when `anndata_out` is enabled.
pub(crate) fn run_call_cells_stage(
    alevin_fry: &Path,
    quant_dir: &Path,
    out_dir: &Path,
    threads: u32,
    opts: &CallCellsOpts,
    anndata_out: bool,
) -> Result<CallCellsStageOutput> {
    let mut cmd = Command::new(alevin_fry);
    cmd.arg("call-cells")
        .arg("-i")
        .arg(quant_dir)
        .arg("-o")
        .arg(out_dir)
        .arg("-t")
        .arg(threads.max(1).to_string());
    opts.append_to(&mut cmd, anndata_out);

    let cmd_string = prog_utils::get_cmd_line_string(&cmd);
    info!("cmd : {:?}", cmd);
    let cc_start = Instant::now();
    exec::run_checked(&mut cmd, "[call-cells]")?;
    let duration = cc_start.elapsed();

    let mut n_cells_called = None;
    let mut prefiltered_input_detected = false;
    let mut warnings = Vec::new();
    let json_path = out_dir.join("call_cells.json");
    if let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        n_cells_called = val
            .get("summary")
            .and_then(|s| s.get("n_cells_called"))
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        prefiltered_input_detected = val
            .get("prefiltered_input_detected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(arr) = val.get("warnings").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    warnings.push(s.to_string());
                }
            }
        }
    }

    let mut anndata_path = None;
    let mut anndata_duration = None;
    if anndata_out {
        if n_cells_called == Some(0) {
            warn!(
                "call-cells called 0 barcodes; skipping filtered AnnData conversion for {}",
                out_dir.display()
            );
        } else {
            let conv_start = Instant::now();
            stage_call_cells_anndata_metadata(quant_dir, out_dir)?;
            let h5ad_path = out_dir.join("alevin").join("quants.h5ad");
            af_anndata::convert_csr_to_anndata(out_dir, &h5ad_path)?;
            anndata_duration = Some(conv_start.elapsed());
            anndata_path = Some(h5ad_path);
        }
    }

    Ok(CallCellsStageOutput {
        out_dir: out_dir.to_path_buf(),
        cmd_string,
        duration,
        anndata_path,
        anndata_duration,
        n_cells_called,
        prefiltered_input_detected,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simpleaf_commands::CallCellsMethodArg;
    use crate::utils::prog_utils::AlevinFryCapabilities;

    #[test]
    fn filter_feature_dump_preserves_order_and_handles_duplicate_multiplex_barcodes() {
        let td = tempfile::tempdir().unwrap();
        let src_fd = td.path().join("featureDump.txt");
        let calls = td.path().join("cell_calls.tsv");
        let dst_fd = td.path().join("featureDump.filtered.txt");

        fs::write(
            &src_fd,
            "CB\tsample_name\tMappedReads\n\
             AAAA\tS1\t1000\n\
             AAAA\tS2\t15\n\
             CCCC\tS1\t20\n\
             GGGG\tS2\t2500\n",
        )
        .unwrap();
        fs::write(
            &calls,
            "CB\tTotalUMIs\tStatus\tIsCell\n\
             AAAA\t900.00\tcalled-knee\t1\n\
             AAAA\t12.00\tempty\t0\n\
             CCCC\t18.00\tempty\t0\n\
             GGGG\t2100.00\tcalled-knee\t1\n",
        )
        .unwrap();

        let kept = filter_feature_dump_by_cell_calls(&src_fd, &calls, &dst_fd).unwrap();
        assert_eq!(kept, 2);
        assert_eq!(
            fs::read_to_string(&dst_fd).unwrap(),
            "CB\tsample_name\tMappedReads\n\
             AAAA\tS1\t1000\n\
             GGGG\tS2\t2500\n"
        );
    }

    #[test]
    fn call_cells_opts_require_main_flag_and_forward_arguments() {
        let mut opts = CallCellsOpts {
            call_cells_use_nuclear_fraction: true,
            ..Default::default()
        };
        let err = opts
            .validate_and_check_capabilities(None, None)
            .expect_err("sub-options without --call-cells must fail");
        assert!(format!("{err:#}").contains("--call-cells"), "{err:#}");

        opts.call_cells = true;
        opts.call_cells_method = Some(CallCellsMethodArg::Joint);
        opts.call_cells_fdr = Some(0.005);
        opts.call_cells_force = true;

        let caps_missing = AlevinFryCapabilities::default();
        let err = opts
            .validate_and_check_capabilities(
                Some(Path::new("/usr/bin/alevin-fry")),
                Some(&caps_missing),
            )
            .expect_err("missing call-cells subcommand must fail");
        assert!(format!("{err:#}").contains("call-cells"), "{err:#}");

        let caps_full = AlevinFryCapabilities {
            call_cells: true,
            call_cells_method: true,
            call_cells_use_nuclear_fraction: true,
            call_cells_no_per_sample: true,
            call_cells_force: true,
            ..AlevinFryCapabilities::default()
        };
        opts.validate_and_check_capabilities(
            Some(Path::new("/usr/bin/alevin-fry")),
            Some(&caps_full),
        )
        .expect("all required capabilities present");

        let mut cmd = Command::new("alevin-fry");
        opts.append_to(&mut cmd, true);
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
                "--use-nuclear-fraction",
                "--force",
                "--write-filtered-mtx",
            ]
        );
    }
}
