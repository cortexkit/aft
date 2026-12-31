use super::AppContext;

const FOLDER: &str = "This project brings its own output filters, but AFT doesn't use the folder .cortexkit/aft/filters any more. Put them under \"bash.filters\" in .cortexkit/aft.jsonc; they count as soon as the person approves the project's settings.";

fn unused(protected: Option<bool>, env: bool, filters: bool) -> Option<String> {
    let reason = match protected {
        Some(true) => return None,
        Some(false) => "Settings protection is off on this computer",
        None => "AFT can't confirm that Settings protection is on",
    };
    let (keys, verb, pronoun, count) = match (env, filters) {
        (true, true) => (
            "\"bash.env\" and \"bash.filters\"",
            "aren't",
            "they",
            "count",
        ),
        (true, false) => ("\"bash.env\"", "isn't", "it", "counts"),
        (false, true) => ("\"bash.filters\"", "isn't", "it", "counts"),
        (false, false) => return None,
    };
    Some(format!("This project's {keys} {verb} used, because {reason}. With it on, {pronoun} {count} as soon as the person approves the project's settings (ck config protect on)."))
}

pub(super) fn for_command(
    ctx: &AppContext,
    session: &str,
    env_allowed: bool,
    registry: &crate::compress::toml_filter::FilterRegistry,
) -> Vec<String> {
    let config = ctx.config();
    let claim = |notice: &str| {
        ctx.bash_background()
            .claim_bash_settings_notice(session, notice)
    };
    let mut lines = Vec::new();
    if registry.project_folder_ignored() && claim("folder") {
        lines.push(FOLDER.into());
    }
    if let Some(notice) = unused(
        ctx.project_settings_protected(),
        !env_allowed && !config.bash.project_env.is_empty(),
        !registry.project_settings_allowed() && !config.bash.project_filter_settings.is_empty(),
    ) {
        if claim("protection") {
            lines.push(notice);
        }
    }
    let warnings = registry.warnings().iter().filter(|warning| {
        warning.starts_with("User bash.filters entry")
            || warning.starts_with("Project bash.filters entry")
    });
    lines.extend(warnings.filter(|warning| claim(warning)).cloned());
    lines
}
