
use super::{check_remote_arguments, json, BACKGROUND};

#[test]
fn remote_shell_refusals_name_the_unavailable_argument() {
    let background = check_remote_arguments(&json!({"background": true})).unwrap_err();
    assert_eq!(background.code, "invalid_request");
    assert_eq!(background.message, BACKGROUND);
    for (argument, value, code) in [
        ("pty", json!(true), "invalid_request"),
        ("sandbox", json!("host"), "remote_tool_not_available"),
        ("runon", json!("linux"), "remote_tool_not_available"),
        ("shell", json!("powershell"), "remote_tool_not_available"),
    ] {
        let refusal = check_remote_arguments(&json!({(argument): value})).unwrap_err();
        assert_eq!(refusal.code, code);
        assert_eq!(
            refusal.message,
            format!("'{argument}' isn't available for shells on another computer.")
        );
    }
    assert!(check_remote_arguments(&json!({"pty":false, "background":false})).is_ok());
}

#[test]
fn pins_non_linux_shell_refusal() {
    let refusal = if cfg!(target_os = "linux") {
        super::non_linux_refusal()
    } else {
        super::unavailable()
    };
    assert_eq!(refusal.code, "sandbox_unavailable");
    assert_eq!(
        refusal.message.as_bytes(),
        b"Remote shells run only on Linux computers for now."
    );
}
