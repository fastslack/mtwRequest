//! Input a client can send must never take the process down.

use mtw_protocol::MtwMessage;

/// JSON nested through serde_json's private `RawValue` key, which got past
/// its depth limit and overflowed the stack until 1.0.157
/// (RUSTSEC-2026-0650). A stack overflow aborts the process, so on an older
/// serde_json this test does not fail: it kills the run.
#[test]
fn nesting_hidden_in_a_raw_value_does_not_overflow_the_stack() {
    let mut nested = "1".to_string();
    for _ in 0..100 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    let frame = format!(
        r#"{{"id":"x","type":"ping","payload":{{"kind":"Json","data":{nested}}},"timestamp":0}}"#
    );
    // Refused or read as plain data: either is fine.
    let _ = serde_json::from_str::<MtwMessage>(&frame);
}
