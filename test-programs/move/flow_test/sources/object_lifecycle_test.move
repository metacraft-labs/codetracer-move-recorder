/// Sui object lifecycle: mint a `UID`, wrap it in a `key` struct, transfer
/// one object to a recipient and share another.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_object_lifecycle_test_via_ct_print_full`.
module flow_test::object_lifecycle_test {
    public struct Sword has key { id: UID, attack: u64 }

    #[test]
    fun test_object_lifecycle() {
        let mut ctx = tx_context::dummy();
        let recipient = @0xB0B;
        let uid = object::new(&mut ctx);
        let sword = Sword { id: uid, attack: 7 };
        transfer::transfer(sword, recipient);
        let other_sword = Sword { id: object::new(&mut ctx), attack: 9 };
        transfer::share_object(other_sword);
    }
}
