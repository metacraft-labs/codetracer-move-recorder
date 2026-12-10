/// Phantom type parameters: `TypedCoin<phantom T>` instantiated with two
/// currency tags whose runtime layout is identical (one `u64` field).
///
/// Strict pin: `tests/test_construct_coverage.rs::test_phantom_types_test_via_ct_print_full`.
module flow_test::phantom_types_test {
    public struct USD {}
    public struct EUR {}

    public struct TypedCoin<phantom T> has store { value: u64 }

    public fun mint<T>(value: u64): TypedCoin<T> {
        TypedCoin<T> { value }
    }

    public fun burn<T>(c: TypedCoin<T>): u64 {
        let TypedCoin { value } = c;
        value
    }

    #[test]
    fun test_phantom_usd() {
        let usd = mint<USD>(100);
        assert!(burn(usd) == 100, 0);
    }

    #[test]
    fun test_phantom_eur() {
        let eur = mint<EUR>(100);
        assert!(burn(eur) == 100, 0);
    }

    #[test]
    fun test_phantom_types() {
        let usd = mint<USD>(100);
        let eur = mint<EUR>(100);
        let total = burn(usd) + burn(eur);
        assert!(total == 200, 0);
    }
}
