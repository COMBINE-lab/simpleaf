use std::process::{Command, Output};

use tempfile::tempdir;

fn run_simpleaf(args: &[&str]) -> Output {
    let binary = env!("CARGO_BIN_EXE_simpleaf");
    let af_home = tempdir().expect("unable to create temp ALEVIN_FRY_HOME");
    let mut cmd = Command::new(binary);
    cmd.args(args);
    cmd.env("ALEVIN_FRY_HOME", af_home.path());
    cmd.output().expect("failed to execute simpleaf")
}

fn assert_parse_error(args: &[&str]) {
    let output = run_simpleaf(args);
    assert!(
        !output.status.success(),
        "expected parse error for args {:?}",
        args
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Usage:"),
        "expected clap usage in stderr for {:?}, got:\n{}",
        args,
        stderr
    );
}

#[test]
fn quant_requires_input_type_group() {
    assert_parse_error(&[
        "quant", "-c", "10xv3", "-o", "/tmp/out", "-r", "cr-like", "--knee",
    ]);
}

#[test]
fn quant_rejects_conflicting_map_inputs() {
    assert_parse_error(&[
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
        "--index",
        "/tmp/index",
        "-1",
        "r1.fastq",
        "-2",
        "r2.fastq",
    ]);
}

#[test]
fn index_requires_gtf_when_fasta_is_provided() {
    assert_parse_error(&["index", "-f", "genome.fa", "-o", "/tmp/index_out"]);
}

#[test]
fn atac_command_requires_subcommand() {
    assert_parse_error(&["atac"]);
}

fn run_simpleaf_without_af_home(args: &[&str]) -> Output {
    let binary = env!("CARGO_BIN_EXE_simpleaf");
    let mut cmd = Command::new(binary);
    cmd.args(args);
    cmd.env_remove("ALEVIN_FRY_HOME");
    cmd.output().expect("failed to execute simpleaf")
}

#[test]
fn help_and_version_do_not_require_af_home() {
    for args in [
        &["--version"][..],
        &["--help"][..],
        &["index", "--help"][..],
        &["quant", "--version"][..],
    ] {
        let output = run_simpleaf_without_af_home(args);
        assert!(
            output.status.success(),
            "expected success for args {:?} without ALEVIN_FRY_HOME, got status {:?}\nstderr:\n{}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("simpleaf"),
            "expected help/version text for {:?}, got:\n{}",
            args,
            stdout
        );
    }
}

#[test]
fn commands_still_require_af_home() {
    let output = run_simpleaf_without_af_home(&["inspect"]);
    assert!(
        !output.status.success(),
        "expected `inspect` to fail without ALEVIN_FRY_HOME"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("$ALEVIN_FRY_HOME is unset"),
        "expected the ALEVIN_FRY_HOME error, got:\n{}",
        stderr
    );
}

#[cfg(unix)]
#[test]
fn quant_auto_chemistry_rejects_fifo_without_blocking() {
    let binary = env!("CARGO_BIN_EXE_simpleaf");
    let dir = tempdir().expect("unable to create temp workspace");
    let af_home = dir.path().join("af_home");
    let index_dir = dir.path().join("index");
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&af_home).expect("create af_home");
    std::fs::create_dir_all(&index_dir).expect("create index_dir");

    let t2g = dir.path().join("t2g.tsv");
    std::fs::write(&t2g, "tx1\tgene1\n").expect("write t2g");

    let af_info = serde_json::json!({
        "prog_info": {
            "piscem": {"exe_path": "/bin/echo", "version": "0.24.0"},
            "alevin_fry": {"exe_path": "/bin/echo", "version": "0.19.0"},
            "macs": null
        }
    });
    std::fs::write(
        af_home.join("simpleaf_info.json"),
        serde_json::to_string_pretty(&af_info).expect("serialize simpleaf_info.json"),
    )
    .expect("write simpleaf_info.json");

    let index_json = serde_json::json!({
        "index_type": "piscem",
        "t2g_file": t2g.to_string_lossy()
    });
    std::fs::write(
        index_dir.join("simpleaf_index.json"),
        serde_json::to_string_pretty(&index_json).expect("serialize simpleaf_index.json"),
    )
    .expect("write simpleaf_index.json");

    let fifo1 = dir.path().join("r1.fifo");
    let fifo2 = dir.path().join("r2.fifo");
    for fifo in [&fifo1, &fifo2] {
        let status = Command::new("mkfifo")
            .arg(fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed for {:?}", fifo);
    }

    let output = Command::new(binary)
        .env("ALEVIN_FRY_HOME", &af_home)
        .args([
            "quant",
            "-c",
            "auto",
            "-o",
            &out_dir.to_string_lossy(),
            "-r",
            "cr-like",
            "--knee",
            "-i",
            &index_dir.to_string_lossy(),
            "-1",
            &fifo1.to_string_lossy(),
            "-2",
            &fifo2.to_string_lossy(),
        ])
        .output()
        .expect("failed to execute simpleaf quant");

    assert!(
        !output.status.success(),
        "expected `simpleaf quant -c auto` to reject FIFO inputs"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("seekable regular files") && combined.contains("not a regular file"),
        "expected seekable-regular-file error for FIFO, got:\n{}",
        combined
    );
}

#[test]
fn chemistry_detect_help_exposes_opt_in_blind_discover() {
    let output = run_simpleaf_without_af_home(&["chemistry", "detect", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--blind-discover"),
        "expected --blind-discover flag in help output:\n{stdout}"
    );
}
