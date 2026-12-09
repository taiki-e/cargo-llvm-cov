// SPDX-License-Identifier: Apache-2.0 OR MIT

#![forbid(unsafe_code)]

// Refs:
// - https://doc.rust-lang.org/nightly/rustc/instrument-coverage.html

use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    io::{self, BufWriter, Write as _},
    process::ExitCode,
};

use anyhow::{Context as _, Result, bail};
use cargo_config2::Flags;

use crate::{
    cli::{Args, ShowEnvOptions, Subcommand},
    context::Context,
    process::ProcessBuilder,
};

#[macro_use]
mod term;

#[macro_use]
mod process;

mod cargo;
mod clean;
mod cli;
mod context;
mod demangler;
mod env;
mod fs;
mod metadata;
mod regex_vec;
mod report;
mod wrapper;

fn main() -> ExitCode {
    term::init_coloring();
    let env = env::Snapshot::new();
    let res = if demangler::is_enabled(&env) {
        demangler::try_main(&env)
    } else if wrapper::is_enabled(&env) {
        wrapper::try_main(&env)
    } else {
        try_main(&env)
    };
    if let Err(e) = res {
        error!("{e:#}");
    }
    if term::error() || term::warn() && env.var_os("CARGO_LLVM_COV_DENY_WARNINGS").is_some() {
        process::last_failure_exit_code().unwrap_or(ExitCode::FAILURE)
    } else {
        ExitCode::SUCCESS
    }
}

fn try_main(env: &env::Snapshot) -> Result<()> {
    let Some(args) = Args::parse()? else { return Ok(()) };
    term::verbose::set(args.0.verbose != 0);

    match args.0.subcommand {
        Subcommand::Clean => clean::run(args, env)?,
        Subcommand::ShowEnv => {
            let cx = &Context::new(args, env)?;
            let writer = &mut ShowEnvWriter {
                writer: BufWriter::new(io::stdout().lock()), // Buffered because it is written with newline many times.
                options: cx.args.show_env.clone(),
            };
            set_env(cx, writer, IsNextest(true))?; // Include env vars for nextest.
            writer.set("CARGO_LLVM_COV_TARGET_DIR", cx.ws.metadata.target_directory.as_str())?;
            writer.set("CARGO_LLVM_COV_BUILD_DIR", cx.ws.metadata.build_directory().as_str())?;
            writer.writer.flush()?;
        }
        Subcommand::Report { .. } => {
            let cx = &Context::new(args, env)?;
            report::generate(cx)?;
        }
        Subcommand::Run => {
            let cx = &Context::new(args, env)?;
            clean::clean_partial(cx)?;
            run_run(cx)?;
            report::generate(cx)?;
        }
        Subcommand::Nextest { .. } => {
            let cx = &Context::new(args, env)?;
            clean::clean_partial(cx)?;
            run_nextest(cx)?;
            report::generate(cx)?;
        }
        Subcommand::NextestArchive => {
            let cx = &Context::new(args, env)?;
            clean::clean_partial(cx)?;
            archive_nextest(cx)?;
        }
        Subcommand::None | Subcommand::Test => {
            let cx = &Context::new(args, env)?;
            clean::clean_partial(cx)?;
            run_test(cx)?;
            report::generate(cx)?;
        }
    }
    Ok(())
}

trait EnvTarget {
    fn set(&mut self, key: &str, value: &str) -> Result<()> {
        self.set_os(key, OsStr::new(value))
    }
    fn set_os(&mut self, key: &str, value: &OsStr) -> Result<()>;
    fn add_arg(&mut self, arg: &str);
    fn unset(&mut self, cx: &Context<'_>, key: &str) -> Result<()>;
}

impl EnvTarget for ProcessBuilder {
    fn set_os(&mut self, key: &str, value: &OsStr) -> Result<()> {
        self.env(key, value);
        Ok(())
    }
    fn add_arg(&mut self, arg: &str) {
        self.arg(arg);
    }
    fn unset(&mut self, _cx: &Context<'_>, key: &str) -> Result<()> {
        self.env_remove(key);
        Ok(())
    }
}

struct ShowEnvWriter<W: io::Write> {
    writer: W,
    options: ShowEnvOptions,
}

impl<W: io::Write> EnvTarget for ShowEnvWriter<W> {
    fn set(&mut self, key: &str, value: &str) -> Result<()> {
        self.options
            .show_env_format
            .writeln(&mut self.writer, key, value)
            .context("failed to write env to stdout")
    }
    fn set_os(&mut self, key: &str, value: &OsStr) -> Result<()> {
        self.set(key, os_str_to_str(value)?)
    }
    fn add_arg(&mut self, arg: &str) {
        warn!("cannot set argument `{arg}`");
    }
    fn unset(&mut self, cx: &Context<'_>, key: &str) -> Result<()> {
        if cx.env.var_os(key).is_some() {
            warn!("cannot unset environment variable `{key}`");
        }
        Ok(())
    }
}

struct IsNextest(bool);

fn set_env(
    cx: &Context<'_>,
    env: &mut dyn EnvTarget,
    IsNextest(is_nextest): IsNextest,
) -> Result<()> {
    fn push_common_flags(cx: &Context<'_>, flags: &mut Flags) {
        if cx.stable_coverage {
            flags.push("-C");
            // TODO: if user already set -C instrument-coverage=..., respect it
            // https://doc.rust-lang.org/rustc/instrument-coverage.html#-c-instrument-coverageoptions
            flags.push("instrument-coverage");
        } else {
            flags.push("-Z");
            flags.push("instrument-coverage");
            if cx.ws.target_is_windows {
                // `-C codegen-units=1` is needed to work around link error on windows
                // https://github.com/rust-lang/rust/issues/85461
                // https://github.com/microsoft/windows-rs/issues/1006#issuecomment-887789950
                // This has been fixed in https://github.com/rust-lang/rust/pull/91470,
                // but old nightly compilers still need this.
                flags.push("-C");
                flags.push("codegen-units=1");
            }
        }
        if cx.args.build.continuous_mode {
            flags.push("-C");
            flags.push("llvm-args=--runtime-counter-relocation");
        }
        if cx.args.build.mcdc {
            // Tracking issue: https://github.com/rust-lang/rust/issues/124144
            // TODO: Unstable MC/DC support has been removed in https://github.com/rust-lang/rust/pull/144999
            flags.push("-Z");
            flags.push("coverage-options=mcdc");
        } else if cx.args.build.branch {
            // Tracking issue: https://github.com/rust-lang/rust/issues/79649
            flags.push("-Z");
            flags.push("coverage-options=branch");
        }
        // Workaround for https://github.com/rust-lang/rust/issues/91092.
        // Unnecessary since https://github.com/rust-lang/rust/pull/111469.
        let needs_atomic_counter_workaround = if cx.ws.rustc_version.nightly {
            cx.ws.rustc_version.major_minor() <= (1, 71)
        } else {
            cx.ws.rustc_version.major_minor() < (1, 71)
        };
        if needs_atomic_counter_workaround {
            flags.push("-C");
            flags.push("llvm-args=--instrprof-atomic-counter-update-all");
        }
        if !cx.args.build.no_cfg_coverage {
            flags.push("--cfg=coverage");
        }
        if cx.ws.rustc_version.nightly && !cx.args.build.no_cfg_coverage_nightly {
            flags.push("--cfg=coverage_nightly");
        }
        if cx.ws.target_for_config.triple().ends_with("-windows-gnullvm") {
            // https://github.com/taiki-e/cargo-llvm-cov/issues/254#issuecomment-3700090953
            flags.push("-C");
            flags.push("link-arg=-Wl,--no-gc-sections");
        }
    }

    // Set LLVM_PROFILE_FILE.
    {
        let mut enable_continuous_mode = cx.args.build.continuous_mode;
        let mut llvm_profile_file_name =
            if let Some(llvm_profile_file_name) = cx.env.var("LLVM_PROFILE_FILE_NAME")? {
                if !llvm_profile_file_name.ends_with(".profraw") {
                    bail!("extension of LLVM_PROFILE_FILE_NAME must be 'profraw'");
                }
                if llvm_profile_file_name.split("%%").any(|s| s.contains("%c")) {
                    enable_continuous_mode = false; // already enabled
                }
                llvm_profile_file_name.to_owned()
            } else {
                // TODO: remove %p (for nextest?) by default? https://github.com/taiki-e/cargo-llvm-cov/issues/335#issuecomment-1890349373
                let mut llvm_profile_file_name = format!("{}-%p", cx.ws.name);
                if is_nextest {
                    // https://github.com/taiki-e/cargo-llvm-cov/issues/258
                    // https://clang.llvm.org/docs/SourceBasedCodeCoverage.html#running-the-instrumented-program
                    // Select the number of threads that is the same as the one nextest uses by default here.
                    // https://github.com/nextest-rs/nextest/blob/c54694dfe7be016993983b5dedbcf2b50d4b1a6e/nextest-runner/src/config/test_threads.rs
                    // https://github.com/nextest-rs/nextest/blob/c54694dfe7be016993983b5dedbcf2b50d4b1a6e/nextest-runner/src/config/config_impl.rs#L30
                    // TODO: should we respect custom test-threads?
                    // - If the number of threads specified by the user is negative or
                    //   less or equal to available cores, it should not really be a problem
                    //   because it does not exceed the number of available cores.
                    // - Even if the number of threads specified by the user is greater than
                    //   available cores, it is expected that the number of threads that can
                    //   write simultaneously will not exceed the number of available cores.
                    let _ = write!(
                        llvm_profile_file_name,
                        "-%{}m",
                        // TODO: clamp to 1..=9?
                        // https://doc.rust-lang.org/rustc/instrument-coverage.html#running-the-instrumented-binary-to-generate-raw-coverage-profiling-data
                        // > N must be between 1 and 9
                        std::thread::available_parallelism().map_or(1, usize::from)
                    );
                } else {
                    llvm_profile_file_name.push_str("-%m");
                }
                llvm_profile_file_name.push_str(".profraw");
                llvm_profile_file_name
            };
        if enable_continuous_mode {
            llvm_profile_file_name = format!("%c{llvm_profile_file_name}");
        }
        let llvm_profile_file = cx.ws.target_dir.join(llvm_profile_file_name);
        env.set("LLVM_PROFILE_FILE", llvm_profile_file.as_str())?;
    }

    // Set rustflags and related env vars.
    {
        let mut rustflags = Flags::default();
        push_common_flags(cx, &mut rustflags);
        if cx.args.remap_path_prefix {
            rustflags.push("--remap-path-prefix");
            rustflags.push(format!("{}/=", cx.ws.metadata.workspace_root));
        }
        wrapper::set_env(cx, env, &rustflags)?;
        if !wrapper::use_wrapper(cx) {
            if cx.args.target.is_none() {
                // cfg needed for trybuild support.
                // https://github.com/dtolnay/trybuild/pull/121
                // https://github.com/dtolnay/trybuild/issues/122
                // https://github.com/dtolnay/trybuild/pull/123
                rustflags.push("--cfg=trybuild_no_target");
            }
            let mut additional_flags = rustflags.flags;
            let mut rustflags =
                cx.ws.config.rustflags(&cx.ws.target_for_config)?.unwrap_or_default();
            rustflags.flags.append(&mut additional_flags);

            if let Some(restriction) = cx.args.build.target_restriction {
                let coverage_triple = match restriction {
                    cli::TargetRestriction::TargetOnly => cx.args.target.as_deref().expect(
                        "`--target` must be specified when `--coverage-target-only` is used",
                    ),
                    cli::TargetRestriction::HostOnly => cx.ws.config.host_triple()?,
                };
                env.set(
                    &format!("CARGO_TARGET_{}_RUSTFLAGS", target_u_upper(coverage_triple)),
                    &rustflags.encode_space_separated()?,
                )?;
                env.unset(cx, "RUSTFLAGS")?;
                env.unset(cx, "CARGO_ENCODED_RUSTFLAGS")?;
            } else {
                // First, try with RUSTFLAGS because `nextest` subcommand sometimes doesn't work well with encoded flags.
                if let Ok(v) = rustflags.encode_space_separated() {
                    env.set("RUSTFLAGS", &v)?;
                    env.unset(cx, "CARGO_ENCODED_RUSTFLAGS")?;
                } else {
                    env.set("CARGO_ENCODED_RUSTFLAGS", &rustflags.encode()?)?;
                }
            }
        }
    }

    // Set rustdocflags.
    // Note that rustdoc ignores rustc-wrapper: https://github.com/rust-lang/rust/issues/56232
    if cx.args.doctests {
        let mut rustdocflags =
            cx.ws.config.rustdocflags(&cx.ws.target_for_config)?.unwrap_or_default();
        {
            push_common_flags(cx, &mut rustdocflags);
            // flags needed for doctest coverage.
            // https://doc.rust-lang.org/nightly/rustc/instrument-coverage.html#including-doc-tests
            rustdocflags.push("-Z");
            rustdocflags.push("unstable-options");
            rustdocflags.push("--persist-doctests");
            rustdocflags.push(cx.ws.doctests_dir.as_str());
            // Since the 2024 edition rustdoc merges all doctests of a crate into a
            // single binary. The directory it then creates under --persist-doctests
            // is named after the edition only (merged_doctest_<edition>_<n>), not
            // after the crate. Cargo invokes rustdoc once per package, so in a
            // workspace every package writes to the same directory and all but the
            // last one are overwritten.
            // https://github.com/taiki-e/cargo-llvm-cov/issues/440
            //
            // --merge-doctests is available since 1.94-nightly.
            // https://github.com/rust-lang/rust/pull/149565
            if cx.ws.rustc_version.major_minor() >= (1, 94) {
                rustdocflags.push("--merge-doctests=no");
            }
        }
        // First, try with RUSTDOCFLAGS because `nextest` subcommand sometimes doesn't work well with encoded flags.
        if let Ok(v) = rustdocflags.encode_space_separated() {
            env.set("RUSTDOCFLAGS", &v)?;
            env.unset(cx, "CARGO_ENCODED_RUSTDOCFLAGS")?;
        } else {
            env.set("CARGO_ENCODED_RUSTDOCFLAGS", &rustdocflags.encode()?)?;
        }
    }

    // Set env vars for FFI coverage.
    if cx.args.build.include_ffi {
        let clang_flags = " -fprofile-instr-generate -fcoverage-mapping -fprofile-update=atomic";
        let relocation = " -mllvm --runtime-counter-relocation";
        let host = cx.ws.config.host_triple()?;
        for flags in ["CFLAGS", "CXXFLAGS"] {
            // https://github.com/rust-lang/cc-rs/blob/cc-v1.13.0/src/lib.rs#L5725
            let (target, kind) = match cx.args.build.target_restriction {
                Some(cli::TargetRestriction::HostOnly) => (host, "HOST"),
                Some(cli::TargetRestriction::TargetOnly) | None => {
                    let target = cx.ws.target_for_config.triple();
                    (target, if host == target { "HOST" } else { "TARGET" })
                }
            };
            let target_u = target_u_lower(target);
            let flags_target = &*format!("{flags}_{target}");
            let flags_target_u = &*format!("{flags}_{target_u}");
            let kind_flags = &*format!("{kind}_{flags}");
            let mut found = None;
            let mut config_env_force = vec![];
            for key in (cx.args.subcommand != Subcommand::ShowEnv)
                .then_some(flags_target)
                .into_iter()
                .chain([flags_target_u, kind_flags])
                .chain(
                    (cx.args.build.target_restriction.is_none()
                        || cx.ws.target_for_config.triple() == host)
                        .then_some(flags),
                )
            {
                let config_env = cx.ws.config.env.get(key);
                if let Some(cargo_config2::EnvConfigValue { value, force: true, .. }) = config_env {
                    config_env_force.push((key, value));
                    continue;
                }
                // Use raw_var_os instead of var_os to match cc-rs's behavior.
                // https://github.com/rust-lang/cc-rs/blob/cc-v1.13.0/src/build_env.rs#L106
                if let Some(var) = cx.env.raw_var_os(key) {
                    found = Some((key, var.to_owned()));
                    break;
                }
                if let Some(var) = config_env {
                    found = Some((key, var.value.clone()));
                    break;
                }
            }
            let mut use_config_env_force = false;
            let (key, mut var) = found.unwrap_or_else(|| {
                if cx.ws.config.cargo_version().map_or(true, |v| v.major_minor() >= (1, 63)) {
                    for (k, v) in config_env_force {
                        if v.to_str().is_some() {
                            use_config_env_force = true;
                            return (k, v.clone());
                        }
                    }
                }
                // Environment variables that use hyphens are not available in many environments, so avoid it if not set.
                (flags_target_u, OsString::new())
            });
            var.push(clang_flags);
            if cx.args.build.continuous_mode {
                var.push(relocation);
            }
            if use_config_env_force {
                use toml_writer::WriteTomlValue as _;
                // To override config's env var with force=true, we need to use --config.
                let mut arg = String::from("--config=env.");
                arg.push_str(key);
                arg.push_str(".value=\"");
                toml_writer::TomlStringBuilder::new(var.to_str().unwrap())
                    .as_basic()
                    .write_toml_value(&mut arg)?;
                arg.push('"');
                env.add_arg(&arg);
            } else {
                env.set_os(key, &var)?;
            }
        }
    }

    // Set other env vars.
    env.set("CARGO_LLVM_COV", "1")?;
    if cx.args.subcommand == Subcommand::ShowEnv {
        env.set("CARGO_LLVM_COV_SHOW_ENV", "1")?;
    }
    Ok(())
}

fn run_test(cx: &Context<'_>) -> Result<()> {
    let mut cargo = cx.cargo();

    set_env(cx, &mut cargo, IsNextest(false))?;

    cargo.arg("test");
    if cx.need_doctest_in_workspace {
        // https://github.com/rust-lang/cargo/issues/9427
        cargo.arg("-Z");
        cargo.arg("doctest-in-workspace");
    }

    if cx.args.build.ignore_run_fail {
        {
            let mut cargo = cargo.clone();
            cargo.arg("--no-run");
            cargo::test_or_run_args(cx, &mut cargo);
            if term::verbose() {
                status!("Running", "{cargo}");
                cargo.stdout_to_stderr().run()?;
            } else {
                // Capture output to prevent duplicate warnings from appearing in two runs.
                cargo.run_with_output()?;
            }
        }

        cargo.arg("--no-fail-fast");
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        if let Err(e) = cargo.run() {
            warn!("{e:#}");
        }
    } else {
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        cargo.run()?;
    }

    Ok(())
}

fn archive_nextest(cx: &Context<'_>) -> Result<()> {
    let mut cargo = cx.cargo();

    set_env(cx, &mut cargo, IsNextest(true))?;

    cargo.arg("nextest").arg("archive");

    cargo::test_or_run_args(cx, &mut cargo);
    if term::verbose() {
        status!("Running", "{cargo}");
    }
    stdout_to_stderr(cx, &mut cargo);
    cargo.run()?;

    Ok(())
}

fn run_nextest(cx: &Context<'_>) -> Result<()> {
    let mut cargo = cx.cargo();

    set_env(cx, &mut cargo, IsNextest(true))?;

    cargo.arg("nextest").arg("run");

    if cx.args.build.ignore_run_fail {
        {
            let mut cargo = cargo.clone();
            cargo.arg("--no-run");
            cargo::test_or_run_args(cx, &mut cargo);
            if term::verbose() {
                status!("Running", "{cargo}");
                cargo.stdout_to_stderr().run()?;
            } else {
                // Capture output to prevent duplicate warnings from appearing in two runs.
                cargo.run_with_output()?;
            }
        }

        cargo.arg("--no-fail-fast");
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        if let Err(e) = cargo.run() {
            warn!("{e:#}");
        }
    } else {
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        cargo.run()?;
    }
    Ok(())
}

fn run_run(cx: &Context<'_>) -> Result<()> {
    let mut cargo = cx.cargo();

    set_env(cx, &mut cargo, IsNextest(false))?;

    if cx.args.build.ignore_run_fail {
        {
            let mut cargo = cargo.clone();
            cargo.arg("build");
            cargo::test_or_run_args(cx, &mut cargo);
            if term::verbose() {
                status!("Running", "{cargo}");
                cargo.stdout_to_stderr().run()?;
            } else {
                // Capture output to prevent duplicate warnings from appearing in two runs.
                cargo.run_with_output()?;
            }
        }

        cargo.arg("run");
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        if let Err(e) = cargo.run() {
            warn!("{e:#}");
        }
    } else {
        cargo.arg("run");
        cargo::test_or_run_args(cx, &mut cargo);
        if term::verbose() {
            status!("Running", "{cargo}");
        }
        stdout_to_stderr(cx, &mut cargo);
        cargo.run()?;
    }
    Ok(())
}

fn stdout_to_stderr(cx: &Context<'_>, cargo: &mut ProcessBuilder) {
    if cx.args.report.no_report
        || cx.args.report.output_dir.is_some()
        || cx.args.report.output_path.is_some()
    {
        // Do not redirect if unnecessary.
    } else {
        // Redirect stdout to stderr as the report is output to stdout by default.
        cargo.stdout_to_stderr();
    }
}

fn target_u_lower(target: &str) -> String {
    target.replace(['-', '.'], "_")
}
fn target_u_upper(target: &str) -> String {
    let mut target = target_u_lower(target);
    target.make_ascii_uppercase();
    target
}

fn os_str_to_str(s: &OsStr) -> Result<&str> {
    s.to_str().with_context(|| {
        #[allow(clippy::unnecessary_debug_formatting)]
        {
            format!("{} ({s:?}) contains invalid utf-8 data", s.display())
        }
    })
}
