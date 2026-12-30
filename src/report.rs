// SPDX-License-Identifier: Apache-2.0 OR MIT

// Refs:
// - https://llvm.org/docs/CommandGuide/llvm-profdata.html
// - https://llvm.org/docs/CommandGuide/llvm-cov.html

use std::{
    collections::{BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    io::{self, BufRead as _, BufWriter, Write as _},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context as _, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_config2::Color;
use cargo_llvm_cov::json::{CodeCovJsonExport, CoverageKind, LlvmCovJsonExport};
use regex::Regex;
use serde_derive::Deserialize;
use tar::Archive;
use tempfile::NamedTempFile;
use walkdir::WalkDir;

use crate::{
    cargo::Workspace,
    cli::{ReportOptions, escape},
    context::Context,
    demangler, env, fs,
    metadata::Metadata,
    os_str_to_str,
    regex_vec::{RegexVec, RegexVecBuilder},
    term,
};

pub(crate) fn generate(cx: &Context<'_>) -> Result<()> {
    if cx.args.report.no_report {
        return Ok(());
    }

    if let Some(output_dir) = &cx.args.report.output_dir {
        fs::create_dir_all(output_dir)?;
        if cx.args.report.html {
            fs::create_dir_all(output_dir.join("html"))?;
        }
        if cx.args.report.text {
            fs::create_dir_all(output_dir.join("text"))?;
        }
    }

    merge_profraw(cx).context("failed to merge profile data")?;

    let object_files = object_files(cx).context("failed to collect object files")?;
    let argfile;
    let object_args = if cx.args.report.use_llvm_cov_argfile {
        // The report and any JSON exports share this file.
        argfile = llvm_cov_argfile(cx.ws.target_dir.as_std_path(), &object_files)?;
        let mut arg = OsString::from("@");
        arg.push(argfile.path());
        vec![arg]
    } else {
        object_files
            .into_iter()
            .map(|f| {
                let mut arg = OsString::from("-object=");
                arg.push(f);
                arg
            })
            .collect()
    };

    let ignore_filename_regex = ignore_filename_regex(cx, &object_args)?;
    let format = ReportFormat::from_args(&cx.args.report);
    format
        .generate_report(cx, &object_args, ignore_filename_regex.as_deref())
        .context("failed to generate report")?;

    if cx.args.report.fail_under_functions.is_some()
        || cx.args.report.fail_under_lines.is_some()
        || cx.args.report.fail_under_file_lines.is_some()
        || cx.args.report.fail_under_regions.is_some()
        || cx.args.report.fail_uncovered_functions.is_some()
        || cx.args.report.fail_uncovered_lines.is_some()
        || cx.args.report.fail_uncovered_regions.is_some()
        || cx.args.report.show_missing_lines
    {
        let format = ReportFormat::Json;
        let json = format
            .get_json(cx, &object_args, ignore_filename_regex.as_ref())
            .context("failed to get json")?;

        if let Some(fail_under_functions) = cx.args.report.fail_under_functions {
            // Handle --fail-under-functions.
            let functions_percent = json
                .get_coverage_percent(CoverageKind::Functions)
                .context("failed to get function coverage")?;
            if functions_percent < fail_under_functions {
                term::error::set(true);
            }
        }

        if let Some(fail_under_lines) = cx.args.report.fail_under_lines {
            // Handle --fail-under-lines.
            let lines_percent = json
                .get_coverage_percent(CoverageKind::Lines)
                .context("failed to get line coverage")?;
            if lines_percent < fail_under_lines {
                term::error::set(true);
            }
        }

        if let Some(fail_under_file_lines) = cx.args.report.fail_under_file_lines {
            // Handle --fail-under-file-lines.
            if !json.all_files_above_coverage(fail_under_file_lines) {
                term::error::set(true);
            }
        }

        if let Some(fail_under_regions) = cx.args.report.fail_under_regions {
            // Handle --fail-under-regions.
            let regions_percent = json
                .get_coverage_percent(CoverageKind::Regions)
                .context("failed to get region coverage")?;
            if regions_percent < fail_under_regions {
                term::error::set(true);
            }
        }

        if let Some(fail_uncovered_functions) = cx.args.report.fail_uncovered_functions {
            // Handle --fail-uncovered-functions.
            let uncovered =
                json.count_uncovered_functions().context("failed to count uncovered functions")?;
            if uncovered > fail_uncovered_functions {
                term::error::set(true);
            }
        }
        if let Some(fail_uncovered_lines) = cx.args.report.fail_uncovered_lines {
            // Handle --fail-uncovered-lines.
            let uncovered_files = json.get_uncovered_lines(ignore_filename_regex.as_deref());
            let uncovered = uncovered_files
                .iter()
                .fold(0_u64, |uncovered, (_, lines)| uncovered + lines.len() as u64);

            if uncovered > fail_uncovered_lines {
                term::error::set(true);
            }
        }
        if let Some(fail_uncovered_regions) = cx.args.report.fail_uncovered_regions {
            // Handle --fail-uncovered-regions.
            let uncovered =
                json.count_uncovered_regions().context("failed to count uncovered regions")?;
            if uncovered > fail_uncovered_regions {
                term::error::set(true);
            }
        }

        if cx.args.report.show_missing_lines {
            // Handle --show-missing-lines.
            let uncovered_files = json.get_uncovered_lines(ignore_filename_regex.as_deref());
            if !uncovered_files.is_empty() {
                let mut stdout = BufWriter::new(io::stdout().lock()); // Buffered because it is written with newline many times.
                show_missing_lines(&mut stdout, &uncovered_files)?;
            }
        }
    }

    if cx.args.report.open {
        let path = &cx.args.report.output_dir.as_ref().unwrap().join("html/index.html");
        status!("Opening", "{path}");
        open_report(cx, path)?;
    }
    Ok(())
}

fn show_missing_lines(
    out: &mut dyn io::Write,
    uncovered_files: &cargo_llvm_cov::json::UncoveredLines,
) -> Result<()> {
    writeln!(out, "Uncovered Lines:")?;
    for (file, lines) in uncovered_files {
        write!(out, "{file}: ")?;
        let mut first = true;
        for segment in lines.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
            let start = segment[0];
            let end = segment[segment.len() - 1];
            if first {
                first = false;
            } else {
                write!(out, ", ")?;
            }
            if start == end {
                write!(out, "{start}")?;
            } else {
                write!(out, "{start}-{end}")?;
            }
        }
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}

fn open_report(cx: &Context<'_>, path: &Utf8Path) -> Result<()> {
    match &cx.ws.config.doc.browser {
        Some(browser) => {
            cmd!(&browser.path)
                .args(&browser.args)
                .arg(path)
                .run()
                .with_context(|| format!("couldn't open report with {}", browser.path.display()))?;
        }
        None => opener::open(path).context("couldn't open report")?,
    }
    Ok(())
}

fn merge_profraw(cx: &Context<'_>) -> Result<()> {
    // Convert raw profile data.
    let mut input_files = String::new();
    for path in glob::glob(
        Utf8Path::new(&glob::Pattern::escape(cx.ws.target_dir.as_str())).join("*.profraw").as_str(),
    )?
    .filter_map(Result::ok)
    {
        input_files.push_str(os_str_to_str(path.as_os_str())?);
        input_files.push('\n');
    }
    if input_files.is_empty() {
        if cx.ws.profdata_file.exists() {
            return Ok(());
        }
        bail!(
            "not found *.profraw files in {}; this may occur if target directory is accidentally \
             cleared, or running report subcommand without running any tests or binaries",
            cx.ws.target_dir
        );
    }
    let input_files_path = &cx.ws.target_dir.join(format!("{}-profraw-list", cx.ws.name));
    fs::write(input_files_path, input_files)?;
    let mut cmd = cx.process(&cx.llvm_profdata);
    cmd.args(["merge", "-sparse"])
        .arg("-f")
        .arg(input_files_path)
        .arg("-o")
        .arg(&cx.ws.profdata_file);
    if let Some(mode) = &cx.args.report.failure_mode {
        cmd.arg(format!("-failure-mode={mode}"));
    }
    if let Some(flags) = &cx.llvm_profdata_flags {
        cmd.args(flags.split(' ').filter(|s| !s.trim_start().is_empty()));
    }
    if term::verbose() {
        status!("Running", "{cmd}");
    }
    cmd.stdout_to_stderr().run()?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BinariesMetadata {
    rust_build_meta: RustBuildMeta,
    rust_binaries: HashMap<String, Binary>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RustBuildMeta {
    #[serde(default)]
    target_directory: String,
    build_directory: Option<String>,
    base_output_directories: Vec<String>,
    #[serde(default)]
    non_test_binaries: HashMap<String, Vec<Binary>>,
    #[serde(default)]
    build_script_out_dirs: HashMap<String, String>,
    #[serde(default)]
    linked_paths: Vec<String>,
}
#[derive(Debug, Deserialize)]
struct Binary {
    #[serde(alias = "binary-name")]
    name: Option<String>,
    #[serde(rename = "package-id")]
    package_id: Option<String>,
    #[serde(alias = "binary-path")]
    path: String,
}
enum ArchiveOwner {
    Workspace,
    Foreign(String),
    Unknown,
}
struct ArchiveOutputs {
    binaries: HashMap<PathBuf, ArchiveOwner>,
    generated: BTreeSet<PathBuf>,
    linked: BTreeSet<PathBuf>,
}
impl BinariesMetadata {
    fn from_archive(path: &str) -> Result<Self> {
        let read_error = || format!("failed to read nextest archive `{path}`");
        let decoder =
            ruzstd::decoding::StreamingDecoder::new(fs::open(path)?).with_context(read_error)?;
        for entry in Archive::new(decoder).entries().with_context(read_error)? {
            let entry = entry.with_context(read_error)?;
            if entry.path()?.ends_with("target/nextest/binaries-metadata.json") {
                return serde_json::from_reader(io::BufReader::new(entry)).with_context(|| {
                    format!("failed to parse binaries-metadata.json in nextest archive {path:?}")
                });
            }
        }
        bail!("not found binaries-metadata.json in nextest archive {path:?}");
    }

    fn read(root: &Utf8Path) -> Option<Self> {
        let file = fs::open(root.join("nextest/binaries-metadata.json")).ok()?;
        serde_json::from_reader(io::BufReader::new(file)).ok()
    }

    fn unit_outputs(&self, ws: &Workspace, root: &Utf8Path) -> ArchiveOutputs {
        #[derive(Deserialize)]
        struct CargoMetadata {
            workspace_root: String,
            workspace_members: BTreeSet<String>,
            packages: Vec<ArchivePackage>,
        }
        #[derive(Deserialize)]
        struct ArchivePackage {
            id: String,
            name: String,
            manifest_path: String,
        }

        let members: HashMap<_, _> = ws
            .metadata
            .workspace_members
            .iter()
            .map(|&id| {
                let pkg = &ws.metadata[id];
                (&*pkg.name, pkg)
            })
            .collect();
        let mut owners = HashMap::new();
        if let Some(cargo) =
            fs::open(root.join("nextest/cargo-metadata.json")).ok().and_then(|file| {
                serde_json::from_reader::<_, CargoMetadata>(io::BufReader::new(file)).ok()
            })
        {
            let original_root = PathBuf::from(cargo.workspace_root.replace('\\', "/"));
            for pkg in cargo.packages {
                let original_manifest = PathBuf::from(pkg.manifest_path.replace('\\', "/"));
                let manifest = match original_manifest.strip_prefix(&original_root) {
                    Ok(rel) => ws.metadata.workspace_root.as_std_path().join(rel),
                    Err(_) => original_manifest,
                };
                let current = members.get(&*pkg.name).filter(|p| {
                    cargo.workspace_members.contains(&pkg.id)
                        && p.manifest_path.as_std_path() == manifest
                });
                owners.insert(pkg.id, (pkg.name, current.copied()));
            }
        }
        let meta = &self.rust_build_meta;
        let original =
            meta.build_directory.as_ref().unwrap_or(&meta.target_directory).replace('\\', "/");
        let mut binaries = HashMap::new();
        let mut insert = |bin: &Binary, id: Option<&String>, prefix: Option<&str>| {
            let path = bin.path.replace('\\', "/");
            let mut rel = Path::new(&path);
            if let Some(prefix) = prefix {
                let Ok(path) = rel.strip_prefix(prefix) else { return };
                rel = path;
            }
            if rel.as_os_str().is_empty()
                || !rel.components().all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return;
            }
            let owner = match id.and_then(|id| owners.get(id)) {
                Some((_, Some(pkg)))
                    if pkg.targets.iter().any(|t| bin.name.as_deref() == Some(&*t.name)) =>
                {
                    ArchiveOwner::Workspace
                }
                Some((_, Some(_))) if bin.name.is_none() => ArchiveOwner::Unknown,
                Some((name, _)) => ArchiveOwner::Foreign(name.clone()),
                None => ArchiveOwner::Unknown,
            };
            binaries.insert(root.as_std_path().join(rel), owner);
        };
        // Only test binary paths include the producer's original build directory.
        for test in self.rust_binaries.values() {
            insert(test, test.package_id.as_ref(), Some(&original));
        }
        for (id, bins) in &meta.non_test_binaries {
            for bin in bins {
                insert(bin, Some(id), None);
            }
        }
        let relocate = |path: &String| root.as_std_path().join(path.replace('\\', "/"));
        ArchiveOutputs {
            binaries,
            generated: meta.build_script_out_dirs.values().map(relocate).collect(),
            linked: meta.linked_paths.iter().map(relocate).collect(),
        }
    }
}

impl ArchiveOutputs {
    fn is_coverage_object(&self, cx: &Context<'_>, file: &Path, build: &Path) -> bool {
        if let Some(owner) = self.binaries.get(file) {
            // A local build may have replaced an archived binary in place.
            return match owner {
                ArchiveOwner::Foreign(name) => {
                    cx.args.dep_coverage.contains(name) || file.with_extension("d").is_file()
                }
                ArchiveOwner::Workspace | ArchiveOwner::Unknown => true,
            };
        }
        let Some(out) = file
            .ancestors()
            .find(|dir| dir.ends_with("out") && dir.ancestors().nth(3) == Some(build))
        else {
            return true;
        };
        // A local build can add binaries to an extracted archive.
        if fs::has_compiler_dep_info(out.parent().unwrap()) {
            return true;
        }
        // Nextest copies files directly inside linked library search directories. A linked
        // subdirectory does not make the enclosing Cargo compilation unit a build-script output.
        if file.parent().is_some_and(|dir| self.linked.contains(dir)) {
            return false;
        }
        // archive.include and overlaid archives can supply instrumented objects that
        // the surviving metadata does not list. Check each such file independently.
        cmd!(
            &cx.llvm_cov,
            "report",
            "-instr-profile",
            &cx.ws.profdata_file,
            "-ignore-filename-regex=.",
            "-object",
            file
        )
        .read_optional()
        .is_some()
    }
}

fn object_files(cx: &Context<'_>) -> Result<Vec<OsString>> {
    fn walk_target_dir<'a>(
        cx: &'a Context<'a>,
        target_dir: &Utf8Path,
        archive_outputs: Option<&'a ArchiveOutputs>,
    ) -> impl Iterator<Item = walkdir::DirEntry> + 'a + use<'a> {
        let build_dir = target_dir.join("build");
        WalkDir::new(target_dir)
            .into_iter()
            .filter_entry(move |entry| {
                let path = entry.path();
                if entry.file_type().is_dir() {
                    if path.parent() == Some(build_dir.as_std_path()) {
                        // A v2 package can itself be named out, fingerprint, or incremental.
                        return true;
                    }
                    if path.ends_with("incremental")
                        || path.ends_with(".fingerprint")
                        || path.ends_with("fingerprint")
                    {
                        return false;
                    }
                    if path.starts_with(&build_dir) && path.ends_with("out") {
                        // v1 out directories and v2 execution units hold build script outputs.
                        let unit = path.parent().unwrap();
                        return is_v2_layout_unit_dir(unit, build_dir.as_std_path())
                            && !unit.join("run").exists()
                            && !archive_outputs.is_some_and(|o| o.generated.contains(path));
                    }
                    return true;
                }
                let Some(pkg) =
                    build_script_package(path, build_dir.as_std_path(), archive_outputs)
                else {
                    return true;
                };
                cx.args.report.include_build_script
                    && cx
                        .workspace_members
                        .included
                        .iter()
                        .any(|&id| &*cx.ws.metadata[id].name == pkg)
            })
            .filter_map(Result::ok)
    }
    /// Make the path relative if it's a descendent of the current working dir, otherwise just return
    /// the original path
    fn make_relative<'a>(cx: &Context<'_>, p: &'a Path) -> &'a Path {
        p.strip_prefix(cx.ws.config.current_dir()).unwrap_or(p)
    }

    let re = pkg_hash_re(cx)?;
    let mut files = vec![];
    let mut searched_dir = String::new();
    // To support testing binary crate like tests that use the CARGO_BIN_EXE
    // environment variable, pass all compiled executables.
    // This is not the ideal way, but the way unstable book says it is cannot support them.
    // https://doc.rust-lang.org/nightly/rustc/instrument-coverage.html#tips-for-listing-the-binaries-automatically
    let mut profiles = vec![];
    let archive_outputs = if cx.args.subcommand.read_nextest_archive() {
        let root = cx.ws.target_dir.join("target");
        let archive_file = cx.args.nextest_archive_file.as_ref().unwrap();
        let metadata = BinariesMetadata::from_archive(archive_file)?;
        let bases = &metadata.rust_build_meta.base_output_directories;
        if bases.is_empty() {
            bail!("no base output directories in nextest archive {archive_file:?}");
        }
        // Nextest can record both host and cross-target profile directories.
        for base in bases {
            let base = Utf8Path::new(base);
            if base.as_str().is_empty()
                || !base
                    .as_std_path()
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                bail!("invalid base output directory {base:?} in nextest archive {archive_file:?}");
            }
            profiles.push((root.join(base), None));
        }
        Some(metadata.unit_outputs(&cx.ws, &root))
    } else {
        // Proc macros and build scripts may be built for the host during a cross build.
        for target in cx.target_dir_name().into_iter().chain([""]) {
            let profile = Utf8Path::new(target).join(cx.profile_dir_name());
            let build_dir = cx.ws.build_dir.as_ref().map(|dir| dir.join(&profile));
            profiles.push((cx.ws.target_dir.join(profile), build_dir));
        }
        // A manually extracted archive has the same metadata under the target dir.
        BinariesMetadata::read(&cx.ws.target_dir)
            .map(|meta| meta.unit_outputs(&cx.ws, &cx.ws.target_dir))
    };

    for (target_dir, build_dir) in profiles {
        let mut collect = |dir: &Utf8Path, archive: Option<&ArchiveOutputs>| {
            let build = dir.join("build");
            for entry in walk_target_dir(cx, dir, archive) {
                let file = entry.path();
                let name_matches = fs::file_stem_recursive(file)
                    .and_then(OsStr::to_str)
                    .is_some_and(|stem| re.is_match(stem));
                if !name_matches || !fs::is_object(file, cx.ws.target_is_windows) {
                    continue;
                }
                if archive.is_none_or(|a| a.is_coverage_object(cx, file, build.as_std_path())) {
                    files.push(make_relative(cx, file).as_os_str().to_owned());
                }
            }
            if !searched_dir.is_empty() {
                searched_dir.push(',');
            }
            searched_dir.push_str(dir.as_str());
        };
        collect(&target_dir, archive_outputs.as_ref());
        if let Some(build_dir) = build_dir.filter(|dir| *dir != target_dir) {
            collect(&build_dir, None);
        }
    }

    if cx.args.doctests {
        for f in glob::glob(
            Utf8Path::new(&glob::Pattern::escape(cx.ws.doctests_dir.as_str()))
                .join("*/rust_out")
                .as_str(),
        )?
        .filter_map(Result::ok)
        {
            if fs::is_object(&f, cx.ws.target_is_windows) {
                files.push(make_relative(cx, &f).to_owned().into_os_string());
            }
        }
        searched_dir.push(',');
        searched_dir.push_str(cx.ws.doctests_dir.as_str());
    }

    // trybuild
    let trybuild_target_dir = cx.ws.trybuild_target_dir();
    let mut collect_trybuild_target_dir = |mut trybuild_target_dir: Utf8PathBuf| -> Result<()> {
        // Currently, trybuild always use debug build.
        trybuild_target_dir.push("debug");
        if trybuild_target_dir.is_dir() {
            let mut trybuild_targets = vec![];
            for metadata in trybuild_metadata(&cx.ws, &cx.ws.metadata.target_directory)? {
                for package in metadata.packages {
                    for target in package.targets {
                        trybuild_targets.push(target.name);
                    }
                }
            }
            if !trybuild_targets.is_empty() {
                let re = Regex::new(&format!("^({})(-[0-9a-f]+)?$", trybuild_targets.join("|")))
                    .unwrap();
                for entry in walk_target_dir(cx, &trybuild_target_dir, None) {
                    let path = make_relative(cx, entry.path());
                    if let Some(file_stem) = fs::file_stem_recursive(path).unwrap().to_str() {
                        if re.is_match(file_stem) {
                            continue;
                        }
                    }
                    if fs::is_object(path, cx.ws.target_is_windows) {
                        files.push(path.to_owned().into_os_string());
                    }
                }
                searched_dir.push(',');
                searched_dir.push_str(trybuild_target_dir.as_str());
            }
        }
        Ok(())
    };
    // Check both host and target because proc-macro and build script are built for host.
    if let Some(target) = cx.target_dir_name() {
        let mut trybuild_target_dir = trybuild_target_dir.clone();
        trybuild_target_dir.push(target);
        collect_trybuild_target_dir(trybuild_target_dir)?;
    }
    collect_trybuild_target_dir(trybuild_target_dir)?;

    // ui_test
    let ui_test_target_dir = cx.ws.ui_test_target_dir();
    let mut collect_ui_test_target_dir = |ui_test_target_dir: Utf8PathBuf| -> Result<()> {
        if ui_test_target_dir.is_dir() {
            for entry in walk_target_dir(cx, &ui_test_target_dir, None) {
                let path = make_relative(cx, entry.path());
                if fs::is_object(path, cx.ws.target_is_windows) {
                    files.push(path.to_owned().into_os_string());
                }
            }
            searched_dir.push(',');
            searched_dir.push_str(ui_test_target_dir.as_str());
        }
        Ok(())
    };
    collect_ui_test_target_dir(ui_test_target_dir)?;

    files.extend(cx.args.report.object.iter().map(|path| path.as_os_str().to_owned()));

    // This sort is necessary to make the result of `llvm-cov show` match between macOS and Linux.
    files.sort_unstable();

    if files.is_empty() {
        bail!(
            "not found object files (searched directories: {searched_dir}); this may occur if \
             show-env subcommand is used incorrectly (see docs or other warnings), or unsupported \
             commands or configs are used",
        );
    }
    Ok(files)
}

/// Returns `true` when `unit_dir` is a v2 build-dir layout unit dir,
/// `build/<unit>/<hash>`. Path shape, not the `fingerprint` sibling, since
/// nextest archives extract `out` dirs without it.
fn is_v2_layout_unit_dir(unit_dir: &Path, build_dir: &Path) -> bool {
    unit_dir.parent().and_then(Path::parent) == Some(build_dir)
}

fn pkg_hash_re(cx: &Context<'_>) -> Result<RegexVec> {
    let mut targets = BTreeSet::new();
    // Do not refer cx.workspace_members.include because it mixes --exclude and --exclude-from-report.
    for &id in &cx.ws.metadata.workspace_members {
        let pkg = &cx.ws.metadata[id];
        targets.insert(&pkg.name);
        for t in &pkg.targets {
            targets.insert(&t.name);
        }
    }
    let mut re = RegexVecBuilder::new("^(lib)?(", ")(-[0-9a-f]+)?$");
    for &t in &targets {
        re.or(&t.replace('-', "(-|_)"));
    }
    re.build()
}

// Cargo v1 stores its build script in build/<package>-<hash>/, and v2 stores it in
// build/<package>/<hash>/out/ alongside the same layout used for ordinary compilation units.
fn build_script_package<'a>(
    file: &'a Path,
    build: &Path,
    archive: Option<&ArchiveOutputs>,
) -> Option<&'a str> {
    let stem = file.file_stem()?.to_str()?;
    if !(stem.starts_with("build-script-") || stem.starts_with("build_script_")) {
        return None;
    }
    let parent = file.parent()?;
    let mut parts = parent.strip_prefix(build).ok()?.iter();
    let package = parts.next()?.to_str()?;
    let is_hash = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_hexdigit);
    let Some(hash) = parts.next() else {
        let (name, hash) = package.rsplit_once('-')?;
        return is_hash(hash.as_bytes()).then_some(name);
    };
    if parts.as_path() != Path::new("out") || !is_hash(hash.as_encoded_bytes()) {
        return None;
    }
    // In v2 a regular bin or test target can also have a build_script_* name.
    let is_script = match fs::read_dir(parent.with_file_name("fingerprint")) {
        Ok(entries) => entries
            .flatten()
            .any(|entry| entry.file_name().as_encoded_bytes().starts_with(b"dep-build-script-")),
        // Nextest omits fingerprints. Recorded binaries and hashed test harnesses from an
        // overlaid archive are still identifiable.
        Err(_) => {
            !archive.is_some_and(|o| o.binaries.contains_key(file))
                && !stem.rsplit_once('-').is_some_and(|(_, suffix)| suffix == hash)
        }
    };
    is_script.then_some(package)
}

/// Collects metadata for packages generated by trybuild. If the trybuild test
/// directory is not found, it returns an empty vector.
fn trybuild_metadata(ws: &Workspace, target_dir: &Utf8Path) -> Result<Vec<Metadata>> {
    // https://github.com/dtolnay/trybuild/pull/219
    let mut trybuild_dir = target_dir.join("tests").join("trybuild");
    if !trybuild_dir.is_dir() {
        trybuild_dir.pop();
        if !trybuild_dir.is_dir() {
            return Ok(vec![]);
        }
    }
    let mut metadata = vec![];
    for entry in fs::read_dir(trybuild_dir)?.filter_map(Result::ok) {
        let manifest_path = &entry.path().join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        metadata.push(Metadata::new(manifest_path, ws.config.cargo())?);
    }
    Ok(metadata)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ReportFormat {
    /// `llvm-cov report`
    None,
    /// `llvm-cov export -format=text`
    Json,
    /// `llvm-cov export -format=lcov`
    LCov,
    /// `llvm-cov export -format=lcov` later converted to XML
    Cobertura,
    /// `llvm-cov show -format=lcov` later converted to Codecov JSON
    Codecov,
    /// `llvm-cov show -format=text`
    Text,
    /// `llvm-cov show -format=html`
    Html,
}

impl ReportFormat {
    fn from_args(options: &ReportOptions) -> Self {
        if options.json {
            Self::Json
        } else if options.lcov {
            Self::LCov
        } else if options.cobertura {
            Self::Cobertura
        } else if options.codecov {
            Self::Codecov
        } else if options.text {
            Self::Text
        } else if options.html {
            Self::Html
        } else {
            Self::None
        }
    }

    const fn llvm_cov_args(self) -> &'static [&'static str] {
        match self {
            Self::None => &["report"],
            Self::Json | Self::Codecov => &["export", "-format=text"],
            Self::LCov | Self::Cobertura => &["export", "-format=lcov"],
            Self::Text => &["show", "-format=text"],
            Self::Html => &["show", "-format=html"],
        }
    }

    fn use_color(self, cx: &Context<'_>) -> Option<&'static str> {
        if matches!(self, Self::Json | Self::LCov | Self::Html) {
            // `llvm-cov export` doesn't have `-use-color` flag.
            // https://llvm.org/docs/CommandGuide/llvm-cov.html#llvm-cov-export
            // Color output cannot be disabled when generating html.
            return None;
        }
        if self == Self::Text && cx.args.report.output_dir.is_some() {
            return Some("-use-color=0");
        }
        match cx.ws.config.term.color {
            Some(Color::Auto) | None => None,
            Some(Color::Always) => Some("-use-color=1"),
            Some(Color::Never) => Some("-use-color=0"),
        }
    }

    fn generate_report(
        self,
        cx: &Context<'_>,
        object_args: &[OsString],
        ignore_filename_regex: Option<&str>,
    ) -> Result<()> {
        let mut cmd = cx.process(&cx.llvm_cov);

        cmd.args(self.llvm_cov_args());
        cmd.args(self.use_color(cx));
        cmd.arg(format!("-instr-profile={}", cx.ws.profdata_file));
        cmd.args(object_args);
        if let Some(ignore_filename_regex) = ignore_filename_regex {
            cmd.arg("-ignore-filename-regex");
            cmd.arg(ignore_filename_regex);
        }

        match self {
            Self::Text | Self::Html => {
                cmd.args([
                    &format!("-show-instantiations={}", cx.args.report.show_instantiations),
                    "-show-line-counts-or-regions",
                    "-show-expansions",
                    "-show-branches=count",
                ]);
                if cmd!(&cx.llvm_cov, "show", "--help")
                    .read()
                    .unwrap_or_default()
                    .contains("-show-mcdc")
                {
                    // -show-mcdc requires LLVM 18+
                    cmd.arg("-show-mcdc");
                }
                // -coverage-watermark only affects the coloring of the html report.
                if self == Self::Html {
                    if let Some(coverage_watermark) = &cx.args.report.coverage_watermark {
                        cmd.arg(format!("-coverage-watermark={coverage_watermark}"));
                    }
                }
                let mut demangler = OsString::from("-Xdemangler=");
                demangler.push(&cx.current_exe);
                cmd.arg(demangler);
                demangler::set_env(&mut cmd);
                if let Some(output_dir) = &cx.args.report.output_dir {
                    if self == Self::Html {
                        cmd.arg(format!("-output-dir={}", output_dir.join("html")));
                    } else {
                        cmd.arg(format!("-output-dir={}", output_dir.join("text")));
                    }
                }
            }
            Self::Json | Self::LCov | Self::Cobertura | Self::Codecov => {
                if cx.args.report.summary_only {
                    cmd.arg("-summary-only");
                }
                if cx.args.report.skip_functions {
                    cmd.arg("-skip-functions");
                }
            }
            Self::None => {}
        }

        if let Some(flags) = &cx.llvm_cov_flags {
            cmd.args(flags.split(' ').filter(|s| !s.trim_start().is_empty()));
        }

        if cx.args.report.cobertura {
            if term::verbose() {
                status!("Running", "{cmd}");
            }
            let lcov = cmd.read_with_stderr()?;
            // Convert to XML
            let cdata = lcov2cobertura::parse_lines(
                lcov.as_bytes().lines(),
                &cx.ws.metadata.workspace_root,
                &[],
            )?;
            let demangler = lcov2cobertura::RustDemangler::new();
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .context("SystemTime before UNIX EPOCH!")?
                .as_secs();
            let out = lcov2cobertura::coverage_to_string(&cdata, now, demangler)?;

            if let Some(output_path) = &cx.args.report.output_path {
                fs::write(output_path, out)?;
                eprintln!();
                status!("Finished", "report saved to {output_path}");
            } else {
                // write XML to stdout
                println!("{out}");
            }
            return Ok(());
        }

        if cx.args.report.codecov {
            if term::verbose() {
                status!("Running", "{cmd}");
            }
            let cov = cmd.read_with_stderr()?;
            let cov: LlvmCovJsonExport = serde_json::from_str(&cov)?;
            let cov = CodeCovJsonExport::from_llvm_cov_json_export(cov, ignore_filename_regex);
            let out = serde_json::to_string(&cov)?;

            if let Some(output_path) = &cx.args.report.output_path {
                fs::write(output_path, out)?;
                eprintln!();
                status!("Finished", "report saved to {output_path}");
            } else {
                // write JSON to stdout
                println!("{out}");
            }
            return Ok(());
        }

        if let Some(output_path) = &cx.args.report.output_path {
            if term::verbose() {
                status!("Running", "{cmd}");
            }

            let out = cmd.read_with_stderr()?;
            if self == Self::Json {
                let mut cov = serde_json::from_str::<LlvmCovJsonExport>(&out)?;
                cov.inject(cx.ws.current_manifest.clone());
                fs::write(output_path, serde_json::to_string(&cov)?)?;
            } else {
                fs::write(output_path, out)?;
            }

            eprintln!();
            status!("Finished", "report saved to {output_path}");
            return Ok(());
        }

        if term::verbose() {
            status!("Running", "{cmd}");
        }

        if self == Self::Json {
            let out = cmd.read_with_stderr()?;
            let mut cov = serde_json::from_str::<LlvmCovJsonExport>(&out)?;
            cov.inject(cx.ws.current_manifest.clone());

            let mut stdout = BufWriter::new(io::stdout().lock()); // Buffered because it is written many times.
            serde_json::to_writer(&mut stdout, &cov)?;
            stdout.flush()?;
        } else {
            cmd.run()?;
        }

        if matches!(self, Self::Html | Self::Text) {
            if let Some(output_dir) = &cx.args.report.output_dir {
                eprintln!();
                if self == Self::Html {
                    status!("Finished", "report saved to {}", output_dir.join("html"));
                } else {
                    status!("Finished", "report saved to {}", output_dir.join("text"));
                }
            }
        }
        Ok(())
    }

    /// Generates JSON to perform further analysis on it.
    fn get_json(
        self,
        cx: &Context<'_>,
        object_args: &[OsString],
        ignore_filename_regex: Option<&String>,
    ) -> Result<LlvmCovJsonExport> {
        if let Self::Json = self {
        } else {
            bail!("requested JSON for non-JSON type");
        }

        let mut cmd = cx.process(&cx.llvm_cov);
        cmd.args(self.llvm_cov_args());
        cmd.arg(format!("-instr-profile={}", cx.ws.profdata_file));
        cmd.args(object_args);
        if let Some(ignore_filename_regex) = ignore_filename_regex {
            cmd.arg("-ignore-filename-regex");
            cmd.arg(ignore_filename_regex);
        }
        if term::verbose() {
            status!("Running", "{cmd}");
        }
        let cmd_out = cmd.read()?;
        let json = serde_json::from_str::<LlvmCovJsonExport>(&cmd_out)
            .context("failed to parse json from llvm-cov")?;
        Ok(json)
    }
}

fn llvm_cov_argfile(target_dir: &Path, object_files: &[OsString]) -> Result<NamedTempFile> {
    let mut contents = Vec::new();
    // LLVM uses Windows quoting on Windows and GNU quoting elsewhere.
    for object in object_files {
        if cfg!(windows) {
            writeln!(contents, "-object={}", escape::cmd(os_str_to_str(object)?.into()))?;
            continue;
        }

        // Unix paths need not be UTF-8.
        contents.extend_from_slice(b"-object=\"");
        for &byte in object.as_encoded_bytes() {
            if matches!(byte, b'\\' | b'"') {
                contents.push(b'\\');
            }
            contents.push(byte);
        }
        contents.extend_from_slice(b"\"\n");
    }

    let mut file = tempfile::Builder::new()
        .prefix("llvm-cov-objects-")
        .suffix(".rsp")
        .tempfile_in(target_dir)
        .with_context(|| format!("failed to create argument file in `{}`", target_dir.display()))?;
    file.write_all(&contents)
        .with_context(|| format!("failed to write to file `{}`", file.path().display()))?;
    Ok(file)
}

fn ignore_filename_regex(cx: &Context<'_>, object_args: &[OsString]) -> Result<Option<String>> {
    // On Windows, we should escape the separator.
    const SEPARATOR: &str = if cfg!(windows) { "\\\\" } else { "/" };

    #[derive(Default)]
    struct Out(String);

    impl Out {
        fn push(&mut self, s: impl AsRef<str>) {
            if !self.0.is_empty() {
                self.0.push('|');
            }
            self.0.push_str(s.as_ref());
        }

        fn push_abs_path(&mut self, path: impl AsRef<Path>) {
            // TODO: use os_str_to_str?
            let path = regex::escape(&path.as_ref().to_string_lossy());
            let path = format!("^{path}($|{SEPARATOR})");
            self.push(path);
        }
    }

    let mut out = Out::default();

    if let Some(ignore_filename) = &cx.args.report.ignore_filename_regex {
        out.push(ignore_filename);
    }
    if !cx.args.report.no_default_ignore_filename_regex {
        let vendor_dirs =
            cx.ws.config.source.values().filter_map(|source| source.directory.as_deref());

        // On Windows, file paths in cargo config.toml's can use `/` or `\` (when escaped as `\\`).
        // This value is going to be passed through into a regex, not through a path resolution step
        // that is agnostic to slash direction. llvm-cov uses paths with backslashes, which will
        // fail to match against a vendor directory like: `vendor/rust`. Both slash types are
        // reserved characters for file paths, meaning a naive string replacement can safely correct
        // the paths.
        // TODO: use os_str_to_str?
        #[cfg(windows)]
        let vendor_dirs = vendor_dirs
            .map(|dir| std::path::PathBuf::from(dir.to_string_lossy().replace("/", "\\")));

        vendor_dirs.for_each(|directory| out.push_abs_path(directory));

        if cx.args.dep_coverage.is_empty() {
            // TODO: Should we use the actual target path instead of using `tests|examples|benches`?
            //       We may have a directory like tests/support, so maybe we need both?
            let dirs = if cx.args.report.include_examples {
                "tests|benches"
            } else {
                "tests|examples|benches"
            };
            let rustc_version = r"([0-9a-f]+|[0-9]+\.[0-9]+\.[0-9]+)";
            let test_file = r"(tests\.rs|[0-9a-zA-Z_-]+[_-]tests\.rs)";
            if cx.args.remap_path_prefix {
                out.push(format!(
                    r"(^|{SEPARATOR})(rustc{SEPARATOR}{rustc_version}{SEPARATOR}|({dirs}){SEPARATOR}|{test_file}$)"
                ));
            } else {
                let workspace_root = regex::escape(cx.ws.metadata.workspace_root.as_str());
                out.push(format!(
                    r"{SEPARATOR}rustc{SEPARATOR}{rustc_version}{SEPARATOR}|^{workspace_root}({SEPARATOR}.*)?{SEPARATOR}(({dirs}){SEPARATOR}|{test_file}$)"
                ));
            }
            out.push_abs_path(&cx.ws.target_dir);
            if let Some(build_dir) = &cx.ws.build_dir {
                if *build_dir != cx.ws.target_dir {
                    out.push_abs_path(build_dir);
                }
            }
            if cx.args.remap_path_prefix {
                if let Some(path) = env::home_dir() {
                    out.push_abs_path(path);
                }
            }
            if let Some(path) = cx.ws.config.cargo_home() {
                // TODO: use os_str_to_str?
                let path = regex::escape(&path.as_os_str().to_string_lossy());
                let path = format!("^{path}{SEPARATOR}(registry|git){SEPARATOR}");
                out.push(path);
            }
            if let Some(path) = cx.ws.config.rustup_home() {
                out.push_abs_path(path.join("toolchains"));
            }
            for path in resolve_excluded_paths(cx) {
                if cx.args.remap_path_prefix {
                    let path = path.strip_prefix(&cx.ws.metadata.workspace_root).unwrap_or(&path);
                    out.push_abs_path(path);
                } else {
                    out.push_abs_path(path);
                }
            }
        } else {
            let format = ReportFormat::Json;
            let json = format.get_json(cx, object_args, None).context("failed to get json")?;
            let crates_io_re = Regex::new(&format!(
                "{SEPARATOR}registry{SEPARATOR}src{SEPARATOR}index\\.crates\\.io-[0-9a-f]+{SEPARATOR}[0-9A-Za-z-_]+-[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z\\.-]+)?(\\+[0-9A-Za-z\\.-]+)?{SEPARATOR}"
            ))?;
            let dep_re = Regex::new(&format!(
                "{SEPARATOR}registry{SEPARATOR}src{SEPARATOR}index\\.crates\\.io-[0-9a-f]+{SEPARATOR}({})-[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z\\.-]+)?(\\+[0-9A-Za-z\\.-]+)?{SEPARATOR}",
                cx.args.dep_coverage.join("|")
            ))?;
            let mut set = BTreeSet::new();
            for data in &json.data {
                for file in &data.files {
                    // TODO: non-crates-io
                    if let Some(crates_io) = crates_io_re.find(&file.filename) {
                        if !dep_re.is_match(crates_io.as_str()) {
                            set.insert(regex::escape(crates_io.as_str()));
                        }
                    } else {
                        // TODO: dedup
                        set.insert(regex::escape(&file.filename));
                    }
                }
            }
            for f in set {
                out.push(f);
            }
        }
    }

    if out.0.is_empty() { Ok(None) } else { Ok(Some(out.0)) }
}

fn resolve_excluded_paths(cx: &Context<'_>) -> Vec<Utf8PathBuf> {
    let excluded: Vec<_> = cx
        .workspace_members
        .excluded
        .iter()
        .map(|&id| cx.ws.metadata[id].manifest_path.parent().unwrap())
        .collect();
    let included = cx
        .workspace_members
        .included
        .iter()
        .map(|&id| cx.ws.metadata[id].manifest_path.parent().unwrap());
    let mut excluded_path = vec![];
    let mut contains: HashMap<&Utf8Path, Vec<_>> = HashMap::default();
    for included in included {
        for &excluded in excluded.iter().filter(|e| included.starts_with(e)) {
            if let Some(v) = contains.get_mut(&excluded) {
                v.push(included);
            } else {
                contains.insert(excluded, vec![included]);
            }
        }
    }
    if contains.is_empty() {
        for &manifest_dir in &excluded {
            excluded_path.push(manifest_dir.to_owned());
        }
        return excluded_path;
    }

    for &excluded in &excluded {
        let Some(included) = contains.get(&excluded) else {
            excluded_path.push(excluded.to_owned());
            continue;
        };

        for _ in WalkDir::new(excluded).into_iter().filter_entry(|e| {
            let p = e.path();
            if !p.is_dir() {
                if p.extension().is_some_and(|e| e == "rs") {
                    excluded_path.push(p.to_owned().try_into().unwrap());
                }
                return false;
            }

            let mut contains = false;
            for included in included {
                if included.starts_with(p) {
                    if p.starts_with(included) {
                        return false;
                    }
                    contains = true;
                }
            }
            if contains {
                // continue to walk
                return true;
            }
            excluded_path.push(p.to_owned().try_into().unwrap());
            false
        }) {}
    }
    excluded_path
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, path::Path};

    use cargo_llvm_cov::json::UncoveredLines;
    use fs_err as fs;

    // Preserve spaces, embedded quotes, and trailing backslashes.
    #[test]
    fn llvm_cov_argfile() {
        let dir = tempfile::tempdir().unwrap();
        let objects = [r"C:\test file".into(), r#"a\"b"#.into(), r"the end\".into()];
        let file = super::llvm_cov_argfile(dir.path(), &objects).unwrap();

        let contents = fs::read_to_string(file.path()).unwrap();
        let first =
            if cfg!(windows) { r#"-object="C:\test file""# } else { r#"-object="C:\\test file""# };
        assert_eq!(contents.lines().collect::<Vec<_>>(), [
            first,
            r#"-object="a\\\"b""#,
            r#"-object="the end\\""#,
        ]);
    }

    // LLVM expects UTF-8, not unpaired surrogates.
    #[cfg(windows)]
    #[test]
    fn llvm_cov_argfile_invalid_unicode() {
        use std::os::windows::ffi::OsStringExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = OsString::from_wide(&[0xD800]);
        assert!(super::llvm_cov_argfile(dir.path(), &[path]).is_err());
    }

    // Preserve non-UTF-8 bytes in Unix paths.
    #[cfg(unix)]
    #[test]
    fn llvm_cov_argfile_non_utf8() {
        use std::os::unix::ffi::OsStringExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = OsString::from_vec(b"coverage\xFF".to_vec());
        let file = super::llvm_cov_argfile(dir.path(), &[path]).unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), b"-object=\"coverage\xFF\"\n");
    }

    #[test]
    fn show_missing_lines() {
        let mut m = UncoveredLines::new();
        m.insert("f".to_owned(), vec![]);
        let mut o = vec![];

        o.clear();
        m.get_mut("f").unwrap().push(1);
        super::show_missing_lines(&mut o, &m).unwrap();
        assert_eq!(str::from_utf8(&o).unwrap(), "Uncovered Lines:\nf: 1\n");

        o.clear();
        m.get_mut("f").unwrap().push(2);
        super::show_missing_lines(&mut o, &m).unwrap();
        assert_eq!(str::from_utf8(&o).unwrap(), "Uncovered Lines:\nf: 1-2\n");

        o.clear();
        m.get_mut("f").unwrap().extend_from_slice(&[3, 5, 7, 8]);
        super::show_missing_lines(&mut o, &m).unwrap();
        assert_eq!(str::from_utf8(&o).unwrap(), "Uncovered Lines:\nf: 1-3, 5, 7-8\n");
    }

    #[test]
    fn v2_layout_unit_dir() {
        let build_dir = Path::new("target/debug/build");
        // v2 unit dirs are two components below `build/`.
        assert!(super::is_v2_layout_unit_dir(
            Path::new("target/debug/build/repro/abc123"),
            build_dir
        ));
        // v1 build-script dirs are one component below `build/`.
        assert!(!super::is_v2_layout_unit_dir(
            Path::new("target/debug/build/repro-abc123"),
            build_dir
        ));
        // Nested dirs inside a build-script $OUT_DIR are not unit dirs.
        assert!(!super::is_v2_layout_unit_dir(
            Path::new("target/debug/build/repro-abc123/out/nested"),
            build_dir
        ));
        // Dirs outside `build/` are not unit dirs.
        assert!(!super::is_v2_layout_unit_dir(
            Path::new("target/debug/incremental/repro-abc123"),
            build_dir
        ));
    }

    #[test]
    fn build_script_layouts() {
        let build = Path::new("target").join("debug").join("build");
        let file = build.join("my-package-abc123").join("build-script-probe");
        assert_eq!(super::build_script_package(&file, &build, None), Some("my-package"));
        let out = build.join("my-package").join("abc123").join("out");
        let script = out.join("build_script_probe");
        assert_eq!(super::build_script_package(&script, &build, None), Some("my-package"));
        let test = out.join("build_script_probe-abc123");
        assert_eq!(super::build_script_package(&test, &build, None), None);
        assert_eq!(
            super::build_script_package(
                &out.join("nested").join("build_script_probe"),
                &build,
                None
            ),
            None
        );
    }
}
