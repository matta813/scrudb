//! Basic smoke tests for the `scrudb` crate.

#[test]
fn version_is_not_empty() {
    assert!(!scrudb::version().is_empty());
}
