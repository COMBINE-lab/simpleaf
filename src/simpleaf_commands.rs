pub mod inspect;
pub use self::inspect::inspect_simpleaf;

pub mod refresh;
pub use self::refresh::refresh_prog_info;

pub(crate) mod call_cells;
pub mod chemistry;

pub mod paths;
pub use self::paths::set_paths;

pub mod indexing;
pub use self::indexing::build_ref_and_index;

pub mod quant;
pub use self::quant::map_and_quant;

pub mod multiplex_quant;

pub mod workflow;
pub use self::workflow::{
    get_workflow, list_workflows, patch_manifest_or_template, refresh_protocol_estuary,
    run_workflow,
};

pub use crate::atac::commands::AtacCommand;
pub use crate::defaults::{DefaultMappingParams, DefaultParams};

use anyhow::Context;
use clap::{ArgGroup, Args, Subcommand, ValueEnum, builder::ArgPredicate};
use std::path::{Path, PathBuf};

/// Dictionary backend to request from piscem build / map commands.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiscemDict {
    Auto,
    Sshash,
    Tiny,
}

impl PiscemDict {
    pub fn as_cli(&self) -> &'static str {
        match self {
            PiscemDict::Auto => "auto",
            PiscemDict::Sshash => "sshash",
            PiscemDict::Tiny => "tiny",
        }
    }
}

/// How piscem should split its thread budget between mapping and gzip decoding.
///
/// From piscem 0.22.0 (piscem-rs 0.9.x), `-t` is a single execution-slot budget
/// shared by mapping and decompression, and a live broker solves the split
/// during the run. These two options steer that; simpleaf only forwards them
/// (writing an inline-JSON `--thread-policy` to a file first).
///
/// Flattened into every subcommand that invokes a piscem `map-*`, so the help
/// text is written once.
#[derive(Args, Clone, Debug)]
pub struct PiscemDecoderOpts {
    /// Gzip decoder selection passed to piscem: `auto`, `serial`, `parallel`,
    /// or `parallel=N`.
    ///
    /// `auto` lets piscem adapt the mapping/decode split while the run
    /// proceeds. `serial` gives mapping the whole budget. `parallel` forces the
    /// parallel decoder where the input allows it; `parallel=N` fixes N decode
    /// slots per gzip input and stops the adaptation. Inputs that cannot be
    /// read positionally (FIFOs, process substitution) stay serial regardless.
    #[arg(
        long,
        default_value = "auto",
        value_name = "MODE",
        help_heading = "Piscem Mapping Options"
    )]
    pub decoder: String,

    /// Piscem thread and decoder policy, as inline JSON or a path to a JSON file.
    ///
    /// A value beginning with `{` is parsed as inline JSON; anything else is a
    /// path. Every field is optional and defaults to a measured value; an
    /// unrecognised field is an error rather than a silent no-op. Currently
    /// understood: `{"parallel_decode": {"min_threads_per_stream": 8}}`, the
    /// number of threads that must be free per gzip input before the parallel
    /// decoder is engaged at all.
    #[arg(
        long,
        value_name = "JSON_OR_PATH",
        help_heading = "Piscem Mapping Options"
    )]
    pub thread_policy: Option<String>,
}

/// Flex-specific decoder engagement policy.
///
/// Flex maps ~50 nt probe reads against a tiny probe-set index, so mapping is
/// very cheap and gzip inflation dominates the mapping stage. The parallel
/// decoder therefore pays far earlier than on a full-transcriptome workload, and
/// piscem's general default (`min_threads_per_stream: 8`) leaves it disengaged on
/// every multi-lane Flex library whose core count is not several times its lane
/// count — both mates of every lane count as a stream, so 4 lanes need 64
/// threads. `4` was measured across five Flex datasets to engage where it pays
/// and stay serial below its bar (no low-budget regression). This is applied
/// only on the Flex (`multiplex-quant`) path; standard scRNA keeps piscem's
/// default until a full-index experiment justifies changing it there.
pub const FLEX_DECODE_THREAD_POLICY: &str = r#"{"parallel_decode": {"min_threads_per_stream": 4}}"#;

impl PiscemDecoderOpts {
    /// Append these options to a piscem `map-*` invocation.
    ///
    /// The user's `--thread-policy` wins; otherwise `default_policy` is used
    /// (the Flex `multiplex-quant` path passes [`FLEX_DECODE_THREAD_POLICY`]).
    /// With neither, no `--thread-policy` is emitted, so piscem's own defaults
    /// apply. piscem accepts only a path for `--thread-policy`, so an inline-JSON
    /// policy is first written to `output_dir`; see `materialize_thread_policy`.
    pub fn append_to(
        &self,
        cmd: &mut std::process::Command,
        output_dir: &Path,
        default_policy: Option<&str>,
    ) -> anyhow::Result<()> {
        cmd.arg("--decoder").arg(&self.decoder);
        if let Some(policy) = self.thread_policy.as_deref().or(default_policy) {
            let policy_path = materialize_thread_policy(policy, output_dir)?;
            cmd.arg("--thread-policy").arg(policy_path);
        }
        Ok(())
    }

    /// Preflight for `--thread-policy`, run before any long work: the value,
    /// inline or read from its file, must be a JSON object.
    ///
    /// piscem reads the policy only after it has loaded the index, and on the
    /// `multiplex-quant` path the index may first have to be downloaded or
    /// built, so a typo or a wrong path would otherwise surface minutes in.
    /// The field names are left to piscem, which rejects unknown ones, so a
    /// newer piscem can add fields without a simpleaf release.
    pub fn check_thread_policy(&self) -> anyhow::Result<()> {
        let Some(policy) = self.thread_policy.as_deref() else {
            return Ok(());
        };
        if is_inline_policy(policy) {
            parse_policy_object(policy)
                .with_context(|| format!("--thread-policy {policy} is not valid"))
        } else {
            let text = std::fs::read_to_string(policy)
                .with_context(|| format!("could not read --thread-policy file {policy}"))?;
            parse_policy_object(&text)
                .with_context(|| format!("--thread-policy file {policy} is not valid"))
        }
    }
}

/// A `--thread-policy` value whose first non-whitespace byte is `{` is inline
/// JSON; anything else is a path.
fn is_inline_policy(policy: &str) -> bool {
    policy.trim_start().starts_with('{')
}

/// Parse a thread policy and require a JSON object, the only shape piscem
/// accepts.
fn parse_policy_object(text: &str) -> anyhow::Result<()> {
    let value: serde_json::Value = serde_json::from_str(text).context("not valid JSON")?;
    anyhow::ensure!(
        value.is_object(),
        "a thread policy must be a JSON object, such as {FLEX_DECODE_THREAD_POLICY}"
    );
    Ok(())
}

/// Return a filesystem path for a thread-policy value. Inline JSON (a value
/// whose first non-whitespace byte is `{`) is written into `output_dir` and its
/// path returned; anything else is treated as an already-existing path. piscem's
/// `--thread-policy` accepts a path on every release simpleaf targets today, so
/// this keeps the Flex default (and any user-supplied inline value) working
/// without requiring a newer piscem. A path is passed through unchanged and
/// works with every piscem.
///
/// Inline JSON is checked for syntax only, so a typo fails here rather than
/// after piscem has loaded the index; piscem still checks the fields.
fn materialize_thread_policy(policy: &str, output_dir: &Path) -> anyhow::Result<PathBuf> {
    if is_inline_policy(policy) {
        parse_policy_object(policy)
            .with_context(|| format!("--thread-policy {policy} is not valid"))?;
        std::fs::create_dir_all(output_dir)?;
        let path = output_dir.join("thread_policy.json");
        std::fs::write(&path, policy)
            .with_context(|| format!("could not write thread policy to {}", path.display()))?;
        Ok(path)
    } else {
        Ok(PathBuf::from(policy))
    }
}

/// Options controlling SSHash's external minimizer sort during `piscem build`.
///
/// Flattened into both index-building subcommands. These matter most on HPC,
/// where `/tmp` may be small and the job runs under a memory cgroup.
#[derive(Args, Clone, Debug)]
pub struct PiscemBuildResourceOpts {
    /// Directory for SSHash's external minimizer-sort scratch files. This is a
    /// later, separate phase from the cDBG construction that `--work-dir`
    /// covers. Unset leaves piscem's default.
    #[arg(long, value_name = "DIR", help_heading = "Piscem Index Options")]
    pub tmp_dir: Option<PathBuf>,

    /// RAM ceiling, in GiB, for SSHash's external minimizer sort. A smaller
    /// value spills to disk sooner, trading peak memory for build time.
    ///
    /// The default of 8 is deliberately fixed rather than deferring to piscem,
    /// whose own default scales with the machine's total RAM and so makes peak
    /// index-build memory vary from host to host.
    #[arg(
        long,
        value_name = "GIB",
        default_value_t = 8,
        help_heading = "Piscem Index Options"
    )]
    pub ram_limit_gib: usize,
}

impl PiscemBuildResourceOpts {
    /// Append these options to a `piscem build` invocation.
    pub fn append_to(&self, cmd: &mut std::process::Command) {
        if let Some(ref dir) = self.tmp_dir {
            cmd.arg("--tmp-dir").arg(dir);
        }
        cmd.arg("--ram-limit-gib")
            .arg(self.ram_limit_gib.to_string());
    }
}

/// Collision policy for cell-barcode correction in alevin-fry.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellBarcodeCorrection {
    Unique,
    Frequency,
}

impl CellBarcodeCorrection {
    fn as_cli(self) -> &'static str {
        match self {
            Self::Unique => "unique",
            Self::Frequency => "frequency",
        }
    }
}

/// One-error barcode neighbourhood searched by alevin-fry.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarcodeNeighborhood {
    #[value(name = "hamming-1")]
    HammingOne,
    #[value(name = "substitution-or-shift-1")]
    SubstitutionOrShiftOne,
}

impl BarcodeNeighborhood {
    fn as_cli(self) -> &'static str {
        match self {
            Self::HammingOne => "hamming-1",
            Self::SubstitutionOrShiftOne => "substitution-or-shift-1",
        }
    }
}

/// Collision policy for sample/probe-barcode correction in alevin-fry.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleBarcodeCorrection {
    Exact,
    Unique,
    Frequency,
}

impl SampleBarcodeCorrection {
    fn as_cli(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Unique => "unique",
            Self::Frequency => "frequency",
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum LegacySampleCorrectionMode {
    Exact,
    #[value(name = "1-edit")]
    OneEdit,
}

fn confidence_parser(value: &str) -> Result<String, String> {
    let value = value.trim();
    let (numerator, denominator) = if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator
            .parse::<u64>()
            .map_err(|_| format!("invalid barcode-correction confidence {value:?}"))?;
        let denominator = denominator
            .parse::<u64>()
            .map_err(|_| format!("invalid barcode-correction confidence {value:?}"))?;
        (numerator, denominator)
    } else {
        let (whole, fractional) = value.split_once('.').unwrap_or((value, ""));
        if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("invalid barcode-correction confidence {value:?}"));
        }
        if !fractional.bytes().all(|byte| byte.is_ascii_digit()) || fractional.len() > 18 {
            return Err(format!("invalid barcode-correction confidence {value:?}"));
        }
        let denominator = 10_u64
            .checked_pow(fractional.len() as u32)
            .ok_or_else(|| "barcode-correction confidence is too precise".to_string())?;
        let whole = whole
            .parse::<u64>()
            .map_err(|_| format!("invalid barcode-correction confidence {value:?}"))?;
        let fractional = if fractional.is_empty() {
            0
        } else {
            fractional
                .parse::<u64>()
                .map_err(|_| format!("invalid barcode-correction confidence {value:?}"))?
        };
        let numerator = whole
            .checked_mul(denominator)
            .and_then(|whole| whole.checked_add(fractional))
            .ok_or_else(|| "barcode-correction confidence is too large".to_string())?;
        (numerator, denominator)
    };

    if denominator == 0 || numerator > denominator {
        return Err(format!(
            "barcode-correction confidence must be between zero and one (got {numerator}/{denominator})"
        ));
    }
    Ok(value.to_string())
}

fn memory_size_parser(value: &str) -> Result<String, String> {
    let value = value.trim();
    let split = value
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(value.len());
    let (number, suffix) = value.split_at(split);
    if number.is_empty() {
        return Err("memory size must start with a positive number".to_string());
    }
    let number = number
        .parse::<f64>()
        .map_err(|_| format!("invalid memory size {value:?}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err("memory size must be positive and finite".to_string());
    }
    let multiplier = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1_u64,
        "k" | "kb" => 1_000,
        "ki" | "kib" => 1_u64 << 10,
        "m" | "mb" => 1_000_000,
        "mi" | "mib" => 1_u64 << 20,
        "g" | "gb" => 1_000_000_000,
        "gi" | "gib" => 1_u64 << 30,
        "t" | "tb" => 1_000_000_000_000,
        "ti" | "tib" => 1_u64 << 40,
        other => return Err(format!("unsupported memory-size suffix {other:?}")),
    };
    if number * multiplier as f64 > u64::MAX as f64 {
        return Err("memory size exceeds the supported range".to_string());
    }
    Ok(value.to_string())
}

/// Optional cell-barcode overrides shared by RNA, multiplex RNA, and ATAC.
#[derive(Args, Clone, Debug, Default)]
pub struct CellBarcodeCorrectionOpts {
    /// Cell-barcode collision policy (inherited default: unique).
    #[arg(long, value_enum, help_heading = "Advanced Barcode Correction Options")]
    pub cell_bc_correction: Option<CellBarcodeCorrection>,

    /// One-error cell-barcode neighbourhood. When omitted, alevin-fry chooses
    /// the protocol/filter-specific default.
    #[arg(long, value_enum, help_heading = "Advanced Barcode Correction Options")]
    pub cell_bc_neighborhood: Option<BarcodeNeighborhood>,

    /// Frequency confidence as a decimal or exact fraction. The inherited
    /// default is 97.5% for RNA and 90% for ATAC.
    #[arg(
        long,
        value_name = "CONFIDENCE",
        value_parser = confidence_parser,
        help_heading = "Advanced Barcode Correction Options"
    )]
    pub cell_bc_confidence: Option<String>,
}

impl CellBarcodeCorrectionOpts {
    pub(crate) fn append_to(&self, command: &mut std::process::Command) {
        if let Some(policy) = self.cell_bc_correction {
            command.arg("--cell-bc-correction").arg(policy.as_cli());
        }
        if let Some(neighborhood) = self.cell_bc_neighborhood {
            command
                .arg("--cell-bc-neighborhood")
                .arg(neighborhood.as_cli());
        }
        if let Some(confidence) = &self.cell_bc_confidence {
            command.arg("--cell-bc-confidence").arg(confidence);
        }
    }
}

/// Per-chunk codec for the collated RAD, forwarded to `alevin-fry collate`.
///
/// The type default is [`CompressCodec::None`] (a `Default`-constructed opts set
/// forwards nothing); the *CLI* default is `lz4`, set on the `--compress` arg, so
/// a plain invocation compresses.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CompressCodec {
    /// lz4 (pure-Rust; always available in alevin-fry).
    Lz4,
    /// zstd (needs an alevin-fry built with the `zstd` feature).
    Zstd,
    /// No compression.
    #[default]
    None,
}

impl CompressCodec {
    /// The value forwarded as `--compress=<codec>`, or `None` when no `--compress`
    /// flag should be forwarded (uncompressed).
    fn as_collate_arg(self) -> Option<&'static str> {
        match self {
            CompressCodec::Lz4 => Some("lz4"),
            CompressCodec::Zstd => Some("zstd"),
            CompressCodec::None => Option::None,
        }
    }
}

/// Cell-calling algorithm forwarded to `alevin-fry call-cells --method`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallCellsMethodArg {
    /// Deterministic 3-axis joint caller (bimodal depth + DM MLE + optional USA f_U).
    Joint,
    /// Deterministic analytical EmptyDrops baseline (OrdMag knee + DM NLL rescue).
    #[value(name = "emptydrops")]
    EmptyDrops,
    /// Legacy v0.20.0 Zipf + Poissonized Bhattacharyya caller.
    #[value(name = "zipf-bhatt")]
    ZipfBhatt,
}

impl CallCellsMethodArg {
    pub(crate) fn as_cli(self) -> &'static str {
        match self {
            Self::Joint => "joint",
            Self::EmptyDrops => "emptydrops",
            Self::ZipfBhatt => "zipf-bhatt",
        }
    }
}

/// Optional post-quantification ambient-aware cell calling options forwarded to
/// `alevin-fry call-cells` (shared by `quant` and `multiplex-quant`).
#[derive(Args, Clone, Debug, Default)]
pub struct CallCellsOpts {
    /// Run post-quantification ambient-aware cell calling (`alevin-fry call-cells`)
    /// after quantification, writing outputs to `<output>/af_call_cells`.
    ///
    /// Works best with unfiltered permit lists (`--unfiltered-pl`). When combined
    /// with `--anndata-out`, also writes a filtered `<output>/af_call_cells/alevin/quants.h5ad`
    /// alongside the unfiltered `af_quant/alevin/quants.h5ad`.
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells: bool,

    /// Cell-calling method forwarded to `alevin-fry call-cells --method`
    /// (`joint`, `emptydrops`, or `zipf-bhatt`). Left unset, alevin-fry's default applies.
    #[arg(long, value_enum, help_heading = "Cell Calling Options")]
    pub call_cells_method: Option<CallCellsMethodArg>,

    /// Benjamini-Hochberg FDR threshold forwarded to `alevin-fry call-cells --fdr`.
    #[arg(long, value_name = "FDR", help_heading = "Cell Calling Options")]
    pub call_cells_fdr: Option<f64>,

    /// Minimum UMI total for rescue candidates, forwarded to `alevin-fry call-cells --min-rescue-umis`.
    #[arg(long, value_name = "MINUMIS", help_heading = "Cell Calling Options")]
    pub call_cells_min_rescue_umis: Option<f64>,

    /// Minimum excess Hellinger divergence from ambient RNA required for rescue,
    /// forwarded to `alevin-fry call-cells --min-rescue-h2`.
    #[arg(long, value_name = "MINH2", help_heading = "Cell Calling Options")]
    pub call_cells_min_rescue_h2: Option<f64>,

    /// Incorporate USA unspliced/(spliced+unspliced) nuclear fraction into snRNA
    /// soup pruning and sub-knee rescue (recommended for snRNA; requires USA-mode input).
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_use_nuclear_fraction: bool,

    /// Disable automatic per-sample stratification on multi-sample (e.g. Flex) matrices.
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_no_per_sample: bool,

    /// Disable above-knee ambient-soup plateau pruning.
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_no_prune: bool,

    /// Disable ambient-divergent rescue.
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_no_rescue: bool,

    /// Also write a filtered `alevin/quants_mat.{mtx,rows,cols}` inside `af_call_cells`
    /// containing only called cells (automatically enabled when `--anndata-out` is set).
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_write_filtered_mtx: bool,

    /// Override `alevin-fry call-cells` pre-filtered input safeguards (forwarded as `--force`;
    /// diagnostic warnings are still recorded in `call_cells.json`).
    #[arg(long, help_heading = "Cell Calling Options")]
    pub call_cells_force: bool,
}

impl CallCellsOpts {
    pub(crate) fn any_suboption_set(&self) -> bool {
        self.call_cells_method.is_some()
            || self.call_cells_fdr.is_some()
            || self.call_cells_min_rescue_umis.is_some()
            || self.call_cells_min_rescue_h2.is_some()
            || self.call_cells_use_nuclear_fraction
            || self.call_cells_no_per_sample
            || self.call_cells_no_prune
            || self.call_cells_no_rescue
            || self.call_cells_write_filtered_mtx
            || self.call_cells_force
    }

    pub(crate) fn validate_and_check_capabilities(
        &self,
        alevin_fry: Option<&std::path::Path>,
        caps: Option<&crate::utils::prog_utils::AlevinFryCapabilities>,
    ) -> anyhow::Result<()> {
        if !self.call_cells {
            if self.any_suboption_set() {
                anyhow::bail!(
                    "`--call-cells-*` options require `--call-cells` to enable post-quantification cell calling"
                );
            }
            return Ok(());
        }
        if let (Some(af), Some(caps)) = (alevin_fry, caps) {
            if !caps.call_cells {
                return Err(crate::utils::prog_utils::missing_alevin_fry_subcommand(
                    af,
                    "call-cells",
                ));
            }
            if self.call_cells_method.is_some() && !caps.call_cells_method {
                return Err(crate::utils::prog_utils::missing_alevin_fry_option(
                    af,
                    "call-cells",
                    "--method",
                ));
            }
            if self.call_cells_use_nuclear_fraction && !caps.call_cells_use_nuclear_fraction {
                return Err(crate::utils::prog_utils::missing_alevin_fry_option(
                    af,
                    "call-cells",
                    "--use-nuclear-fraction",
                ));
            }
            if self.call_cells_no_per_sample && !caps.call_cells_no_per_sample {
                return Err(crate::utils::prog_utils::missing_alevin_fry_option(
                    af,
                    "call-cells",
                    "--no-per-sample",
                ));
            }
            if self.call_cells_force && !caps.call_cells_force {
                return Err(crate::utils::prog_utils::missing_alevin_fry_option(
                    af,
                    "call-cells",
                    "--force",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn append_to(&self, command: &mut std::process::Command, anndata_out: bool) {
        if let Some(method) = self.call_cells_method {
            command.arg("--method").arg(method.as_cli());
        }
        if let Some(fdr) = self.call_cells_fdr {
            command.arg("--fdr").arg(fdr.to_string());
        }
        if let Some(min_umis) = self.call_cells_min_rescue_umis {
            command.arg("--min-rescue-umis").arg(min_umis.to_string());
        }
        if let Some(min_h2) = self.call_cells_min_rescue_h2 {
            command.arg("--min-rescue-h2").arg(min_h2.to_string());
        }
        if self.call_cells_use_nuclear_fraction {
            command.arg("--use-nuclear-fraction");
        }
        if self.call_cells_no_per_sample {
            command.arg("--no-per-sample");
        }
        if self.call_cells_no_prune {
            command.arg("--no-prune");
        }
        if self.call_cells_no_rescue {
            command.arg("--no-rescue");
        }
        if self.call_cells_force {
            command.arg("--force");
        }
        if self.call_cells_write_filtered_mtx || anndata_out {
            command.arg("--write-filtered-mtx");
        }
    }
}

/// Optional collation resource override shared by RNA workflows.
#[derive(Args, Clone, Debug, Default)]
pub struct CollationResourceOpts {
    /// Collation buffer budget (inherited default: 2 GiB).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = memory_size_parser,
        help_heading = "Advanced Resource Options"
    )]
    pub collate_memory_limit: Option<String>,

    /// Compress the collated RAD file with a per-chunk codec. Compression is ON
    /// by default (lz4); pass `--compress none` to disable it, or `--compress
    /// zstd` (needs an alevin-fry build with the `zstd` feature — otherwise
    /// alevin-fry rejects `zstd` when the collate step runs). `--compress` with
    /// no value also selects lz4. The per-chunk framing keeps the collated RAD
    /// chunk-seekable, so the parallel reader still engages.
    #[arg(
        long,
        value_name = "CODEC",
        value_enum,
        num_args = 0..=1,
        default_value = "lz4",
        default_missing_value = "lz4",
        help_heading = "Advanced Resource Options"
    )]
    pub compress: CompressCodec,
}

impl CollationResourceOpts {
    pub(crate) fn append_to(&self, command: &mut std::process::Command) {
        if let Some(memory_limit) = &self.collate_memory_limit {
            command.arg("--memory-limit").arg(memory_limit);
        }
        // Compression is on by default (lz4); `none` (and a Default-constructed
        // opts set) forwards no `--compress`, leaving the collate uncompressed.
        if let Some(codec) = self.compress.as_collate_arg() {
            command.arg(format!("--compress={codec}"));
        }
    }
}

/// Optional sample/probe-barcode overrides for multiplex RNA.
#[derive(Args, Clone, Debug, Default)]
pub struct SampleBarcodeCorrectionOpts {
    /// Sample-barcode correction policy (inherited default: exact).
    #[arg(long, value_enum, help_heading = "Advanced Barcode Correction Options")]
    pub sample_bc_correction: Option<SampleBarcodeCorrection>,

    /// Sample-barcode neighbourhood for non-exact correction (inherited
    /// default: Hamming-1).
    #[arg(long, value_enum, help_heading = "Advanced Barcode Correction Options")]
    pub sample_bc_neighborhood: Option<BarcodeNeighborhood>,

    /// Sample-Frequency confidence as a decimal or exact fraction (inherited
    /// default: 97.5%).
    #[arg(
        long,
        value_name = "CONFIDENCE",
        value_parser = confidence_parser,
        help_heading = "Advanced Barcode Correction Options"
    )]
    pub sample_bc_confidence: Option<String>,

    /// Deprecated compatibility alias for sample-barcode correction.
    #[arg(
        long,
        value_enum,
        hide = true,
        conflicts_with_all = ["sample_bc_correction", "sample_bc_neighborhood"]
    )]
    sample_correction_mode: Option<LegacySampleCorrectionMode>,
}

impl SampleBarcodeCorrectionOpts {
    pub(crate) fn append_to(&self, command: &mut std::process::Command) {
        match self.sample_correction_mode {
            Some(LegacySampleCorrectionMode::Exact) => {
                command.arg("--sample-bc-correction").arg("exact");
            }
            Some(LegacySampleCorrectionMode::OneEdit) => {
                command
                    .arg("--sample-bc-correction")
                    .arg("unique")
                    .arg("--sample-bc-neighborhood")
                    .arg("substitution-or-shift-1");
            }
            None => {
                if let Some(policy) = self.sample_bc_correction {
                    command.arg("--sample-bc-correction").arg(policy.as_cli());
                }
                if let Some(neighborhood) = self.sample_bc_neighborhood {
                    command
                        .arg("--sample-bc-neighborhood")
                        .arg(neighborhood.as_cli());
                }
            }
        }
        if let Some(confidence) = &self.sample_bc_confidence {
            command.arg("--sample-bc-confidence").arg(confidence);
        }
    }
}

/// Resource controls used only by deferred sample-Frequency GPL correction.
#[derive(Args, Clone, Debug, Default)]
pub struct GplResourceOpts {
    /// Deferred GPL buffer budget (inherited default: 512 MiB).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = memory_size_parser,
        help_heading = "Advanced Resource Options"
    )]
    pub gpl_memory_limit: Option<String>,

    /// Temporary directory for compressed GPL correction runs (inherited
    /// default: the GPL output directory).
    #[arg(long, value_name = "DIR", help_heading = "Advanced Resource Options")]
    pub gpl_tmp_dir: Option<PathBuf>,
}

impl GplResourceOpts {
    pub(crate) fn append_to(&self, command: &mut std::process::Command) {
        if let Some(memory_limit) = &self.gpl_memory_limit {
            command.arg("--memory-limit").arg(memory_limit);
        }
        if let Some(tmp_dir) = &self.gpl_tmp_dir {
            command.arg("--tmp-dir").arg(tmp_dir);
        }
    }
}

/// The type of references we might create
/// to map against for quantification with
/// alevin-fry.
#[derive(Clone, Debug)]
pub enum ReferenceType {
    /// The spliced + intronic (splici) reference
    SplicedIntronic,
    /// The spliced + unspliced (splicu) reference
    SplicedUnspliced,
}

fn ref_type_parser(s: &str) -> Result<ReferenceType, String> {
    match s {
        "spliced+intronic" | "splici" => Ok(ReferenceType::SplicedIntronic),
        "spliced+unspliced" | "spliceu" => Ok(ReferenceType::SplicedUnspliced),
        t => Err(format!("Do not recognize reference type {}", t)),
    }
}

#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
#[command(group(
    ArgGroup::new("filter")
    .required(true)
    .args(["expect_cells", "explicit_pl", "forced_cells", "knee", "unfiltered_pl"])
))]
#[command(group(
    ArgGroup::new("input-type")
    .required(true)
    .args(["index", "map_dir"])
))]
pub struct MapQuantOpts {
    /// The name of a registered chemistry, `auto` to detect the chemistry from
    /// the reads via `tussl-chemistry`, or a quoted string representing a
    /// custom geometry specification.
    #[arg(short, long)]
    pub chemistry: String,

    /// When `--chemistry auto` is used, allow proceeding on Medium-confidence
    /// detection (by default only High confidence is accepted automatically).
    #[arg(long, hide_short_help = true)]
    pub auto_allow_medium: bool,

    /// Optional explicit directory holding `tussl-chemistry` whitelists for
    /// `--chemistry auto` (defaults to `$ALEVIN_FRY_HOME/tchem_whitelists/`).
    #[arg(long, hide_short_help = true, value_name = "DIR")]
    pub tchem_whitelist_dir: Option<PathBuf>,

    /// Path to the output directory
    #[arg(short, long)]
    pub output: PathBuf,

    /// Number of threads to use when running. Values below two warn and use two.
    #[arg(short, long, default_value_t = 16)]
    pub threads: u32,

    /// Path to a folder containing the index files
    #[arg(
        short = 'i',
        long = "index",
        help_heading = "Mapping Options",
        requires_ifs([
            (ArgPredicate::IsPresent, "reads1"),
            (ArgPredicate::IsPresent, "reads2")
        ])
    )]
    pub index: Option<PathBuf>,

    /// Comma-separated list of paths to read 1 files. The order must match the read 2 files.
    #[arg(
        short = '1',
        long = "reads1",
        help_heading = "Mapping Options",
        value_delimiter = ',',
        requires = "index",
        conflicts_with = "map_dir"
    )]
    pub reads1: Option<Vec<PathBuf>>,

    /// Comma-separated list of paths to read 2 files. The order must match the read 1 files.
    #[arg(
        short = '2',
        long = "reads2",
        help_heading = "Mapping Options",
        value_delimiter = ',',
        requires = "index",
        conflicts_with = "map_dir"
    )]
    pub reads2: Option<Vec<PathBuf>>,

    /// Deprecated no-op retained for backward compatibility.
    #[arg(long = "use-piscem", requires = "index", hide = true)]
    pub use_piscem: bool,

    /// Enable structural constraints when mapping
    #[arg(long, help_heading = "Piscem Mapping Options")]
    pub struct_constraints: bool,

    /// Record the position of each mapped read in the RAD file.
    ///
    /// alevin-fry detects the positional record type from the RAD header and
    /// adapts automatically, so no downstream option needs to change. The RAD
    /// file is larger. Not available for `multiplex-quant`: there is no
    /// multi-barcode positional record type, and the multi-barcode layout takes
    /// precedence when the record type is resolved.
    #[arg(long, help_heading = "Piscem Mapping Options")]
    pub with_position: bool,

    /// Skip checking of the equivalence classes of k-mers that were too ambiguous to be otherwise
    /// considered (passing this flag can speed up mapping slightly, but may reduce specificity)
    #[arg(
        long,
        conflicts_with = "max_ec_card",
        help_heading = "Piscem Mapping Options"
    )]
    pub ignore_ambig_hits: bool,

    /// Do not consider poison k-mers, even if the underlying index contains them. In this case,
    /// the mapping results will be identical to those obtained as if no poison table was added to
    /// the index.
    #[arg(long, help_heading = "Piscem Mapping Options")]
    pub no_poison: bool,

    /// The skipping strategy to use for k-mer collection
    #[arg(long,
        default_value = &DefaultParams::SKIPPING_STRATEGY,
        value_parser = clap::builder::PossibleValuesParser::new(["permissive", "strict"]),
        help_heading = "Piscem Mapping Options")]
    pub skipping_strategy: String,

    /// Determines the maximum cardinality equivalence class
    /// (number of (txp, orientation status) pairs) to examine (cannot be used with
    /// --ignore-ambig-hits).
    #[arg(
        long,
        default_value_t = DefaultParams::MAX_EC_CARD,
        conflicts_with = "ignore_ambig_hits",
        help_heading = "Piscem Mapping Options")]
    pub max_ec_card: u32,

    /// In the first pass, consider only collected and matched k-mers of a read having <= --max-hit-occ hits.
    #[arg(long,
        default_value_t = DefaultParams::MAX_HIT_OCC,
        help_heading = "Piscem Mapping Options")]
    pub max_hit_occ: u32,

    /// If all collected and matched k-mers of a read have > --max-hit-occ hits, then make a second pass and consider k-mers
    /// having <= --max-hit-occ-recover hits.
    #[arg(long,
        default_value_t = DefaultParams::MAX_HIT_OCC_RECOVER,
        help_heading = "Piscem Mapping Options")]
    pub max_hit_occ_recover: u32,

    /// Threshold for discarding reads with too many mappings
    #[arg(long,
        default_value_t = DefaultParams::MAX_READ_OCC,
        help_heading = "Piscem Mapping Options")]
    pub max_read_occ: u32,

    /// Piscem dictionary backend to use at map time: `auto` (default, honors the
    /// index's embedded choice), `sshash`, or `tiny`.
    #[arg(
        long,
        value_enum,
        default_value_t = PiscemDict::Auto,
        help_heading = "Piscem Mapping Options"
    )]
    pub dict: PiscemDict,

    #[command(flatten)]
    pub decode: PiscemDecoderOpts,

    /// Path to a mapped output directory containing a RAD file to skip mapping
    #[arg(long = "map-dir", conflicts_with_all = ["index", "reads1", "reads2"], help_heading = "Mapping Options")]
    pub map_dir: Option<PathBuf>,

    /// Use knee filtering mode
    #[arg(short, long, help_heading = "Permit List Generation Options")]
    pub knee: bool,

    /// Use unfiltered permit list
    #[arg(short, long, help_heading = "Permit List Generation Options")]
    pub unfiltered_pl: Option<Option<PathBuf>>,

    /// Use forced number of cells
    #[arg(short, long, help_heading = "Permit List Generation Options")]
    pub forced_cells: Option<usize>,

    /// Use a filtered, explicit permit list
    #[arg(short = 'x', long, help_heading = "Permit List Generation Options")]
    pub explicit_pl: Option<PathBuf>,

    /// Use expected number of cells
    #[arg(short, long, help_heading = "Permit List Generation Options")]
    pub expect_cells: Option<usize>,

    /// The expected direction/orientation of alignments in the chemistry being processed. If
    /// not provided, will default to `fw` for 10xv2/10xv3, otherwise `both`.
    #[arg(short = 'd', long, help_heading="Permit List Generation Options", value_parser = clap::builder::PossibleValuesParser::new(["fw", "rc", "both"]))]
    pub expected_ori: Option<String>,

    /// Minimum read count threshold for a cell to be retained/processed; only use with --unfiltered-pl
    #[arg(
        long,
        help_heading = "Permit List Generation Options",
        default_value_t = 10
    )]
    pub min_reads: usize,

    #[command(flatten)]
    pub cell_correction: CellBarcodeCorrectionOpts,

    #[command(flatten)]
    pub collation_resources: CollationResourceOpts,

    /// Path to a transcript to gene map file
    #[arg(short = 'm', long, help_heading = "UMI Resolution Options")]
    pub t2g_map: Option<PathBuf>,

    /// UMI resolution mode
    #[arg(short, long, help_heading = "UMI Resolution Options", value_parser = clap::builder::PossibleValuesParser::new(["cr-like", "cr-like-em", "parsimony", "parsimony-em", "parsimony-gene", "parsimony-gene-em"]))]
    pub resolution: String,

    /// Cells with fewer than this many reads are resolved by alevin-fry's
    /// tiny-cell fast path, which applies `cr-like` (winner-take-all) semantics
    /// regardless of `--resolution`. Pass 0 to resolve every cell with the
    /// requested strategy.
    ///
    /// Left unset, alevin-fry's own default applies.
    #[arg(long, value_name = "N", help_heading = "UMI Resolution Options")]
    pub small_thresh: Option<usize>,

    /// UMI edit distance (0 or 1), forwarded to alevin-fry as `--umi-edit-dist`.
    ///
    /// With `cr-like` or `cr-like-em`, 1 merges UMIs of the same cell and
    /// feature that differ at one position before resolution, as Cell Ranger
    /// does. That correction is not available in USA mode (a 3-column t2g
    /// map), and it turns off alevin-fry's small-cell fast path, so
    /// `--small-thresh` has no effect. With the `parsimony` strategies, 1 links
    /// UMIs one mismatch apart in the UMI graph and 0 links only identical
    /// ones.
    ///
    /// Left unset, alevin-fry's own default applies (0 for `cr-like` and
    /// `cr-like-em`, 1 for the `parsimony` strategies).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(..=1),
        help_heading = "UMI Resolution Options"
    )]
    pub umi_edit_dist: Option<u32>,

    /// Generate an anndata (h5ad format) count matrix from the standard (matrix-market format)
    /// output.
    #[arg(long, help_heading = "Output Options")]
    pub anndata_out: bool,

    /// Also write alevin-fry's molecule table (`alevin/molecules.parquet`): one row per resolved
    /// molecule (cell barcode, UMI, feature, supporting reads, status), before molecules are
    /// summed into the count matrix.
    ///
    /// Requires an alevin-fry whose `quant` has `--dump-molecules`; simpleaf checks this before
    /// any work starts.
    #[arg(long, help_heading = "Output Options")]
    pub dump_molecules: bool,

    #[command(flatten)]
    pub call_cells: CallCellsOpts,
}

#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
#[command(group(
        ArgGroup::new("reftype")
        .required(true)
        .args(["fasta", "ref_seq", "probe_csv", "feature_csv"])
))]
pub struct IndexOpts {
    /// Specify whether an expanded reference, spliced+intronic (or splici) or spliced+unspliced (or spliceu), should be built
    #[arg(long, help_heading="Expanded Reference Options", display_order = 1, default_value = "spliced+intronic", value_parser = ref_type_parser)]
    pub ref_type: ReferenceType,

    /// Path to a reference genome to be used for the expanded reference construction
    #[arg(short, long, help_heading="Expanded Reference Options", display_order = 2, 
              requires_ifs([
                (ArgPredicate::IsPresent, "gtf") 
              ]),
              conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"])]
    pub fasta: Option<PathBuf>,

    /// Path to a reference GTF/GFF3 file to be used for the expanded reference construction
    #[arg(
        short,
        long,
        help_heading = "Expanded Reference Options",
        display_order = 3,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"]
    )]
    pub gtf: Option<PathBuf>,

    /// Denotes that the input annotation is a GFF3 (instead of GTF) file
    #[arg(
        long,
        display_order = 4,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"]
    )]
    pub gff3_format: bool,

    /// The Read length used in roers to add flanking lengths to intronic sequences
    #[arg(
        short,
        long,
        help_heading = "Expanded Reference Options",
        display_order = 5,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"],
        default_value_t = 91,
        hide_default_value = true
    )]
    pub rlen: i64,

    /// Deprecated no-op retained for backward compatibility.
    #[arg(long = "use-piscem", hide = true)]
    pub use_piscem: bool,

    /// Deduplicate identical sequences in roers when building the expanded reference
    #[arg(
        long = "dedup",
        help_heading = "Expanded Reference Options",
        display_order = 6,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"]
    )]
    pub dedup: bool,

    /// Path to a FASTA file containing reference sequences to directly build index on, and avoid expanded reference construction
    #[arg(long, alias = "refseq", help_heading = "Direct Reference Options", display_order = 7,
              conflicts_with_all = ["dedup", "unspliced", "spliced", "rlen", "gtf", "fasta", "feature_csv", "probe_csv"])]
    pub ref_seq: Option<PathBuf>,

    /// Path to a FASTA file with extra spliced sequence to add to the index
    #[arg(
        long,
        help_heading = "Expanded Reference Options",
        display_order = 8,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"]
    )]
    pub spliced: Option<PathBuf>,

    /// Path to a FASTA file with extra unspliced sequence to add to the index
    #[arg(
        long,
        help_heading = "Expanded Reference Options",
        display_order = 9,
        requires = "fasta",
        conflicts_with_all = ["ref_seq", "feature_csv", "probe_csv"]
    )]
    pub unspliced: Option<PathBuf>,

    /// Minimizer length to be used to construct the piscem index (must be < k)
    #[arg(
        short = 'm',
        long = "minimizer-length",
        default_value_t = 19,
        help_heading = "Piscem Index Options",
        display_order = 2
    )]
    pub minimizer_length: u32,

    /// Paths to decoy sequence FASTA files used to insert poison
    /// k-mer information into the index.
    #[arg(
        long,
        help_heading = "Piscem Index Options",
        value_delimiter = ',',
        display_order = 3
    )]
    pub decoy_paths: Option<Vec<PathBuf>>,

    /// The seed value to use in SSHash index construction
    /// (try changing this in the rare event index build fails).
    #[arg(
        long = "seed",
        help_heading = "Piscem Index Options",
        default_value_t = 1,
        display_order = 4
    )]
    pub hash_seed: u64,

    /// The working directory where temporary files should be placed
    #[arg(
        long = "work-dir",
        help_heading = "Piscem Index Options",
        default_value = "./workdir.noindex",
        display_order = 5
    )]
    pub work_dir: PathBuf,

    /// Path to output directory (will be created if it doesn't exist)
    #[arg(short, long, display_order = 1)]
    pub output: PathBuf,

    /// Overwrite existing files if the output directory is already populated
    #[arg(long, display_order = 6)]
    pub overwrite: bool,

    /// Piscem dictionary backend: `auto` (default, emits Tiny artifacts for
    /// small references), `sshash` (compact), or `tiny` (fast-path).
    #[arg(
        long,
        value_enum,
        default_value_t = PiscemDict::Auto,
        help_heading = "Piscem Index Options",
        display_order = 7
    )]
    pub dict: PiscemDict,

    #[command(flatten)]
    pub build_resources: PiscemBuildResourceOpts,

    /// Number of threads to use when running
    #[arg(short, long, default_value_t = 16, display_order = 2)]
    pub threads: u32,

    /// The value of k to be used to construct the index
    #[arg(
        short = 'k',
        long = "kmer-length",
        default_value_t = 31,
        display_order = 3
    )]
    pub kmer_length: u32,

    /// Keep duplicated identical sequences when constructing the index
    #[arg(long, display_order = 4)]
    pub keep_duplicates: bool,

    /// Path to a CSV file containing probe sequences to use for direct reference indexing. The file must follow the format of 10x Probe Set Reference v2 CSV, containing four mandatory columns: gene_id, probe_seq, probe_id, and included (TRUE or FALSE), and an optional column: region (spliced or unspliced).
    #[arg(long, help_heading = "Direct Reference Options", display_order = 7,
    conflicts_with_all = ["dedup", "unspliced", "spliced", "rlen", "gtf", "fasta", "ref_seq", "feature_csv"])]
    pub probe_csv: Option<PathBuf>,

    /// How probes flagged `included = FALSE` in `--probe-csv` are treated. `decoy` (default) indexes their sequences as piscem decoys (alongside any `--decoy-paths`) so reads from an excluded probe are recognised and discarded rather than mis-assigned to a retained probe; `ignore` drops them from the reference entirely. Excluded probes are never quantified in either mode. Has no effect on other reference types.
    #[arg(
        long,
        value_enum,
        default_value_t = crate::utils::probe_utils::ExcludedProbeMode::Decoy,
        help_heading = "Direct Reference Options",
        display_order = 8
    )]
    pub excluded_probes: crate::utils::probe_utils::ExcludedProbeMode,

    /// Path to a CSV file containing feature barcode sequences to use for direct reference indexing. The file must follow the format of 10x Feature Reference CSV. Currently, only three columns are used: id, name, and sequence.
    #[arg(long, help_heading = "Direct Reference Options", display_order = 7,
    conflicts_with_all = ["dedup", "unspliced", "spliced", "rlen", "gtf", "fasta", "ref_seq", "probe_csv"])]
    pub feature_csv: Option<PathBuf>,
}

/// Remove chemistries from the local chemistry registry
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
pub struct ChemistryRemoveOpts {
    /// A chemistry name or a regex pattern matching the names of chemistries in the registry to remove
    #[arg(short, long)]
    pub name: String,
    /// Print the chemistries that would be removed without removing them
    #[arg(short, long)]
    pub dry_run: bool,
}

/// Download the permit list files for registered chemistries
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
pub struct ChemistryFetchOpts {
    /// A comma-separated list of chemistry names to fetch (or a *single* regex pattern for matching multiple chemistries). Use '.*' to fetch for all registered chemistries.
    #[arg(short, long, required = true, value_delimiter = ',')]
    pub name: Vec<String>,
    /// Print the permit list file(s) that will be downloaded without downloading them
    #[arg(short, long)]
    pub dry_run: bool,
}

/// Remove cached permit list files that do not belong to any registered chemistries
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = false)]
pub struct ChemistryCleanOpts {
    /// Print the permit list file(s) that will be removed without removing them
    #[arg(short, long)]
    pub dry_run: bool,
}

/// Look up chemistries in the local registry and print the details
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
pub struct ChemistryLookupOpts {
    /// The name of a registered chemistry, or a regex pattern for matching registered chemistries' names.
    #[arg(short, long)]
    pub name: String,
}

/// Add a new or update an existing chemistry in the local registry
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true, disable_version_flag = true)]
pub struct ChemistryAddOpts {
    /// The name to give to the chemistry
    #[arg(short, long)]
    pub name: String,
    /// A quoted string representing the geometry to which the chemistry maps
    #[arg(short, long, required_unless_present = "from_json")]
    pub geometry: Option<String>,
    /// The direction of the first (most upstream) mappable biological sequence.
    #[arg(short, long, required_unless_present = "from_json", value_parser = clap::builder::PossibleValuesParser::new(["fw", "rc", "both"]))]
    pub expected_ori: Option<String>,
    /// The (fully-qualified) path to a local permit list file that will be copied into
    /// the ALEVIN_FRY_HOME directory for future use.
    #[arg(long)]
    pub local_url: Option<PathBuf>,
    /// The url of a remote file that will be downloaded (on demand)
    /// to provide a permit list for use with this chemistry. This file
    /// should be obtainable with the equivalent of `wget <local-url>`.
    /// The file will only be downloaded the first time it is needed and
    /// will be locally cached in ALEVIN_FRY_HOME after that.
    #[arg(long)]
    pub remote_url: Option<String>,
    /// A semver format version tag,
    /// e.g., `0.1.0`, indicating the
    /// version of the chemistry definition.
    /// To update a registered chemistry,
    /// please provide a higher version number,
    /// e.g., `0.2.0`.
    #[arg(long, default_value = "0.0.0")]
    pub version: Option<String>,
    /// Instead of providing the chemistry directly on the command line, use the
    /// chemistry definition provided in the provided JSON file. This JSON file
    /// can be local or remote, but it must contain a valid JSON object with the
    /// provided `--name` as the key of the chemistry you wish to add.
    #[arg(long)]
    pub from_json: Option<String>,
}

/// Update the local chemistry registry according to the upstream repository
#[derive(Args, Clone, Debug)]
#[command(disable_version_flag = true)]
pub struct ChemistryRefreshOpts {
    /// overwrite existing chemistries even if the versions aren't newer
    #[arg(short, long)]
    pub force: bool,
    /// print the chemistries that will be added or updated without
    /// modifying the local registry.
    #[arg(short, long)]
    pub dry_run: bool,
}

/// Detect the single-cell chemistry and read layout from sample FASTQ files
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
pub struct ChemistryDetectOpts {
    /// Path to read 1 FASTQ file (plain or gzipped)
    #[arg(short = '1', long)]
    pub reads1: PathBuf,
    /// Optional path to read 2 FASTQ file (plain or gzipped)
    #[arg(short = '2', long)]
    pub reads2: Option<PathBuf>,
    /// Number of reads to sample from each file
    #[arg(long, default_value_t = tussl_chemistry::SAMPLE_READS_DEFAULT)]
    pub sample_reads: usize,
    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
    /// Include all candidate layouts in human-readable text output
    #[arg(long)]
    pub all: bool,
    /// Optional explicit directory holding `tussl-chemistry` whitelists
    /// (defaults to `$ALEVIN_FRY_HOME/tchem_whitelists/`)
    #[arg(long, value_name = "DIR")]
    pub whitelist_dir: Option<PathBuf>,
    /// Opt-in experimental fallback: if no known chemistry matches
    /// (`Verdict::NoMatch`), run reference-free CLPA + squared Cohen's kappa
    /// blind discovery on paired-end reads to propose candidate CB/UMI/linker
    /// spans. Never overrides a known chemistry match.
    #[arg(long)]
    pub blind_discover: bool,
}

#[derive(Debug, Subcommand)]
#[command(arg_required_else_help = true)]
pub enum ChemistryCommand {
    Refresh(ChemistryRefreshOpts),
    Add(ChemistryAddOpts),
    Remove(ChemistryRemoveOpts),
    Clean(ChemistryCleanOpts),
    Lookup(ChemistryLookupOpts),
    Fetch(ChemistryFetchOpts),
    Detect(ChemistryDetectOpts),
}

#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = false)]
pub struct SetPathOpts {
    /// path to piscem to use
    #[arg(short, long)]
    piscem: Option<PathBuf>,
    /// path to alevin-fry to use
    #[arg(short, long)]
    alevin_fry: Option<PathBuf>,
    /// path to macs3 to use
    #[arg(short, long)]
    macs: Option<PathBuf>,
}

/// Options for the `multiplex-quant` subcommand — multiplexed sample quantification.
///
/// This command handles the complete multiplexed pipeline: reference index building
/// (from probe set or pre-built), mapping, barcode correction (cell + sample),
/// hierarchical collation, and quantification with sample-prefixed output.
#[derive(Args, Clone, Debug)]
#[command(arg_required_else_help = true)]
pub struct MultiplexQuantOpts {
    /// Chemistry name (e.g. 10x-flexv1-gex-3p). Provides defaults for geometry,
    /// cell BC whitelist, sample BC list, and probe set. All can be overridden
    /// individually. If omitted, --geometry and --cell-bc-list are required.
    #[arg(short, long)]
    pub chemistry: Option<String>,

    /// Override the read geometry string (for example,
    /// `1{b[16]u[12]x[0-3]hamming(f[TTGCTAGGACCG],1)s[10]x:}2{r:}`).
    #[arg(short, long)]
    pub geometry: Option<String>,

    /// Target organism for automatic probe set selection
    #[arg(long, value_enum)]
    pub organism: Option<crate::utils::chem_utils::Organism>,

    /// Path to cell barcode whitelist (one barcode per line, overrides chemistry default)
    #[arg(long)]
    pub cell_bc_list: Option<PathBuf>,

    /// Expected read orientation (case-insensitive; `either` is also accepted,
    /// as a synonym for `both`)
    #[arg(long, default_value = "both", ignore_case = true,
        value_parser = clap::builder::PossibleValuesParser::new([
            clap::builder::PossibleValue::new("fw"),
            clap::builder::PossibleValue::new("rc"),
            clap::builder::PossibleValue::new("both").alias("either"),
        ]))]
    pub expected_ori: String,

    /// Sample barcode orientation: `forward` (whitelist matches read as-is) or
    /// `reverse` (reverse-complement the whitelist before lookup). Overrides
    /// the chemistry preset's `sample_bc_ori` when set. Useful for cycle-plan
    /// variants (e.g. 10x Flex Configuration B) where the sample BC is read
    /// off the opposite strand from the canonical preset. Vocabulary matches
    /// the preset JSON and alevin-fry's `--sample-bc-ori`.
    #[arg(long,
        value_parser = clap::builder::PossibleValuesParser::new(["forward", "reverse"]))]
    pub sample_bc_ori: Option<String>,

    #[command(flatten)]
    pub cell_correction: CellBarcodeCorrectionOpts,

    #[command(flatten)]
    pub sample_correction: SampleBarcodeCorrectionOpts,

    #[command(flatten)]
    pub gpl_resources: GplResourceOpts,

    #[command(flatten)]
    pub collation_resources: CollationResourceOpts,

    /// Path to output directory
    #[arg(short, long)]
    pub output: PathBuf,

    /// Number of threads to use. Values below two warn and use two.
    #[arg(short, long, default_value_t = 16)]
    pub threads: u32,

    /// Path to pre-built probe index (overrides auto-build)
    #[arg(short = 'i', long, help_heading = "Mapping Options")]
    pub index: Option<PathBuf>,

    /// Path to probe set CSV or FASTA (overrides auto-download).
    /// If a CSV is provided, it is converted to FASTA and a t2g map
    /// is generated automatically.
    #[arg(long, help_heading = "Probe Set Options")]
    pub probe_set: Option<PathBuf>,

    /// How probes flagged `included = FALSE` in a probe set CSV are treated when
    /// simpleaf builds the probe index. `decoy` (default) indexes their sequences
    /// as piscem decoys so reads from an excluded probe are recognised and
    /// discarded instead of being mis-assigned to a retained probe; `ignore`
    /// drops them from the reference entirely. Excluded probes are never
    /// quantified in either mode. Has no effect on a pre-built `--index`.
    #[arg(
        long,
        value_enum,
        default_value_t = crate::utils::probe_utils::ExcludedProbeMode::Decoy,
        help_heading = "Probe Set Options"
    )]
    pub excluded_probes: crate::utils::probe_utils::ExcludedProbeMode,

    /// Path to a transcript-to-gene map file. Use this instead of --probe-set
    /// when working with a transcriptome reference rather than a probe set.
    #[arg(short = 'm', long, help_heading = "Reference Options")]
    pub t2g_map: Option<PathBuf>,

    /// Resolve expression separately into spliced and unspliced counts (USA mode).
    /// Requires splicing-aware probe annotations: either a probe CSV with a
    /// `region` column (`spliced` / `unspliced`) or a pre-built index with an
    /// adjacent 3-column t2g file. By default, expression is grouped at the gene
    /// level.
    ///
    /// USA mode resolves over genes, so a probe-set reference is quantified by
    /// `quant` rather than per probe by `quant-probe`, which rejects a 3-column
    /// map. `--probe-mtx` is therefore not available with `--usa`.
    #[arg(long, help_heading = "Reference Options")]
    pub usa: bool,

    /// Quantify per gene with alevin-fry's `quant`, even for a probe-set
    /// reference, which is otherwise quantified per probe by `quant-probe`.
    ///
    /// Counts differ slightly between the two. Over probes, a UMI whose reads
    /// do not single out one probe of its gene (they tie between two of its
    /// probes, or every read matches both) has no winning probe: `cr-like`
    /// drops it and the EM strategies divide it between those probes, while
    /// the gene axis counts it once. Pass this, together with
    /// `--excluded-probes ignore`, to reproduce a run made before per-probe
    /// quantification and excluded-probe decoys became the defaults. `--probe-mtx` is not
    /// available with it, since only `quant-probe` writes that matrix.
    #[arg(long, help_heading = "Quantification Options")]
    pub gene_level: bool,

    /// Path to sample/probe barcode file with rotation mapping
    /// (overrides auto-download). 3-column TSV: observed, canonical, sample_name.
    #[arg(long, help_heading = "Reference Options")]
    pub sample_bc_list: Option<PathBuf>,

    /// Select and name a subset of the chemistry's samples without hand-writing
    /// barcodes. TSV mapping a registry sample id to your name, one per line
    /// (e.g. `BC001<TAB>kidney`); a single-column line keeps the registry id as
    /// the name. The barcode sequences — every spelling — always come from the
    /// chemistry's registry list, so omitting a spelling (the usual cause of
    /// silent demultiplexing loss) is impossible. Requires --chemistry; cannot be
    /// combined with --sample-bc-list.
    #[arg(
        long,
        value_name = "SHEET",
        conflicts_with = "sample_bc_list",
        help_heading = "Reference Options"
    )]
    pub samples: Option<PathBuf>,

    /// Comma-separated list of R1 FASTQ files
    #[arg(
        short = '1',
        long,
        required = true,
        value_delimiter = ',',
        help_heading = "Mapping Options"
    )]
    pub reads1: Vec<PathBuf>,

    /// Comma-separated list of R2 FASTQ files
    #[arg(
        short = '2',
        long,
        required = true,
        value_delimiter = ',',
        help_heading = "Mapping Options"
    )]
    pub reads2: Vec<PathBuf>,

    /// UMI resolution mode
    ///
    /// `parsimony-gene` and `parsimony-gene-em` build equivalence classes with
    /// reads already projected to genes, so no per-probe assignment survives to
    /// sum. They are not available where a probe-set reference is quantified per
    /// probe: use `parsimony` or `parsimony-em`, or pass `--gene-level`.
    #[arg(short, long, default_value = "cr-like",
        help_heading = "Quantification Options",
        value_parser = clap::builder::PossibleValuesParser::new([
            "cr-like", "cr-like-em", "parsimony", "parsimony-em",
            "parsimony-gene", "parsimony-gene-em"
        ]))]
    pub resolution: String,

    /// Cells with fewer than this many reads are resolved by alevin-fry's
    /// tiny-cell fast path, which applies `cr-like` (winner-take-all) semantics
    /// regardless of `--resolution`. Pass 0 to resolve every cell with the
    /// requested strategy.
    ///
    /// Left unset, alevin-fry's own default applies.
    #[arg(long, value_name = "N", help_heading = "Quantification Options")]
    pub small_thresh: Option<usize>,

    /// UMI edit distance (0 or 1), forwarded to alevin-fry as `--umi-edit-dist`.
    ///
    /// With `cr-like` or `cr-like-em`, 1 merges UMIs of the same cell and
    /// feature that differ at one position before resolution, as Cell Ranger
    /// does. That correction is not available with `--usa`, and it turns off
    /// alevin-fry's small-cell fast path, so `--small-thresh` has no effect.
    /// With the `parsimony` strategies, 1 links UMIs one mismatch apart in the
    /// UMI graph and 0 links only identical ones.
    ///
    /// Left unset, alevin-fry's own default applies (0 for `cr-like` and
    /// `cr-like-em`, 1 for the `parsimony` strategies).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(..=1),
        help_heading = "Quantification Options"
    )]
    pub umi_edit_dist: Option<u32>,

    /// k-mer length for probe index building
    #[arg(long, default_value_t = 23, help_heading = "Probe Set Options")]
    pub kmer_length: usize,

    /// The skipping strategy to use for k-mer collection
    #[arg(long,
        default_value = "permissive",
        value_parser = clap::builder::PossibleValuesParser::new(["permissive", "strict"]),
        help_heading = "Piscem Mapping Options")]
    pub skipping_strategy: String,

    /// Enable structural constraints when mapping
    #[arg(long, help_heading = "Piscem Mapping Options")]
    pub struct_constraints: bool,

    /// Maximum cardinality equivalence class to examine
    #[arg(long, default_value_t = DefaultParams::MAX_EC_CARD, help_heading = "Piscem Mapping Options")]
    pub max_ec_card: u32,

    /// Piscem dictionary backend: `auto` (default), `sshash`, or `tiny`. Applies
    /// both to the auto-built probe index (build time) and to map-sc (map time).
    #[arg(
        long,
        value_enum,
        default_value_t = PiscemDict::Auto,
        help_heading = "Piscem Mapping Options"
    )]
    pub dict: PiscemDict,

    #[command(flatten)]
    pub decode: PiscemDecoderOpts,

    /// Minimum read count threshold for unfiltered permit list
    #[arg(long, default_value_t = 10, help_heading = "Permit List Options")]
    pub min_reads: usize,

    /// Generate an anndata (h5ad format) count matrix from the standard (matrix-market format) output
    ///
    /// With `--probe-mtx`, also write the probe matrix as `alevin/probe_quants.h5ad`.
    #[arg(long, help_heading = "Output Options")]
    pub anndata_out: bool,

    /// Also write alevin-fry's molecule table (`alevin/molecules.parquet`): one row per resolved
    /// molecule (cell barcode, UMI, feature, supporting reads, status), before molecules are
    /// summed into the count matrix.
    ///
    /// Requires an alevin-fry whose `quant-probe` (or `quant`, for a run quantified per gene)
    /// has `--dump-molecules`; simpleaf checks this before any work starts.
    #[arg(long, help_heading = "Output Options")]
    pub dump_molecules: bool,

    /// Also write the probe x cell count matrix that the gene matrix is summed from
    /// (`alevin/probe_quants_mat.mtx`, with its row and column files).
    ///
    /// Only a run quantified per probe has one, so this needs a probe-set
    /// reference (the chemistry's registered probe set, `--probe-set`, or a
    /// pre-built `--index` that simpleaf built from a probe CSV; not
    /// `--t2g-map`), neither `--usa` nor `--gene-level`, and an alevin-fry whose
    /// `quant-probe` has `--probe-mtx`. simpleaf checks all of these before any
    /// work starts.
    ///
    /// With `--anndata-out`, also write it as `alevin/probe_quants.h5ad`.
    #[arg(long, help_heading = "Output Options")]
    pub probe_mtx: bool,

    #[command(flatten)]
    pub call_cells: CallCellsOpts,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// build the (expanded) reference index
    Index(IndexOpts),
    /// operate on or inspect the chemistry registry
    #[command(subcommand)]
    Chemistry(ChemistryCommand),
    /// inspect the current configuration
    Inspect {},
    /// quantify a sample
    Quant(MapQuantOpts),
    /// quantify a multiplexed sample (e.g. 10x Flex, or any custom multi-barcode protocol)
    MultiplexQuant(MultiplexQuantOpts),
    /// set paths to the programs that simpleaf will use
    SetPaths(SetPathOpts),
    /// refreshes version information associated with programs used by simpleaf
    RefreshProgInfo {},
    /// run a sub-command dealing with atac-seq data
    #[command(subcommand)]
    Atac(AtacCommand),
    /// simpleaf workflow related command set
    Workflow(WorkflowOpts),
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct WorkflowOpts {
    #[command(subcommand)]
    pub command: WorkflowCommands,
}

#[derive(Debug, Subcommand)]
pub enum WorkflowCommands {
    /// Print a summary of the currently available workflows.
    List {},

    /// Update the local copy of protocol esturary to the latest version.
    Refresh {},

    #[command(arg_required_else_help = true)]
    /// Get the workflow template and related files of a registered workflow.
    Get {
        /// path to dump the folder containing the workflow related files.
        #[arg(short, long, requires = "name")]
        output: PathBuf,

        /// name of the queried workflow.
        #[arg(short, long)]
        name: String,
        // only write the essential information without any instructions
        // #[arg(short, long)]
        // essential_only: bool,
    },

    #[command(arg_required_else_help = true)]
    #[command(group(
        clap::ArgGroup::new("source")
        .required(true)
        .args(&["manifest", "template"]),
    ))]
    /// Patch a workflow template or instantiated manifest with a subset of parameters
    /// to produce a series of workflow manifests.
    Patch {
        /// fully-instantiated manifest (JSON file) to patch. If this argument
        /// is given, the patch is applied directly to the JSON file in a manner
        /// akin to simple key-value replacement. Since the manifest is
        /// fully-instantiated, no derived values will be affected.
        #[arg(short, long)]
        manifest: Option<PathBuf>,
        /// partially-instantiated template (JSONNET file) to patch. If this
        /// argument is given, the patch is applied *before* the template is
        /// instantiated (i.e. if you override a variable used elswhere in
        /// the template, all derived values will be affected).
        #[arg(short, long)]
        template: Option<PathBuf>,
        /// patch to apply as a ';' separated parameter table with headers
        /// declared as specified in the documentation.
        #[arg(short, long)]
        patch: PathBuf,
        /// output directory where the patched manifest files (i.e. the output
        /// of applying the patching procedure) should be stored. If no directory
        /// is provided, the patched manifests are stored in the same location
        /// as the input template or manifest to which patching is applied.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    #[command(arg_required_else_help = true)]
    #[command(group(
        clap::ArgGroup::new("source")
        .required(true)
        .args(&["manifest", "template"]),
    ))]
    /// Parse and instantiate a workflow template and invoke the workflow commands, or run an
    /// instantiated manifest directly.
    Run {
        /// path to an instantiated simpleaf workflow template.
        #[arg(short, long, display_order = 1)]
        template: Option<PathBuf>,

        /// output directory for log files and the workflow outputs that have no explicit output directory.
        // NOTE @DongzeHe  --- per our discussion, we should make the output paramter
        // here optional, and derive it from the template or manifest if it is not provided.
        #[arg(short, long, display_order = 2)]
        output: Option<PathBuf>,

        /// return after instantiating the template (JSONNET file) into a manifest (JSON foramt) without actually executing
        /// the resulting manifest.
        #[arg(short,
            long,
            display_order = 3,
            conflicts_with_all=["start_at", "resume", "skip_step"],
            help_heading = "Control Flow"
        )]
        no_execution: bool,

        /// path to an instantiated simpleaf workflow template.
        #[arg(
            short,
            long,
            display_order = 4,
            conflicts_with_all=["template", "output", "no_execution", "jpaths", "ext_codes"]
        )]
        manifest: Option<PathBuf>,

        /// Start the execution from a specific Step. All previous steps will be ignored.  
        #[arg(
            short,
            long,
            default_value_t = 1,
            display_order = 5,
            conflicts_with_all=["resume"],
            help_heading = "Control Flow"
        )]
        start_at: u64,

        /// resume execution from the termination step of a previous run.
        /// To use this flag, the output directory must contains the JSON file generated from a previous run.
        #[arg(
            short,
            long,
            conflicts_with = "start_at",
            display_order = 6,
            conflicts_with_all=["start_at"],
            help_heading = "Control Flow",
        )]
        resume: bool,

        /// comma separated library search paths passing to internal Jsonnet engine as --jpath flags.
        #[arg(
            short,
            long,
            display_order = 7,
            value_delimiter = ',',
            help_heading = "Jsonnet"
        )]
        jpaths: Option<Vec<PathBuf>>,

        /// comma separated string passing to internal Jsonnet engine as --ext-code flags.
        #[arg(
            short,
            long,
            display_order = 8,
            value_delimiter = ',',
            help_heading = "Jsonnet",
            hide = true
        )]
        ext_codes: Option<Vec<String>>,

        /// comma separated integers indicating which steps (commands) will be skipped during the execution.
        #[arg(
            long,
            display_order = 9,
            value_delimiter = ',',
            help_heading = "Control Flow"
        )]
        skip_step: Option<Vec<u64>>,
    },
}

#[cfg(test)]
mod barcode_forwarding_tests {
    use super::*;

    fn args_of(command: &std::process::Command) -> Vec<String> {
        command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn omitted_barcode_and_resource_overrides_emit_no_arguments() {
        let mut command = std::process::Command::new("alevin-fry");
        CellBarcodeCorrectionOpts::default().append_to(&mut command);
        SampleBarcodeCorrectionOpts::default().append_to(&mut command);
        CollationResourceOpts::default().append_to(&mut command);
        GplResourceOpts::default().append_to(&mut command);
        assert!(args_of(&command).is_empty());
    }

    #[test]
    fn explicit_overrides_are_forwarded_to_their_stage_spellings() {
        let cell = CellBarcodeCorrectionOpts {
            cell_bc_correction: Some(CellBarcodeCorrection::Frequency),
            cell_bc_neighborhood: Some(BarcodeNeighborhood::HammingOne),
            cell_bc_confidence: Some("39/40".to_string()),
        };
        let sample = SampleBarcodeCorrectionOpts {
            sample_bc_correction: Some(SampleBarcodeCorrection::Frequency),
            sample_bc_neighborhood: Some(BarcodeNeighborhood::SubstitutionOrShiftOne),
            sample_bc_confidence: Some("0.975".to_string()),
            sample_correction_mode: None,
        };
        let gpl = GplResourceOpts {
            gpl_memory_limit: Some("1GiB".to_string()),
            gpl_tmp_dir: Some(PathBuf::from("/tmp/gpl")),
        };
        let collate = CollationResourceOpts {
            collate_memory_limit: Some("4GB".to_string()),
            compress: CompressCodec::None,
        };

        let mut gpl_command = std::process::Command::new("alevin-fry");
        cell.append_to(&mut gpl_command);
        sample.append_to(&mut gpl_command);
        gpl.append_to(&mut gpl_command);
        assert_eq!(
            args_of(&gpl_command),
            [
                "--cell-bc-correction",
                "frequency",
                "--cell-bc-neighborhood",
                "hamming-1",
                "--cell-bc-confidence",
                "39/40",
                "--sample-bc-correction",
                "frequency",
                "--sample-bc-neighborhood",
                "substitution-or-shift-1",
                "--sample-bc-confidence",
                "0.975",
                "--memory-limit",
                "1GiB",
                "--tmp-dir",
                "/tmp/gpl",
            ]
        );

        let mut collate_command = std::process::Command::new("alevin-fry");
        collate.append_to(&mut collate_command);
        // `compress: none` leaves the collate command uncompressed (no --compress).
        assert_eq!(args_of(&collate_command), ["--memory-limit", "4GB"]);

        // A real codec forwards `--compress=<codec>` to alevin-fry collate.
        let compress = CollationResourceOpts {
            collate_memory_limit: Some("4GB".to_string()),
            compress: CompressCodec::Lz4,
        };
        let mut compress_command = std::process::Command::new("alevin-fry");
        compress.append_to(&mut compress_command);
        assert_eq!(
            args_of(&compress_command),
            ["--memory-limit", "4GB", "--compress=lz4"]
        );

        // zstd forwards likewise (build-gated downstream by alevin-fry).
        let zstd = CollationResourceOpts {
            collate_memory_limit: None,
            compress: CompressCodec::Zstd,
        };
        let mut zstd_command = std::process::Command::new("alevin-fry");
        zstd.append_to(&mut zstd_command);
        assert_eq!(args_of(&zstd_command), ["--compress=zstd"]);
    }

    #[test]
    fn legacy_sample_modes_translate_without_deprecated_child_arguments() {
        for (legacy, expected) in [
            (
                LegacySampleCorrectionMode::Exact,
                vec!["--sample-bc-correction", "exact"],
            ),
            (
                LegacySampleCorrectionMode::OneEdit,
                vec![
                    "--sample-bc-correction",
                    "unique",
                    "--sample-bc-neighborhood",
                    "substitution-or-shift-1",
                ],
            ),
        ] {
            let options = SampleBarcodeCorrectionOpts {
                sample_correction_mode: Some(legacy),
                ..Default::default()
            };
            let mut command = std::process::Command::new("alevin-fry");
            options.append_to(&mut command);
            assert_eq!(args_of(&command), expected);
            assert!(
                !args_of(&command)
                    .iter()
                    .any(|argument| argument == "--sample-correction-mode")
            );
        }
    }

    #[test]
    fn confidence_and_memory_validation_match_alevin_fry_grammar() {
        for confidence in ["0", "0.90", "0.975", "39/40", "1"] {
            assert!(confidence_parser(confidence).is_ok(), "{confidence}");
        }
        for confidence in ["", "1.01", "40/39", "1/0", "NaN"] {
            assert!(confidence_parser(confidence).is_err(), "{confidence}");
        }

        for memory in ["256MiB", "1GiB", "4GB", "512000000", "1.5G"] {
            assert!(memory_size_parser(memory).is_ok(), "{memory}");
        }
        for memory in ["", "0", "NaN", "1XB"] {
            assert!(memory_size_parser(memory).is_err(), "{memory}");
        }
    }
}

#[cfg(test)]
mod decoder_opts_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn args_of(command: &std::process::Command) -> Vec<String> {
        command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    fn decoder_opts(thread_policy: Option<&str>) -> PiscemDecoderOpts {
        PiscemDecoderOpts {
            decoder: "auto".to_string(),
            thread_policy: thread_policy.map(str::to_string),
        }
    }

    #[test]
    fn inline_thread_policy_is_written_to_a_file() {
        let dir = tempdir().unwrap();
        let policy = r#"{"parallel_decode": {"min_threads_per_stream": 4}}"#;
        let path = materialize_thread_policy(policy, dir.path()).unwrap();
        assert!(path.starts_with(dir.path()));
        assert_eq!(fs::read_to_string(&path).unwrap(), policy);
    }

    #[test]
    fn malformed_inline_thread_policy_is_rejected_before_writing() {
        let dir = tempdir().unwrap();
        let output = dir.path().join("out");
        let error = materialize_thread_policy(
            r#"{"parallel_decode": {"min_threads_per_stream": 4}"#,
            &output,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("not valid JSON"));
        assert!(!output.exists());
    }

    #[test]
    fn thread_policy_preflight_checks_inline_values_and_files() {
        let dir = tempdir().unwrap();
        // no policy, or a well-formed one inline or in a file, passes
        assert!(decoder_opts(None).check_thread_policy().is_ok());
        let policy = r#"{"parallel_decode": {"min_threads_per_stream": 4}}"#;
        assert!(decoder_opts(Some(policy)).check_thread_policy().is_ok());
        let good = dir.path().join("good.json");
        fs::write(&good, policy).unwrap();
        assert!(decoder_opts(good.to_str()).check_thread_policy().is_ok());

        let message = |policy: &str| {
            format!(
                "{:#}",
                decoder_opts(Some(policy))
                    .check_thread_policy()
                    .unwrap_err()
            )
        };
        // malformed inline JSON, and JSON that is not an object
        assert!(message(r#"{"parallel_decode": "#).contains("not valid JSON"));
        assert!(message("  { ] ").contains("not valid JSON"));
        let array = dir.path().join("array.json");
        fs::write(&array, "[]").unwrap();
        assert!(message(array.to_str().unwrap()).contains("must be a JSON object"));
        // a missing file, and a file that is not JSON
        let missing = dir.path().join("missing.json");
        assert!(message(missing.to_str().unwrap()).contains("could not read"));
        let garbage = dir.path().join("garbage.json");
        fs::write(&garbage, "min_threads_per_stream = 4").unwrap();
        assert!(message(garbage.to_str().unwrap()).contains("not valid JSON"));
    }

    #[test]
    fn path_thread_policy_is_passed_through_unchanged() {
        let dir = tempdir().unwrap();
        // A non-`{` value is treated as an existing path and returned as-is; no
        // file is written into the output dir.
        let path = materialize_thread_policy("/some/where/policy.json", dir.path()).unwrap();
        assert_eq!(path, Path::new("/some/where/policy.json"));
        assert!(!dir.path().join("thread_policy.json").exists());
    }

    #[test]
    fn no_policy_and_no_default_emits_no_thread_policy() {
        // quant and atac process pass no default: piscem keeps its own policy.
        let dir = tempdir().unwrap();
        let mut command = std::process::Command::new("piscem");
        decoder_opts(None)
            .append_to(&mut command, dir.path(), None)
            .unwrap();
        assert_eq!(args_of(&command), vec!["--decoder", "auto"]);
        assert!(!dir.path().join("thread_policy.json").exists());
    }

    #[test]
    fn inline_user_policy_reaches_piscem_as_a_file() {
        let dir = tempdir().unwrap();
        // The output directory need not exist yet.
        let output = dir.path().join("out");
        let policy = r#"{"parallel_decode": {"min_threads_per_stream": 2}}"#;
        let mut command = std::process::Command::new("piscem");
        decoder_opts(Some(policy))
            .append_to(&mut command, &output, None)
            .unwrap();
        let written = output.join("thread_policy.json");
        assert_eq!(
            args_of(&command),
            vec![
                "--decoder".to_string(),
                "auto".to_string(),
                "--thread-policy".to_string(),
                written.display().to_string(),
            ]
        );
        assert_eq!(fs::read_to_string(&written).unwrap(), policy);
    }

    #[test]
    fn default_policy_applies_only_when_the_user_gave_none() {
        let dir = tempdir().unwrap();
        let mut command = std::process::Command::new("piscem");
        decoder_opts(None)
            .append_to(&mut command, dir.path(), Some(FLEX_DECODE_THREAD_POLICY))
            .unwrap();
        let written = dir.path().join("thread_policy.json");
        assert_eq!(
            args_of(&command)[2..],
            ["--thread-policy".to_string(), written.display().to_string()]
        );
        assert_eq!(
            fs::read_to_string(&written).unwrap(),
            FLEX_DECODE_THREAD_POLICY
        );

        // A user-supplied path overrides the default and is forwarded verbatim.
        let dir = tempdir().unwrap();
        let mut command = std::process::Command::new("piscem");
        decoder_opts(Some("/some/where/policy.json"))
            .append_to(&mut command, dir.path(), Some(FLEX_DECODE_THREAD_POLICY))
            .unwrap();
        assert_eq!(
            args_of(&command),
            vec![
                "--decoder",
                "auto",
                "--thread-policy",
                "/some/where/policy.json"
            ]
        );
        assert!(!dir.path().join("thread_policy.json").exists());
    }

    #[test]
    fn inline_user_policy_overrides_the_default() {
        // An inline user policy also wins over the default: the file holds the
        // user's JSON, not the Flex default.
        let dir = tempdir().unwrap();
        let policy = r#"{"parallel_decode": {"min_threads_per_stream": 2}}"#;
        let mut command = std::process::Command::new("piscem");
        decoder_opts(Some(policy))
            .append_to(&mut command, dir.path(), Some(FLEX_DECODE_THREAD_POLICY))
            .unwrap();
        let written = dir.path().join("thread_policy.json");
        assert_eq!(
            args_of(&command)[2..],
            ["--thread-policy".to_string(), written.display().to_string()]
        );
        assert_eq!(fs::read_to_string(&written).unwrap(), policy);
    }
}
