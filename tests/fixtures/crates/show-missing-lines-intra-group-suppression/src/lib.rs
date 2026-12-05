// https://github.com/taiki-e/cargo-llvm-cov/issues/404

pub fn describe<T: Default + PartialEq>(value: T) -> &'static str {
    if value == T::default() {
        return "default";
    }
    "other"
}

pub fn unused() -> u32 {
    let x = 1;
    x + 1
}

#[cfg(test)]
mod tests {
    #[test]
    fn executed() {
        assert_eq!(super::describe(0_i32), "default");
        assert_eq!(super::describe(1_i32), "other");
    }

    // Instantiates describe::<u8> without executing it.
    #[test]
    #[ignore]
    fn ignored() {
        assert_eq!(super::describe(0_u8), "default");
    }
}
