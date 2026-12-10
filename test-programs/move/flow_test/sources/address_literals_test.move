/// Address literals: a numeric literal, the package's own named address
/// and the standard library's named address.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_address_literals_test_via_ct_print_full`.
module flow_test::address_literals_test {
    fun id_addr(a: address): address { a }

    #[test]
    fun test_address_literals() {
        let a: address = @0x1cafe;
        let b: address = @flow_test;
        let c: address = @std;
        assert!(id_addr(a) != id_addr(b), 0);
        assert!(id_addr(c) == @0x1, 0);
    }
}
