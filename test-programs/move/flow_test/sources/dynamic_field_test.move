/// Sui dynamic fields: add, borrow and remove a `u64` under a byte-vector
/// key on a parent object's `UID`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_dynamic_field_test_via_ct_print_full`.
module flow_test::dynamic_field_test {
    use sui::dynamic_field;

    public struct Container has key { id: UID }

    #[test]
    fun test_dynamic_field() {
        let mut ctx = tx_context::dummy();
        let mut parent = Container { id: object::new(&mut ctx) };
        dynamic_field::add(&mut parent.id, b"key1", 42u64);
        let v = *dynamic_field::borrow<vector<u8>, u64>(&parent.id, b"key1");
        let removed: u64 = dynamic_field::remove(&mut parent.id, b"key1");
        assert!(v == 42 && removed == 42, 0);
        let Container { id } = parent;
        object::delete(id);
    }
}
