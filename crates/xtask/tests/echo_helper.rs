//! Builds the unbuffered echo helper beside the normal `xtask` binary.
//!
//! The `guest` and `probe` unit tests spawn `echo_unbuffered` as a stand-in
//! serial console. Cargo compiles a normal binary only when an integration test
//! needs it, so this target exists to place it in `target/debug/`, where those
//! unit tests derive its path from `current_exe()`. Without this, `cargo test`
//! builds the helper only as its own (empty) test harness.

#[test]
fn the_echo_helper_is_built() {
    let helper = env!("CARGO_BIN_EXE_echo_unbuffered");
    assert!(
        std::path::Path::new(helper).is_file(),
        "the echo helper is missing at {helper}"
    );
}
