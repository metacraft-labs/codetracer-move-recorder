/// Move 2024 enums: `Status` with a unit arm, a `u64` arm and a
/// `vector<u8>` arm, and a `describe` function that matches every arm.
///
/// Strict pins: `tests/test_construct_coverage.rs::test_variant_constructors_test_via_ct_print_full`
/// and `::test_variant_constructors_test_uses_variant_value_record`.
module flow_test::variant_constructors_test {
    public enum Status has copy, drop {
        Pending,
        Active(u64),
        Failed(vector<u8>),
    }

    public fun describe(s: Status): vector<u8> {
        match (s) {
            Status::Pending => b"pending",
            Status::Active(_) => b"active",
            Status::Failed(reason) => reason,
        }
    }

    #[test]
    fun test_variant_constructors() {
        let pending = Status::Pending;
        let active = Status::Active(5);
        let failed = Status::Failed(b"oops");
        assert!(describe(pending) == b"pending", 0);
        assert!(describe(active) == b"active", 0);
        assert!(describe(failed) == b"oops", 0);
    }
}
