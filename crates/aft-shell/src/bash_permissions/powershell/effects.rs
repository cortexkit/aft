use super::lex::{is_space, keyword_boundary, word_character, Source};

pub(super) fn using_namespace(input: &Source<'_>, mut at: usize) -> bool {
    while is_space(input.at(at)) {
        at += 1;
    }
    input.starts_ignore_ascii_case(at, "namespace")
        && keyword_boundary(input.at(at + "namespace".len()))
}

pub(super) fn unreadable_write(words: &[String]) -> bool {
    words.iter().any(|raw| {
        // A static property setter can change runtime state, such as
        // [Environment]::CurrentDirectory, without reaching a command head.
        raw.contains("::") || raw.split('$').skip(1).any(unreadable_variable_write)
    })
}

fn unreadable_variable_write(raw: &str) -> bool {
    let variable = if let Some(braced) = raw.strip_prefix('{') {
        // Escapes can hide the provider name or the colon. Do not bind these.
        let Some((name, _)) = braced.split_once('}') else {
            return true;
        };
        if name.contains('`') {
            return true;
        }
        name
    } else {
        // The variable may be adjacent to another assignment target or an
        // indexing expression. Only inspect the name before that boundary.
        let end = raw
            .find(|c| !word_character(c) && !matches!(c, ':' | '?'))
            .unwrap_or(raw.len());
        if raw[end..].starts_with('`') {
            return true;
        }
        &raw[..end]
    };
    let Some((drive, name)) = variable.split_once(':') else {
        return false;
    };
    if drive.eq_ignore_ascii_case("env") {
        // Most environment names can affect unscanned code or configuration.
        // Admit only output-color controls from the shared inert-name list.
        return !["NO_COLOR", "FORCE_COLOR"]
            .iter()
            .any(|inert| name.eq_ignore_ascii_case(inert))
            || !aft_base::bash_env::is_inert_shell_env_name(name, false);
    }
    !["global", "local", "script", "private", "using"]
        .iter()
        .any(|scope| drive.eq_ignore_ascii_case(scope))
}
