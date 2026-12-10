/// Ability-constrained generics: `store_value<T: copy + drop + store>`
/// returning `Container<T>`, and `discard<T: drop>`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_generic_constraints_test_via_ct_print_full`.
module flow_test::generic_constraints_test {
    public struct Container<T: copy + drop + store> has copy, drop { inner: T }

    public fun store_value<T: copy + drop + store>(v: T): Container<T> {
        Container { inner: v }
    }

    public fun discard<T: drop>(_v: T) {}

    #[test]
    fun test_generic_constraints() {
        let cu = store_value<u64>(42);
        let cb = store_value<bool>(true);
        discard<Container<u64>>(cu);
        assert!(cb.inner, 0);
        discard(cb);
    }
}
