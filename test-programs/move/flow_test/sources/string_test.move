/// `std::string::String` (Move has no native string type): `utf8`,
/// `append`, `sub_string` and `length`.
///
/// Strict pin: `tests/test_construct_coverage.rs::test_string_test_via_ct_print_full`.
module flow_test::string_test {
    use std::string::{Self, String};

    #[test]
    fun test_string() {
        let mut s: String = string::utf8(b"hello");
        string::append(&mut s, string::utf8(b" world"));
        let head: String = string::sub_string(&s, 0, 5);
        let n = string::length(&s);
        assert!(n == 11, 0);
        assert!(head == string::utf8(b"hello"), 0);
    }
}
