/// Sui `event::emit` of a `copy, drop` event struct.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_event_emit_test_via_ct_print_full`.
module flow_test::event_emit_test {
    use sui::event;

    public struct MyEvent has copy, drop { sender: address, amount: u64 }

    #[test]
    fun test_event_emit() {
        let ctx = tx_context::dummy();
        event::emit(MyEvent { sender: tx_context::sender(&ctx), amount: 1000 });
    }
}
