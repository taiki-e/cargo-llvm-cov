// SPDX-License-Identifier: Apache-2.0 OR MIT

// Refs:
// - https://doc.rust-lang.org/nightly/cargo/commands/cargo-clean.html
// - https://github.com/rust-lang/cargo/blob/0.62.0/src/cargo/ops/cargo_clean.rs

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::Result;
use camino::Utf8Path;
use walkdir::WalkDir;

use crate::{
    cargo::{self, Workspace},
    cli::{self, Args, CleanOptions, UnresolvedArgs},
    context::Context,
    env, fs,
    metadata::{PackageId, TargetKind},
    regex_vec::{RegexVec, RegexVecBuilder},
    term,
};

pub(crate) fn run(
    (mut args, unresolved_args): (Args, UnresolvedArgs),
    env: &env::Snapshot,
) -> Result<()> {
    let mut ws = Workspace::new(unresolved_args.manifest_path.as_deref(), None, false, env)?;
    cli::merge_config_and_args(&mut ws, &mut None, &mut args.verbose, unresolved_args.color)?;
    drop(unresolved_args);
    term::set_coloring(&mut ws.config.term.color);

    if !args.workspace && !args.clean.profraw_only {
        for dir in &[&ws.target_dir, &ws.default_output_dir] {
            rm_rf(dir, args.verbose != 0)?;
        }
        if let Some(dir) = &ws.build_dir {
            rm_rf(dir, args.verbose != 0)?;
        }
        return Ok(());
    }

    clean_ws(&ws, &ws.metadata.workspace_members, &args.clean, args.verbose)?;

    Ok(())
}

// TODO: remove need for this.
// If --no-clean, --no-run, or --no-report is used: do not remove artifacts
// Otherwise, remove the followings to avoid false positives/false negatives:
// - build artifacts of crates to be measured for coverage
// - profdata
// - profraw
// - doctest bins
// - old reports
pub(crate) fn clean_partial(cx: &Context<'_>) -> Result<()> {
    if cx.args.clean.no_clean {
        return Ok(());
    }

    clean_ws_inner(&cx.ws, &cx.workspace_members.included, cx.args.verbose > 1, false)?;

    let mut package_args =
        Vec::with_capacity((cx.workspace_members.included.len() + cx.args.dep_coverage.len()) * 2);
    for &id in &cx.workspace_members.included {
        package_args.push("--package");
        package_args.push(&cx.ws.metadata[id].name);
    }
    for dep in &cx.args.dep_coverage {
        package_args.push("--package");
        package_args.push(dep);
    }
    let mut cmd = cx.cargo();
    cmd.arg("clean").args(package_args);
    cargo::clean_args(cx, &mut cmd);
    if let Err(e) = if cx.args.verbose > 1 { cmd.run() } else { cmd.run_with_output() } {
        warn!("{e:#}");
    }

    let profile = cx.profile_dir_name();
    for dir in [Some(&cx.ws.target_dir), cx.ws.build_dir.as_ref()].into_iter().flatten() {
        let mut profile_dirs = vec![dir.join(profile)];
        if let Some(target) = cx.target_dir_name() {
            profile_dirs.push(dir.join(target).join(profile));
        }
        for profile_dir in profile_dirs {
            clean_other_layout(
                &cx.ws,
                &cx.workspace_members.included,
                &profile_dir,
                cx.args.verbose > 1,
            )?;
        }
    }

    Ok(())
}

fn clean_ws(
    ws: &Workspace,
    pkg_ids: &[PackageId],
    options: &CleanOptions,
    verbose: u8,
) -> Result<()> {
    clean_ws_inner(ws, pkg_ids, verbose != 0, options.profraw_only)?;

    if options.profraw_only {
        return Ok(());
    }

    let mut package_args = Vec::with_capacity(pkg_ids.len() * 2);
    for &id in pkg_ids {
        package_args.push("--package");
        package_args.push(&ws.metadata[id].name);
    }
    let mut args_set = vec![vec![]];
    if ws.target_dir.join("release").exists() {
        args_set.push(vec!["--release"]);
    }
    let target_list = ws.rustc_print("target-list")?;
    for target in target_list.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if ws.target_dir.join(target).exists() {
            args_set.push(vec!["--target", target]);
        }
    }
    for args in args_set {
        let mut cmd = ws.cargo(verbose);
        cmd.args(["clean", "--target-dir", ws.target_dir.as_str()]).args(&package_args);
        if let Some(build_dir) = &ws.build_dir {
            cmd.env("CARGO_BUILD_BUILD_DIR", build_dir.as_str());
        }
        cmd.args(args);
        if verbose > 0 {
            cmd.arg(format!("-{}", "v".repeat(verbose as usize)));
        }
        options.cargo_args(&mut cmd);
        cmd.arg("--manifest-path").arg(&ws.current_manifest);
        if let Err(e) = if verbose > 0 { cmd.run() } else { cmd.run_with_output() } {
            warn!("{e:#}");
        }
    }
    for dir in [Some(&ws.target_dir), ws.build_dir.as_ref()].into_iter().flatten() {
        let mut profile_dirs = vec![dir.clone()];
        for target in target_list.lines().map(str::trim).filter(|s| !s.is_empty()) {
            if dir.join(target).exists() {
                profile_dirs.push(dir.join(target));
            }
        }
        for profile_dir in profile_dirs {
            for profile in ["debug", "release"] {
                clean_other_layout(ws, pkg_ids, &profile_dir.join(profile), verbose != 0)?;
            }
        }
    }
    Ok(())
}

// `cargo clean` only removes artifacts in the build-dir layout of the Cargo that runs it, and the
// v2 layout is the default since Cargo 1.100. Remove the artifacts of the given packages that a
// Cargo with the other layout left in `profile_dir`, otherwise they are reported as object files:
// - v1 layout: `deps/`, `examples/`, and build scripts in `build/<package>-<hash>/`
// - v2 layout: `build/<package>/<hash>/`
// https://github.com/taiki-e/cargo-llvm-cov/issues/536
fn clean_other_layout(
    ws: &Workspace,
    pkg_ids: &[PackageId],
    profile_dir: &Utf8Path,
    verbose: bool,
) -> Result<()> {
    let build_dir = profile_dir.join("build");
    let mut deps = HashSet::new();
    let mut examples = HashSet::new();
    let mut build_scripts = HashMap::new();
    for &id in pkg_ids {
        let pkg = &ws.metadata[id];
        rm_rf(build_dir.join(&*pkg.name), verbose)?;
        for t in &pkg.targets {
            let names = match t.kind {
                TargetKind::Example => &mut examples,
                TargetKind::CustomBuild => build_scripts.entry(&*pkg.name).or_default(),
                TargetKind::Other => &mut deps,
            };
            let crate_name = t.name.replace('-', "_");
            if t.is_library {
                names.insert(format!("lib{crate_name}"));
            }
            names.insert(crate_name);
            names.insert(t.name.to_string());
        }
    }
    clean_v1_artifacts(profile_dir.join("deps"), &deps, verbose)?;
    clean_v1_artifacts(profile_dir.join("examples"), &examples, verbose)?;
    if build_scripts.is_empty() {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(build_dir) else { return Ok(()) };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(names) =
            name.to_str().and_then(strip_cargo_hash).and_then(|pkg| build_scripts.get(pkg))
        else {
            continue;
        };
        // This directory can also contain v2 units for a package named <package>-<hash>.
        // Only remove the build script artifacts directly inside it.
        if entry.file_type()?.is_dir() {
            clean_v1_artifacts(entry.path(), names, verbose)?;
        }
    }
    Ok(())
}

fn strip_cargo_hash(name: &str) -> Option<&str> {
    let (name, hash) = name.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

fn clean_v1_artifacts(dir: impl AsRef<Path>, names: &HashSet<String>, verbose: bool) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(dir) else { return Ok(()) };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Some(stem) = fs::file_stem_recursive(&path).and_then(|s| s.to_str()) else { continue };
        if (names.contains(stem) || strip_cargo_hash(stem).is_some_and(|s| names.contains(s)))
            && (!entry.file_type()?.is_dir() || path.extension().is_some_and(|ext| ext == "dSYM"))
        {
            rm_rf(path, verbose)?;
        }
    }
    Ok(())
}

fn clean_ws_inner(
    ws: &Workspace,
    pkg_ids: &[PackageId],
    verbose: bool,
    profraw_only: bool,
) -> Result<()> {
    clean_profraw_files(ws, verbose)?;

    if profraw_only {
        return Ok(());
    }

    for format in &["html", "text"] {
        rm_rf(ws.default_output_dir.join(format), verbose)?;
    }

    rm_rf(&ws.doctests_dir, verbose)?;
    rm_rf(&ws.profdata_file, verbose)?;

    clean_trybuild_artifacts(ws, pkg_ids, verbose)?;
    clean_ui_test_artifacts(ws, verbose)?;
    Ok(())
}

fn clean_profraw_files(ws: &Workspace, verbose: bool) -> Result<()> {
    for path in glob::glob(
        Utf8Path::new(&glob::Pattern::escape(ws.target_dir.as_str())).join("*.profraw").as_str(),
    )?
    .filter_map(Result::ok)
    {
        rm_rf(path, verbose)?;
    }
    Ok(())
}

fn pkg_hash_re(ws: &Workspace, pkg_ids: &[PackageId]) -> RegexVec {
    let mut re = RegexVecBuilder::new("^(lib)?(", ")(-[0-9a-f]{7,})?$");
    for &id in pkg_ids {
        re.or(&ws.metadata[id].name.replace('-', "(-|_)"));
    }
    re.build().unwrap()
}

fn clean_trybuild_artifacts(ws: &Workspace, pkg_ids: &[PackageId], verbose: bool) -> Result<()> {
    let trybuild_target_dir = ws.trybuild_target_dir();
    let re = pkg_hash_re(ws, pkg_ids);

    for e in WalkDir::new(trybuild_target_dir).into_iter().filter_map(Result::ok) {
        let path = e.path();
        if let Some(file_stem) = fs::file_stem_recursive(path).unwrap().to_str() {
            if re.is_match(file_stem) {
                rm_rf(path, verbose)?;
            }
        }
    }
    Ok(())
}

fn clean_ui_test_artifacts(ws: &Workspace, verbose: bool) -> Result<()> {
    let ui_test_target_dir = ws.ui_test_target_dir();
    rm_rf(ui_test_target_dir, verbose)?;
    Ok(())
}

fn rm_rf(path: impl AsRef<Path>, verbose: bool) -> Result<()> {
    let path = path.as_ref();
    // Using std::fs instead of crate::fs is okay here since we ignore error contents
    #[allow(clippy::disallowed_methods)]
    let m = std::fs::symlink_metadata(path);
    if m.as_ref().is_ok_and(fs::Metadata::is_dir) {
        if verbose {
            status!("Removing", "{}", path.display());
        }
        fs::remove_dir_all(path)?;
    } else if m.is_ok() {
        if verbose {
            status!("Removing", "{}", path.display());
        }
        fs::remove_file(path)?;
    }
    Ok(())
}
