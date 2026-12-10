/// Serialisation and hash builtins: `bcs::to_bytes`, `hash::sha2_256` and
/// `hash::sha3_256`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_hash_builtins_test_via_ct_print_full`.
module flow_test::hash_builtins_test {
    use std::bcs;
    use std::hash;

    public struct Point has copy, drop { x: u64, y: u64 }

    #[test]
    fun test_hash_builtins() {
        let bytes = bcs::to_bytes(&Point { x: 3, y: 4 });
        let d2 = hash::sha2_256(bytes);
        let d3 = hash::sha3_256(bytes);
        assert!(d2.length() == 32 && d3.length() == 32, 0);
    }
}
