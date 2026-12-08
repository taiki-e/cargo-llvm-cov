/// ```
/// assert_eq!(doctests::clamp_to_zero(-2), 0);
/// ```
pub fn clamp_to_zero(x: i32) -> i32 {
    if x < 0 {
        return 0;
    }
    x
}

#[test]
fn positive() {
    assert_eq!(clamp_to_zero(2), 2);
}
