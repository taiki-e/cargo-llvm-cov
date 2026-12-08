#[test]
fn matches_package() {
    let re = regex::Regex::new(r"(?i-u)^([a-z][\w-]+)-(\d{1,3}(?:\.\d+){2})$").unwrap();
    assert_eq!(&re.captures("Rust-crate-1.2.3").unwrap()[2], "1.2.3");
}
