// SPDX-License-Identifier: Apache-2.0 OR MIT

pub(crate) use std::fs::Metadata;
use std::{ffi::OsStr, io, path::Path};

use anyhow::{Context as _, Result};

/// A wrapper for [`std::fs::File::open`].
#[allow(clippy::disallowed_types)] // we are crate::fs
pub(crate) fn open(path: impl AsRef<Path>) -> Result<std::fs::File> {
    fn inner(path: &Path) -> Result<std::fs::File> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::File::open(path);
        res.with_context(|| format!("failed to open file `{}`", path.display()))
    }
    inner(path.as_ref())
}

/// A wrapper for [`std::fs::write`].
pub(crate) fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
    fn inner(path: &Path, contents: &[u8]) -> Result<()> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::write(path, contents);
        res.with_context(|| format!("failed to write to file `{}`", path.display()))
    }
    inner(path.as_ref(), contents.as_ref())
}

/// A wrapper for [`std::fs::create_dir_all`].
pub(crate) fn create_dir_all(path: impl AsRef<Path>) -> Result<()> {
    fn inner(path: &Path) -> Result<()> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::create_dir_all(path);
        res.with_context(|| format!("failed to create directory `{}`", path.display()))
    }
    inner(path.as_ref())
}

/// A wrapper for [`std::fs::read_dir`].
#[allow(clippy::disallowed_types)] // we are crate::fs
pub(crate) fn read_dir(path: impl AsRef<Path>) -> Result<std::fs::ReadDir> {
    fn inner(path: &Path) -> Result<std::fs::ReadDir> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::read_dir(path);
        res.with_context(|| format!("failed to read directory `{}`", path.display()))
    }
    inner(path.as_ref())
}

/// Removes a file from the filesystem **if exists**. (Similar to `rm -f`)
pub(crate) fn remove_file(path: &Path) -> Result<()> {
    #[allow(clippy::disallowed_methods)] // we are crate::fs
    let res = match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        res => res,
    };
    res.with_context(|| format!("failed to remove file `{}`", path.display()))
}

/// Removes a directory at this path **if exists**. (Similar to `rm -rf`)
pub(crate) fn remove_dir_all(path: &Path) -> Result<()> {
    #[allow(clippy::disallowed_methods)] // we are crate::fs
    let res = match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        res => res,
    };
    res.with_context(|| format!("failed to remove directory `{}`", path.display()))
}

/// `a.tar.gz` -> `a` (Note: normal file_stem returns `a.tar`)
pub(crate) fn file_stem_recursive(path: &Path) -> Option<&OsStr> {
    let mut file_name = path.file_name()?;
    while let Some(stem) = Path::new(file_name).file_stem() {
        if file_name == stem {
            break;
        }
        file_name = stem;
    }
    Some(file_name)
}

pub(crate) fn is_object(f: &Path, target_is_windows: bool) -> bool {
    let ext = f.extension().unwrap_or_default();
    // We check extension instead of using is_executable crate because it always return true on WSL:
    // - https://github.com/taiki-e/cargo-llvm-cov/issues/316
    // - https://github.com/taiki-e/cargo-llvm-cov/issues/342
    if ext == "d"
        || ext == "rlib"
        || ext == "rmeta"
        || f.ends_with(".cargo-lock")
        || f.ends_with(".cargo-build-lock")
    {
        return false;
    }
    if target_is_windows && !(ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll")) {
        return false;
    }
    // Using std::fs instead of crate::fs is okay here since we ignore error contents
    #[allow(clippy::disallowed_methods)]
    let Ok(metadata) = std::fs::metadata(f) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    if target_is_windows {
        true
    } else {
        #[cfg(unix)]
        {
            // This is useless on WSL, but check for others just in case.
            use std::os::unix::fs::PermissionsExt as _;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        true
    }
}

// A local build may add compiled units to an extracted archive. Cargo writes a
// dep-info fingerprint for these units even when nextest has no record of them.
pub(crate) fn has_compiler_dep_info(unit_dir: &Path) -> bool {
    let Ok(entries) = read_dir(unit_dir.join("fingerprint")) else { return false };
    entries.flatten().any(|e| e.file_name().as_encoded_bytes().starts_with(b"dep-"))
}
