#![cfg(windows)]

use cortexkit_windows_program_info::{check_program, Program};

#[path = "helpers/aft_binary.rs"]
mod aft_binary;

#[test]
fn windows_shows_the_programs_name_version_and_icon() {
    check_program(
        &aft_binary::aft_binary(),
        &Program {
            file: "aft",
            description: "Agent Foundational Toolkit",
            version: env!("CARGO_PKG_VERSION"),
        },
    )
    .unwrap_or_else(|wrong| panic!("{wrong}"));
}
