//! Opt-in reference-free blind chemistry discovery via Cross-Locus Pairwise
//! Agreement (CLPA) and chance-corrected squared Cohen's kappa ($\kappa^2$).
//!
//! Adapted from the statistical framework of VERNIER (`chemistry.py`), designed
//! as a **diagnostic fallback** for `simpleaf chemistry detect --blind-discover`
//! when `tussl-chemistry` returns `Verdict::NoMatch`.
//!
//! It is **never** invoked automatically during `simpleaf quant -c auto` and
//! never overrides a known `tussl-chemistry` match. Every proposal carries an
//! explicit warning that the geometry is inferred purely from read statistics
//! and should be inspected before quantification.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Maximum length of the technical read scanned by fixed-offset CLPA.
const MAX_SCAN_LEN: usize = 96;
/// Minimum Shannon entropy (bits) to classify a position as variable (CB or UMI).
const VAR_ENTROPY_MIN: f64 = 1.20;
/// Conditioning window width (bp) for CLPA cross-locus bucketing.
const ANCHOR_WIN: usize = 8;
/// Minimum number of cross-locus pairs required to score a conditioning window.
const MIN_CROSS_LOCUS_PAIRS: usize = 25;
/// Maximum cross-locus pairs accumulated per candidate conditioning window.
const MAX_CROSS_LOCUS_PAIRS: usize = 4_000;
/// Minimum squared Cohen's kappa ($\kappa^2$) to accept a discovered structure.
const MIN_KAPPA2_SCORE: f64 = 1.0;
/// Initial pilot read sample size (matching VERNIER's progressive growth).
const PILOT_INITIAL_READS: usize = 32_000;
/// Maximum pilot read sample size when growing for sparse libraries.
const PILOT_MAX_READS: usize = 160_000;

/// A conserved k-mer motif observed across the technical read.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ConservedMotif {
    pub sequence: String,
    pub read_fraction: f64,
    pub median_pos: f64,
    pub std_pos: f64,
    pub staggered: bool,
}

/// A proposed constant/linker span inside the technical read (or anchor-aligned frame).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LinkerSpan {
    pub start: usize,
    pub end: usize,
    pub consensus: String,
}

/// Per-position statistical profile used for CB / UMI / linker classification.
#[derive(Debug, Clone, Serialize)]
pub struct PositionStats {
    pub pos: usize,
    pub entropy_bits: f64,
    pub marginal_p2: f64,
    pub cross_locus_agreement: f64,
    pub kappa: f64,
    pub consensus_base: char,
    pub role: String,
}

/// Discovery mode describing the inferred technical read layout.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryMode {
    StandardDroplet,
    Combinatorial,
    AnchorRelativeStagger,
}

/// Structured blind chemistry proposal emitted when a strong cross-locus cell
/// barcode signal is detected on an unknown library.
#[derive(Debug, Clone, Serialize)]
pub struct BlindDiscoveryProposal {
    pub mode: DiscoveryMode,
    /// Which input file carries the technical barcode+UMI read (`"R1"` or `"R2"`).
    pub barcode_mate: String,
    /// Which input file carries the cDNA read (`"R2"` or `"R1"`).
    pub cdna_mate: String,
    /// Half-open `[start, end)` cell barcode spans in the technical read (or
    /// anchor-aligned frame when `anchor_relative` is true).
    pub cb_spans: Vec<(usize, usize)>,
    /// Total cell barcode length in bases.
    pub cb_len: usize,
    /// Half-open `[start, end)` UMI span, if identified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub umi_span: Option<(usize, usize)>,
    /// UMI length in bases (0 if none identified).
    pub umi_len: usize,
    /// Conserved constant/linker intervals discovered between or flanking variable spans.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub linkers: Vec<LinkerSpan>,
    /// Whether coordinates are relative to a staggered conserved anchor sequence.
    pub anchor_relative: bool,
    /// Staggered conserved anchor sequence, when `anchor_relative` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_seq: Option<String>,
    /// Number of variable CB bases immediately upstream of `anchor_seq` when
    /// `anchor_relative` is true (with `anchor_left_const` constant bases between them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_left_cb_len: Option<usize>,
    /// Candidate `simpleaf` / `piscem` geometry string for fixed-offset layouts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_geometry: Option<String>,
    /// Winning conditioning window squared Cohen's kappa ($\kappa^2$).
    pub best_kappa2: f64,
    /// Number of distinct cross-locus read pairs supporting the winning window.
    pub cross_locus_pairs: usize,
    /// Number of paired reads analyzed.
    pub reads_analyzed: usize,
    /// Mean chance-corrected Cohen's kappa across proposed CB positions.
    pub mean_cb_kappa: f64,
    /// Qualitative confidence (`"high"`, `"medium"`, or `"low"`).
    pub confidence: String,
    /// Top conserved 10-mer motifs observed in the technical read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conserved_motifs: Vec<ConservedMotif>,
    /// Per-position entropy, agreement, and $\kappa$ profile.
    pub profile: Vec<PositionStats>,
    /// Explicit reminder that blind discovery is a statistical proposal.
    pub warning: String,
}

/// Outcome of running blind CLPA discovery.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BlindDiscoveryResult {
    Proposed(Box<BlindDiscoveryProposal>),
    NoStructure {
        reads_analyzed: usize,
        reason: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        conserved_motifs: Vec<ConservedMotif>,
    },
}

#[inline]
fn base_index(b: u8) -> Option<usize> {
    match b {
        b'A' | b'a' => Some(0),
        b'C' | b'c' => Some(1),
        b'G' | b'g' => Some(2),
        b'T' | b't' => Some(3),
        _ => None,
    }
}

#[inline]
fn norm_base(b: u8) -> u8 {
    match b {
        b'a' => b'A',
        b'c' => b'C',
        b'g' => b'G',
        b't' => b'T',
        other => other,
    }
}

#[inline]
fn is_acgt_slice(s: &[u8]) -> bool {
    s.iter().all(|&b| base_index(b).is_some())
}

/// Read up to `max_reads` uppercase DNA sequences from a plain or gzipped FASTQ file.
pub fn sample_fastq_sequences(path: &Path, max_reads: usize) -> Result<Vec<Vec<u8>>> {
    let (reader, _fmt) = niffler::from_path(path)
        .with_context(|| format!("failed to open FASTQ file {}", path.display()))?;
    let mut br = BufReader::with_capacity(1 << 16, reader);
    let mut out = Vec::with_capacity(max_reads.min(PILOT_INITIAL_READS));
    let mut line = Vec::with_capacity(256);

    while out.len() < max_reads {
        // Line 1: header
        line.clear();
        let n1 = br.read_until(b'\n', &mut line)?;
        if n1 == 0 {
            break;
        }
        // Line 2: sequence
        line.clear();
        let n2 = br.read_until(b'\n', &mut line)?;
        if n2 == 0 {
            break;
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        let seq: Vec<u8> = line.iter().map(|&b| norm_base(b)).collect();
        // Line 3: '+'
        line.clear();
        if br.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        // Line 4: quality
        line.clear();
        if br.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        out.push(seq);
    }

    Ok(out)
}

/// Run blind CLPA + squared Cohen's kappa discovery on paired FASTQ files.
///
/// Reads an initial pilot batch of `min(max_reads, 32_000)` paired reads and
/// grows up to `min(max_reads, 160_000)` if cross-locus pair density is low.
pub fn discover_from_fastqs(
    r1: &Path,
    r2: &Path,
    max_reads: usize,
) -> Result<BlindDiscoveryResult> {
    let budget = max_reads.clamp(1_000, PILOT_MAX_READS);
    let init_n = budget.min(PILOT_INITIAL_READS);
    let mut s1 = sample_fastq_sequences(r1, init_n)?;
    let mut s2 = sample_fastq_sequences(r2, init_n)?;
    let n = s1.len().min(s2.len());
    s1.truncate(n);
    s2.truncate(n);

    if n < 50 {
        return Ok(BlindDiscoveryResult::NoStructure {
            reads_analyzed: n,
            reason: format!(
                "Too few paired reads ({n}) to estimate cross-locus pairwise agreement (need >= 50)."
            ),
            conserved_motifs: Vec::new(),
        });
    }

    let res = discover_from_sequences(&s1, &s2);
    let needs_more = match &res {
        BlindDiscoveryResult::Proposed(p) => p.cross_locus_pairs < 120,
        BlindDiscoveryResult::NoStructure { .. } => true,
    };

    if needs_more && n >= init_n && budget > init_n {
        let mut s1_big = sample_fastq_sequences(r1, budget)?;
        let mut s2_big = sample_fastq_sequences(r2, budget)?;
        let n_big = s1_big.len().min(s2_big.len());
        s1_big.truncate(n_big);
        s2_big.truncate(n_big);
        if n_big > n {
            return Ok(discover_from_sequences(&s1_big, &s2_big));
        }
    }

    Ok(res)
}

/// Run blind CLPA + squared Cohen's kappa discovery on in-memory paired sequences.
pub fn discover_from_sequences(r1: &[Vec<u8>], r2: &[Vec<u8>]) -> BlindDiscoveryResult {
    let n = r1.len().min(r2.len());
    if n < 50 {
        return BlindDiscoveryResult::NoStructure {
            reads_analyzed: n,
            reason: format!(
                "Too few paired reads ({n}) to estimate cross-locus pairwise agreement (need >= 50)."
            ),
            conserved_motifs: Vec::new(),
        };
    }
    let r1 = &r1[..n];
    let r2 = &r2[..n];

    // Evaluate both orientations reference-free and pick the one with stronger
    // chance-corrected cross-locus cell barcode signal.
    let cand_r1 = infer_for_orientation(r1, r2, "R1", "R2");
    let cand_r2 = infer_for_orientation(r2, r1, "R2", "R1");

    let chosen = match (cand_r1, cand_r2) {
        (Some(a), Some(b)) => {
            // Prefer significantly stronger kappa^2; if close, prefer the shorter
            // (typical technical) read or more cross-locus pairs.
            if (a.best_kappa2 - b.best_kappa2).abs() > 0.5 {
                if a.best_kappa2 >= b.best_kappa2 { a } else { b }
            } else {
                let med1 = median_len(r1);
                let med2 = median_len(r2);
                if med1 != med2 {
                    if med1 < med2 { a } else { b }
                } else if a.cross_locus_pairs >= b.cross_locus_pairs {
                    a
                } else {
                    b
                }
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            let mut motifs = detect_conserved_motifs(r1, 10, 0.20);
            motifs.extend(detect_conserved_motifs(r2, 10, 0.20));
            motifs.sort_by(|a, b| b.read_fraction.total_cmp(&a.read_fraction));
            motifs.truncate(5);
            return BlindDiscoveryResult::NoStructure {
                reads_analyzed: n,
                reason: "No statistically significant cross-locus cell barcode structure was found in either R1 or R2 (insufficient cross-locus agreement / squared Cohen's kappa).".to_string(),
                conserved_motifs: motifs,
            };
        }
    };

    BlindDiscoveryResult::Proposed(Box::new(chosen))
}

fn median_len(seqs: &[Vec<u8>]) -> usize {
    if seqs.is_empty() {
        return 0;
    }
    let mut lens: Vec<usize> = seqs.iter().map(Vec::len).collect();
    lens.sort_unstable();
    lens[lens.len() / 2]
}

/// Per-position entropy (bits), coverage fraction, marginal collision rate
/// $p_2(p) = \sum_b p_b(p)^2$, and consensus base across `0..len`.
struct PositionalSummary {
    entropy: Vec<f64>,
    coverage: Vec<f64>,
    p2: Vec<f64>,
    consensus: Vec<u8>,
}

fn positional_summary(seqs: &[Vec<u8>], len: usize) -> PositionalSummary {
    let n = seqs.len().max(1) as f64;
    let mut counts = vec![[0u32; 4]; len];
    let mut cov_cnt = vec![0u32; len];

    for s in seqs {
        let m = s.len().min(len);
        for p in 0..m {
            cov_cnt[p] += 1;
            if let Some(bi) = base_index(s[p]) {
                counts[p][bi] += 1;
            }
        }
    }

    let mut entropy = vec![0.0; len];
    let mut coverage = vec![0.0; len];
    let mut p2 = vec![0.25; len];
    let mut consensus = vec![b'N'; len];
    const BASES: [u8; 4] = *b"ACGT";

    for p in 0..len {
        coverage[p] = cov_cnt[p] as f64 / n;
        let tot: u32 = counts[p].iter().sum();
        if tot == 0 {
            continue;
        }
        let tf = tot as f64;
        let mut h = 0.0;
        let mut s2 = 0.0;
        let mut best_b = 0usize;
        let mut best_c = 0u32;
        for (bi, &c) in counts[p].iter().enumerate() {
            if c > best_c {
                best_c = c;
                best_b = bi;
            }
            if c > 0 {
                let pr = c as f64 / tf;
                h -= pr * pr.log2();
                s2 += pr * pr;
            }
        }
        entropy[p] = h;
        p2[p] = s2;
        consensus[p] = BASES[best_b];
    }

    PositionalSummary {
        entropy,
        coverage,
        p2,
        consensus,
    }
}

/// Detect conserved `k`-mer motifs appearing in at least `min_frac` of reads.
pub fn detect_conserved_motifs(seqs: &[Vec<u8>], k: usize, min_frac: f64) -> Vec<ConservedMotif> {
    let n = seqs.len().min(2_000);
    if n == 0 || k == 0 {
        return Vec::new();
    }
    let mut kmer_reads: HashMap<&[u8], usize> = HashMap::new();
    let mut kmer_positions: HashMap<&[u8], Vec<usize>> = HashMap::new();
    let mut seen: Vec<&[u8]> = Vec::new();

    for s in &seqs[..n] {
        let cap = s.len().min(MAX_SCAN_LEN);
        if cap < k {
            continue;
        }
        seen.clear();
        for pos in 0..=cap - k {
            let km = &s[pos..pos + k];
            if !is_acgt_slice(km) {
                continue;
            }
            kmer_positions.entry(km).or_default().push(pos);
            seen.push(km);
        }
        seen.sort_unstable();
        seen.dedup();
        for &km in &seen {
            *kmer_reads.entry(km).or_insert(0) += 1;
        }
    }

    let mut out: Vec<ConservedMotif> = kmer_reads
        .into_iter()
        .filter_map(|(km, cnt)| {
            let frac = cnt as f64 / n as f64;
            if frac < min_frac {
                return None;
            }
            // Skip homopolymers / 2-base low-complexity repeats (like polyT).
            let mut present = [false; 4];
            for &b in km {
                if let Some(bi) = base_index(b) {
                    present[bi] = true;
                }
            }
            if present.iter().filter(|&&x| x).count() < 3 {
                return None;
            }
            let positions = kmer_positions.get(km)?;
            let mut sorted = positions.clone();
            sorted.sort_unstable();
            let med = sorted[sorted.len() / 2] as f64;
            let mean = positions.iter().sum::<usize>() as f64 / positions.len() as f64;
            let var = positions
                .iter()
                .map(|&p| {
                    let d = p as f64 - mean;
                    d * d
                })
                .sum::<f64>()
                / positions.len() as f64;
            let std = var.sqrt();
            Some(ConservedMotif {
                sequence: String::from_utf8_lossy(km).into_owned(),
                read_fraction: frac,
                median_pos: med,
                std_pos: std,
                staggered: frac >= 0.50 && (0.5..=5.0).contains(&std),
            })
        })
        .collect();

    out.sort_by(|a, b| {
        b.read_fraction
            .total_cmp(&a.read_fraction)
            .then_with(|| a.median_pos.total_cmp(&b.median_pos))
    });
    out.truncate(12);
    out
}

/// True when `c1` and `c2` originate from genuinely different transcript loci
/// (immune to 1–3 bp sequencing/PCR errors).
#[inline]
fn is_diff_locus(c1: &[u8], c2: &[u8]) -> bool {
    let l = c1.len().min(c2.len()).min(60);
    if l < 20 {
        return c1 != c2;
    }
    let s2 = &c2[..l];
    for off in [0usize, 15, 30] {
        if off + 10 <= l {
            let needle = &c1[off..off + 10];
            if s2.windows(10).any(|w| w == needle) {
                return false;
            }
        }
    }
    true
}

/// Compute per-position pairwise agreement across `pairs`, excluding non-ACGT bases.
fn pair_agree_and_counts(
    cb_seqs: &[Vec<u8>],
    pairs: &[(usize, usize)],
    len: usize,
    p2: &[f64],
) -> (Vec<f64>, Vec<u32>) {
    let mut same = vec![0u32; len];
    let mut valid = vec![0u32; len];

    for &(i1, i2) in pairs {
        let s1 = &cb_seqs[i1];
        let s2 = &cb_seqs[i2];
        for p in 0..len {
            let b1 = s1[p];
            let b2 = s2[p];
            if base_index(b1).is_some() && base_index(b2).is_some() {
                valid[p] += 1;
                if b1 == b2 {
                    same[p] += 1;
                }
            }
        }
    }

    let agree = (0..len)
        .map(|p| {
            if valid[p] > 0 {
                same[p] as f64 / valid[p] as f64
            } else {
                p2[p]
            }
        })
        .collect();
    (agree, valid)
}

/// Build cross-locus read pairs conditioned on exact agreement at `cond_pos`.
fn collect_cross_locus_pairs(
    cb_seqs: &[Vec<u8>],
    cdna_seqs: &[Vec<u8>],
    len: usize,
    cond_pos: &[usize],
) -> Vec<(usize, usize)> {
    let mut buckets: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    let mut key_buf = Vec::with_capacity(cond_pos.len());

    for (idx, s) in cb_seqs.iter().enumerate() {
        if s.len() < len {
            continue;
        }
        key_buf.clear();
        let mut ok = true;
        for &p in cond_pos {
            let b = s[p];
            if base_index(b).is_none() {
                ok = false;
                break;
            }
            key_buf.push(b);
        }
        if ok {
            buckets.entry(key_buf.clone()).or_default().push(idx);
        }
    }

    // Sort keys deterministically so pair subsampling is reproducible across runs.
    let mut entries: Vec<(Vec<u8>, Vec<usize>)> =
        buckets.into_iter().filter(|(_, v)| v.len() >= 2).collect();
    entries.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut pairs = Vec::new();
    let mut chosen: Vec<usize> = Vec::with_capacity(6);

    'outer: for (_, items) in entries {
        chosen.clear();
        for idx in items {
            let c = &cdna_seqs[idx];
            if chosen.iter().all(|&c0| is_diff_locus(c, &cdna_seqs[c0])) {
                chosen.push(idx);
                if chosen.len() >= 6 {
                    break;
                }
            }
        }
        for a in 0..chosen.len() {
            for b in (a + 1)..chosen.len() {
                pairs.push((chosen[a], chosen[b]));
                if pairs.len() >= MAX_CROSS_LOCUS_PAIRS {
                    break 'outer;
                }
            }
        }
    }

    pairs
}

struct ClpaOutput {
    agree: Vec<f64>,
    best_kappa2: f64,
    best_npairs: usize,
}

/// Exact Cross-Locus Pairwise Agreement $A^{\neq}_W(p)$ ranked by squared
/// Cohen's kappa ($\kappa^2$), followed by symmetric cross-fit unbiasing of $W$.
///
/// Evaluates both contiguous 8 bp windows (for single-block droplet barcodes)
/// and paired cross-run 6+6 bp windows (for split-pool combinatorial kits like
/// BD Rhapsody, Parse, SPLiT-seq, or Singleron where a single 8–9 bp block has
/// only 96–384 values and collides dozens of cells per bucket at >1,000 cells).
fn cross_locus_agreement(
    cb_seqs: &[Vec<u8>],
    cdna_seqs: &[Vec<u8>],
    len: usize,
    summary: &PositionalSummary,
) -> Option<ClpaOutput> {
    let var_pos: Vec<usize> = (0..len)
        .filter(|&i| summary.entropy[i] >= VAR_ENTROPY_MIN)
        .collect();
    if var_pos.len() < ANCHOR_WIN {
        return None;
    }

    let is_var_vec: Vec<bool> = (0..len)
        .map(|i| summary.entropy[i] >= VAR_ENTROPY_MIN)
        .collect();
    let var_runs = contiguous_runs(&is_var_vec, 6);

    let mut cand_windows: BTreeSet<Vec<usize>> = BTreeSet::new();
    for i in (0..=len.saturating_sub(ANCHOR_WIN)).step_by(2) {
        if (i..i + ANCHOR_WIN).all(|p| summary.entropy[p] >= VAR_ENTROPY_MIN) {
            cand_windows.insert((i..i + ANCHOR_WIN).collect());
        }
    }
    for &(a, b) in &var_runs {
        if b - a >= ANCHOR_WIN {
            cand_windows.insert((a..a + ANCHOR_WIN).collect());
            cand_windows.insert((b - ANCHOR_WIN..b).collect());
        }
    }
    // Paired cross-run conditioning windows (6 bp + 6 bp) when multiple variable
    // segments are separated by conserved linkers.
    if var_runs.len() >= 2 {
        let cap_runs = var_runs.len().min(5);
        for i in 0..cap_runs {
            for j in (i + 1)..cap_runs {
                let (a0, a1) = var_runs[i];
                let (b0, b1) = var_runs[j];
                let wa = (a1 - a0).min(6);
                let wb = (b1 - b0).min(6);
                let mut w = Vec::with_capacity(wa + wb);
                w.extend(a0..a0 + wa);
                w.extend(b0..b0 + wb);
                cand_windows.insert(w);
            }
        }
    }

    let mut best: Option<(f64, usize, Vec<usize>, Vec<f64>)> = None;

    for cond_pos in cand_windows {
        let pairs = collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, &cond_pos);
        if pairs.len() < MIN_CROSS_LOCUS_PAIRS {
            continue;
        }
        let (agree, valid) = pair_agree_and_counts(cb_seqs, &pairs, len, &summary.p2);
        let mut kappa2 = 0.0;
        for &p in &var_pos {
            if !cond_pos.contains(&p) && valid[p] > 0 {
                let denom = (1.0 - summary.p2[p]).max(0.05);
                let k = ((agree[p] - summary.p2[p]).max(0.0)) / denom;
                kappa2 += k * k;
            }
        }
        let better = match &best {
            None => true,
            Some((bk, bn, _, _)) => {
                kappa2 > *bk + 1e-12 || ((kappa2 - *bk).abs() <= 1e-12 && pairs.len() > *bn)
            }
        };
        if better {
            best = Some((kappa2, pairs.len(), cond_pos, agree));
        }
    }

    let (best_kappa2, best_npairs, w1_pos, mut best_agree) = best?;

    // Symmetric cross-fit unbiasing of the conditioning set W1.
    //
    // For multi-run combinatorial kits (e.g. split-pool 3x9 bp BD Rhapsody or
    // 3x8 bp Parse/SPLiT-seq), do leave-one-run-out cross-fitting: score each
    // variable run by conditioning on the strongest CB positions OUTSIDE that
    // run, so every barcode block gets full multi-block cell specificity while
    // never conditioning on itself!
    if var_runs.len() >= 2 && w1_pos.len() > ANCHOR_WIN {
        // Identify runs that carry CB signal (either part of winning W1 or
        // showing mean agreement > 0.40 outside W1).
        let cb_runs: Vec<(usize, usize)> = var_runs
            .iter()
            .copied()
            .filter(|&(a, b)| {
                let in_w1 = (a..b).any(|p| w1_pos.contains(&p));
                let out_hi = (a..b)
                    .filter(|p| !w1_pos.contains(p))
                    .any(|p| best_agree[p] > 0.45);
                in_w1 || out_hi
            })
            .collect();
        if cb_runs.len() >= 2 {
            // Leave-one-run-out: unbias each CB run using up to 6 bp from each
            // other CB run (capped at 12 bp total conditioning key).
            let mut unbiased = best_agree.clone();
            for &(ra, rb) in &cb_runs {
                let mut cond = Vec::new();
                for &(oa, ob) in &cb_runs {
                    if (oa, ob) == (ra, rb) {
                        continue;
                    }
                    let take = (ob - oa).min(6);
                    cond.extend(oa..oa + take);
                    if cond.len() >= 12 {
                        cond.truncate(12);
                        break;
                    }
                }
                if cond.len() >= 6 {
                    let prs = collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, &cond);
                    if prs.len() >= 20 {
                        let (ag_r, _) = pair_agree_and_counts(cb_seqs, &prs, len, &summary.p2);
                        unbiased[ra..rb].copy_from_slice(&ag_r[ra..rb]);
                    }
                }
            }
            best_agree = unbiased;
        }
    } else {
        let cond_w = w1_pos.len();
        let other_cb: Vec<usize> = var_pos
            .iter()
            .copied()
            .filter(|&p| !w1_pos.contains(&p) && best_agree[p] > 0.50)
            .collect();

        if other_cb.len() >= cond_w {
            let w2_pos = &other_cb[..cond_w];
            let pairs2 = collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, w2_pos);
            if pairs2.len() >= 20 {
                let (ag2, _) = pair_agree_and_counts(cb_seqs, &pairs2, len, &summary.p2);
                for &p in &w1_pos {
                    best_agree[p] = ag2[p];
                }
                let w3_pos: Vec<usize> = var_pos
                    .iter()
                    .copied()
                    .filter(|&p| !w2_pos.contains(&p) && ag2[p] > 0.50)
                    .collect();
                if w3_pos.len() >= cond_w {
                    let pairs3 =
                        collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, &w3_pos[..cond_w]);
                    if pairs3.len() >= 20 {
                        let (ag3, _) = pair_agree_and_counts(cb_seqs, &pairs3, len, &summary.p2);
                        best_agree = ag2;
                        for &p in w2_pos {
                            best_agree[p] = ag3[p];
                        }
                    }
                }
            }
        } else if other_cb.len() >= 4 {
            let mid = w1_pos.len() / 2;
            let (left_h, right_h) = w1_pos.split_at(mid);
            let cond_l: Vec<usize> = other_cb.iter().chain(right_h.iter()).copied().collect();
            let cond_r: Vec<usize> = other_cb.iter().chain(left_h.iter()).copied().collect();
            let pairs_l = collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, &cond_l);
            if pairs_l.len() >= 20 {
                let (ag_l, _) = pair_agree_and_counts(cb_seqs, &pairs_l, len, &summary.p2);
                for &p in left_h {
                    best_agree[p] = ag_l[p];
                }
            }
            let pairs_r = collect_cross_locus_pairs(cb_seqs, cdna_seqs, len, &cond_r);
            if pairs_r.len() >= 20 {
                let (ag_r, _) = pair_agree_and_counts(cb_seqs, &pairs_r, len, &summary.p2);
                for &p in right_h {
                    best_agree[p] = ag_r[p];
                }
            }
        }
    }

    Some(ClpaOutput {
        agree: best_agree,
        best_kappa2,
        best_npairs,
    })
}

/// Refine a candidate UMI span adjacent to CB using PCR-duplicate agreement
/// (same CB + same cDNA locus + same 4 bp UMI seed) so trailing variable cDNA
/// is trimmed cleanly off the UMI.
fn trim_umi_span_pcr_dup(
    cb_seqs: &[Vec<u8>],
    cdna_seqs: &[Vec<u8>],
    cb_spans: &[(usize, usize)],
    u0: usize,
    u1: usize,
) -> (usize, usize) {
    let span_len = u1.saturating_sub(u0);
    if span_len <= 6 || cb_spans.is_empty() {
        return (u0, u1);
    }
    let cb_min = cb_spans.first().map_or(0, |s| s.0);
    let cb_max = cb_spans.last().map_or(0, |s| s.1);
    let grow_right = u0 >= cb_max || u0.abs_diff(cb_max) <= u1.abs_diff(cb_min);

    let mut buckets: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    let cb_total: usize = cb_spans.iter().map(|(a, b)| b - a).sum();
    let mut key = Vec::with_capacity(cb_total + 24);

    for (idx, (x, y)) in cb_seqs.iter().zip(cdna_seqs.iter()).enumerate() {
        if x.len() < u1 || y.len() < 30 {
            continue;
        }
        key.clear();
        let mut ok = true;
        for &(a, b) in cb_spans {
            if !is_acgt_slice(&x[a..b]) {
                ok = false;
                break;
            }
            key.extend_from_slice(&x[a..b]);
        }
        if !ok {
            continue;
        }
        let loc = &y[8..28];
        if !is_acgt_slice(loc) {
            continue;
        }
        key.extend_from_slice(loc);
        let u_seed = if grow_right {
            &x[u0..u0 + 4]
        } else {
            &x[u1 - 4..u1]
        };
        if !is_acgt_slice(u_seed) {
            continue;
        }
        key.extend_from_slice(u_seed);
        buckets.entry(key.clone()).or_default().push(idx);
    }

    let mut same = vec![0u32; span_len];
    let mut tot = vec![0u32; span_len];
    let mut n_pairs = 0usize;

    'outer: for xs in buckets.values() {
        if xs.len() < 2 {
            continue;
        }
        let m = xs.len().min(10);
        for i in 0..m {
            for j in (i + 1)..m {
                let a = &cb_seqs[xs[i]];
                let b = &cb_seqs[xs[j]];
                n_pairs += 1;
                for k in 0..span_len {
                    let ca = a[u0 + k];
                    let cb = b[u0 + k];
                    if base_index(ca).is_some() && base_index(cb).is_some() {
                        tot[k] += 1;
                        if ca == cb {
                            same[k] += 1;
                        }
                    }
                }
                if n_pairs >= MAX_CROSS_LOCUS_PAIRS {
                    break 'outer;
                }
            }
        }
    }

    if n_pairs < 20 {
        return (u0, u1);
    }
    let a_dup: Vec<f64> = (0..span_len)
        .map(|k| {
            if tot[k] > 0 {
                same[k] as f64 / tot[k] as f64
            } else {
                0.25
            }
        })
        .collect();

    if grow_right {
        let mut slice: Vec<f64> = a_dup[4..span_len.min(8)].to_vec();
        slice.sort_by(|a, b| a.total_cmp(b));
        let hi = slice[slice.len() / 2];
        if hi < 0.70 {
            return (u0, u1);
        }
        let thr = (0.5 * (0.25 + hi)).max(0.55);
        let mut k_end = 4;
        while k_end < span_len && a_dup[k_end] >= thr {
            k_end += 1;
        }
        (u0, u0 + k_end)
    } else {
        let mut slice: Vec<f64> = a_dup[span_len.saturating_sub(8)..span_len - 4].to_vec();
        slice.sort_by(|a, b| a.total_cmp(b));
        let hi = slice[slice.len() / 2];
        if hi < 0.70 {
            return (u0, u1);
        }
        let thr = (0.5 * (0.25 + hi)).max(0.55);
        let mut k_start = span_len - 4;
        while k_start > 0 && a_dup[k_start - 1] >= thr {
            k_start -= 1;
        }
        (u0 + k_start, u1)
    }
}

/// Extract contiguous runs of `true` with length `>= min_len`.
fn contiguous_runs(flags: &[bool], min_len: usize) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        if flags[i] {
            let mut j = i;
            while j < flags.len() && flags[j] {
                j += 1;
            }
            if j - i >= min_len {
                runs.push((i, j));
            }
            i = j;
        } else {
            i += 1;
        }
    }
    runs
}

/// Build a candidate `simpleaf` / `piscem` geometry string for a fixed-position layout.
fn build_candidate_geometry(
    barcode_mate: &str,
    read_len: usize,
    cb_spans: &[(usize, usize)],
    umi_span: Option<(usize, usize)>,
    summary: &PositionalSummary,
) -> Option<String> {
    if cb_spans.is_empty() {
        return None;
    }

    #[derive(Clone, Copy)]
    enum SegKind {
        Cb,
        Umi,
    }
    let mut segs: Vec<(usize, usize, SegKind)> =
        cb_spans.iter().map(|&(a, b)| (a, b, SegKind::Cb)).collect();
    if let Some((u0, u1)) = umi_span {
        segs.push((u0, u1, SegKind::Umi));
    }
    segs.sort_by_key(|&(a, _, _)| a);

    // Ensure non-overlapping spans.
    for w in segs.windows(2) {
        if w[0].1 > w[1].0 {
            return None;
        }
    }

    let mut tech = String::new();
    let mut cursor = 0usize;
    for &(start, end, kind) in &segs {
        if start > cursor {
            let gap_len = start - cursor;
            let all_const = (cursor..start).all(|p| summary.entropy[p] < 0.70);
            if all_const && gap_len >= 4 {
                let cons: String = (cursor..start)
                    .map(|p| summary.consensus[p] as char)
                    .collect();
                tech.push_str(&format!("f[{cons}]"));
            } else {
                tech.push_str(&format!("x[{gap_len}]"));
            }
        }
        match kind {
            SegKind::Cb => tech.push_str(&format!("b[{}]", end - start)),
            SegKind::Umi => tech.push_str(&format!("u[{}]", end - start)),
        }
        cursor = end;
    }
    if cursor < read_len {
        tech.push_str("x:");
    }

    let geom = if barcode_mate == "R1" {
        format!("1{{{tech}}}2{{r:}}")
    } else {
        format!("1{{r:}}2{{{tech}}}")
    };

    // Validate against `simpleaf`'s geometry parser so we never emit syntactically invalid geometry.
    if crate::utils::af_utils::validate_geometry(&geom).is_ok() {
        Some(geom)
    } else {
        None
    }
}

/// Find positions of `needle` inside `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Detect a tightly localized staggered short linker (e.g. 4–6 bp linkers like
/// BD Rhapsody Enhanced/V2 `GTGA`/`GACA` behind a 0–3 bp phasing stagger) that
/// is too short for the `k = 10` motif scan.
fn detect_staggered_short_linker(seqs: &[Vec<u8>]) -> Option<ConservedMotif> {
    let n = seqs.len().min(2_000);
    if n < 50 {
        return None;
    }
    for k in [6usize, 4usize] {
        let mut first_pos: HashMap<&[u8], Vec<usize>> = HashMap::new();
        let mut seen: Vec<&[u8]> = Vec::new();
        for s in &seqs[..n] {
            let start_lo = 6usize;
            let end_hi = s.len().min(36);
            if end_hi < start_lo + k {
                continue;
            }
            seen.clear();
            for pos in start_lo..=end_hi - k {
                let km = &s[pos..pos + k];
                if !is_acgt_slice(km) {
                    continue;
                }
                if !seen.contains(&km) {
                    seen.push(km);
                    first_pos.entry(km).or_default().push(pos);
                }
            }
        }
        let mut best: Option<ConservedMotif> = None;
        for (km, positions) in first_pos {
            let frac = positions.len() as f64 / n as f64;
            if frac < 0.70 {
                continue;
            }
            let mut present = [false; 4];
            for &b in km {
                if let Some(bi) = base_index(b) {
                    present[bi] = true;
                }
            }
            if present.iter().filter(|&&x| x).count() < 3 {
                continue;
            }
            let mut sorted = positions.clone();
            sorted.sort_unstable();
            let q25 = sorted[sorted.len() / 4];
            let med = sorted[sorted.len() / 2] as f64;
            let q75 = sorted[(sorted.len() * 3) / 4];
            // Genuine phasing stagger (e.g. 0..3 bp) spreads the central 50% of
            // positions across >= 1 bp; a fixed linker with rare upstream random
            // hits has IQR == 0.
            if q75.saturating_sub(q25) == 0 {
                continue;
            }
            let mean = positions.iter().sum::<usize>() as f64 / positions.len() as f64;
            let var = positions
                .iter()
                .map(|&p| {
                    let d = p as f64 - mean;
                    d * d
                })
                .sum::<f64>()
                / positions.len() as f64;
            let std = var.sqrt();
            if (0.5..=3.5).contains(&std) {
                let cand = ConservedMotif {
                    sequence: String::from_utf8_lossy(km).into_owned(),
                    read_fraction: frac,
                    median_pos: med,
                    std_pos: std,
                    staggered: true,
                };
                let better = match &best {
                    None => true,
                    Some(b) => {
                        cand.read_fraction > b.read_fraction + 0.02
                            || ((cand.read_fraction - b.read_fraction).abs() <= 0.02
                                && cand.median_pos < b.median_pos)
                    }
                };
                if better {
                    best = Some(cand);
                }
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

/// Infer chemistry layout for one candidate mate orientation (`tech` = barcode/UMI, `cdna` = cDNA).
fn infer_for_orientation(
    tech: &[Vec<u8>],
    cdna: &[Vec<u8>],
    barcode_mate: &str,
    cdna_mate: &str,
) -> Option<BlindDiscoveryProposal> {
    let med_l = median_len(tech);
    let scan_l = med_l.min(MAX_SCAN_LEN);
    if scan_l < ANCHOR_WIN + 4 {
        return None;
    }

    let mut motifs = detect_conserved_motifs(tech, 10, 0.20);

    // Check for staggered conserved linker (phasing stagger: std(pos) in 0.5..=5.0, >=50% reads),
    // e.g. inDrop or BD Rhapsody V1 (10+ bp linkers), or tightly localized 4-6 bp staggered
    // linkers (e.g. BD Rhapsody Enhanced/V2 `GTGA`/`GACA`).
    let has_fixed_long_linker = motifs
        .iter()
        .any(|m| m.read_fraction >= 0.50 && m.std_pos < 0.5);
    let staggered_anc = motifs.iter().find(|m| m.staggered).cloned().or_else(|| {
        if has_fixed_long_linker {
            return None;
        }
        let short = detect_staggered_short_linker(tech)?;
        motifs.insert(0, short.clone());
        Some(short)
    });
    if let Some(anc_motif) = staggered_anc
        && let Some(prop) = infer_staggered_anchor(
            tech,
            cdna,
            barcode_mate,
            cdna_mate,
            anc_motif.sequence.as_bytes(),
            anc_motif.median_pos,
            &motifs,
        )
    {
        return Some(prop);
    }

    // Standard fixed-offset or multi-linker combinatorial layout.
    infer_aligned_frame(
        tech,
        cdna,
        scan_l,
        barcode_mate,
        cdna_mate,
        false,
        None,
        None,
        &motifs,
    )
}

/// Align reads on a staggered conserved anchor `anc` into a unified frame
/// `[left_var_cb][anc][right_post_anc]`, then run the unified CLPA classifier.
fn infer_staggered_anchor(
    tech: &[Vec<u8>],
    cdna: &[Vec<u8>],
    barcode_mate: &str,
    cdna_mate: &str,
    anc: &[u8],
    median_pos: f64,
    motifs: &[ConservedMotif],
) -> Option<BlindDiscoveryProposal> {
    let mut left_rev: Vec<Vec<u8>> = Vec::new();
    let mut right_fwd: Vec<Vec<u8>> = Vec::new();
    let mut cdna_al: Vec<Vec<u8>> = Vec::new();
    // For short anchors (< 8 bp), constrain the search window around `median_pos`
    // so random upstream occurrences inside CLS1 don't misalign the read.
    let min_pos = if anc.len() < 8 {
        (median_pos.floor() as usize).saturating_sub(5).max(6)
    } else {
        6
    };
    let max_pos = if anc.len() < 8 {
        (median_pos.ceil() as usize) + 6
    } else {
        MAX_SCAN_LEN
    };

    for (s, c) in tech.iter().zip(cdna.iter()) {
        if s.len() < min_pos + anc.len() + 10 {
            continue;
        }
        let search_hi = s.len().min(max_pos + anc.len());
        if search_hi < min_pos + anc.len() {
            continue;
        }
        if let Some(rel) = find_subslice(&s[min_pos..search_hi], anc) {
            let idx = min_pos + rel;
            if idx >= 6 && idx + anc.len() + 10 <= s.len() {
                let mut lr = s[..idx].to_vec();
                lr.reverse();
                left_rev.push(lr);
                right_fwd.push(s[idx + anc.len()..].to_vec());
                cdna_al.push(c.clone());
            }
        }
    }

    if left_rev.len() < 40 {
        return None;
    }

    let ll = left_rev.iter().map(Vec::len).max().unwrap_or(0).min(30);
    let lr = median_len(&right_fwd).min(MAX_SCAN_LEN.saturating_sub(ll + anc.len()));
    if ll < 6 || lr < 10 {
        return None;
    }

    let sum_l = positional_summary(&left_rev, ll);
    // Skip any constant bases immediately left of the anchor.
    let mut l_const = 0usize;
    while l_const < ll && sum_l.entropy[l_const] < VAR_ENTROPY_MIN {
        l_const += 1;
    }
    // Count high-coverage variable bases immediately upstream of `l_const` (this
    // strips off the variable-length 0..3 bp phasing stagger at the 5' end!).
    let mut l_var_len = 0usize;
    while l_const + l_var_len < ll
        && sum_l.entropy[l_const + l_var_len] >= VAR_ENTROPY_MIN
        && sum_l.coverage[l_const + l_var_len] >= 0.90
    {
        l_var_len += 1;
    }
    if l_var_len < 6 {
        return None;
    }

    let frame_len = l_var_len + l_const + anc.len() + lr;
    let mut aligned_tech: Vec<Vec<u8>> = Vec::with_capacity(left_rev.len());
    let mut aligned_cdna: Vec<Vec<u8>> = Vec::with_capacity(left_rev.len());

    for ((lr_s, rf_s), c) in left_rev.iter().zip(right_fwd.iter()).zip(cdna_al.iter()) {
        if lr_s.len() >= l_const + l_var_len && rf_s.len() >= lr {
            let mut row = Vec::with_capacity(frame_len);
            let mut left_seg = lr_s[..l_const + l_var_len].to_vec();
            left_seg.reverse();
            row.extend_from_slice(&left_seg);
            row.extend_from_slice(anc);
            row.extend_from_slice(&rf_s[..lr]);
            aligned_tech.push(row);
            aligned_cdna.push(c.clone());
        }
    }

    if aligned_tech.len() < 40 {
        return None;
    }

    infer_aligned_frame(
        &aligned_tech,
        &aligned_cdna,
        frame_len,
        barcode_mate,
        cdna_mate,
        true,
        Some(String::from_utf8_lossy(anc).into_owned()),
        Some(l_var_len),
        motifs,
    )
}

#[allow(clippy::too_many_arguments)]
fn infer_aligned_frame(
    tech: &[Vec<u8>],
    cdna: &[Vec<u8>],
    len: usize,
    barcode_mate: &str,
    cdna_mate: &str,
    anchor_relative: bool,
    anchor_seq: Option<String>,
    anchor_left_cb_len: Option<usize>,
    motifs: &[ConservedMotif],
) -> Option<BlindDiscoveryProposal> {
    let summary = positional_summary(tech, len);
    let clpa = cross_locus_agreement(tech, cdna, len, &summary)?;
    if clpa.best_kappa2 < MIN_KAPPA2_SCORE {
        return None;
    }

    let is_var: Vec<bool> = (0..len)
        .map(|p| summary.entropy[p] >= VAR_ENTROPY_MIN)
        .collect();
    let mut var_agrees: Vec<f64> = (0..len)
        .filter(|&p| is_var[p])
        .map(|p| clpa.agree[p])
        .collect();
    if var_agrees.is_empty() {
        return None;
    }
    var_agrees.sort_by(|a, b| a.total_cmp(b));
    let p90_idx = ((var_agrees.len() - 1) as f64 * 0.90).round() as usize;
    let cb_top = var_agrees[p90_idx];
    let ag_thr = if cb_top > 0.50 {
        (0.5 * (0.25 + cb_top)).max(0.42)
    } else {
        0.50
    };

    let is_cb: Vec<bool> = (0..len)
        .map(|p| is_var[p] && clpa.agree[p] > ag_thr)
        .collect();
    let cb_spans = contiguous_runs(&is_cb, 6);
    let cb_len: usize = cb_spans.iter().map(|(a, b)| b - a).sum();
    if cb_len == 0 {
        return None;
    }

    let rem_var: Vec<bool> = (0..len).map(|p| is_var[p] && !is_cb[p]).collect();
    let umi_candidates = contiguous_runs(&rem_var, 4);

    let umi_span = if !umi_candidates.is_empty() {
        let cb_min = cb_spans[0].0;
        let cb_max = cb_spans.last().unwrap().1;
        let mut trimmed: Vec<(usize, usize)> = Vec::with_capacity(umi_candidates.len());
        for &(u0, u1) in &umi_candidates {
            let sp = if u0 == cb_max || u1 == cb_min {
                trim_umi_span_pcr_dup(tech, cdna, &cb_spans, u0, u1)
            } else {
                (u0, u1)
            };
            trimmed.push(sp);
        }
        let adj: Vec<(usize, usize)> = trimmed
            .iter()
            .copied()
            .filter(|&(u0, u1)| {
                let l = u1.saturating_sub(u0);
                (u0 == cb_max || u1 == cb_min) && (4..=24).contains(&l)
            })
            .collect();
        if !adj.is_empty() {
            adj.into_iter().max_by_key(|&(a, b)| b - a)
        } else {
            trimmed.into_iter().max_by_key(|&(a, b)| b - a)
        }
    } else {
        None
    };
    let umi_len = umi_span.map_or(0, |(a, b)| b - a);

    // Identify conserved linker/constant regions (entropy < 0.70, length >= 4) up to the end of CB/UMI.
    let active_end = cb_spans
        .last()
        .map(|s| s.1)
        .unwrap_or(0)
        .max(umi_span.map_or(0, |s| s.1));
    let is_const: Vec<bool> = (0..active_end).map(|p| summary.entropy[p] < 0.70).collect();
    let linkers: Vec<LinkerSpan> = contiguous_runs(&is_const, 4)
        .into_iter()
        .map(|(a, b)| LinkerSpan {
            start: a,
            end: b,
            consensus: (a..b).map(|p| summary.consensus[p] as char).collect(),
        })
        .collect();

    // Compute per-position stats and mean CB Cohen's kappa.
    let mut cb_kappa_sum = 0.0;
    let mut cb_kappa_n = 0usize;
    let mut profile = Vec::with_capacity(len);
    for p in 0..len {
        let denom = (1.0 - summary.p2[p]).max(0.05);
        let kappa = ((clpa.agree[p] - summary.p2[p]) / denom).clamp(-1.0, 1.0);
        let in_cb = cb_spans.iter().any(|&(a, b)| (a..b).contains(&p));
        let in_umi = umi_span.is_some_and(|(a, b)| (a..b).contains(&p));
        let role = if in_cb {
            cb_kappa_sum += kappa;
            cb_kappa_n += 1;
            "cb"
        } else if in_umi {
            "umi"
        } else if summary.entropy[p] < 0.70 {
            "constant"
        } else {
            "other"
        };
        profile.push(PositionStats {
            pos: p,
            entropy_bits: summary.entropy[p],
            marginal_p2: summary.p2[p],
            cross_locus_agreement: clpa.agree[p],
            kappa,
            consensus_base: summary.consensus[p] as char,
            role: role.to_string(),
        });
    }

    let mean_cb_kappa = if cb_kappa_n > 0 {
        cb_kappa_sum / cb_kappa_n as f64
    } else {
        0.0
    };
    if mean_cb_kappa < 0.35 {
        return None;
    }

    let mode = if anchor_relative {
        DiscoveryMode::AnchorRelativeStagger
    } else if cb_spans.len() > 1 {
        DiscoveryMode::Combinatorial
    } else {
        DiscoveryMode::StandardDroplet
    };

    let candidate_geometry = if !anchor_relative {
        build_candidate_geometry(barcode_mate, len, &cb_spans, umi_span, &summary)
    } else {
        None
    };

    let confidence = if clpa.best_kappa2 >= 4.0 && mean_cb_kappa >= 0.70 && clpa.best_npairs >= 100
    {
        "high"
    } else if clpa.best_kappa2 >= 2.0 && mean_cb_kappa >= 0.40 && clpa.best_npairs >= 50 {
        "medium"
    } else {
        "low"
    }
    .to_string();

    let warning = if anchor_relative {
        "Blind CLPA statistical proposal (staggered anchor layout). Inspect the discovered anchor, CB spans, linkers, and UMI before writing a custom seqproc `.geom` or passing `-c` to `simpleaf quant`.".to_string()
    } else {
        "Blind CLPA statistical proposal (unverified against vendor barcode lists). Inspect the proposed CB/UMI/linker spans and validate before running `simpleaf quant -c <geometry>`.".to_string()
    };

    Some(BlindDiscoveryProposal {
        mode,
        barcode_mate: barcode_mate.to_string(),
        cdna_mate: cdna_mate.to_string(),
        cb_spans,
        cb_len,
        umi_span,
        umi_len,
        linkers,
        anchor_relative,
        anchor_seq,
        anchor_left_cb_len,
        candidate_geometry,
        best_kappa2: clpa.best_kappa2,
        cross_locus_pairs: clpa.best_npairs,
        reads_analyzed: tech.len(),
        mean_cb_kappa,
        confidence,
        conserved_motifs: motifs.to_vec(),
        profile,
        warning,
    })
}

/// Render a human-readable summary of a [`BlindDiscoveryResult`].
pub fn format_discovery_text(res: &BlindDiscoveryResult) -> String {
    let mut out = String::new();
    out.push_str("--- blind CLPA discovery (experimental, opt-in) ---\n");
    match res {
        BlindDiscoveryResult::NoStructure {
            reads_analyzed,
            reason,
            conserved_motifs,
        } => {
            out.push_str(&format!(
                "status        : no_structure ({reads_analyzed} reads analyzed)\n"
            ));
            out.push_str(&format!("reason        : {reason}\n"));
            if !conserved_motifs.is_empty() {
                out.push_str("top motifs    :\n");
                for m in conserved_motifs.iter().take(3) {
                    out.push_str(&format!(
                        "  {} (in {:.1}% of reads, median pos {:.1}, std {:.2})\n",
                        m.sequence,
                        m.read_fraction * 100.0,
                        m.median_pos,
                        m.std_pos
                    ));
                }
            }
        }
        BlindDiscoveryResult::Proposed(p) => {
            let mode_str = match p.mode {
                DiscoveryMode::StandardDroplet => "standard_droplet",
                DiscoveryMode::Combinatorial => "combinatorial",
                DiscoveryMode::AnchorRelativeStagger => "anchor_relative_stagger",
            };
            let cb_desc: Vec<String> = p
                .cb_spans
                .iter()
                .map(|(a, b)| format!("[{a}..{b}) ({} bp)", b - a))
                .collect();
            out.push_str(&format!(
                "status        : proposed ({mode_str}, confidence: {})\n",
                p.confidence
            ));
            out.push_str(&format!(
                "mates         : barcode={}, cDNA={} ({} reads analyzed)\n",
                p.barcode_mate, p.cdna_mate, p.reads_analyzed
            ));
            out.push_str(&format!(
                "cell barcode  : {} -> total {} bp (mean kappa={:.3}, best kappa^2={:.2}, pairs={})\n",
                cb_desc.join(" + "),
                p.cb_len,
                p.mean_cb_kappa,
                p.best_kappa2,
                p.cross_locus_pairs
            ));
            if let Some((u0, u1)) = p.umi_span {
                out.push_str(&format!(
                    "umi           : [{u0}..{u1}) ({} bp)\n",
                    p.umi_len
                ));
            } else {
                out.push_str("umi           : none detected\n");
            }
            if let Some(ref anc) = p.anchor_seq {
                out.push_str(&format!(
                    "anchor        : {} (staggered; {} bp variable CB upstream)\n",
                    anc,
                    p.anchor_left_cb_len.unwrap_or(0)
                ));
            }
            if !p.linkers.is_empty() {
                let ldesc: Vec<String> = p
                    .linkers
                    .iter()
                    .map(|l| format!("[{}..{}) {}", l.start, l.end, l.consensus))
                    .collect();
                out.push_str(&format!("linkers       : {}\n", ldesc.join(", ")));
            }
            if let Some(ref geom) = p.candidate_geometry {
                out.push_str(&format!("candidate geom: {geom}\n"));
            }
            out.push_str(&format!("WARNING       : {}\n", p.warning));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn rand_dna(&mut self, len: usize) -> Vec<u8> {
            const B: [u8; 4] = *b"ACGT";
            (0..len)
                .map(|_| B[(self.next_u64() & 3) as usize])
                .collect()
        }
    }

    #[test]
    fn discovers_unknown_standard_cb_umi_and_swapped_orientation() {
        let mut rng = SplitMix64(42);
        let n_cells = 80;
        let cells: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(14)).collect();

        let mut r1 = Vec::new();
        let mut r2 = Vec::new();
        for _ in 0..4_000 {
            let cb = &cells[(rng.next_u64() as usize) % n_cells];
            let umi = rng.rand_dna(9);
            let mut tech = Vec::with_capacity(35);
            tech.extend_from_slice(cb);
            tech.extend_from_slice(&umi);
            tech.extend_from_slice(b"TTTTTTTTTTTT");
            let cdna = rng.rand_dna(70);
            r1.push(tech);
            r2.push(cdna);
        }

        let res = discover_from_sequences(&r1, &r2);
        let BlindDiscoveryResult::Proposed(p) = res else {
            panic!("expected proposal, got {res:?}");
        };
        assert_eq!(p.mode, DiscoveryMode::StandardDroplet);
        assert_eq!(p.barcode_mate, "R1");
        assert_eq!(p.cb_spans, vec![(0, 14)]);
        assert_eq!(p.umi_span, Some((14, 23)));
        assert_eq!(p.candidate_geometry.as_deref(), Some("1{b[14]u[9]x:}2{r:}"));

        // Swapped R1/R2 must recover barcode_mate == "R2" and valid geometry.
        let res_sw = discover_from_sequences(&r2, &r1);
        let BlindDiscoveryResult::Proposed(ps) = res_sw else {
            panic!("expected swapped proposal, got {res_sw:?}");
        };
        assert_eq!(ps.barcode_mate, "R2");
        assert_eq!(ps.cb_spans, vec![(0, 14)]);
        assert_eq!(ps.umi_span, Some((14, 23)));
        assert_eq!(
            ps.candidate_geometry.as_deref(),
            Some("1{r:}2{b[14]u[9]x:}")
        );
    }

    #[test]
    fn discovers_combinatorial_split_cb_with_linker_and_umi() {
        let mut rng = SplitMix64(1337);
        let n_cells = 80;
        let cb1s: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(8)).collect();
        let cb2s: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(8)).collect();
        let linker = b"GTCGACGTAC"; // 10 bp conserved linker

        let mut r1 = Vec::new();
        let mut r2 = Vec::new();
        for _ in 0..4_000 {
            let cid = (rng.next_u64() as usize) % n_cells;
            let umi = rng.rand_dna(8);
            let mut tech = Vec::new();
            tech.extend_from_slice(&cb1s[cid]);
            tech.extend_from_slice(linker);
            tech.extend_from_slice(&cb2s[cid]);
            tech.extend_from_slice(&umi);
            tech.extend_from_slice(b"TTTTTTTTTT");
            r1.push(tech);
            r2.push(rng.rand_dna(65));
        }

        let BlindDiscoveryResult::Proposed(p) = discover_from_sequences(&r1, &r2) else {
            panic!("expected combinatorial proposal");
        };
        assert_eq!(p.mode, DiscoveryMode::Combinatorial);
        assert_eq!(p.cb_spans, vec![(0, 8), (18, 26)]);
        assert_eq!(p.umi_span, Some((26, 34)));
        assert_eq!(p.linkers.len(), 1);
        assert_eq!(p.linkers[0].consensus, "GTCGACGTAC");
        assert_eq!(
            p.candidate_geometry.as_deref(),
            Some("1{b[8]f[GTCGACGTAC]b[8]u[8]x:}2{r:}")
        );
    }

    #[test]
    fn discovers_staggered_multi_segment_chemistry() {
        let mut rng = SplitMix64(2026);
        let n_cells = 80;
        let cls1: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(9)).collect();
        let cls2: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(9)).collect();
        let cls3: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(9)).collect();
        let l1 = b"ACTGGCCTGCGA"; // 12 bp
        let l2 = b"GGTAGCGGTGACA"; // 13 bp
        let staggers: [&[u8]; 4] = [b"", b"A", b"GT", b"TCA"];

        let mut r1 = Vec::new();
        let mut r2 = Vec::new();
        for i in 0..4_500 {
            let cid = (rng.next_u64() as usize) % n_cells;
            let umi = rng.rand_dna(8);
            let mut tech = Vec::new();
            tech.extend_from_slice(staggers[i % 4]);
            tech.extend_from_slice(&cls1[cid]);
            tech.extend_from_slice(l1);
            tech.extend_from_slice(&cls2[cid]);
            tech.extend_from_slice(l2);
            tech.extend_from_slice(&cls3[cid]);
            tech.extend_from_slice(&umi);
            tech.extend_from_slice(b"TTTTTTTTTTTT");
            r1.push(tech);
            r2.push(rng.rand_dna(70));
        }

        let BlindDiscoveryResult::Proposed(p) = discover_from_sequences(&r1, &r2) else {
            panic!("expected staggered proposal");
        };
        assert_eq!(p.mode, DiscoveryMode::AnchorRelativeStagger);
        assert!(p.anchor_relative);
        assert_eq!(p.cb_spans, vec![(0, 9), (21, 30), (43, 52)]);
        assert_eq!(p.cb_len, 27);
        assert_eq!(p.umi_span, Some((52, 60)));
        assert_eq!(p.umi_len, 8);
        assert_eq!(p.linkers.len(), 2);
    }

    #[test]
    fn rejects_pure_random_reads_without_false_proposal() {
        let mut rng = SplitMix64(99);
        let r1: Vec<Vec<u8>> = (0..3_000).map(|_| rng.rand_dna(60)).collect();
        let r2: Vec<Vec<u8>> = (0..3_000).map(|_| rng.rand_dna(60)).collect();

        let res = discover_from_sequences(&r1, &r2);
        assert!(
            matches!(res, BlindDiscoveryResult::NoStructure { .. }),
            "random reads must not yield a blind proposal: {res:?}"
        );
    }

    #[test]
    fn trims_trailing_variable_sequence_from_umi_via_pcr_duplicates() {
        let mut rng = SplitMix64(777);
        let n_cells = 40;
        let cells: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(16)).collect();
        // Create 200 distinct molecules (cell + umi + locus) each sequenced ~15 times
        // with random trailing bases after the 10 bp UMI.
        let mut mols = Vec::new();
        for _ in 0..200 {
            let cid = (rng.next_u64() as usize) % n_cells;
            let umi = rng.rand_dna(10);
            let cdna = rng.rand_dna(70);
            mols.push((cid, umi, cdna));
        }

        let mut r1 = Vec::new();
        let mut r2 = Vec::new();
        for _ in 0..3_500 {
            let (cid, umi, cdna) = &mols[(rng.next_u64() as usize) % mols.len()];
            let mut tech = Vec::with_capacity(42);
            tech.extend_from_slice(&cells[*cid]);
            tech.extend_from_slice(umi);
            // Independent random trailing 16 bp (not shared across PCR duplicates!)
            tech.extend_from_slice(&rng.rand_dna(16));
            r1.push(tech);
            r2.push(cdna.clone());
        }

        let BlindDiscoveryResult::Proposed(p) = discover_from_sequences(&r1, &r2) else {
            panic!("expected proposal");
        };
        assert_eq!(p.cb_spans, vec![(0, 16)]);
        assert_eq!(p.umi_span, Some((16, 26)));
        assert_eq!(p.umi_len, 10);
    }

    #[test]
    fn discovers_from_gzipped_fastq_files() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let td = tempfile::tempdir().unwrap();
        let r1_path = td.path().join("unknown_R1.fastq.gz");
        let r2_path = td.path().join("unknown_R2.fastq.gz");

        let mut rng = SplitMix64(12345);
        let n_cells = 60;
        let cells: Vec<Vec<u8>> = (0..n_cells).map(|_| rng.rand_dna(14)).collect();

        {
            let mut g1 = GzEncoder::new(
                std::fs::File::create(&r1_path).unwrap(),
                Compression::fast(),
            );
            let mut g2 = GzEncoder::new(
                std::fs::File::create(&r2_path).unwrap(),
                Compression::fast(),
            );
            let q1 = "I".repeat(35);
            let q2 = "I".repeat(65);
            for i in 0..3_000 {
                let cb = &cells[(rng.next_u64() as usize) % n_cells];
                let umi = rng.rand_dna(9);
                let mut s1 = Vec::with_capacity(35);
                s1.extend_from_slice(cb);
                s1.extend_from_slice(&umi);
                s1.extend_from_slice(b"TTTTTTTTTTTT");
                let s2 = rng.rand_dna(65);
                writeln!(g1, "@r{i}\n{}\n+\n{q1}", std::str::from_utf8(&s1).unwrap()).unwrap();
                writeln!(g2, "@r{i}\n{}\n+\n{q2}", std::str::from_utf8(&s2).unwrap()).unwrap();
            }
            g1.finish().unwrap();
            g2.finish().unwrap();
        }

        let BlindDiscoveryResult::Proposed(p) =
            discover_from_fastqs(&r1_path, &r2_path, 32_000).unwrap()
        else {
            panic!("expected proposal from gzipped FASTQs");
        };
        assert_eq!(p.cb_spans, vec![(0, 14)]);
        assert_eq!(p.umi_span, Some((14, 23)));
        assert_eq!(p.candidate_geometry.as_deref(), Some("1{b[14]u[9]x:}2{r:}"));
    }

    #[test]
    #[ignore = "requires local human BD Rhapsody FASTQ test dataset"]
    fn blind_discovery_on_real_bd_rhapsody_fastqs() {
        let r1 = Path::new(
            "/scratch1/rob/alevin-fry-ecosystem/workdir.noindex/complex_e2e/bd_vdjnext2034/VDJ2034_WTA_R1.fastq.gz",
        );
        let r2 = Path::new(
            "/scratch1/rob/alevin-fry-ecosystem/workdir.noindex/complex_e2e/bd_vdjnext2034/VDJ2034_WTA_R2.fastq.gz",
        );
        let res = discover_from_fastqs(r1, r2, 64_000).unwrap();
        let BlindDiscoveryResult::Proposed(p) = res else {
            panic!("expected blind proposal on real BD Rhapsody FASTQs, got {res:?}");
        };
        assert_eq!(p.barcode_mate, "R1");
        assert!(
            p.anchor_relative,
            "BD Rhapsody has a 0-3 bp phasing stagger"
        );
        assert_eq!(p.cb_spans, vec![(0, 9), (13, 22), (26, 35)]);
        assert_eq!(p.cb_len, 27);
        assert_eq!(p.umi_span, Some((35, 43)));
        assert_eq!(p.umi_len, 8);
    }
}
