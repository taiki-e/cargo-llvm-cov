// SPDX-License-Identifier: Apache-2.0 OR MIT

#![cfg(not(miri))] // Miri doesn't support std::process::Command: https://github.com/rust-lang/miri/issues/3374

mod auxiliary;

use std::{
    collections::HashSet,
    io::{self, Write as _},
    path::Path,
    process::Command,
};

use build_context::RUSTC_MINOR_VERSION;
use cargo_config2::{Config, Flags, ResolveOptions, cfg::TargetVendor};
use fs_err as fs;
use test_helper::cli::CommandTestExt as _;

use self::auxiliary::*;

const SUBCOMMANDS: &[&str] = &["", "run", "report", "clean", "show-env", "nextest"];

fn test_set() -> Vec<(&'static str, &'static [&'static str])> {
    let mut set: Vec<(&'static str, &'static [&'static str])> = vec![
        ("summary.txt", &[]),
        ("txt", &["--text", "--show-instantiations"]),
        ("hide-instantiations.txt", &["--text"]),
        ("lcov.info", &["--lcov", "--summary-only"]),
        // TODO: test Cobertura output
        ("codecov.json", &["--codecov"]),
    ];
    if RUSTC_MINOR_VERSION >= 95 {
        // LLVM 22 (1.95) bumped llvm.coverage.json.export version.
        set.push(("json", &["--json", "--summary-only"]));
        // TODO: full JSON output is unstable between platform.
        // ("full.json", &["--json"]),
    }
    set
}

fn run(model: &str, name: &str, args: &[&str], envs: &[(&str, &str)]) {
    for (extension, args2) in test_set() {
        test_report(model, name, extension, None, &[args2, args].concat(), envs);
    }
}

fn cargo_llvm_cov_in(subcommand: &str, workspace_root: &Path) -> Command {
    let mut cmd = cargo_llvm_cov(subcommand);
    cmd.current_dir(workspace_root)
        .env("CARGO_TARGET_DIR", workspace_root.join("target"))
        .env_remove("CARGO_LLVM_COV_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    cmd
}

// TODO:
// - add tests for non-crates.io dependencies

#[test]
fn real1() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    run("real1", "workspace_root", &[], &[]);
    run("real1", "all", &["--all"], &[]);
    run("real1", "manifest_path", &["--manifest-path", "member1/member2/Cargo.toml"], &[]);
    run("real1", "package1", &["--package", "member2"], &[]);
    run("real1", "exclude", &["--all", "--exclude", "crate1"], &[]);
}

#[test]
fn virtual1() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    run("virtual1", "workspace_root", &[], &[]);
    run("virtual1", "package1", &["--package", "member1"], &[]);
    run("virtual1", "package2", &["--package", "member1", "--package", "member2"], &[]);
    run("virtual1", "package3", &["--package", "member2"], &[]);
    run("virtual1", "package4", &["--package", "member3"], &[]);
    run("virtual1", "package5", &["--package", "member4"], &[]);
    run("virtual1", "package6", &["--package", "member3", "--package", "member4"], &[]);
    run("virtual1", "exclude1", &["--workspace", "--exclude", "member1"], &[]);
    run("virtual1", "exclude2", &["--workspace", "--exclude", "member2"], &[]);
    run(
        "virtual1",
        "exclude-from-report1",
        &["--workspace", "--exclude-from-report", "member1"],
        &[],
    );
    run(
        "virtual1",
        "exclude-from-report2",
        &["--workspace", "--exclude-from-report", "member2"],
        &[],
    );
    run("virtual1", "exclude-from-test1", &["--workspace", "--exclude-from-test", "member1"], &[]);
    run("virtual1", "exclude-from-test2", &["--workspace", "--exclude-from-test", "member2"], &[]);
}

#[test]
fn no_test() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    run("no_test", "no_test", &[], &[]);
    if !(cfg!(windows) && cfg!(target_env = "msvc")) {
        run("no_test", "link_dead_code", &[], &[("RUSTFLAGS", "-C link-dead-code")]);
    }
}

#[test]
fn bin_crate() {
    if RUSTC_MINOR_VERSION < 100 {
        return; // 1.100 changed report generation
    }
    run("bin_crate", "bin_crate", &[], &[]);

    let model = "bin_crate";
    let name = "run";
    for (extension, args2) in test_set() {
        test_report(model, name, extension, Some("run"), &[args2, &["--", "1"]].concat(), &[]);
    }
}

#[test]
fn continuous_mode() {
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        return; // hang
    }
    for (option, count) in [(None, 0), (Some("--continuous-mode"), 1)] {
        let project = test_project("continuous_mode");
        let mut cmd = cargo_llvm_cov_in("test", project.path());
        if option.is_some() {
            let env = std::env::vars_os()
                .filter(|(k, _)| !cmd.get_envs().any(|(key, val)| key == k && val.is_none()));
            let config =
                Config::load_with_options(project.path(), ResolveOptions::default().env(env))
                    .unwrap();
            let targets = config.build_target_for_config(None::<&str>).unwrap();
            let [target] = targets.as_slice() else { panic!("expected one target: {targets:?}") };
            if config.cfg::<TargetVendor, _>(target).unwrap() == Some(TargetVendor::apple) {
                let mut flags = config.rustflags(target).unwrap().unwrap_or_default();
                let mut previous = "";
                let custom_linker = flags.flags.iter().any(|arg| {
                    let codegen = match previous {
                        "-C" | "--codegen" => Some(arg.as_str()),
                        _ => arg.strip_prefix("-C").or_else(|| arg.strip_prefix("--codegen=")),
                    };
                    previous = arg;
                    matches!(
                        codegen.and_then(|opt| opt.split_once('=')),
                        Some(("linker" | "linker-flavor" | "linker_flavor", _))
                    )
                });
                if config.linker(target).unwrap().is_some() || custom_linker {
                    eprintln!(
                        "skipping --continuous-mode because a custom Apple linker driver used"
                    );
                    continue;
                }
                for section in ["__llvm_prf_cnts", "__llvm_prf_bits", "__llvm_prf_data"] {
                    flags.push(format!("-Clink-arg=-Wl,-sectalign,__DATA,{section},0x4000"));
                }
                cmd.env("CARGO_ENCODED_RUSTFLAGS", flags.encode().unwrap());
            }
        }
        let output = cmd
            .args(option)
            .args(["--test", "kill", "--text"])
            .env_remove("LLVM_PROFILE_FILE_NAME")
            .assert_success();
        output.stdout_contains(format!(" {count}|    println!(\"ready\");"));
        output.stdout_contains(" 0|        println!(\"received input\");");
    }
}

#[allow(clippy::disallowed_methods)] // use std::env::var_os since this is test
fn skip_nextest() -> bool {
    std::env::var_os("CI").is_none()
        && Command::new("cargo-nextest")
            .arg("--version")
            .output()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

#[test]
fn nextest_profiles() {
    if skip_nextest() {
        return;
    }
    for (model, threshold) in [("bin_crate", "50"), ("build_dir", "100")] {
        let workspace_root = test_project(model);
        for args in [
            &[][..],
            &["--profile", "default", "--cargo-profile", "dev"],
            &["--profile", "ci"],
            &["--profile", "ci", "--cargo-profile", "dev"],
        ] {
            let mut cmd = cargo_llvm_cov_in("nextest", workspace_root.path());
            if model == "build_dir" {
                // Keep the fixture's {cargo-cache-home}/build directory inside the tempdir.
                cmd.env("CARGO_HOME", workspace_root.path().join("cargo-home"));
            }
            cmd.args(["--text", "--fail-under-lines", threshold]).args(args).assert_success();
        }
    }
}

fn test_nextest_archive(model: &str, args: &[&str], threshold: &str) {
    let workspace_root = test_project(model);
    cargo_llvm_cov_in("nextest-archive", workspace_root.path())
        .args(["--archive-file", "a.tar.zst"])
        .args(args)
        .assert_success();
    cargo_llvm_cov_in("nextest", workspace_root.path())
        .args(["--archive-file", "a.tar.zst", "--text", "--fail-under-lines", threshold])
        .assert_success();
    cargo_llvm_cov_in("report", workspace_root.path())
        .args(["--nextest-archive-file", "a.tar.zst", "--fail-under-lines", threshold])
        .assert_success();
}

#[test]
fn nextest_archive() {
    if skip_nextest() {
        return;
    }
    for args in [&[][..], &["--release"], &["--cargo-profile", "custom"], &[
        "--target",
        build_context::TARGET,
    ]] {
        test_nextest_archive("real1", args, "70");
    }
    test_nextest_archive(
        "issue520",
        &["--target", build_context::TARGET, "--coverage-target-only"],
        "100",
    );
}

#[test]
fn nextest_archive_host_and_target() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // trybuild requires Rust 1.88.
    }
    if skip_nextest() || build_context::TARGET != build_context::HOST {
        return;
    }
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // coverage is not supported yet on this host.
        return;
    }
    // --target puts the proc macro and integration test in separate profile directories.
    test_nextest_archive("trybuild", &["--target", build_context::HOST], "50");
}

#[test]
fn nextest_archive_partitions() {
    if skip_nextest() {
        return;
    }
    let report = test_project("real1");
    let archive = report.path().join("tests.tar.zst");
    {
        let build = test_project("real1");
        cargo_llvm_cov_in("nextest-archive", build.path())
            .args(["--remap-path-prefix", "--archive-file"])
            .arg(&archive)
            .assert_success();
    }

    let target = report.path().join("target/llvm-cov-target");
    fs::create_dir_all(&target).unwrap();
    for shard in 1..=2 {
        let worker = test_project("real1");
        cargo_llvm_cov_in("nextest", worker.path())
            .args(["--no-report", "--archive-file"])
            .arg(&archive)
            .arg("--workspace-remap")
            .arg(worker.path())
            .args(["--partition", &format!("slice:{shard}/2"), "--retries=0"])
            .env("LLVM_PROFILE_FILE_NAME", format!("shard-{shard}-%p-%m.profraw"))
            .assert_success();
        for entry in fs::read_dir(worker.path().join("target/llvm-cov-target")).unwrap() {
            let entry = entry.unwrap();
            if entry.path().extension().is_some_and(|ext| ext == "profraw") {
                fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
            }
        }
    }
    let decoder =
        ruzstd::decoding::StreamingDecoder::new(fs::File::open(&archive).unwrap()).unwrap();
    tar::Archive::new(decoder).unpack(&target).unwrap();
    cargo_llvm_cov_in("report", report.path())
        .args(["--text", "--remap-path-prefix", "--nextest-archive-file"])
        .arg(&archive)
        .assert_success()
        .stdout_contains("4|pub fn func(x: u32)");
}

#[test]
fn dep_coverage() {
    let workspace_root = test_project("dep_coverage");
    let package_dir = regex::Regex::new(r"[/\\](regex(?:-syntax)?)-[0-9]").unwrap();
    for (deps, min) in
        [("regex", "2"), ("regex-syntax", "20"), ("regex", "2"), ("regex,regex-syntax", "20")]
    {
        let output = cargo_llvm_cov_in("", workspace_root.path())
            .args(["--dep-coverage", deps, "--fail-under-lines", min])
            .args(["--lcov", "--summary-only"])
            .assert_success();
        let reported: HashSet<_> = output
            .stdout
            .lines()
            .filter_map(|line| line.strip_prefix("SF:"))
            .map(|file| {
                let captures = package_dir
                    .captures(file)
                    .unwrap_or_else(|| panic!("unexpected coverage for {file}"));
                captures.get(1).unwrap().as_str()
            })
            .collect();
        assert_eq!(reported, deps.split(',').collect(), "--dep-coverage {deps}");
    }
}

#[test]
fn instantiations() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    // TODO: fix https://github.com/taiki-e/cargo-llvm-cov/issues/43
    run("instantiations", "instantiations", &[], &[]);
}

#[test]
fn report_forwards_llvm_warnings() {
    let workspace = test_project("bin_crate");
    let root = workspace.path();
    cargo_llvm_cov_in("", root).assert_success();
    cargo_llvm_cov_in("clean", root).arg("--profraw-only").assert_success();
    let profile = root
        .join("target/llvm-cov-target")
        .join(format!("{}.profdata", root.file_name().unwrap().to_str().unwrap()));
    fs::OpenOptions::new()
        .write(true)
        .open(profile)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();

    let path = root.join("coverage.info");
    cargo_llvm_cov_in("report", root)
        .args(["--lcov", "--output-path"])
        .arg(&path)
        .assert_success()
        .stderr_contains("profile data may be out of date");
    let lcov = fs::read_to_string(path).unwrap();
    assert!(lcov.contains("SF:"));
    assert!(!lcov.contains("warning:"));
}

// --use-llvm-cov-argfile should give the same report as inline -object arguments.
#[test]
fn report_use_llvm_cov_argfile() {
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // coverage is not supported yet on this host.
        return;
    }
    let workspace = test_project("bin_crate");
    let root = workspace.path();
    let target = build_context::TARGET;
    cargo_llvm_cov_in("run", root)
        .args(["--target", target, "--no-report", "--", "1"])
        .assert_success();

    let args = ["--target", target, "--json", "--summary-only", "--fail-under-lines=0"];
    let expected = cargo_llvm_cov_in("report", root).args(args).assert_success();
    expected.stdout_contains("main.rs");

    // Move all binaries out of automatic discovery so each report needs its explicit object.
    let debug = root.join("target/llvm-cov-target").join(target).join("debug");
    fs::rename(debug, root.join("objects")).unwrap();
    let bin = root.join("objects/bin_crate").with_extension(std::env::consts::EXE_EXTENSION);

    // An object named @args must not expand the contents of args.
    fs::write(root.join("args"), "--invalid-option").unwrap();
    for name in ["@args", "covered binary caf\u{e9}^%PATH%!TEMP!", "covered^%PATH%!TEMP!"] {
        fs::copy(&bin, root.join(name)).unwrap();
        let object = format!("--object={name}");
        cargo_llvm_cov_in("report", root)
            .args(args)
            .arg(&object)
            .assert_success()
            .stdout_eq(&expected.stdout);
        cargo_llvm_cov_in("report", root)
            .args(["--verbose", "--use-llvm-cov-argfile"])
            .args(args)
            .arg(&object)
            .assert_success()
            .stderr_contains("llvm-cov-objects-")
            .stdout_eq(&expected.stdout);
    }
}

// `--coverage-watermark` only changes the colors in the html report, so there is nothing stable
// to snapshot. Just check that the html report is still generated when the flag is passed.
#[test]
fn coverage_watermark() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    let workspace_root = test_project("real1");
    let output_dir = tempfile::tempdir().unwrap();
    cargo_llvm_cov("test")
        .args(["--html", "--coverage-watermark", "70,40", "--output-dir"])
        .arg(output_dir.path())
        .current_dir(workspace_root.path())
        .assert_success();
    assert!(output_dir.path().join("html").join("index.html").exists());
}

#[cfg(unix)] // `echo` may not be available on Windows.
#[test]
fn coverage_watermark_llvm_version_check() {
    let workspace_root = test_project("real1");
    cargo_llvm_cov("test")
        .args(["--html", "--coverage-watermark=70,40"])
        .env("LLVM_COV", "echo")
        .env("LLVM_PROFDATA", "echo")
        .current_dir(workspace_root.path())
        .assert_failure()
        .stderr_contains("--coverage-watermark requires llvm-cov from LLVM 15+");
    assert!(!workspace_root.path().join("target/llvm-cov-target").exists());
}

#[test]
fn cargo_config() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    run("cargo_config", "cargo_config", &[], &[]);
    run("cargo_config_toml", "cargo_config_toml", &[], &[]);
}

#[test]
fn branch() {
    if !build_context::RUSTC_NIGHTLY {
        return;
    }
    let project = test_project("cargo_config");
    cargo_llvm_cov_in("test", project.path())
        .args(["--branch", "--text", "--fail-under-lines", "80"])
        .assert_success()
        .stdout_contains("Branch (");
}

#[test]
fn doctests() {
    if !build_context::RUSTC_NIGHTLY {
        return;
    }
    let project = test_project("doctests");
    for branch in [None, Some("--branch")] {
        let output = cargo_llvm_cov_in("test", project.path())
            .args(["--doctests", "--text", "--fail-under-lines", "30"])
            .args(branch)
            .assert_success();
        output.stderr_contains(" - clamp_to_zero (line ");
        // TODO: On Windows, the persisted rust_out.exe is currently missing from the report.
        #[cfg(not(windows))]
        output.stdout_contains("1|        return 0;");
        if branch.is_some() {
            output.stdout_contains("Branch (");
        }
    }
}

#[test]
fn doctests_remap_path_prefix() {
    if !build_context::RUSTC_NIGHTLY || RUSTC_MINOR_VERSION < 90 {
        return;
    }
    let project = test_project("doctests");
    let output = cargo_llvm_cov_in("test", project.path())
        .args(["--doctests", "--remap-path-prefix", "--lcov"])
        .assert_success();
    let files: Vec<_> =
        output.stdout.lines().filter_map(|line| line.strip_prefix("SF:")).map(Path::new).collect();
    assert_eq!(files, [Path::new("src/lib.rs")]);
    // TODO: On Windows, the persisted rust_out.exe is currently missing from the report.
    #[cfg(not(windows))]
    output.stdout_contains("DA:2,1");
}

#[test]
fn trybuild() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // coverage is not supported yet on this host.
        return;
    }
    run("trybuild", "trybuild", &["--test", "ui"], &[]);
    run("trybuild", "trybuild_target", &["--test", "ui", "--target", build_context::TARGET], &[]);
}

#[test]
fn ui_test() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // coverage is not supported yet on this host.
        return;
    }
    if build_context::TARGET != build_context::HOST {
        // report is a bit different from other targets (no Unexecuted instantiation)
        return;
    }
    run("ui_test", "ui_test", &["--test", "ui"], &[]);
    run("ui_test", "ui_test_target", &["--test", "ui", "--target", build_context::TARGET], &[]);
}

#[test]
fn build_dir() {
    if RUSTC_MINOR_VERSION < 91 {
        return; // build-dir requires Cargo 1.91.
    }
    run("build_dir", "build_dir", &[], &[]);
}

#[test]
fn build_dir_layout_v2() {
    if RUSTC_MINOR_VERSION < 100 {
        return; // build-dir v2 layout stabilized in Rust 1.100
    }
    run("real1", "workspace_root", &[], &[("CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT", "true")]);
    run("real1", "all", &["--all"], &[("CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT", "true")]);
    run("real1", "manifest_path", &["--manifest-path", "member1/member2/Cargo.toml"], &[(
        "CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT",
        "true",
    )]);
    run("real1", "package1", &["--package", "member2"], &[(
        "CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT",
        "true",
    )]);
    run("real1", "exclude", &["--all", "--exclude", "crate1"], &[(
        "CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT",
        "true",
    )]);
}

// https://github.com/taiki-e/cargo-llvm-cov/issues/303
#[test]
fn issue303() {
    if RUSTC_MINOR_VERSION < 100 {
        return; // 1.100 changed report generation
    }
    run("issue303", "issue303", &["--manifest-path", "one/Cargo.toml", "--workspace"], &[]);
}

// https://github.com/taiki-e/cargo-llvm-cov/issues/361
#[test]
fn issue361() {
    if RUSTC_MINOR_VERSION < 100 {
        return; // 1.88 changed report generation
    }
    run("issue361", "issue361", &["--package", "crate-b"], &[]);
}

// https://github.com/taiki-e/cargo-llvm-cov/issues/520
// A unit dir extracted without `fingerprint`/`run` must still be detected as the v2 layout.
#[test]
fn issue520() {
    if RUSTC_MINOR_VERSION < 100 {
        return; // build-dir v2 layout stabilized in Rust 1.100
    }
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // issue520 test crate has build script but coverage is not supported yet on this host.
        // TODO: Using --coverage-target-only on aarch64-pc-windows-msvc is better approach here.
        return;
    }
    let model = "issue520";
    let workspace_root = test_project(model);
    let output_path = fixtures_dir().join("coverage-reports").join(model).join("report.txt");
    fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    let expected = &fs::read_to_string(&output_path).unwrap_or_default();
    let mut cmd = cargo_llvm_cov("");
    cmd.args(["--color", "never", "--output-path"])
        .arg(&output_path)
        .arg("--remap-path-prefix")
        .current_dir(workspace_root.path())
        .env("CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT", "true");

    if build_context::TARGET == build_context::HOST {
        cmd.env_remove("CARGO_BUILD_TARGET");
    }
    cmd.assert_success();

    if build_context::TARGET != build_context::HOST {
        return;
    }

    let target_dir = workspace_root.path().join("target/llvm-cov-target");
    let mut build_script_out = None;
    let mut extra_binary = None;
    for entry in fs::read_dir(target_dir.join("debug/build/out")).unwrap() {
        let unit = entry.unwrap().path();
        let out = unit.join("out");
        if unit.join("run").is_dir() {
            build_script_out = Some(out);
            fs::remove_dir_all(unit.join("run")).unwrap();
        } else {
            let hash = unit.file_name().unwrap().to_str().unwrap();
            let suffix = std::env::consts::EXE_SUFFIX;
            let test = out.join(format!("issue520-{hash}{suffix}"));
            if test.is_file() {
                let extra = out.join(format!("issue520{suffix}"));
                fs::rename(test, &extra).unwrap();
                extra_binary = Some(extra);
            }
        }
        fs::remove_dir_all(unit.join("fingerprint")).unwrap();
    }
    let build_script_out = build_script_out.unwrap();
    let extra_binary = extra_binary.unwrap();
    fs::copy(
        build_script_out.join("issue520-deadbeef.exe"),
        extra_binary.with_file_name("out-aabb.exe"),
    )
    .unwrap();
    fs::copy(extra_binary, build_script_out.join("out-ccdd.exe")).unwrap();
    fs::create_dir_all(target_dir.join("nextest")).unwrap();
    fs::write(
        target_dir.join("nextest/binaries-metadata.json"),
        serde_json::json!({
            "rust-build-meta": {
                "base-output-directories": ["debug"],
                "build-script-out-dirs": {"out": build_script_out.strip_prefix(&target_dir).unwrap()},
            },
            "rust-binaries": {},
        })
        .to_string(),
    )
    .unwrap();

    for (subcommand, args) in [("report", &[][..]), ("test", &["--no-clean"][..])] {
        cargo_llvm_cov(subcommand)
            .args(args)
            .args(["--verbose", "--color", "never", "--output-path"])
            .arg(&output_path)
            .arg("--remap-path-prefix")
            .env("RUSTFLAGS", "--cfg second_build")
            .env("CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT", "true")
            .env_remove("CARGO_BUILD_TARGET")
            .current_dir(workspace_root.path())
            .assert_success()
            .stderr_not_contains("out-aabb.exe")
            .stderr_not_contains("out-ccdd.exe");
        normalize_output(&output_path, &[]);
        assert_output(&output_path, expected);
    }
}

#[test]
fn no_coverage() {
    if !build_context::RUSTC_NIGHTLY {
        return; // feature(coverage_attribute) requires nightly
    }
    let model = "no_coverage";
    for (extension, args2) in test_set() {
        // TODO: On windows, the order of the instantiations in the generated coverage report will be different.
        if extension == "full.json" && cfg!(windows) {
            continue;
        }
        test_report(model, model, extension, None, args2, &[]);
    }

    let name = "no_cfg_coverage";
    for (extension, args2) in test_set() {
        // TODO: On windows, the order of the instantiations in the generated coverage report will be different.
        if extension == "full.json" && cfg!(windows) {
            continue;
        }
        test_report(model, name, extension, None, &[args2, &["--no-cfg-coverage"]].concat(), &[]);
    }
}

#[test]
fn merge() {
    // The order of the instantiations in the generated coverage report will be different depending on the version and the platform.
    if !build_context::RUSTC_NIGHTLY
        || !cfg!(any(all(target_arch = "aarch64", target_os = "macos")))
    {
        return;
    }
    let output_dir = fixtures_dir().join("coverage-reports").join("merge");
    merge_with_failure_mode(&output_dir, false);
}

#[test]
fn merge_failure_mode_all() {
    let tempdir = tempfile::tempdir().unwrap();
    merge_with_failure_mode(tempdir.path(), true);
}

fn merge_with_failure_mode(output_dir: &Path, failure_mode_all: bool) {
    let model = "merge";
    fs::create_dir_all(output_dir).unwrap();
    for (extension, args) in test_set() {
        let workspace_root = test_project(model);
        let output_path = &output_dir.join(model).with_extension(extension);
        let expected = &fs::read_to_string(output_path).unwrap_or_default();
        cargo_llvm_cov("")
            .args(["--color", "never", "--no-report", "--features", "a"])
            .arg("--remap-path-prefix")
            .current_dir(workspace_root.path())
            .assert_success();
        cargo_llvm_cov("")
            .args(["--color", "never", "--no-report", "--features", "b"])
            .arg("--remap-path-prefix")
            .current_dir(workspace_root.path())
            .assert_success();
        let mut cmd = cargo_llvm_cov("report");
        cmd.args(["--color", "never", "--output-path"])
            .arg(output_path)
            .arg("--remap-path-prefix")
            .args(args)
            .current_dir(workspace_root.path());
        cmd.assert_success();

        if failure_mode_all {
            perturb_one_header(workspace_root.path()).unwrap();
            cmd.assert_failure()
                .stderr_contains("unrecognized instrumentation profile encoding format");
            cmd.args(["--failure-mode", "all"]);
            cmd.assert_success();
        } else {
            normalize_output(output_path, args);
            assert_output(output_path, expected);
        }
    }
}

#[test]
fn clean_ws() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    let model = "merge";
    let name = "clean_ws";
    let output_dir = fixtures_dir().join("coverage-reports").join(model);
    fs::create_dir_all(&output_dir).unwrap();
    for (extension, args) in test_set() {
        let workspace_root = test_project(model);
        let output_path = &output_dir.join(name).with_extension(extension);
        let expected = &fs::read_to_string(output_path).unwrap_or_default();
        cargo_llvm_cov("")
            .args(["--color", "never", "--no-report", "--features", "a"])
            .arg("--remap-path-prefix")
            .current_dir(workspace_root.path())
            .assert_success();
        cargo_llvm_cov("report")
            .args(["--color", "never", "--output-path"])
            .arg(output_path)
            .arg("--remap-path-prefix")
            .args(args)
            .current_dir(workspace_root.path())
            .assert_success();

        normalize_output(output_path, args);
        assert_output(output_path, expected);

        cargo_llvm_cov("")
            .args(["clean", "--color", "never", "--workspace"])
            .current_dir(workspace_root.path())
            .assert_success();
        cargo_llvm_cov("")
            .args(["--color", "never", "--no-report", "--features", "a"])
            .arg("--remap-path-prefix")
            .current_dir(workspace_root.path())
            .assert_success();
        cargo_llvm_cov("report")
            .args(["--color", "never", "--output-path"])
            .arg(output_path)
            .arg("--remap-path-prefix")
            .args(args)
            .current_dir(workspace_root.path())
            .assert_success();

        normalize_output(output_path, args);
        assert_output(output_path, expected);
    }
}

// https://github.com/taiki-e/cargo-llvm-cov/issues/536
#[test]
fn clean_other_layout() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    let model = "real1";
    let name = "clean_other_layout";
    let output_dir = fixtures_dir().join("coverage-reports").join(model);
    fs::create_dir_all(&output_dir).unwrap();
    let exe = if cfg!(windows) { ".exe" } else { "" };
    for (extension, args) in test_set() {
        let workspace_root = test_project(model);
        let output_path = &output_dir.join(name).with_extension(extension);
        let expected = &fs::read_to_string(output_path).unwrap_or_default();

        // What a Cargo with the other build-dir layout leaves behind. These are not object files,
        // so llvm-cov fails if they are reported.
        let target_dir = workspace_root.path().join("target/llvm-cov-target");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n")
            .unwrap();
        let profile_dir = target_dir.join("debug");
        let unit_dir = profile_dir.join("build/crate1/0123456789012345");
        fs::create_dir_all(unit_dir.join("fingerprint")).unwrap();
        let stale = [
            profile_dir.join(format!("deps/crate1-0123456789012345{exe}")),
            unit_dir.join(format!("out/crate1-0123456789012345{exe}")),
        ];
        for path in &stale {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        cargo_llvm_cov("")
            .args(["--color", "never", "--output-path"])
            .arg(output_path)
            .arg("--remap-path-prefix")
            .args(args)
            .current_dir(workspace_root.path())
            .assert_success();

        normalize_output(output_path, args);
        assert_output(output_path, expected);
        for path in &stale {
            assert!(!path.exists(), "{}", path.display());
        }
    }
}

#[test]
fn clean_profraw_only() {
    let model = "real1";
    let workspace_root = test_project(model);

    cargo_llvm_cov("")
        .args(["--color", "never", "--no-report"])
        .arg("--remap-path-prefix")
        .current_dir(workspace_root.path())
        .assert_success();

    let entries_before =
        walkdir::WalkDir::new(&workspace_root).into_iter().map(Result::unwrap).collect::<Vec<_>>();

    let paths_before = entries_before.iter().map(walkdir::DirEntry::path).collect::<HashSet<_>>();

    assert!(
        paths_before
            .iter()
            .any(|path| path.extension().is_some_and(|extension| extension == "profraw"))
    );

    cargo_llvm_cov("clean")
        .args(["--color", "never", "--profraw-only"])
        .current_dir(workspace_root.path())
        .assert_success();

    assert!(workspace_root.path().join("target/llvm-cov-target").exists());

    let entries_after =
        walkdir::WalkDir::new(&workspace_root).into_iter().map(Result::unwrap).collect::<Vec<_>>();

    let paths_after = entries_after.iter().map(walkdir::DirEntry::path).collect::<HashSet<_>>();

    for path in &paths_before {
        if path.extension().is_some_and(|extension| extension == "profraw") {
            continue;
        }
        assert!(paths_after.contains(path), "{} was deleted by clean", path.display());
    }

    for path in paths_after {
        assert!(path.extension().is_none_or(|extension| extension != "profraw"));
        assert!(paths_before.contains(path), "{} was created by clean", path.display());
    }
}

#[test]
#[cfg_attr(windows, ignore)] // `echo` may not be available
fn open_report() {
    let model = "real1";
    let workspace_root = test_project(model);
    cargo_llvm_cov("")
        .args(["--color", "never", "--open"])
        .current_dir(workspace_root.path())
        .env("BROWSER", "echo")
        .assert_success()
        .stdout_contains(
            workspace_root.path().join("target/llvm-cov/html/index.html").to_string_lossy(),
        );
}

#[test]
fn show_env() {
    cargo_llvm_cov("show-env")
        .assert_success()
        .stdout_not_contains("export")
        .stdout_not_contains("set");
    cargo_llvm_cov("show-env")
        .arg("--sh")
        .assert_success()
        .stdout_contains("export")
        .stdout_not_contains("set");
    cargo_llvm_cov("show-env")
        .arg("--cmd")
        .assert_success()
        .stdout_contains("set")
        .stdout_not_contains("set -gx")
        .stdout_not_contains("export");
    cargo_llvm_cov("show-env")
        .arg("--fish")
        .assert_success()
        .stdout_contains("set -gx")
        .stdout_not_contains("export");

    let mut flags = Flags::default();
    flags.push("--deny warnings");
    flags.push("--cfg=tests");
    let flags = flags.encode().unwrap();

    cargo_llvm_cov("show-env")
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .arg("--pwsh")
        .assert_success()
        .stdout_not_contains("$env:CARGO_ENCODED_RUSTFLAGS=")
        .stdout_not_contains("$env:RUSTFLAGS=")
        // Verify the prefix related content + the encoding of "-"
        .stdout_contains("$env:__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS=\"`u{2d}")
        // Verify binary character didn't lead to incompatible output for pwsh
        .stdout_contains("`u{1f}");
    cargo_llvm_cov("show-env")
        .arg("--sh")
        .arg("--pwsh")
        .assert_failure()
        .stderr_contains("may not be used together with");
}

#[test]
fn show_env_doctests_remap_path_prefix() {
    if !build_context::RUSTC_NIGHTLY || RUSTC_MINOR_VERSION < 90 {
        return;
    }
    let project = test_project("doctests");
    let mut cmd = cargo_llvm_cov_in("show-env", project.path());
    cmd.arg("--doctests").assert_success().stdout_not_contains("--remap-path-prefix");
    let output = cmd.arg("--remap-path-prefix").assert_success();
    let flags = output.stdout.lines().find(|line| line.contains("RUSTDOCFLAGS=")).unwrap();
    assert!(flags.contains("--remap-path-prefix"), "{flags}");
}

#[test]
fn show_env_continuous_mode() {
    let project = test_project("continuous_mode");
    let mut cmd = cargo_llvm_cov_in("show-env", project.path());
    cmd.args(["--target", "x86_64-unknown-linux-gnu", "--no-rustc-wrapper", "--include-ffi"])
        .env_remove("LLVM_PROFILE_FILE_NAME")
        .env("CFLAGS_x86_64_unknown_linux_gnu", "")
        .env("CXXFLAGS_x86_64_unknown_linux_gnu", "");
    cmd.assert_success()
        .stdout_not_contains("%c")
        .stdout_not_contains("runtime-counter-relocation");
    let output = cmd.arg("--continuous-mode").assert_success();
    output.stdout_contains("%c").stdout_contains("llvm-args=--runtime-counter-relocation");
    for key in ["CFLAGS_", "CXXFLAGS_"] {
        let flags = output.stdout.lines().find(|line| line.starts_with(key)).unwrap();
        assert!(flags.contains("-mllvm --runtime-counter-relocation"), "{flags}");
    }
    for (pattern, expected) in [
        ("run-%p.profraw", "%crun-%p.profraw"),
        ("run-%c-%p.profraw", "run-%c-%p.profraw"),
        ("run-%%c-%p.profraw", "%crun-%%c-%p.profraw"),
    ] {
        cmd.env("LLVM_PROFILE_FILE_NAME", pattern)
            .assert_success()
            .stdout_contains(Path::new("target").join(expected).to_string_lossy());
    }
}

#[test]
fn invalid_arg() {
    for value in [
        "",
        "70",
        "70,",
        ",0",
        "70,40,0",
        "nan,nan",
        "100,inf",
        "101,40",
        "70,-1",
        "40,70",
        "70,70",
        "70.00000001,70",
    ] {
        cargo_llvm_cov("test")
            .args(["--html", "--coverage-watermark", value])
            .assert_failure()
            .stderr_contains("invalid --coverage-watermark value");
    }
    for subcommand in
        ["", "test", "run", "report", "clean", "show-env", "nextest", "nextest-archive"]
    {
        if subcommand != "report" {
            cargo_llvm_cov(subcommand)
                .arg("--object=path")
                .assert_failure()
                .stderr_contains("--object is specific to report");
        }
        if subcommand != "show-env" {
            for flag in ["--sh", "--pwsh", "--cmd", "--csh", "--fish", "--nu", "--xonsh"] {
                cargo_llvm_cov(subcommand)
                    .arg(flag)
                    .assert_failure()
                    .stderr_contains(format!("{flag} is specific to show-env"));
            }
        }
        if !matches!(subcommand, "" | "test") {
            if matches!(subcommand, "nextest" | "nextest-archive") {
                cargo_llvm_cov(subcommand)
                    .arg("--doc")
                    .assert_failure()
                    .stderr_contains("doctest is not supported for nextest");
                cargo_llvm_cov(subcommand)
                    .arg("--doctests")
                    .assert_failure()
                    .stderr_contains("doctest is not supported for nextest");
            } else {
                cargo_llvm_cov(subcommand)
                    .arg("--doc")
                    .assert_failure()
                    .stderr_contains("--doc is specific to");
                if !matches!(subcommand, "report" | "show-env") {
                    cargo_llvm_cov(subcommand)
                        .arg("--doctests")
                        .assert_failure()
                        .stderr_contains("--doctests is specific to");
                }
            }
        }
        if !matches!(subcommand, "" | "test" | "nextest" | "nextest-archive") {
            for arg in [
                "--lib",
                "--bins",
                "--examples",
                "--test=v",
                "--tests",
                "--bench=v",
                "--benches",
                "--all-targets",
                "--no-run",
                "--no-fail-fast",
                "--exclude=v",
                "--exclude-from-test=v",
            ] {
                cargo_llvm_cov(subcommand).arg(arg).assert_failure().stderr_contains(format!(
                    "{} is specific to",
                    arg.strip_suffix("=v").unwrap_or(arg)
                ));
            }
        }
        if !matches!(subcommand, "" | "test" | "run" | "nextest" | "nextest-archive") {
            for arg in [
                "--bin=v",
                "--example=v",
                "--exclude-from-report=v",
                "--no-report",
                "--no-clean",
                "--ignore-run-fail",
            ] {
                cargo_llvm_cov(subcommand).arg(arg).assert_failure().stderr_contains(format!(
                    "{} is specific to",
                    arg.strip_suffix("=v").unwrap_or(arg)
                ));
            }
        }
        if !matches!(subcommand, "" | "test" | "run" | "nextest" | "nextest-archive" | "show-env") {
            for arg in ["--continuous-mode", "--no-cfg-coverage", "--no-cfg-coverage-nightly"] {
                cargo_llvm_cov(subcommand).arg(arg).assert_failure().stderr_contains(format!(
                    "{} is specific to",
                    arg.strip_suffix("=v").unwrap_or(arg)
                ));
            }
        }
        if !matches!(subcommand, "" | "test" | "nextest" | "nextest-archive" | "clean" | "report") {
            for arg in ["--workspace", "--all"] {
                cargo_llvm_cov(subcommand).arg(arg).assert_failure().stderr_contains(format!(
                    "{} is specific to",
                    if arg == "--all" {
                        "--workspace"
                    } else {
                        arg.strip_suffix("=v").unwrap_or(arg)
                    }
                ));
            }
        }
        if matches!(subcommand, "" | "test" | "run" | "nextest" | "report") {
            cargo_llvm_cov(subcommand)
                .args(["--coverage-watermark=70,40"])
                .assert_failure()
                .stderr_contains(
                    "--coverage-watermark can only be used together with either --html or --open",
                );
            if subcommand != "report" {
                cargo_llvm_cov(subcommand)
                    .args(["--use-llvm-cov-argfile", "--no-report"])
                    .assert_failure()
                    .stderr_contains(
                        "error: --use-llvm-cov-argfile may not be used together with --no-report",
                    );
                cargo_llvm_cov(subcommand)
                    .args(["--html", "--coverage-watermark=70,40", "--no-report"])
                    .assert_failure()
                    .stderr_contains(
                        "--coverage-watermark may not be used together with --no-report",
                    );
            }
        } else {
            cargo_llvm_cov(subcommand)
                .arg("--use-llvm-cov-argfile")
                .assert_failure()
                .stderr_contains("error: --use-llvm-cov-argfile is specific to");
            cargo_llvm_cov(subcommand)
                .args(["--html", "--coverage-watermark=70,40"])
                .assert_failure()
                .stderr_contains("--coverage-watermark is specific to");
        }
    }
}

#[test]
fn invalid_arg_no_passthrough() {
    // These subcommands don't allow passthrough args.
    // In other subcommands, if passthrough args are invalid,
    // it will be detected by cargo or cargo-nextest.
    for subcommand in ["report", "clean", "show-env"] {
        cargo_llvm_cov(subcommand)
            .arg("-a")
            .assert_failure()
            .stderr_contains(format!("invalid option '-a' for subcommand '{subcommand}'"));
        cargo_llvm_cov(subcommand)
            .arg("--b")
            .assert_failure()
            .stderr_contains(format!("invalid option '--b' for subcommand '{subcommand}'"));
        cargo_llvm_cov(subcommand)
            .arg("c")
            .assert_failure()
            .stderr_contains("unexpected argument \"c\"");
    }
}

#[test]
fn invalid_cargo_profile() {
    let project = test_project("real1");
    for (subcommand, option) in [("test", "--profile"), ("nextest", "--cargo-profile")] {
        for name in ["", ".", "dir/profile"] {
            cargo_llvm_cov(subcommand)
                .args([option, name])
                .current_dir(&project)
                .assert_failure()
                .stderr_contains("invalid Cargo profile name");
        }
    }
    assert!(!project.path().join("target").exists());
}

#[test]
fn help() {
    for &subcommand in SUBCOMMANDS {
        let short = cargo_llvm_cov(subcommand).arg("-h").assert_success();
        let long = cargo_llvm_cov(subcommand).arg("--help").assert_success();
        let expected_pat = &format!("cargo llvm-cov {subcommand}");
        short.stdout_contains(expected_pat);
        long.stdout_contains(expected_pat);
        if matches!(subcommand, "" | "test" | "run" | "report") {
            long.stdout_contains("--use-llvm-cov-argfile");
        }
        assert_eq!(short.stdout, long.stdout);
    }
}

#[test]
fn version() {
    let expected = &format!("cargo-llvm-cov {}", env!("CARGO_PKG_VERSION"));
    for &subcommand in SUBCOMMANDS {
        if subcommand.is_empty() {
            cargo_llvm_cov(subcommand).arg("-V").assert_success().stdout_eq(expected);
            cargo_llvm_cov(subcommand).arg("--version").assert_success().stdout_eq(expected);
        } else {
            cargo_llvm_cov(subcommand).arg("-V").assert_failure().stderr_contains(format!(
                "invalid option '--version' for subcommand '{subcommand}'"
            ));
            cargo_llvm_cov(subcommand).arg("--version").assert_failure().stderr_contains(format!(
                "invalid option '--version' for subcommand '{subcommand}'"
            ));
        }
    }
}

#[test]
fn argfile() -> io::Result<()> {
    let tempdir = tempfile::tempdir().unwrap();
    let argfile = tempdir.path().join("args");
    let mut file = fs::File::create(&argfile)?;
    file.write_all(b"llvm-cov\n--version\n")?;
    file.sync_all()?;
    drop(file);

    // `@path` is expanded to one argument per line, and may also supply the subcommand.
    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .arg(format!("@{}", argfile.display()))
        .assert_success()
        .stdout_eq(format!("cargo-llvm-cov {}", env!("CARGO_PKG_VERSION")));
    tempdir.close()
}

#[test]
fn argfile_after_separator() -> io::Result<()> {
    let tempdir = tempfile::tempdir().unwrap();
    let missing = format!("@{}", tempdir.path().join("missing").display());
    let expected = format!("cargo-llvm-cov {}", env!("CARGO_PKG_VERSION"));
    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .args(["llvm-cov", "--version", "--", &missing, "@shell:missing"])
        .assert_success()
        .stdout_eq(&expected)
        .stderr_eq("");

    // A separator supplied by an argument file also ends expansion.
    let argfile = tempdir.path().join("args");
    fs::write(&argfile, "llvm-cov\n--version\n--\n@missing\n@shell:missing\n")?;
    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .arg(format!("@{}", argfile.display()))
        .arg(&missing)
        .assert_success()
        .stdout_eq(&expected)
        .stderr_eq("");
    tempdir.close()
}

#[test]
fn argfile_shell_warning() {
    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .args(["llvm-cov", "@shell:missing"])
        .assert_failure()
        .stderr_contains("warning: @shell: argument files are not supported");
    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .env("__CARGO_LLVM_COV_RUSTC_WRAPPER", "1")
        .args(["rustc", "@shell:missing"])
        .assert_failure()
        .stderr_contains("warning: @shell: argument files are not supported");
}

// cargo passes rustc args via an `@path` argfile when the command line is too long,
// in which case the rustc-wrapper receives them that way as well.
#[test]
fn argfile_rustc_wrapper() -> io::Result<()> {
    if build_context::HOST == "aarch64-pc-windows-msvc" {
        // coverage is not supported yet on this host.
        return Ok(());
    }
    let workspace_root = test_project("bin_crate");
    // `__CARGO_TEST_FORCE_ARGFILE` forces cargo to always use argfiles
    cargo_llvm_cov("test")
        .current_dir(&workspace_root)
        .arg("--text")
        .env("__CARGO_TEST_FORCE_ARGFILE", "1")
        .assert_success()
        .stdout_contains("fn main");
    workspace_root.close()
}

#[cfg(windows)]
#[test]
fn argfile_rustc_wrapper_long_command() -> io::Result<()> {
    let tempdir = tempfile::tempdir().unwrap();
    let argfile = tempdir.path().join("args");
    let mut contents = String::from("--version\n");
    for i in 0..4000 {
        contents.push_str(&format!("--cfg\nlong_argument_{i}\n"));
    }
    let mut file = fs::File::create(&argfile)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);

    Command::new(env!("CARGO_BIN_EXE_cargo-llvm-cov"))
        .env("__CARGO_LLVM_COV_RUSTC_WRAPPER", "1")
        .arg("rustc")
        .arg(format!("@{}", argfile.display()))
        .assert_success()
        .stdout_contains("rustc ");
    tempdir.close()
}

#[test]
fn update_readme() {
    let new = cargo_llvm_cov("").arg("--help").assert_success().stdout;
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md");
    let command = "cargo llvm-cov --help";
    test_helper::doc::sync_command_output_to_markdown(path, "readme-long-help", command, new);
}

#[test]
fn workspace_with_bin() {
    if RUSTC_MINOR_VERSION < 88 {
        return; // 1.88 changed report generation
    }
    let model = "workspace-with-bin";
    let workspace_root = test_project(model);
    let output_dir = fixtures_dir().join("coverage-reports").join(model);
    for subcommand in ["test", "report"] {
        let output_path = &output_dir.join(subcommand).with_extension("txt");
        let expected = &fs::read_to_string(output_path).unwrap_or_default();
        cargo_llvm_cov(subcommand)
            .args(["--color", "never", "--workspace", "--output-path"])
            .arg(output_path)
            .current_dir(workspace_root.path())
            .assert_success();

        normalize_output(output_path, &[]);
        assert_output(output_path, expected);
    }
}
