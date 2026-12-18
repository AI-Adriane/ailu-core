//! Helpers shared by the observability contract tests.

/// Assert `ts` has the shape of JS `Date.prototype.toISOString()`:
/// `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn assert_iso8601_shape(ts: &str) {
    let b = ts.as_bytes();
    assert_eq!(ts.len(), 24, "unexpected timestamp length: {ts:?}");
    for (index, expected) in [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
        (23, b'Z'),
    ] {
        assert_eq!(b[index], expected, "bad separator at {index} in {ts:?}");
    }
    for (index, byte) in b.iter().enumerate() {
        if ![4, 7, 10, 13, 16, 19, 23].contains(&index) {
            assert!(byte.is_ascii_digit(), "non-digit at {index} in {ts:?}");
        }
    }
}
