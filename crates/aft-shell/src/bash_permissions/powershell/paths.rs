use std::path::{Path, PathBuf};

use super::{effects, policy::is_static_word, Command};
use crate::bash_permissions::path_resolution;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    One,
    Transfer,
    Rename,
    New,
    Tee,
    Location,
    PopLocation,
}

fn shape(head: &str) -> Option<Shape> {
    Some(match head.to_ascii_lowercase().as_str() {
        "set-content" | "add-content" | "clear-content" | "remove-item" | "set-item"
        | "out-file" | "export-csv" | "export-clixml" => Shape::One,
        "move-item" | "copy-item" => Shape::Transfer,
        "rename-item" => Shape::Rename,
        "new-item" | "mkdir" => Shape::New,
        "tee-object" => Shape::Tee,
        "set-location" | "push-location" => Shape::Location,
        "pop-location" => Shape::PopLocation,
        _ => return None,
    })
}

pub(super) fn has_command_model(head: &str) -> bool {
    shape(head).is_some()
}

pub(super) fn changes_directory(head: &str) -> bool {
    matches!(shape(head), Some(Shape::Location | Shape::PopLocation))
        || head.eq_ignore_ascii_case("cd..")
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
    if shape == Shape::PopLocation {
        return None;
    }
    let args = operands(command, shape)?;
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

fn operands(command: &Command, shape: Shape) -> Option<Operands<'_>> {
    let mut args = Operands::default();
    let mut pending = None;
    let mut positional = Vec::new();
    let mut words = command.raw_words[1..].iter().zip(&command.words[1..]);
    while let Some((raw, word)) = words.next() {
        // A comma can make an array; splatting can supply both a path and
        // a different parameter set than the words suggest.
        if raw.contains(',') || raw.starts_with('@') {
            return None;
        }
        let mut operand = Operand {
            raw,
            word,
            literal: false,
        };
        if let Some(name) = raw.strip_prefix('-').filter(|name| !name.is_empty()) {
            if pending.is_some() {
                return None;
            }
            let flag = name.split(':').next()?.to_ascii_lowercase();
            match flag.as_str() {
                "whatif"
                | "confirm"
                | "force"
                | "recurse"
                | "passthru"
                | "append"
                | "noclobber"
                | "nonewline"
                | "notypeinformation"
                | "includetypeinformation"
                | "verbose"
                | "debug"
                    if !name.contains(':') =>
                {
                    continue
                }
                "path" | "literalpath" | "lp" | "pspath"
                    if !matches!(shape, Shape::Tee | Shape::PopLocation) => {}
                "filepath" if matches!(shape, Shape::One | Shape::Tee) => {}
                "destination" if shape == Shape::Transfer => {}
                "newname" if shape == Shape::Rename => {}
                "name" if shape == Shape::New => {}
                "variable" if shape == Shape::Tee => {}
                "value" | "itemtype" | "type" | "encoding" | "inputobject" | "delimiter"
                | "depth" | "width" | "erroraction" => {}
                _ => return None,
            }
            if let Some((_, value)) = raw.split_once(':').filter(|(_, value)| !value.is_empty()) {
                operand.raw = value;
                operand.word = word.split_once(':')?.1;
            } else {
                pending = Some(flag);
                continue;
            }
            bind_operand(&mut args, &flag, operand)?;
        } else if let Some(flag) = pending.take() {
            bind_operand(&mut args, &flag, operand)?;
        } else {
            positional.push(operand);
        }
    }
    if pending.is_some() {
        return None;
    }
    let mut positional = positional.into_iter();
    if args.path.is_none() && !args.variable {
        args.path = positional.next();
    }
    if args.destination.is_none() && matches!(shape, Shape::Transfer | Shape::Rename) {
        args.destination = positional.next();
    }
    // Non-content shapes have no remaining file-like positional parameter
    // that can silently be ignored by the target check.
    if matches!(
        shape,
        Shape::Transfer
            | Shape::Rename
            | Shape::New
            | Shape::Location
            | Shape::PopLocation
            | Shape::Tee
    ) && positional.next().is_some()
    {
        return None;
    }
    if args.variable && args.path.is_some() {
        return None;
    }
    Some(args)
}

fn bind_operand<'a>(args: &mut Operands<'a>, flag: &str, mut operand: Operand<'a>) -> Option<()> {
    let slot = match flag {
        "path" | "filepath" => &mut args.path,
        "literalpath" | "lp" | "pspath" => {
            operand.literal = true;
            &mut args.path
        }
        "destination" | "newname" | "name" => &mut args.destination,
        "variable" => {
            if !is_static_word(operand.raw)
                || operand.word.contains(':')
                || effects::is_binding_preference(operand.word)
            {
                return None;
            }
            args.variable = true;
            return Some(());
        }
        // A newly created link could change the meaning of a later literal
        // path, while the scanner only sees the filesystem before execution.
        "itemtype" | "type"
            if !operand.word.eq_ignore_ascii_case("file")
                && !operand.word.eq_ignore_ascii_case("directory") =>
        {
            return None
        }
        _ => return Some(()),
    };
    if slot.replace(operand).is_some() {
        return None;
    }
    Some(())
}

fn resolve(raw: &str, word: &str, literal: bool, cwd: Option<&Path>) -> Option<PathBuf> {
    let drive_absolute = word.as_bytes().get(..3).is_some_and(|p| {
        p[0].is_ascii_alphabetic() && p[1] == b':' && matches!(p[2], b'/' | b'\\')
    });
    if !is_static_word(raw)
        || word.is_empty()
        || word.starts_with(['~', '@'])
        || word.contains(['\0', '|', '<', '>', '"', '*', '?'])
        || (!literal && word.contains(['[', ']']))
        || word[if drive_absolute { 2 } else { 0 }..].contains(':')
        || word
            .split(['/', '\\'])
            .any(|segment| segment != "." && segment != ".." && segment.ends_with(['.', ' ']))
    {
        return None;
    }
    let path = Path::new(word);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd?.join(path)
    };
    path_resolution::resolve(&absolute, false)
}
