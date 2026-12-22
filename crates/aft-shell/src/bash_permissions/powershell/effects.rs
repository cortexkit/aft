use super::lex::{is_space, keyword_boundary, word_character, Source};

pub(super) fn using_namespace(input: &Source<'_>, mut at: usize) -> bool {
    while is_space(input.at(at)) {
        at += 1;
    }
    input.starts_ignore_ascii_case(at, "namespace")
        && keyword_boundary(input.at(at + "namespace".len()))
}

pub(super) fn type_operator(input: &Source<'_>, at: usize) -> bool {
    ["-as", "-is", "-isnot"].iter().any(|op| {
        input.starts_ignore_ascii_case(at, op) && !word_character(input.at(at + op.len()))
    })
}

pub(super) fn unreadable_write(words: &[String]) -> bool {
    has_write_effect(words, unreadable_variable_write)
}

pub(super) fn unreadable_location_write(words: &[String]) -> bool {
    has_write_effect(words, |raw| {
        if let Some((drive, name)) = variable_name(raw).and_then(|name| name.split_once(':')) {
            if drive.eq_ignore_ascii_case("env") {
                // Ordinary environment values are not location changes. These
                // names can alter command lookup or module loading, which can
                // run a different script or module in the current runspace.
                return ["PATH", "PATHEXT", "PSModulePath"]
                    .iter()
                    .any(|lookup| name.eq_ignore_ascii_case(lookup));
            }
        }
        unreadable_variable_write(raw)
    })
}

fn has_write_effect(words: &[String], variable_write: impl Fn(&str) -> bool) -> bool {
    words.iter().any(|raw| {
        // A property setter or index write can change objects that the reader
        // does not track, even when the target is stored in a local variable.
        raw.contains(['.', '[', ']'])
            || raw.contains("::")
            || raw.split('$').skip(1).any(&variable_write)
    })
}

fn variable_name(raw: &str) -> Option<&str> {
    let variable = if let Some(braced) = raw.strip_prefix('{') {
        let (name, _) = braced.split_once('}')?;
        (!name.contains('`')).then_some(name)?
    } else {
        let end = raw
            .find(|c| !word_character(c) && !matches!(c, ':' | '?'))
            .unwrap_or(raw.len());
        if raw[end..].starts_with('`') {
            return None;
        }
        &raw[..end]
    };
    Some(variable)
}

fn is_scope(scope: &str) -> bool {
    ["global", "local", "script", "private", "using"]
        .iter()
        .any(|candidate| scope.eq_ignore_ascii_case(candidate))
}

pub(super) fn unreadable_access(raw: &str) -> bool {
    let Some(variable) = variable_name(raw) else {
        return true;
    };
    let name = match variable.split_once(':') {
        Some((scope, name)) if is_scope(scope) || scope.eq_ignore_ascii_case("variable") => name,
        _ => variable,
    };
    [
        "ExecutionContext",
        "Host",
        "PSCmdlet",
        "MyInvocation",
        "PSSenderInfo",
    ]
    .iter()
    .any(|object| name.eq_ignore_ascii_case(object))
}

fn unreadable_variable_write(raw: &str) -> bool {
    let Some(variable) = variable_name(raw) else {
        // Escapes can hide the name or the colon separating it from its drive.
        return true;
    };
    let name = variable.split_once(':').map_or(variable, |(_, name)| name);
    if is_binding_preference(name.trim_end_matches('?')) {
        return true;
    }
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
    !is_scope(drive)
}

pub(super) fn is_binding_preference(name: &str) -> bool {
    [
        "PSDefaultParameterValues",
        "PSNativeCommandArgumentPassing",
        "PSModuleAutoloadingPreference",
    ]
    .iter()
    .any(|preference| name.eq_ignore_ascii_case(preference))
}
