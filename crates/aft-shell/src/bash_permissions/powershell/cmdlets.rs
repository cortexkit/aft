//! The cmdlets the PowerShell reader can read, and a model of how PowerShell
//! binds their arguments.
//!
//! A cmdlet is readable only when it is listed in `cmdlet_table` and every
//! argument binds to a parameter whose effect the reader models. Cmdlets can
//! themselves run commands, load code or write files, so any cmdlet that is
//! not listed, including any from an imported or autoloaded module, makes the
//! line unreadable.

use super::{cmdlet_table::CMDLETS, policy::is_static_word, Command, PipelineInput};

/// What the reader knows about one parameter's argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A switch: it takes no argument.
    Switch,
    /// Literal words only, because a computed value could be a script block
    /// that the cmdlet runs, or could select behaviour the reader can't see.
    Static,
    /// Any value: the cmdlet only reads, prints or compares it.
    Any,
    /// A literal script block only; the reader scans its body.
    Block,
    /// Literal property names or a literal script block.
    StaticOrBlock,
    /// A file system path reported to the path model.
    Path,
    /// A read path reported when it resolves without evaluating an argument.
    ReadPath,
    /// A literal operand the path model needs (destination, new name, item
    /// type, variable name).
    Operand,
    /// Credentials: rejected on the command line, but harmless when bound
    /// from pipeline input, because the file system provider refuses them.
    Ignored,
    /// Listed only so abbreviations resolve against the real parameter set.
    /// Using it makes the line unreadable.
    Unmodeled,
}

/// The parameter type, as far as positional binding depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ty {
    /// A switch parameter.
    Flag,
    /// `ScriptBlock` or `ScriptBlock[]`.
    Script,
    /// `Object`, `PSObject` or arrays of them: any argument binds unchanged.
    Object,
    /// Any other type.
    Text,
}

pub(super) const MANDATORY: u8 = 1;
pub(super) const BY_VALUE: u8 = 2;
pub(super) const BY_PROPERTY: u8 = 4;
pub(super) const REMAINING: u8 = 8;
/// A slot mask that covers every parameter set of the cmdlet.
pub(super) const ALL: u64 = u64::MAX;

/// A parameter's attributes in the parameter sets selected by the mask:
/// (set mask, position or -1, attribute flags).
type Slot = (u64, i8, u8);

#[derive(Debug)]
pub(super) struct Param {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub kind: Kind,
    pub ty: Ty,
    pub slots: &'static [Slot],
    /// Present only on Windows or in Windows PowerShell 5.1.
    #[cfg(test)]
    pub extra: bool,
}

pub(super) struct Cmdlet {
    pub name: &'static str,
    pub sets: &'static [&'static str],
    pub should_process: bool,
    pub params: &'static [Param],
}

pub(super) const fn p(
    name: &'static str,
    aliases: &'static [&'static str],
    kind: Kind,
    ty: Ty,
    slots: &'static [Slot],
) -> Param {
    Param {
        name,
        aliases,
        kind,
        ty,
        slots,
        #[cfg(test)]
        extra: false,
    }
}

pub(super) const fn x(
    name: &'static str,
    aliases: &'static [&'static str],
    kind: Kind,
    ty: Ty,
) -> Param {
    Param {
        name,
        aliases,
        kind,
        ty,
        slots: &[(ALL, -1, 0)],
        #[cfg(test)]
        extra: true,
    }
}

// Common parameters exist in every parameter set of every cmdlet. The
// variable parameters (-OutVariable and the like) assign variables in the
// caller's scope, which the reader does not model.
const COMMON: &[Param] = &[
    p("Verbose", &["vb"], Kind::Switch, Ty::Flag, &[(ALL, -1, 0)]),
    p("Debug", &["db"], Kind::Switch, Ty::Flag, &[(ALL, -1, 0)]),
    p(
        "ErrorAction",
        &["ea"],
        Kind::Static,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "WarningAction",
        &["wa"],
        Kind::Static,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "InformationAction",
        &["infa"],
        Kind::Static,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "ProgressAction",
        &["proga"],
        Kind::Static,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "ErrorVariable",
        &["ev"],
        Kind::Unmodeled,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "WarningVariable",
        &["wv"],
        Kind::Unmodeled,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "InformationVariable",
        &["iv"],
        Kind::Unmodeled,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "OutVariable",
        &["ov"],
        Kind::Unmodeled,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "OutBuffer",
        &["ob"],
        Kind::Static,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    p(
        "PipelineVariable",
        &["pv"],
        Kind::Unmodeled,
        Ty::Text,
        &[(ALL, -1, 0)],
    ),
    // Windows PowerShell 5.1 cmdlets that support transactions also take it.
    x("UseTransaction", &["usetx"], Kind::Unmodeled, Ty::Flag),
];

const SHOULD_PROCESS: &[Param] = &[
    p("WhatIf", &["wi"], Kind::Switch, Ty::Flag, &[(ALL, -1, 0)]),
    p("Confirm", &["cf"], Kind::Switch, Ty::Flag, &[(ALL, -1, 0)]),
];

/// The listed cmdlet with this name. Background jobs are listed for pwsh
/// only: Windows PowerShell 5.1 starts `Start-Job` in the user's Documents
/// folder, so relative paths in the block would resolve elsewhere, and its
/// `Start-ThreadJob` comes from a separately installed module.
pub(super) fn lookup(name: &str, legacy: bool) -> Option<&'static Cmdlet> {
    let cmdlet = find(name)?;
    let pwsh_only = ["Start-Job", "Start-ThreadJob"].contains(&cmdlet.name);
    (!legacy || !pwsh_only).then_some(cmdlet)
}

pub(super) fn find(name: &str) -> Option<&'static Cmdlet> {
    CMDLETS
        .iter()
        .find(|cmdlet| cmdlet.name.eq_ignore_ascii_case(name))
}

impl Cmdlet {
    pub(super) fn all_params(&self) -> impl Iterator<Item = &'static Param> + '_ {
        let should: &'static [Param] = if self.should_process {
            SHOULD_PROCESS
        } else {
            &[]
        };
        self.params.iter().chain(COMMON).chain(should)
    }

    fn set_mask(&self) -> u64 {
        if self.sets.len() >= 64 {
            ALL
        } else {
            (1 << self.sets.len()) - 1
        }
    }
}

impl Param {
    fn sets(&self) -> u64 {
        self.slots.iter().fold(0, |mask, slot| mask | slot.0)
    }

    fn slot(&self, set: usize) -> Option<(i8, u8)> {
        self.slots
            .iter()
            .find(|slot| slot.0 & (1 << set) != 0)
            .map(|slot| (slot.1, slot.2))
    }
}

/// One argument: a word, or words joined by trailing commas into an array.
#[derive(Clone, Debug)]
pub(super) struct Arg<'a> {
    pub raw: Vec<&'a str>,
    pub words: Vec<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Static,
    Block,
    Computed,
}

impl Arg<'_> {
    fn form(&self) -> Form {
        if let [raw] = self.raw.as_slice() {
            if raw.starts_with('{') && raw.ends_with('}') {
                return Form::Block;
            }
        }
        if self.raw.iter().all(|raw| is_static_word(raw)) {
            Form::Static
        } else {
            Form::Computed
        }
    }

    /// The single literal word of a path-model operand.
    pub(super) fn single(&self) -> Option<(&str, &str)> {
        match (self.raw.as_slice(), self.words.as_slice()) {
            ([raw], [word]) if !raw.contains(',') => Some((raw, word)),
            _ => None,
        }
    }
}

/// The arguments bound in one parameter set PowerShell may choose.
#[derive(Debug)]
pub(super) struct Binding<'a> {
    pub args: Vec<(&'static Param, Option<Arg<'a>>)>,
}

enum Token<'a> {
    Named(&'static Param, Option<Arg<'a>>),
    Positional(Arg<'a>),
}

/// Resolve `-name` the way PowerShell does: an exact name or alias wins,
/// otherwise the prefix must match exactly one parameter.
fn resolve(cmdlet: &Cmdlet, name: &str) -> Option<&'static Param> {
    let mut exact = cmdlet.all_params().filter(|param| {
        param.name.eq_ignore_ascii_case(name)
            || param
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
    });
    if let Some(param) = exact.next() {
        return exact.next().is_none().then_some(param);
    }
    let prefix = |candidate: &str| {
        candidate.len() >= name.len()
            && candidate.as_bytes()[..name.len()].eq_ignore_ascii_case(name.as_bytes())
    };
    let mut matches = cmdlet
        .all_params()
        .filter(|param| prefix(param.name) || param.aliases.iter().any(|alias| prefix(alias)));
    let param = matches.next()?;
    matches.next().is_none().then_some(param)
}

fn parameter_token(raw: &str) -> bool {
    let mut chars = raw.chars();
    chars.next() == Some('-')
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '?'))
}

/// Collect one argument starting at `index`, following trailing commas.
fn argument<'a>(command: &'a Command, mut index: usize) -> Option<(Arg<'a>, usize)> {
    let mut arg = Arg {
        raw: Vec::new(),
        words: Vec::new(),
    };
    loop {
        let raw = command.raw_words.get(index)?;
        arg.raw.push(raw);
        arg.words.push(&command.words[index]);
        index += 1;
        if !raw.ends_with(',') || index == command.raw_words.len() {
            return Some((arg, index));
        }
    }
}

fn tokens<'a>(cmdlet: &Cmdlet, command: &'a Command) -> Option<Vec<Token<'a>>> {
    let mut tokens = Vec::new();
    let mut index = 1;
    while let Some(raw) = command.raw_words.get(index) {
        // Splatting can supply any parameter; `--` changes how the remaining
        // words bind.
        let splat = raw.starts_with('@')
            && !matches!(raw.as_bytes().get(1), Some(b'(' | b'{' | b'\'' | b'"'));
        if splat || raw == "--" || raw.starts_with(',') {
            return None;
        }
        if !parameter_token(raw) {
            let (arg, next) = argument(command, index)?;
            tokens.push(Token::Positional(arg));
            index = next;
            continue;
        }
        let (name, value) = match raw[1..].split_once(':') {
            Some((name, value)) => (name, Some(value)),
            None => (&raw[1..], None),
        };
        let param = resolve(cmdlet, name)?;
        if param.ty == Ty::Flag {
            // A colon value can turn the switch off or bind a computed value.
            if value.is_some() {
                return None;
            }
            tokens.push(Token::Named(param, None));
            index += 1;
            continue;
        }
        let arg = match value.filter(|value| !value.is_empty()) {
            Some(value) => {
                let word = command.words[index].split_once(':')?.1;
                let (mut arg, next) = if value.ends_with(',') {
                    argument(command, index + 1)?
                } else {
                    (
                        Arg {
                            raw: Vec::new(),
                            words: Vec::new(),
                        },
                        index + 1,
                    )
                };
                arg.raw.insert(0, value);
                arg.words.insert(0, word);
                index = next;
                arg
            }
            None => {
                let next = command.raw_words.get(index + 1)?;
                if parameter_token(next) {
                    return None;
                }
                let (arg, next) = argument(command, index + 1)?;
                index = next;
                arg
            }
        };
        tokens.push(Token::Named(param, Some(arg)));
    }
    Some(tokens)
}

fn accepts(kind: Kind, form: Form) -> bool {
    match kind {
        Kind::Static => form == Form::Static,
        Kind::Any | Kind::ReadPath => true,
        Kind::Block => form == Form::Block,
        Kind::StaticOrBlock => form != Form::Computed,
        Kind::Path | Kind::Operand => form == Form::Static,
        Kind::Switch | Kind::Ignored | Kind::Unmodeled => false,
    }
}

/// Parameters the reader allows to receive pipeline input unseen.
fn pipeline_safe(kind: Kind) -> bool {
    !matches!(kind, Kind::Path | Kind::Operand | Kind::Unmodeled)
}

struct Candidate<'a> {
    binding: Binding<'a>,
    /// A literal block was bound to a parameter that needs a type conversion.
    coerced: bool,
    /// PowerShell can use this set, but an argument or a pipeline input
    /// reaches a parameter the reader does not model.
    unreadable: bool,
}

/// Bind the command's arguments in every parameter set PowerShell could
/// choose. Returns `None` when an argument or a pipeline input could reach
/// a parameter the reader does not model, or when no set fits.
pub(super) fn bind<'a>(cmdlet: &Cmdlet, command: &'a Command) -> Option<Vec<Binding<'a>>> {
    bind_with_pipeline(cmdlet, command, false)
}

/// A file operand supplied by the pipeline is not among the checked argv.
/// Reuse binding to distinguish an unbound path from an explicit operand.
pub(super) fn file_pipeline_arguments_readable(cmdlet: &Cmdlet, command: &Command) -> bool {
    command.pipeline == PipelineInput::None
        || !cmdlet.params.iter().any(|param| {
            matches!(param.kind, Kind::Path | Kind::ReadPath | Kind::Operand)
                && param
                    .slots
                    .iter()
                    .any(|(_, _, flags)| flags & (BY_VALUE | BY_PROPERTY) != 0)
        })
        || bind_with_pipeline(cmdlet, command, true).is_some()
}

fn bind_with_pipeline<'a>(
    cmdlet: &Cmdlet,
    command: &'a Command,
    check_piped_reads: bool,
) -> Option<Vec<Binding<'a>>> {
    let tokens = tokens(cmdlet, command)?;
    let mut valid = cmdlet.set_mask();
    let mut named: Vec<(&'static Param, Option<Arg<'a>>)> = Vec::new();
    let mut positional = Vec::new();
    for token in tokens {
        match token {
            Token::Named(param, arg) => {
                if named.iter().any(|(seen, _)| std::ptr::eq(*seen, param)) {
                    return None;
                }
                if !arg.as_ref().map_or(param.kind == Kind::Switch, |arg| {
                    accepts(param.kind, arg.form())
                }) {
                    return None;
                }
                valid &= param.sets();
                named.push((param, arg));
            }
            Token::Positional(arg) => positional.push(arg),
        }
    }
    let piped = command.pipeline;
    let mut candidates = Vec::new();
    for set in (0..cmdlet.sets.len().min(64)).filter(|set| valid & (1 << set) != 0) {
        if let Some(candidate) =
            bind_set(cmdlet, set, &named, &positional, piped, check_piped_reads)
        {
            candidates.push(candidate);
        }
    }
    // PowerShell first tries to bind positional arguments without converting
    // them, so a literal block goes to a script block parameter if one fits.
    if candidates.iter().any(|candidate| !candidate.coerced) {
        candidates.retain(|candidate| !candidate.coerced);
    }
    if candidates.is_empty() || candidates.iter().any(|candidate| candidate.unreadable) {
        return None;
    }
    Some(
        candidates
            .into_iter()
            .map(|candidate| candidate.binding)
            .collect(),
    )
}

/// Bind one parameter set. `None` means PowerShell cannot use this set.
fn bind_set<'a>(
    cmdlet: &Cmdlet,
    set: usize,
    named: &[(&'static Param, Option<Arg<'a>>)],
    positional: &[Arg<'a>],
    piped: PipelineInput,
    check_piped_reads: bool,
) -> Option<Candidate<'a>> {
    let bound = |param: &Param| named.iter().any(|(seen, _)| std::ptr::eq(*seen, param));
    let mut by_position: Vec<(i8, &'static Param)> = cmdlet
        .all_params()
        .filter_map(|param| Some((param.slot(set)?.0, param)))
        .filter(|(position, param)| *position >= 0 && !bound(param))
        .collect();
    by_position.sort_by_key(|(position, _)| *position);
    let remaining = cmdlet.all_params().find(|param| {
        !bound(param)
            && param
                .slot(set)
                .is_some_and(|(_, flags)| flags & REMAINING != 0)
    });

    let mut binding = Binding {
        args: named.to_vec(),
    };
    let mut assigned: Vec<&'static Param> = Vec::new();
    let mut coerced = false;
    let mut unreadable = false;
    for (index, arg) in positional.iter().enumerate() {
        let param = match by_position.get(index) {
            Some((_, param)) => *param,
            None => remaining?,
        };
        let form = arg.form();
        match (form, param.ty) {
            // A string never converts to a script block.
            (Form::Static, Ty::Script) => return None,
            (Form::Block, Ty::Text) => coerced = true,
            _ => {}
        }
        unreadable |= !accepts(param.kind, form);
        binding.args.push((param, Some(arg.clone())));
        assigned.push(param);
    }
    let set_bound =
        |param: &Param| bound(param) || assigned.iter().any(|p| std::ptr::eq(*p, param));
    let receives = |flags: u8| match piped {
        PipelineInput::None => false,
        PipelineInput::Strings => flags & BY_VALUE != 0,
        PipelineInput::Any => flags & (BY_VALUE | BY_PROPERTY) != 0,
    };
    for param in cmdlet.all_params() {
        let Some((_, flags)) = param.slot(set) else {
            continue;
        };
        if set_bound(param) {
            // A computed argument for a parameter that takes pipeline input
            // by property name may be a script block that PowerShell runs for
            // each input object.
            if piped != PipelineInput::None && flags & BY_PROPERTY != 0 {
                unreadable |= binding
                    .args
                    .iter()
                    .filter(|(bound, _)| std::ptr::eq(*bound, param))
                    .any(|(_, arg)| arg.as_ref().is_some_and(|arg| arg.form() == Form::Computed));
            }
            continue;
        }
        if flags & MANDATORY != 0 && !receives(flags) {
            // Without pipeline input a missing mandatory parameter makes
            // PowerShell reject this set (the bash tool is non-interactive).
            return None;
        }
        unreadable |= receives(flags)
            && (!pipeline_safe(param.kind) || (check_piped_reads && param.kind == Kind::ReadPath));
    }
    Some(Candidate {
        binding,
        coerced,
        unreadable,
    })
}
