// llvm-cov will reject these files if the object-file search enters $OUT_DIR.
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let dst = std::path::Path::new(&out).join("issue520-deadbeef.exe");
    std::fs::write(&dst, b"not-an-object").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&dst).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dst, perms).unwrap();
    }
    std::fs::write(std::path::Path::new(&out).join("foo.o"), b"not-an-object").unwrap();
}
