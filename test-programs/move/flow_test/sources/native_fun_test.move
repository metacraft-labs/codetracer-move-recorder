/// Calls into `native fun` declarations of the standard library.
///
/// `vector::length` is declared `native`, but the compiler lowers a call
/// to it to the `VecLen` bytecode instruction, so it never opens a frame;
/// `hash::sha2_256` is a native the VM dispatches as a call.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_native_fun_test_via_ct_print_full`.
module flow_test::native_fun_test {
    #[test]
    fun test_native_fun() {
        let v: vector<u8> = b"abcde";
        let n = vector::length(&v);
        let digest = std::hash::sha2_256(v);
        assert!(n == 5 && digest.length() == 32, 0);
    }
}
