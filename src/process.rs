// SPDX-License-Identifier: Apache-2.0 OR MIT

use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::OsString,
    fmt, io,
    process::{Command, ExitCode, ExitStatus, Output, Stdio},
    str,
    sync::atomic::{AtomicU8, Ordering},
};

use anyhow::{Context as _, Error, Result};
use shell_escape::escape;

use crate::env::is_unix_terminal;

macro_rules! cmd {
    ($program:expr $(, $arg:expr)* $(,)?) => {{
        let mut _cmd = $crate::process::ProcessBuilder::new($program);
        $(
            _cmd.arg($arg);
        )*
        _cmd
    }};
}

// Use AtomicU8 because ExitCode::from only accepts u8.
static LAST_FAILURE_EXIT_CODE: AtomicU8 = AtomicU8::new(0);
pub(crate) fn last_failure_exit_code() -> Option<ExitCode> {
    let last_failure_exit_code = ExitCode::from(LAST_FAILURE_EXIT_CODE.load(Ordering::Relaxed));
    if last_failure_exit_code == ExitCode::SUCCESS { None } else { Some(last_failure_exit_code) }
}

// A builder for an external process, inspired by https://github.com/rust-lang/cargo/blob/0.47.0/src/cargo/util/process_builder.rs
#[must_use]
#[derive(Clone)]
pub(crate) struct ProcessBuilder {
    /// The program to execute.
    program: OsString,
    /// A list of arguments to pass to the program.
    args: Vec<OsString>,
    /// The environment variables in the process's environment.
    env: BTreeMap<String, Option<OsString>>,
    stdout_to_stderr: bool,
    /// `true` to include environment variables in display.
    display_env_vars: Cell<bool>,
}

impl From<cargo_config2::PathAndArgs> for ProcessBuilder {
    fn from(value: cargo_config2::PathAndArgs) -> Self {
        let mut cmd = ProcessBuilder::new(value.path);
        cmd.args(value.args);
        cmd
    }
}

impl ProcessBuilder {
    /// Creates a new `ProcessBuilder`.
    pub(crate) fn new(program: impl Into<OsString>) -> Self {
        let mut this = Self {
            program: program.into(),
            args: vec![],
            env: BTreeMap::new(),
            stdout_to_stderr: false,
            display_env_vars: Cell::new(false),
        };
        this.env_remove("LLVM_COV_FLAGS");
        this.env_remove("LLVM_PROFDATA_FLAGS");
        this
    }

    /// Adds an argument to pass to the program.
    pub(crate) fn arg(&mut self, arg: impl Into<OsString>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    /// Adds multiple arguments to pass to the program.
    pub(crate) fn args(
        &mut self,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> &mut Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub(crate) fn reserve_exact_args(&mut self, additional: usize) {
        self.args.reserve_exact(additional);
    }

    /// Set a variable in the process's environment.
    pub(crate) fn env(&mut self, key: impl Into<String>, val: impl Into<OsString>) -> &mut Self {
        self.env.insert(key.into(), Some(val.into()));
        self
    }

    /// Remove a variable from the process's environment.
    pub(crate) fn env_remove(&mut self, key: impl Into<String>) -> &mut Self {
        self.env.insert(key.into(), None);
        self
    }

    /// Redirects the child's stdout to the parent's stderr.
    pub(crate) fn stdout_to_stderr(&mut self) -> &mut Self {
        self.stdout_to_stderr = true;
        self
    }

    /// Enables environment variables display.
    pub(crate) fn display_env_vars(&mut self) -> &mut Self {
        self.display_env_vars.set(true);
        self
    }

    /// Executes a process, waiting for completion, and mapping non-zero exit
    /// status to an error.
    pub(crate) fn run(&self) -> Result<Output> {
        let stdout = if self.stdout_to_stderr { io::stderr().into() } else { Stdio::inherit() };
        self.run_command(stdout, Stdio::inherit())
    }

    /// Executes a process, captures its stdio output, returning the captured
    /// output, or an error if non-zero exit status.
    pub(crate) fn run_with_output(&self) -> Result<Output> {
        self.run_command(Stdio::piped(), Stdio::piped())
    }

    fn run_command(&self, stdout: Stdio, stderr: Stdio) -> Result<Output> {
        let output = self.output(stdout, stderr).with_context(|| {
            process_error(format!("could not execute process {self}"), None, None)
        })?;
        if output.status.success() {
            Ok(output)
        } else {
            if let Some(code) = output.status.code().and_then(|code| u8::try_from(code).ok()) {
                LAST_FAILURE_EXIT_CODE.store(code, Ordering::Relaxed);
            }
            Err(process_error(
                format!("process didn't exit successfully: {self}"),
                Some(output.status),
                Some(&output),
            ))
        }
    }

    /// Executes a process, captures its stdio output, returning the captured
    /// standard output as a `String`.
    pub(crate) fn read(&self) -> Result<String> {
        self.read_stdout(Stdio::piped())
    }

    /// Executes a process, captures its stdout output, returning the captured
    /// standard output as a `String`.
    pub(crate) fn read_with_stderr(&self) -> Result<String> {
        self.read_stdout(Stdio::inherit())
    }

    fn read_stdout(&self, stderr: Stdio) -> Result<String> {
        assert!(!self.stdout_to_stderr);
        let output = self.run_command(Stdio::piped(), stderr)?;
        Self::decode_stdout(output.stdout)
            .with_context(|| format!("failed to parse output from {self}"))
    }

    /// Reads stdout for a best-effort probe without recording a failure exit code.
    pub(crate) fn read_optional(&self) -> Option<String> {
        assert!(!self.stdout_to_stderr);
        let output = self.output(Stdio::piped(), Stdio::null()).ok()?;
        if !output.status.success() {
            return None;
        }
        Self::decode_stdout(output.stdout).ok()
    }

    fn decode_stdout(bytes: Vec<u8>) -> Result<String, std::string::FromUtf8Error> {
        let mut output = String::from_utf8(bytes)?;
        while output.ends_with('\n') || output.ends_with('\r') {
            output.pop();
        }
        Ok(output)
    }

    fn output(&self, stdout: Stdio, stderr: Stdio) -> io::Result<Output> {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        for (key, value) in &self.env {
            if let Some(value) = value {
                cmd.env(key, value);
            } else {
                cmd.env_remove(key);
            }
        }
        // Command::output defaults to closing stdin, but cargo run and test may need it.
        cmd.stdin(Stdio::inherit()).stdout(stdout).stderr(stderr).output()
    }
}

// Based on https://github.com/rust-lang/cargo/blob/0.47.0/src/cargo/util/process_builder.rs
impl fmt::Display for ProcessBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("`")?;

        if self.display_env_vars.get() {
            for (key, val) in &self.env {
                if let Some(val) = val {
                    let val = escape(val.to_string_lossy());
                    if is_unix_terminal() {
                        write!(f, "{key}={val} ")?;
                    } else {
                        write!(f, "set {key}={val}&& ")?;
                    }
                }
            }
        }

        f.write_str(&escape(self.program.to_string_lossy()))?;

        for arg in &self.args {
            write!(f, " {}", escape(arg.to_string_lossy()))?;
        }

        f.write_str("`")?;

        Ok(())
    }
}

// Based on https://github.com/rust-lang/cargo/blob/0.47.0/src/cargo/util/errors.rs
/// Creates a new process error.
///
/// `status` can be `None` if the process did not launch.
/// `output` can be `None` if the process did not launch, or output was not captured.
fn process_error(mut msg: String, status: Option<ExitStatus>, output: Option<&Output>) -> Error {
    match status {
        Some(s) => {
            msg.push_str(" (");
            msg.push_str(&s.to_string());
            msg.push(')');
        }
        None => msg.push_str(" (never executed)"),
    }

    if let Some(out) = output {
        match str::from_utf8(&out.stdout) {
            Ok(s) if !s.trim_start().is_empty() => {
                msg.push_str("\n--- stdout\n");
                msg.push_str(s);
            }
            Ok(_) | Err(_) => {}
        }
        match str::from_utf8(&out.stderr) {
            Ok(s) if !s.trim_start().is_empty() => {
                msg.push_str("\n--- stderr\n");
                msg.push_str(s);
            }
            Ok(_) | Err(_) => {}
        }
    }

    Error::msg(msg)
}
