/// Sui's `&mut TxContext`: an entry function that reads the sender and
/// mints a fresh `UID` from the context.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_tx_context_test_via_ct_print_full`.
module flow_test::tx_context_test {
    public struct Token has key { id: UID }

    public entry fun mint(ctx: &mut TxContext) {
        let sender = tx_context::sender(ctx);
        let token = Token { id: object::new(ctx) };
        transfer::transfer(token, sender);
    }

    #[test]
    fun test_tx_context() {
        let mut ctx = tx_context::dummy();
        mint(&mut ctx);
    }
}
