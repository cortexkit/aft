//! Whether this Linux keeps a program from reading the memory of the person's
//! other programs. The setting is `kernel.yama.ptrace_scope`: at 0 every
//! program may, which is how Debian, Red Hat and their relatives come. A saved
//! key stands in AFT's memory while a command uses it.

/// Keep the doctor and the saved-key refusal in step with CortexKit setup.
pub const PROTECT_COMMAND: &str = "ck setup operator-prompt";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramMemory {
    Protected,
    /// [`PROTECT_COMMAND`] protects it.
    Open,
    /// This Linux doesn't have the setting, or its value says nothing.
    NoProtection,
}

impl ProgramMemory {
    /// Reads the setting anew each time, so that a change counts at once.
    #[cfg(target_os = "linux")]
    pub fn read() -> Self {
        let value = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").ok();
        Self::of(value.as_deref())
    }

    pub fn of(value: Option<&str>) -> Self {
        match value.and_then(|value| value.trim().parse::<u32>().ok()) {
            Some(0) => Self::Open,
            Some(_) => Self::Protected,
            None => Self::NoProtection,
        }
    }
}

#[test]
fn only_a_positive_setting_protects() {
    for (value, expected) in [
        (Some("1"), ProgramMemory::Protected),
        (Some(" 2\n"), ProgramMemory::Protected),
        (Some("0\n"), ProgramMemory::Open),
        (Some("-1"), ProgramMemory::NoProtection),
        (Some("broken"), ProgramMemory::NoProtection),
        (Some(""), ProgramMemory::NoProtection),
        (None, ProgramMemory::NoProtection),
    ] {
        assert_eq!(ProgramMemory::of(value), expected, "{value:?}");
    }
}
