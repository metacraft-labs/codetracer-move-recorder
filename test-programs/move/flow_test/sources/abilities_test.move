/// Ability-matrix fixture: one struct per ability profile, each exercised
/// in its own `#[test]` function.
///
/// * `OnlyDrop` has `drop` only: it may fall out of scope unused.
/// * `OnlyCopy` has `copy` only: it may be duplicated, but every copy must
///   be consumed explicitly, since it cannot be dropped.
/// * `HotPotato` has no abilities: the value must be consumed before its
///   scope ends, here by `consume`, which unpacks it with
///   `let HotPotato { value } = potato;` into the local `value`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_abilities_test_via_ct_print_full`.
module flow_test::abilities_test {
    public struct OnlyDrop has drop { x: u64 }

    public struct OnlyCopy has copy { x: u64 }

    public struct HotPotato { value: u64 }

    public fun make_potato(value: u64): HotPotato {
        HotPotato { value }
    }

    public fun consume(potato: HotPotato): u64 {
        let HotPotato { value } = potato;
        // Used twice, so the compiler stores it in a local rather than
        // leaving it on the operand stack.
        assert!(value > 0, 1);
        value
    }

    public fun unpack_copy(c: OnlyCopy): u64 {
        let OnlyCopy { x } = c;
        x
    }

    #[test]
    fun test_only_drop() {
        let d = OnlyDrop { x: 11 };
        assert!(d.x == 11, 0);
    }

    #[test]
    fun test_only_copy() {
        let a = OnlyCopy { x: 22 };
        let b = a;
        let sum = unpack_copy(a) + unpack_copy(b);
        assert!(sum == 44, 0);
    }

    #[test]
    fun test_hot_potato() {
        let potato = make_potato(33);
        let value = consume(potato);
        assert!(value == 33, 0);
    }
}
