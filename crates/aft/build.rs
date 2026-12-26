use cortexkit_windows_program_info::{embed, Program};

fn main() {
    embed(&Program {
        file: "aft",
        description: "Code Tools",
        version: env!("CARGO_PKG_VERSION"),
    });
}
