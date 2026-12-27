use cortexkit_windows_program_info::{embed, Program};

fn main() {
    embed(&Program {
        file: "aft",
        description: "Agent Foundational Toolkit",
        version: env!("CARGO_PKG_VERSION"),
    });
}
