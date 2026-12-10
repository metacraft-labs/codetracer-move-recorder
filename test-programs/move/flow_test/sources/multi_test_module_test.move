/// Three `#[test]` functions sharing helper functions; `sui move test
/// --trace` writes one trace per test.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_multi_test_module_test_per_test_isolation`.
module flow_test::multi_test_module_test {
    fun add(a: u64, b: u64): u64 { a + b }

    fun double(a: u64): u64 { add(a, a) }

    fun square(a: u64): u64 { a * a }

    #[test]
    fun test_add() {
        assert!(add(2, 3) == 5, 0);
    }

    #[test]
    fun test_double() {
        assert!(double(4) == 8, 0);
    }

    #[test]
    fun test_square() {
        assert!(square(6) == 36, 0);
    }
}
