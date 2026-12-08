// SPDX-License-Identifier: Apache-2.0 OR MIT

pub(crate) use std::env::{VarError, args_os, consts, current_dir, current_exe, home_dir};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, Result};
pub(crate) use cargo_config2::{cargo_home_with_cwd, rustup_home_with_cwd};

pub(crate) struct Snapshot(pub(crate) HashMap<String, OsString>);

impl Snapshot {
    pub(crate) fn new() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
            .collect::<HashMap<String, OsString>>();
        // https://github.com/sfackler/shell-escape/blob/9bfec037f6fde99a7e4caf029919b0bb4b808c85/src/lib.rs#L18
        if !cfg!(unix) && !vars.contains_key("MSYSTEM") {
            IS_UNIX_TERMINAL.store(false, Ordering::Relaxed);
        }
        Self(vars)
    }

    pub(crate) fn var(&self, key: &str) -> Result<Option<&str>> {
        match self.0.get(key) {
            Some(v) if v.is_empty() => Ok(None),
            Some(v) => match v.to_str() {
                Some(v) => Ok(Some(v)),
                None => Err(VarError::NotUnicode(v.to_owned()).into()),
            },
            None => Ok(None),
        }
    }

    pub(crate) fn raw_var_os(&self, key: &str) -> Option<&OsStr> {
        self.0.get(key).map(OsString::as_os_str)
    }

    pub(crate) fn var_os(&self, key: &str) -> Option<&OsStr> {
        self.raw_var_os(key).filter(|v| !v.is_empty())
    }

    pub(crate) fn var_required(&self, key: &str) -> Result<&str> {
        self.var(key)
            .with_context(|| format!("invalid {key}"))?
            .with_context(|| format!("{key} not set"))
    }

    pub(crate) fn var_os_required(&self, key: &str) -> Result<&OsStr> {
        self.var_os(key).with_context(|| format!("{key} not set"))
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }
}

static IS_UNIX_TERMINAL: AtomicBool = AtomicBool::new(true);
pub(crate) fn is_unix_terminal() -> bool {
    IS_UNIX_TERMINAL.load(Ordering::Relaxed)
}
