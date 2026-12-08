use std::{
    io::Read as _,
    process::{Command, Stdio},
};

#[test]
fn kill() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_continuous_mode"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until the child has reached the line we check.
    child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
}
