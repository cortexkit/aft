use std::path::{Path, PathBuf};

use super::{
    cmdlets::{self, Binding, Kind},
    effects,
    policy::is_static_word,
    Command,
};
use crate::bash_permissions::{path_resolution, scan::FILE_COMMANDS, scan_report};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    One,
    Transfer,
    Rename,
    New,
    Tee,
    Location,
}

fn shape(head: &str) -> Option<Shape> {
    Some(match head.to_ascii_lowercase().as_str() {
        "set-content" | "add-content" | "clear-content" | "remove-item" | "out-file" => Shape::One,
        "move-item" | "copy-item" => Shape::Transfer,
        "rename-item" => Shape::Rename,
        "new-item" | "mkdir" => Shape::New,
        "tee-object" => Shape::Tee,
        "set-location" | "push-location" => Shape::Location,
        _ => return None,
    })
}

pub(super) fn changes_directory(head: &str) -> bool {
    matches!(shape(head), Some(Shape::Location))
        || head.eq_ignore_ascii_case("pop-location")
        || location_function(head)
}

pub(super) fn can_relocate_links(head: &str) -> bool {
    matches!(shape(head), Some(Shape::Transfer | Shape::Rename))
}

/// The built-in functions that change location and take no arguments:
/// `cd..`, `cd\`, `cd~` and the drive functions such as `D:`.
pub(super) fn location_function(head: &str) -> bool {
    head.eq_ignore_ascii_case("cd..")
        || head.eq_ignore_ascii_case("cd~")
        || head.eq_ignore_ascii_case("cd\\")
        || matches!(head.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
}

pub(super) fn targets(
    command: &Command,
    head: &str,
    cwd: Option<&Path>,
    redirect_cwd: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    let mut targets = Vec::new();
    for redirect in &command.redirects {
        if !redirect.raw.eq_ignore_ascii_case("$null") {
            targets.push(resolve(&redirect.raw, &redirect.word, false, redirect_cwd)?);
        }
    }
    let Some(shape) = shape(head) else {
        return Some(targets);
    };
    // Every parameter set PowerShell could choose must name modeled targets.
    for binding in cmdlets::bind(cmdlets::find(head)?, command)? {
        for target in binding_targets(&binding, shape, cwd)? {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    Some(targets)
}

pub(super) fn native_targets(command: &Command, program: &str, cwd: Option<&Path>) -> Vec<PathBuf> {
    if !FILE_COMMANDS.contains(&program) {
        return Vec::new();
    }
    command.raw_words[1..]
        .iter()
        .zip(&command.words[1..])
        .filter(|(_, word)| {
            !(word.starts_with('-') || (program == "chmod" && word.starts_with('+')))
        })
        .filter_map(|(raw, word)| resolve(raw, word, true, cwd))
        .collect()
}

/// Report concrete reads without changing the command ask for reads whose
/// targets cannot be determined, just as Bash does for `cat`.
pub(super) fn read_targets(bindings: &[Binding<'_>], cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    for binding in bindings {
        // Resolve-Path uses this parameter as its location while resolving
        // its other paths, even when it returns absolute paths.
        let base = binding
            .args
            .iter()
            .find(|(param, _)| param.name == "RelativeBasePath")
            .and_then(|(_, arg)| arg.as_ref());
        let resolved_base = base.and_then(|arg| {
            let (raw, word) = arg.single()?;
            resolve(raw, word, true, cwd)
        });
        let path_cwd = if base.is_some() {
            resolved_base.as_deref()
        } else {
            cwd
        };
        for (param, arg) in &binding.args {
            if param.kind != Kind::ReadPath || param.name == "RelativeBasePath" {
                continue;
            }
            let Some(arg) = arg else { continue };
            for (&raw, &word) in arg.raw.iter().zip(&arg.words) {
                let literal = param.name == "LiteralPath";
                if raw == word && !raw.contains(['\'', '"', '`', '(', ')', '{', '}']) {
                    // The lexer keeps unquoted commas in the word, but the
                    // cmdlet receives a separate path for each array element.
                    targets.extend(
                        raw.split(',')
                            .filter_map(|part| resolve(part, part, literal, path_cwd)),
                    );
                } else {
                    targets.extend(resolve(raw, word, literal, path_cwd));
                }
            }
        }
        targets.extend(resolved_base);
    }
    targets
}

fn binding_targets(
    binding: &Binding<'_>,
    shape: Shape,
    cwd: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    let mut targets = Vec::new();
    let args = operands(binding)?;
    let path = match args.path {
        Some(path) => path,
        // A named -Variable binding selects no file for Tee-Object.
        None if shape == Shape::Tee && args.variable => return Some(targets),
        _ => return None,
    };
    if shape == Shape::Location && matches!(path.word, "+" | "-") {
        return None;
    }
    let resolved = resolve(path.raw, path.word, path.literal, cwd)?;
    let destination_cwd = match shape {
        Shape::Rename => Some(resolved.parent()?),
        Shape::New => Some(resolved.as_path()),
        _ => cwd,
    };
    if let Some(destination) = args.destination {
        if shape == Shape::Rename && destination.word.contains(['/', '\\']) {
            return None;
        }
        targets.push(resolve(
            destination.raw,
            destination.word,
            destination.literal,
            destination_cwd,
        )?);
    } else if matches!(shape, Shape::Transfer | Shape::Rename) {
        return None;
    }
    targets.push(resolved);
    Some(targets)
}

#[derive(Clone, Copy)]
struct Operand<'a> {
    raw: &'a str,
    word: &'a str,
    literal: bool,
}

#[derive(Default)]
struct Operands<'a> {
    path: Option<Operand<'a>>,
    destination: Option<Operand<'a>>,
    variable: bool,
}

/// Read the path-model operands from one parameter set's binding. The table
/// gives these parameters the `Path` or `Operand` kind, so the binder has
/// already required each to be one literal word.
fn operands<'a>(binding: &'a Binding<'_>) -> Option<Operands<'a>> {
    let mut args = Operands::default();
    for (param, arg) in &binding.args {
        let Some(arg) = arg else { continue };
        let param = param.name.to_ascii_lowercase();
        let slot = match param.as_str() {
            "path" | "filepath" | "literalpath" => &mut args.path,
            "destination" | "newname" | "name" => &mut args.destination,
            "variable" => {
                let (raw, word) = arg.single()?;
                if !is_static_word(raw)
                    || word.contains(':')
                    || effects::is_binding_preference(word)
                {
                    return None;
                }
                args.variable = true;
                continue;
            }
            // A newly created link could change the meaning of a later literal
            // path, while the scanner only sees the filesystem before execution.
            "itemtype" => {
                let (_, word) = arg.single()?;
                if !word.eq_ignore_ascii_case("file") && !word.eq_ignore_ascii_case("directory") {
                    return None;
                }
                continue;
            }
            _ => continue,
        };
        let (raw, word) = arg.single()?;
        let operand = Operand {
            raw,
            word,
            literal: param == "literalpath",
        };
        if slot.replace(operand).is_some() {
            return None;
        }
    }
    if args.variable && args.path.is_some() {
        return None;
    }
    Some(args)
}

pub(super) fn resolve(raw: &str, word: &str, literal: bool, cwd: Option<&Path>) -> Option<PathBuf> {
    let resolved = if is_static_word(raw) {
        resolve_literal(word, literal, cwd)
    } else {
        None
    };
    if resolved.is_none() {
        scan_report::note(scan_report::Reason::Dynamic, Some(raw));
    }
    resolved
}

pub(super) fn resolve_literal(word: &str, literal: bool, cwd: Option<&Path>) -> Option<PathBuf> {
    if !literal_operand(word, literal) {
        return None;
    }
    let path = Path::new(word);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd?.join(path)
    };
    path_resolution::resolve(&absolute, false)
        .inspect(|resolved| scan_report::leads_to(&absolute, resolved))
}

pub(super) fn literal_operand(word: &str, literal: bool) -> bool {
    let drive_absolute = word.as_bytes().get(..3).is_some_and(|p| {
        p[0].is_ascii_alphabetic() && p[1] == b':' && matches!(p[2], b'/' | b'\\')
    });
    !(word.is_empty()
        || word.starts_with(['~', '@'])
        || word.contains(['\0', '|', '<', '>', '"', '*', '?'])
        || (!literal && word.contains(['[', ']']))
        || word[if drive_absolute { 2 } else { 0 }..].contains(':')
        || word
            .split(['/', '\\'])
            .any(|segment| segment != "." && segment != ".." && segment.ends_with(['.', ' '])))
}
