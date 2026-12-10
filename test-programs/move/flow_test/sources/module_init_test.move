/// Sui one-time module initialiser `fun init(ctx: &mut TxContext)`.
///
/// Publishing runs `init` once; a unit test has no publish step, so the
/// test calls `init` directly with a dummy context, the same call the
/// publisher makes.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_module_init_test_via_ct_print_full`.
module flow_test::module_init_test {
    public struct Bootstrap has key { id: UID }

    fun init(ctx: &mut TxContext) {
        let bs = Bootstrap { id: object::new(ctx) };
        transfer::transfer(bs, tx_context::sender(ctx));
    }

    #[test]
    fun test_module_init() {
        let mut ctx = tx_context::dummy();
        init(&mut ctx);
    }
}
