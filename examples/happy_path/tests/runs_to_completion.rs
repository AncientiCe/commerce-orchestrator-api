//! The README sends new users to `cargo run -p happy_path` first, so the example
//! must keep completing a checkout as the facade's rules tighten.

use std::process::Command;

#[test]
fn the_example_completes_a_checkout() {
    let output = Command::new(env!("CARGO_BIN_EXE_happy_path"))
        .env("NO_COLOR", "1")
        .output()
        .expect("the happy_path binary runs");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "happy_path failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Checkout completed") && stdout.contains("status=Completed"),
        "happy_path did not report a completed checkout\nstdout:\n{stdout}"
    );
}
