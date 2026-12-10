/// `std::vector` operations beyond `push_back` / `borrow`: `swap_remove`,
/// `pop_back`, `contains`, `reverse`, `append`, `index_of` and
/// `borrow_mut`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_vector_operations_test_via_ct_print_full`.
module flow_test::vector_operations_test {
    #[test]
    fun test_vector_operations() {
        let mut v: vector<u64> = vector[10, 20, 30, 40];
        let removed = vector::swap_remove(&mut v, 1);
        assert!(removed == 20, 0);
        let popped = vector::pop_back(&mut v);
        assert!(popped == 30, 0);
        let has_40 = vector::contains(&v, &40);
        assert!(has_40, 0);
        vector::reverse(&mut v);
        let other: vector<u64> = vector[7, 8];
        vector::append(&mut v, other);
        let (found, idx) = vector::index_of(&v, &7);
        assert!(found && idx == 2, 0);
        let first = vector::borrow_mut(&mut v, 0);
        *first = 100;
        assert!(v == vector[100, 10, 7, 8], 0);
    }
}
