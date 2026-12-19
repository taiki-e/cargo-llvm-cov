// https://github.com/taiki-e/cargo-llvm-cov/issues/404

fn classify<T: PartialOrd + Default>(x: T) -> &'static str {
    if x > T::default() {
        return "positive";
    }
    "other"
}

#[test]
fn positive_i32() {
    assert_eq!(classify(1_i32), "positive");
}

#[test]
fn other_f32() {
    assert_eq!(classify(-1.0_f32), "other");
}
