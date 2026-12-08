// https://github.com/taiki-e/cargo-llvm-cov/issues/404

// Both functions on one line: same line, different instantiation groups.
#[rustfmt::skip]
mod shared {
    pub fn dead() -> u32 { 1 } pub fn live() -> u32 { 2 }
}

#[test]
fn live() {
    assert_eq!(shared::live(), 2);
}
