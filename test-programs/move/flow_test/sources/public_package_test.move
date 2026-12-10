/// Move 2024 `public(package)` visibility: `pkg_app` calls a
/// `public(package)` function of `pkg_lib`, another module of the same
/// package.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_public_package_test_via_ct_print_full`.
module flow_test::pkg_lib {
    public(package) fun helper(): u64 { 7 }
}

module flow_test::pkg_app {
    use flow_test::pkg_lib;

    public fun call_helper(): u64 {
        pkg_lib::helper()
    }

    #[test]
    fun test_public_package() {
        let v = call_helper();
        assert!(v == 7, 0);
    }
}
