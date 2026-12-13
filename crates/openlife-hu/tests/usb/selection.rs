use super::*;
#[test]
fn only_switch_explicit_baseline() {
    assert!(candidate(0x18d1, 0x2d00, false));
    assert!(candidate(0x18d1, 0x2d01, false));
    assert!(!candidate(0x1d6b, 0x0104, false));
    assert!(candidate(0x1d6b, 0x0104, true));
    assert!(!candidate(0x18d1, 0x4ee7, true));
}
#[test]
fn use_direction_and_reject_ambiguous_endpoints() {
    assert_eq!(pair([3, 0x82].into_iter()).unwrap(), (0x82, 3));
    assert!(pair([0x81].into_iter()).is_err());
    assert!(pair([0x81, 2, 0x83].into_iter()).is_err());
}
