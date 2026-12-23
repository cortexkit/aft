//! Paths that can still be checked when the shell parse has trustworthy word
//! boundaries but the readability check could not model the whole line.

use super::super::{
    created_links, descriptor_aliases, folder_options, function_scope, heredoc, heredoc_args,
    indirect::{self, ShellSyntax},
    readability, redirect_args,
};
use super::operands::PathWord;
use super::{
    basename, collect_redirect_targets_with, external_target, file_operands, literal_path_target,
    node_text, permission_tree, program_name, redirect_operation, same_external_target,
    ExecutableNames, Part, PathArgTarget, ProcessPath, ReadExemption, RedirectTarget, CWD_COMMANDS,
    FILE_COMMANDS, LINK_MAKERS,
};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::path::Path;
use tree_sitter::Node;

pub(super) struct Recovery<'a> {
    pub(super) project_root: &'a Path,
    pub(super) read_exemption: Option<ReadExemption<'a>>,
    pub(super) names: ExecutableNames,
}

impl Recovery<'_> {
    /// The targets, and whether every command was read. Without that, a
    /// target can be missing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn known_targets<'tree>(
        &self,
        root: Node<'tree>,
        source: &str,
        commands: &[Node<'tree>],
        heredoc_args: &heredoc_args::HeredocArgs<'tree>,
        syntax: ShellSyntax,
        input_tail: bool,
        depth: usize,
        trust_directory_vars: bool,
    ) -> (Vec<AccessGrant>, bool) {
        let nodes = heredoc::preorder(root);
        if nodes
            .iter()
            .filter(|node| node.kind() == "variable_assignment")
            .filter_map(|node| node.child_by_field_name("name"))
            .any(|name| node_text(source, name) == "POSIXLY_CORRECT")
        {
            return (Vec::new(), false);
        }
        let trust_directory_vars =
            trust_directory_vars && directory_vars_unchanged(nodes.iter().copied(), source);
        // A translation can change the argv of its command or where its
        // redirect points, not the words in an independent statement.
        let locale_quotes: Vec<_> = nodes
            .iter()
            .filter(|&&node| readability::locale_quote(node, source))
            .map(Node::start_byte)
            .collect();
        let has_locale_quote = |node: Node<'_>| {
            locale_quotes
                .get(locale_quotes.partition_point(|&start| start < node.start_byte()))
                .is_some_and(|&start| start < node.end_byte())
        };
        let mut complete = true;
        let mut targets: Vec<AccessGrant> = Vec::new();
        let mut report = |target, operation, exemption| {
            let grant = match target {
                PathArgTarget::Path(path) => {
                    external_target(self.project_root, &path, operation, exemption)
                }
                // A literal word names one place.
                PathArgTarget::Paths(_, process) => process
                    .into_iter()
                    .next()
                    .map(|place| place.grant(operation, GrantKind::File)),
                _ => None,
            };
            let Some(grant) = grant else {
                return;
            };
            if let Some(prior) = targets
                .iter_mut()
                .find(|old| same_external_target(old, &grant))
            {
                if operation == AccessOperation::Write {
                    *prior = grant;
                }
            } else {
                targets.push(grant);
            }
        };

        let _aliases = descriptor_aliases::enter(root, source, true);
        let definitions = function_scope::definitions(root, source);
        for &command in commands {
            // A redirect and the words after it can look like separate arguments
            // in the tree even when Bash would read them as one word.
            let Some(mut args) = redirect_args::arguments(command, source) else {
                return (Vec::new(), false);
            };
            let Some(head_node) = command.child_by_field_name("name") else {
                continue;
            };
            if has_locale_quote(head_node) {
                // A translated command name could name a shell builtin that
                // changes how the rest of the line is parsed.
                return (Vec::new(), false);
            }
            let Some(head) = decode_literal_word(node_text(source, head_node)) else {
                continue;
            };
            args.extend(heredoc_args.get(&command).into_iter().flatten().copied());
            let translated =
                has_locale_quote(command) || args.iter().copied().any(has_locale_quote);
            let words: Vec<_> = args.iter().map(|&node| node_text(source, node)).collect();
            if aliases_may_expand(syntax, &head, &words, translated) {
                return (Vec::new(), false);
            }
            if translated {
                complete = false;
                continue;
            }
            let in_function = std::iter::successors(command.parent(), Node::parent)
                .any(|parent| parent.kind() == "function_definition");
            // A function body can run after definitions written later in the
            // line. Outside a function, a later definition cannot shadow a call.
            let functions: std::collections::HashSet<_> = definitions
                .iter()
                .filter(|(_, position)| in_function || *position < command.start_byte())
                .map(|(name, _)| *name)
                .collect();
            if functions.contains(head.as_str())
                || (self.names.fold_case && !basename(&head).is_ascii())
            {
                continue;
            }
            let program = program_name(basename(&head), self.names);
            let parts = || {
                std::iter::once(program.as_ref())
                    .chain(words.iter().copied())
                    .map(|text| Part {
                        text: text.to_owned(),
                    })
                    .collect::<Vec<_>>()
            };
            if head == "cd" {
                if let Some(path) = literal_cd_directory(&words) {
                    report(
                        PathWord::Folder(path).target(None),
                        AccessOperation::Read,
                        None,
                    );
                }
            } else if head == "pushd" && syntax == ShellSyntax::Bash {
                let path = match words.as_slice() {
                    [path] => Some(path),
                    [stop, path] if decode_literal_word(stop).as_deref() == Some("--") => {
                        Some(path)
                    }
                    _ => None,
                };
                if let Some(path) = path.and_then(|path| decode_literal_word(path)) {
                    report(
                        PathWord::Folder(path).target(None),
                        AccessOperation::Read,
                        None,
                    );
                }
            } else if FILE_COMMANDS.contains(&program.as_ref()) && program != "cd" {
                let exemption = (program == "cat").then_some(self.read_exemption).flatten();
                // Without the line's order, no name counts as settled on disk, so
                // a recursive copy keeps its whole destination subtree.
                for (word, operation, _) in
                    file_operands(&program, &parts(), &words, None, &|_| false)
                {
                    report(word.literal_absolute_target(), operation, exemption);
                }
            }
            if LINK_MAKERS.contains(&program.as_ref()) {
                if let Some((locations, sources)) =
                    created_links::link_paths(&program, &words, None)
                {
                    for location in locations {
                        report(PathArgTarget::Path(location), AccessOperation::Write, None);
                    }
                    for path in sources {
                        report(
                            literal_path_target(&path, None),
                            AccessOperation::Write,
                            None,
                        );
                    }
                } else {
                    for path in created_links::link_paths_for_refusal(&program, &words) {
                        report(PathArgTarget::Path(path), AccessOperation::Write, None);
                    }
                }
            }
            for folder in
                folder_options::write_folders_for_refusal(&program, &words, trust_directory_vars)
            {
                use folder_options::FolderWord::*;
                let mut write = |target| report(target, AccessOperation::Write, None);
                match folder {
                    Raw(raw) => write(literal_word_target(&raw)),
                    Chain(words) => {
                        for word in words {
                            write(literal_word_target(&word));
                        }
                    }
                    Parent(ref raw) if decode_literal_word(raw).is_some() => {
                        write(folder_options::target(&folder, None));
                    }
                    _ => {}
                }
            }
            if let Some(readable) = readability::check_command_for_path_recovery(
                command,
                source,
                input_tail,
                syntax,
                self.names,
                functions,
                in_function,
            ) {
                for file in readable.code_files(command) {
                    if let Some(path) = file.location(None, Some(self.project_root)) {
                        report(PathArgTarget::Path(path), AccessOperation::Read, None);
                        continue;
                    }
                    let (path, cwd) = file.written(None);
                    let place = literal_path_target(path, cwd);
                    if matches!(place, PathArgTarget::Paths(..)) {
                        report(place, AccessOperation::Read, None);
                    }
                }
                for (path, _) in readable.write_dirs() {
                    report(
                        literal_path_target(path, None),
                        AccessOperation::Write,
                        None,
                    );
                }
                for script in readable
                    .delegated(command)
                    .iter()
                    .filter(|script| !script.remote)
                {
                    if let Some(indirect::Folder::Literal(folder)) = &script.folder {
                        report(
                            literal_path_target(folder, None),
                            AccessOperation::Read,
                            None,
                        );
                    }
                    let trust_directory_vars =
                        trust_directory_vars && !script.changes_directory_vars;
                    let (known, script_complete) =
                        self.delegated_targets(script, syntax, depth + 1, trust_directory_vars);
                    complete &= script_complete;
                    for target in known {
                        let place = match ProcessPath::granted(&target) {
                            Some(place) => PathArgTarget::process(place),
                            None => PathArgTarget::Path(target.path),
                        };
                        report(place, target.operation, None);
                    }
                }
            }
        }

        for node in nodes
            .into_iter()
            .filter(|&node| node.kind() == "file_redirect" && !has_locale_quote(node))
        {
            collect_redirect_targets_with(source, node, &literal_word_target, &mut |target| {
                let (place, input_only, descriptor) = match target {
                    RedirectTarget::Path {
                        path,
                        input_only,
                        descriptor,
                    } => (PathArgTarget::Path(path), input_only, descriptor),
                    RedirectTarget::Process {
                        path,
                        input_only,
                        descriptor,
                    } => (PathArgTarget::process(path), input_only, descriptor),
                    _ => return,
                };
                let reads_only = input_only && !descriptor_aliases::reopens(descriptor);
                report(place, redirect_operation(reads_only), self.read_exemption);
            });
        }
        (targets, complete)
    }

    fn delegated_targets(
        &self,
        script: &indirect::Script,
        syntax: ShellSyntax,
        depth: usize,
        trust_directory_vars: bool,
    ) -> (Vec<AccessGrant>, bool) {
        if depth > indirect::MAX_DEPTH {
            return (Vec::new(), false);
        }
        let Some((tree, repaired)) = permission_tree(&script.code) else {
            return (Vec::new(), false);
        };
        let source = repaired.as_deref().unwrap_or(&script.code);
        let root = tree.root_node();
        let syntax = script.syntax.unwrap_or(syntax);
        if !readability::trusted_boundaries(root, source, syntax) {
            return (Vec::new(), false);
        }
        let Some((commands, heredoc_args)) = heredoc_args::permission_commands(root) else {
            return (Vec::new(), false);
        };
        self.known_targets(
            root,
            source,
            &commands,
            &heredoc_args,
            syntax,
            script.input_tail,
            depth,
            trust_directory_vars,
        )
    }
}

/// Use the whole tree: a loop or function can run a change written later
/// before a command that relies on the starting HOME and PWD.
pub(super) fn directory_vars_unchanged<'tree>(
    nodes: impl IntoIterator<Item = Node<'tree>>,
    source: &str,
) -> bool {
    !nodes.into_iter().any(|node| match node.kind() {
        "variable_assignment" | "for_statement" => node
            .child_by_field_name(if node.kind() == "for_statement" {
                "variable"
            } else {
                "name"
            })
            .is_some_and(|name| directory_var(node_text(source, name))),
        "declaration_command" | "unset_command" => {
            let mut cursor = node.walk();
            changes_directory_vars(source, node.named_children(&mut cursor))
        }
        "command" => command_changes_directory_vars(node, source),
        _ => false,
    })
}

fn command_changes_directory_vars(node: Node<'_>, source: &str) -> bool {
    let Some(mut name) = node
        .child_by_field_name("name")
        .and_then(|name| decode_literal_word(node_text(source, name)))
    else {
        return false;
    };
    if CWD_COMMANDS.contains(&name.as_str()) {
        return true;
    }
    if !(matches!(name.as_str(), "builtin" | "command") || declares_variables(&name)) {
        return false;
    }
    let Some(args) = redirect_args::arguments(node, source) else {
        return true;
    };
    let mut args = args.into_iter();
    while matches!(name.as_str(), "builtin" | "command") {
        let Some(next) = args.next() else {
            return false;
        };
        let Some(next) = decode_literal_word(node_text(source, next)) else {
            return true;
        };
        if next != "--" && !(name == "command" && next == "-p") {
            name = next;
        }
    }
    CWD_COMMANDS.contains(&name.as_str())
        || declares_variables(&name) && changes_directory_vars(source, args)
}

fn declares_variables(name: &str) -> bool {
    matches!(
        name,
        "export" | "declare" | "typeset" | "local" | "readonly" | "unset"
    )
}

fn changes_directory_vars<'tree>(source: &str, args: impl Iterator<Item = Node<'tree>>) -> bool {
    args.filter(|arg| arg.kind() != "variable_assignment")
        .any(|arg| {
            decode_literal_word(node_text(source, arg)).is_none_or(|value| {
                let name = value
                    .split_once('=')
                    .map_or(value.as_str(), |(name, _)| name);
                directory_var(name.strip_suffix('+').unwrap_or(name))
            })
        })
}

fn directory_var(name: &str) -> bool {
    matches!(name, "HOME" | "PWD")
}

fn aliases_may_expand(
    syntax: ShellSyntax,
    head: &str,
    mut words: &[&str],
    translated: bool,
) -> bool {
    let mut resolved = None;
    while matches!(resolved.as_deref().unwrap_or(head), "builtin" | "command") {
        if translated {
            return true;
        }
        let Some((word, rest)) = words.split_first() else {
            return false;
        };
        let Some(word) = decode_literal_word(word) else {
            return false;
        };
        words = rest;
        if word != "--" {
            resolved = Some(word);
        }
    }
    let builtin = resolved.as_deref().unwrap_or(head);
    // POSIX shells already expand aliases. A POSIX payload with no alias
    // definitions or hidden code can still name ordinary literal targets.
    if syntax == ShellSyntax::Posix && matches!(builtin, "alias" | "eval" | "." | "source") {
        return true;
    }
    if !matches!(builtin, "shopt" | "set" | "eval") {
        return false;
    }
    if translated {
        return true;
    }
    if builtin == "eval" {
        // A literal eval payload can explicitly turn on aliases or POSIX
        // mode. Don't treat an unrelated eval as an alias-mode instruction.
        return words
            .iter()
            .filter_map(|word| decode_literal_word(word))
            .any(|code| {
                code.contains("expand_aliases")
                    || code.contains("posix")
                    || code.contains("POSIXLY_CORRECT")
            });
    }
    let args = words.iter().map(|word| decode_literal_word(word));
    if builtin == "set" {
        let mut args = args;
        while let Some(option) = args.next() {
            match option.as_deref() {
                None => return true,
                Some("-" | "--") => break,
                Some(option) if !option.starts_with(['-', '+']) => break,
                Some(option) if option.ends_with('o') => {
                    if let Some(name) = args.next() {
                        if option.starts_with('-')
                            && name.as_deref().is_none_or(|name| name == "posix")
                        {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        return false;
    }
    let Some(args) = args.collect::<Option<Vec<_>>>() else {
        return true;
    };
    let mut args = args.iter().map(String::as_str).peekable();
    // Queries and disables cannot switch on alias expansion or POSIX mode.
    let mut enables = false;
    let mut set_mode = false;
    while let Some(arg) = args.next_if(|arg| arg.starts_with('-') && *arg != "-") {
        if arg == "--" {
            break;
        }
        enables |= arg.contains('s');
        set_mode |= arg.contains('o');
    }
    enables && args.any(|arg| arg == if set_mode { "posix" } else { "expand_aliases" })
}

/// Once `cd` has a directory operand, later words cannot change which word
/// names the directory. An expansion before it may still be an option or path.
fn literal_cd_directory(words: &[&str]) -> Option<String> {
    let mut options = true;
    for &raw in words {
        let word = decode_literal_word(raw)?;
        if options && word == "--" {
            options = false;
        } else if !options || !word.starts_with('-') || word.len() == 1 {
            return Some(word);
        }
    }
    None
}

pub(super) fn literal_word_target(raw: &str) -> PathArgTarget {
    decode_literal_word(raw).map_or(PathArgTarget::None, |text| literal_path_target(&text, None))
}
