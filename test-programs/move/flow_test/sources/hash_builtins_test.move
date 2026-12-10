/// Serialisation and hash builtins: `bcs::to_bytes`, `hash::sha2_256` and
/// `hash::sha3_256`. `sui::bcs::to_bytes` wraps `std::bcs::to_bytes`: two
/// functions with the same module and function name at different
/// addresses.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_hash_builtins_test_via_ct_print_full`.
module flow_test::hash_builtins_test {
    use std::bcs;
    use std::hash;

    public struct Point has copy, drop { x: u64, y: u64 }

    #[test]
    fun test_hash_builtins() {
        let bytes = bcs::to_bytes(&Point { x: 3, y: 4 });
        let framed = sui::bcs::to_bytes(&Point { x: 3, y: 4 });
        assert!(framed == bytes, 0);
        let d2 = hash::sha2_256(bytes);
        let d3 = hash::sha3_256(bytes);
        assert!(d2.length() == 32 && d3.length() == 32, 0);
    }
}
