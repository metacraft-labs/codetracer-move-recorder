/// `friend` declarations and `public(friend)` visibility (legacy edition):
/// `auth::query` calls `secrets::reveal` across the friend boundary.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_friend_visibility_test_via_ct_print_full`.
module flow_test::secrets {
    friend flow_test::auth;

    public(friend) fun reveal(): u64 {
        42
    }
}

module flow_test::auth {
    use flow_test::secrets;

    public fun query(): u64 {
        secrets::reveal()
    }

    #[test]
    fun test_friend_visibility() {
        let v = query();
        assert!(v == 42, 0);
    }
}
