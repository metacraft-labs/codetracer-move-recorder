/// `std::option::Option` operations: `some`, `none`, `is_some`, `is_none`,
/// `borrow`, `extract` and `destroy_some`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_option_test_via_ct_print_full`.
module flow_test::option_test {
    fun peek(opt: &Option<u64>): u64 {
        *option::borrow(opt)
    }

    #[test]
    fun test_option() {
        let mut some_val = option::some<u64>(42);
        let none_val = option::none<u64>();
        assert!(option::is_some(&some_val), 0);
        assert!(option::is_none(&none_val), 0);
        let seen = peek(&some_val);
        let extracted = option::extract(&mut some_val);
        assert!(seen == 42 && extracted == 42, 0);
        option::fill(&mut some_val, 7);
        let last = option::destroy_some(some_val);
        assert!(last == 7, 0);
        option::destroy_none(none_val);
    }
}
