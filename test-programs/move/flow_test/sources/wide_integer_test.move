/// Integer widths `u8` .. `u256`, each with a value above the range of the
/// next smaller width and each observed by an `assert!` or returned, so
/// the compiler keeps it; and two `u64`s either side of i64::MAX, where a
/// recorded integer stops being an `Int`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_wide_integer_test_via_ct_print_full`.
module flow_test::wide_integer_test {
    public fun widths(a: u8, b: u16, c: u32, d: u64, e: u128, f: u256): u256 {
        (a as u256) + (b as u256) + (c as u256) + (d as u256) + (e as u256) + f
    }

    public fun u64_boundary(fits: u64, beyond: u64): bool {
        fits < beyond
    }

    #[test]
    fun test_wide_integer() {
        assert!(u64_boundary(9_223_372_036_854_775_807, 9_223_372_036_854_775_808), 0);
        let a: u8 = 200;
        let b: u16 = 40_000;
        let c: u32 = 3_000_000_000;
        let d: u64 = 10_000_000_000_000_000_000;
        let e: u128 = 85_070_591_730_234_615_865_843_651_857_942_052_864;
        let f: u256 = 57_896_044_618_658_097_711_785_492_504_343_953_926_634_992_332_820_282_019_728_792_003_956_564_819_968;
        let total = widths(a, b, c, d, e, f);
        assert!(total > f, 0);
    }
}
