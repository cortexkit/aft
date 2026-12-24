//! Paths that can still be checked when the shell parse has trustworthy word
//! boundaries but the readability check could not model the whole line.

use super::super::{
    created_links, descriptor_aliases, folder_options, function_scope, git_repository, heredoc,
    heredoc_args,
    indirect::{self, ShellSyntax},
    readability, redirect_args, scan_report,
};
use super::operands::PathWord;
use super::{
    basename, collect_redirect_targets_with, external_target, file_operands, known_start,
    literal_path_target, may_name_outside_path, node_text, path_arg_target, path_args,
    permission_tree, program_name, redirect_operation, same_external_target, Directories,
    ExecutableNames, Part, PathArgTarget, ProcessPath, ReadExemption, RedirectTarget, CWD_COMMANDS,
    FILE_COMMANDS, LINK_MAKERS,
};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::path::Path;
use tree_sitter::Node;

/// Whether the line leaves the variables that a path can start with as they
/// are. A folder change sets `PWD`, but not `HOME`.
#[derive(Clone, Copy)]
pub(in crate::bash_permissions) struct KnownVars {
    pub(super) home: bool,
    pub(super) home_and_pwd: bool,
}

impl KnownVars {
    pub(in crate::bash_permissions) const ALL: Self = Self {
        home: true,
        home_and_pwd: true,
    };
    const NONE: Self = Self {
        home: false,
        home_and_pwd: false,
    };

    /// Use the whole tree: a loop or function can run a change written later
    /// before a command that relies on the starting HOME and PWD.
    pub(super) fn after(self, nodes: &[Node<'_>], source: &str) -> Self {
        let unchanged =
            |names: &[&str]| !nodes.iter().any(|&node| changes_vars(node, source, names));
        Self {
            home: self.home && unchanged(&["HOME"]),
            home_and_pwd: self.home_and_pwd && unchanged(&["HOME", "PWD"]),
        }
    }
}

pub(super) struct Recovery<'a> {
    pub(super) project_root: &'a Path,
    pub(super) read_exemption: Option<ReadExemption<'a>>,
    pub(super) names: ExecutableNames,
    /// The folder in which the line starts.
    pub(super) start: Option<&'a Path>,
}

/// Whether the entry for the folder in which the line starts names `path` too:
/// the folder itself and the files directly in it. A folder below it has its
/// own entry, because a rule can deny only that one.
fn named_by_start(path: &Path, start: &Path) -> bool {
    path == start || (path.parent() == Some(start) && !path.is_dir())
}

impl Recovery<'_> {
    /// The targets, and more folders for the host, or `None` when a folder of
    /// the line can be missing from both.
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
        known_vars: KnownVars,
    ) -> (Vec<AccessGrant>, Option<Directories>) {
        let nodes = heredoc::preorder(root);
        if nodes
            .iter()
            .filter(|node| node.kind() == "variable_assignment")
            .filter_map(|node| node.child_by_field_name("name"))
            .any(|name| node_text(source, name) == "POSIXLY_CORRECT")
        {
            return (Vec::new(), None);
        }
        let known_vars = known_vars.after(&nodes, source);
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
        // A path such as `../a` has a known place up to the first folder change.
        let moves = |node: &Node<'_>| {
            let name = node.child_by_field_name("name");
            name.is_some_and(|name| CWD_COMMANDS.contains(&node_text(source, name)))
        };
        let first_move = commands
            .iter()
            .filter(|&node| moves(node))
            .map(Node::start_byte)
            .min();
        let cwd_at = |node: Node<'_>| {
            (first_move.is_none_or(|at| node.start_byte() <= at))
                .then_some(self.start)
                .flatten()
        };
        let mut folders = Some(Directories::default());
        let mut targets: Vec<AccessGrant> = Vec::new();
        let mut report = |target, operation, exemption| {
            let grant = match target {
                PathArgTarget::Path(path) => {
                    scan_report::place(&path, operation, GrantKind::File);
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
                return (Vec::new(), None);
            };
            let Some(head_node) = command.child_by_field_name("name") else {
                continue;
            };
            if has_locale_quote(head_node) {
                // A translated command name could name a shell builtin that
                // changes how the rest of the line is parsed.
                return (Vec::new(), None);
            }
            args.extend(heredoc_args.get(&command).into_iter().flatten().copied());
            let words: Vec<_> = args.iter().map(|&node| node_text(source, node)).collect();
            let Some(head) = decode_literal_word(node_text(source, head_node)) else {
                if self.hides_file_command(&words) {
                    folders = None;
                }
                continue;
            };
            let translated =
                has_locale_quote(command) || args.iter().copied().any(has_locale_quote);
            if aliases_may_expand(syntax, &head, &words, translated) {
                return (Vec::new(), None);
            }
            if translated {
                folders = None;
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
                if self.hides_file_command(&words) {
                    folders = None;
                }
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
            if CWD_COMMANDS.contains(&head.as_str()) {
                let parts = parts();
                let operand = path_args(&parts).next();
                if let Some(word) = operand {
                    known_start::entered(word, cwd_at(command), known_vars, AccessOperation::Read);
                }
            }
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
                    word.report_start(cwd_at(command), known_vars, operation);
                    report(word.literal_absolute_target(), operation, exemption);
                }
            }
            // The permission request for a line that the scanner can't read names
            // no folder that `git` is sent to, so only a report shows them.
            if program == "git" && scan_report::active() {
                let spelled = |names: &[&str]| {
                    let named = |word: &&str| names.iter().any(|name| word.contains(name));
                    words.iter().any(named)
                };
                if (known_vars.home || !spelled(&["~", "$HOME", "${HOME"]))
                    && (known_vars.home_and_pwd || !spelled(&["$PWD", "${PWD"]))
                {
                    let mut process = Vec::new();
                    let write = AccessOperation::Write;
                    git_repository::targets(&words, cwd_at(command), &mut process, |path| {
                        scan_report::place(path, write, GrantKind::File);
                    });
                    for place in process {
                        scan_report::place(&place.path, write, GrantKind::Subtree);
                    }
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
                    // `ln /srv/a b`: the place of `b` is not known here, but `a` is.
                    for word in created_links::checked_ln_words(&words) {
                        let cwd = cwd_at(command);
                        known_start::report(&word, cwd, known_vars, AccessOperation::Write);
                        let PathArgTarget::Path(path) = literal_word_target(&word) else {
                            continue;
                        };
                        scan_report::place(&path, AccessOperation::Write, GrantKind::File);
                        let target =
                            external_target(self.project_root, &path, AccessOperation::Write, None);
                        if let (Some(folders), Some(target)) = (&mut folders, target) {
                            folders.add(&target);
                        }
                    }
                }
            }
            let mut follows = is_file_command(&program) || CWD_COMMANDS.contains(&program.as_ref());
            if follows {
                let exemption = (program == "cat").then_some(self.read_exemption).flatten();
                let named = if program == "ln" {
                    created_links::checked_ln_words(&words)
                } else {
                    words.iter().map(|&word| word.to_owned()).collect()
                };
                for word in &named {
                    self.name_expanded(word, cwd_at(command), known_vars, exemption, &mut folders);
                }
            }
            for folder in
                folder_options::write_folders_for_refusal(&program, &words, known_vars.home_and_pwd)
            {
                use folder_options::FolderWord::*;
                let named: &[String] = match &folder {
                    Raw(raw) | Parent(raw) => std::slice::from_ref(raw),
                    Chain(words) => words,
                    _ => &[],
                };
                for word in named {
                    self.name_expanded(word, cwd_at(command), known_vars, None, &mut folders);
                }
                folder_options::report_start(&folder, cwd_at(command), known_vars);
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
                follows |= !readable.delegated(command).is_empty();
                for (number, script) in readable.delegated(command).iter().enumerate() {
                    if script.remote {
                        continue;
                    }
                    if let Some(indirect::Folder::Literal(folder)) = &script.folder {
                        report(
                            literal_path_target(folder, None),
                            AccessOperation::Read,
                            None,
                        );
                    }
                    let known_vars = if script.changes_directory_vars {
                        KnownVars::NONE
                    } else {
                        known_vars
                    };
                    let (known, script_folders) = {
                        let start = cwd_at(command).filter(|_| script.same_directory);
                        let inner = Recovery { start, ..*self };
                        scan_report::started(command, number, script, || {
                            inner.delegated_targets(script, syntax, depth + 1, known_vars)
                        })
                    };
                    folders = Directories::both(folders, script_folders);
                    for target in known {
                        let place = match ProcessPath::granted(&target) {
                            Some(place) => PathArgTarget::process(place),
                            None => PathArgTarget::Path(target.path),
                        };
                        report(place, target.operation, None);
                    }
                }
            }
            if !follows && self.hides_file_command(&words) {
                folders = None;
            }
        }

        for node in nodes
            .into_iter()
            .filter(|&node| node.kind() == "file_redirect" && !has_locale_quote(node))
        {
            let mut cursor = node.walk();
            for word in node.named_children(&mut cursor) {
                let word = node_text(source, word);
                self.name_expanded(word, cwd_at(node), known_vars, None, &mut folders);
            }
            let literal = |raw: &str| match decode_literal_word(raw) {
                Some(text) => literal_path_target(&text, None),
                None => PathArgTarget::Dynamic,
            };
            collect_redirect_targets_with(source, node, &literal, &mut |target| {
                target.report_start(cwd_at(node), known_vars);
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
        (targets, folders)
    }

    /// Name the folder of a relative path, or of a word that the shell expands,
    /// with the rule of a readable line. The folder is not a target, because the refusal of
    /// outside paths checks only literal words of a line like this.
    fn name_expanded(
        &self,
        word: &str,
        cwd: Option<&Path>,
        known_vars: KnownVars,
        exemption: Option<ReadExemption<'_>>,
        folders: &mut Option<Directories>,
    ) {
        if let Some(literal) = decode_literal_word(word) {
            let (Some(cwd), Some(folders)) = (cwd, folders) else {
                return;
            };
            if let (false, PathArgTarget::Path(path)) = (
                literal.starts_with('/'),
                literal_path_target(&literal, Some(cwd)),
            ) {
                scan_report::unknown_use(&path);
                let target =
                    external_target(self.project_root, &path, AccessOperation::Read, exemption);
                if let Some(target) = target.filter(|_| !named_by_start(&path, cwd)) {
                    folders.add(&target);
                }
            }
            return;
        }
        let uses_home = word.starts_with('~') || word.contains("$HOME") || word.contains("${HOME");
        let uses_pwd = word.contains("$PWD") || word.contains("${PWD");
        // The rule reads `/srv/{a,b}` as one name.
        let plain = word.replace("${HOME}", "").replace("${PWD}", "");
        let known = (known_vars.home || !uses_home)
            && (known_vars.home_and_pwd || !uses_pwd)
            && !plain.contains('{');
        let paths = match path_arg_target(word, cwd) {
            PathArgTarget::Path(path) if known => vec![path],
            PathArgTarget::Paths(paths, process) if known && process.is_empty() => paths,
            _ => {
                if may_name_outside_path(&without_expansions(word), self.project_root) {
                    *folders = None;
                }
                return;
            }
        };
        let Some(folders) = folders else {
            return;
        };
        for path in paths {
            scan_report::unknown_use(&path);
            if cwd.is_some_and(|cwd| named_by_start(&path, cwd)) {
                continue;
            }
            if let Some(target) =
                external_target(self.project_root, &path, AccessOperation::Read, exemption)
            {
                folders.add(&target);
            }
        }
    }

    /// Whether a program that this scan does not follow, such as `strace`, can
    /// start a command that writes files and gets an outside path. The words
    /// of `find -exec cp {} /srv/a` are such a command too.
    fn hides_file_command(&self, words: &[&str]) -> bool {
        let names_outside = |words: &[&str]| {
            let words: Vec<_> = words.iter().map(|word| without_expansions(word)).collect();
            may_name_outside_path(&words.join(" "), self.project_root)
        };
        // The words after the first use of a name have the words after each later one.
        let mut seen = std::collections::HashSet::new();
        names_outside(words)
            && words.iter().enumerate().any(|(at, word)| {
                let Some(word) = decode_literal_word(word) else {
                    return false;
                };
                let rest = &words[at + 1..];
                let program = program_name(basename(&word), self.names);
                let writes = || {
                    is_file_command(&program)
                        || !folder_options::write_folders_for_refusal(&program, rest, false)
                            .is_empty()
                };
                !matches!(program.as_ref(), "cd" | "source" | ".")
                    && seen.insert(program.to_string())
                    && writes()
                    && names_outside(rest)
            })
    }

    fn delegated_targets(
        &self,
        script: &indirect::Script,
        syntax: ShellSyntax,
        depth: usize,
        known_vars: KnownVars,
    ) -> (Vec<AccessGrant>, Option<Directories>) {
        if depth > indirect::MAX_DEPTH {
            return (Vec::new(), None);
        }
        let Some((tree, repaired)) = permission_tree(&script.code) else {
            return (Vec::new(), None);
        };
        let source = repaired.as_deref().unwrap_or(&script.code);
        let root = tree.root_node();
        let syntax = script.syntax.unwrap_or(syntax);
        if !readability::trusted_boundaries(root, source, syntax) {
            return (Vec::new(), None);
        }
        let Some((commands, heredoc_args)) = heredoc_args::permission_commands(root) else {
            return (Vec::new(), None);
        };
        scan_report::parts(root, &script.code, source);
        self.known_targets(
            root,
            source,
            &commands,
            &heredoc_args,
            syntax,
            script.input_tail,
            depth,
            known_vars,
        )
    }
}

fn is_file_command(program: &str) -> bool {
    FILE_COMMANDS.contains(&program) || LINK_MAKERS.contains(&program)
}

/// `word` with a `$` for each expansion, so that `/owner` in `$(a)/owner` does
/// not look like the start of a path. The value in `${x:-/srv}` stays.
fn without_expansions(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    let mut open = 0_usize;
    while let Some(ch) = rest.chars().next() {
        if ch == '`'
            || ["$(", "<(", ">("]
                .iter()
                .any(|start| rest.starts_with(start))
        {
            let end = if ch == '`' {
                rest[1..].find('`').map(|at| at + 2)
            } else {
                closing_parenthesis(rest)
            };
            let Some(end) = end else {
                out.push_str(rest);
                break;
            };
            out.push('$');
            rest = &rest[end..];
        } else if let Some(inner) = rest.strip_prefix("${") {
            let end = inner
                .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .unwrap_or(inner.len());
            let (name, tail) = inner.split_at(end);
            out.push_str(if name == "HOME" { "$HOME" } else { "$" });
            if let Some(value) = tail.trim_start_matches(':').strip_prefix(['-', '=', '+']) {
                out.push(' ');
                open += 1;
                rest = value;
            } else if let Some(end) = tail.find('}') {
                rest = &tail[end + 1..];
            } else {
                out.push_str(tail);
                break;
            }
        } else {
            if ch == '}' && open > 0 {
                open -= 1;
            } else {
                out.push(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn closing_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0;
    text.char_indices().find_map(|(at, ch)| {
        depth += i32::from(ch == '(') - i32::from(ch == ')');
        (ch == ')' && depth == 0).then_some(at + 1)
    })
}

/// Whether `node` can change one of the variables `names`.
fn changes_vars(node: Node<'_>, source: &str, names: &[&str]) -> bool {
    match node.kind() {
        "variable_assignment" | "for_statement" => node
            .child_by_field_name(if node.kind() == "for_statement" {
                "variable"
            } else {
                "name"
            })
            .is_some_and(|name| names.contains(&node_text(source, name))),
        "declaration_command" | "unset_command" => {
            let mut cursor = node.walk();
            declares_one_of(source, node.named_children(&mut cursor), names)
        }
        "command" => command_changes_vars(node, source, names),
        _ => false,
    }
}

fn command_changes_vars(node: Node<'_>, source: &str, names: &[&str]) -> bool {
    let Some(mut name) = node
        .child_by_field_name("name")
        .and_then(|name| decode_literal_word(node_text(source, name)))
    else {
        return false;
    };
    if CWD_COMMANDS.contains(&name.as_str()) {
        return names.contains(&"PWD");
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
    CWD_COMMANDS.contains(&name.as_str()) && names.contains(&"PWD")
        || declares_variables(&name) && declares_one_of(source, args, names)
}

fn declares_variables(name: &str) -> bool {
    matches!(
        name,
        "export" | "declare" | "typeset" | "local" | "readonly" | "unset"
    )
}

fn declares_one_of<'tree>(
    source: &str,
    args: impl Iterator<Item = Node<'tree>>,
    names: &[&str],
) -> bool {
    args.filter(|arg| arg.kind() != "variable_assignment")
        .any(|arg| {
            decode_literal_word(node_text(source, arg)).is_none_or(|value| {
                let name = value
                    .split_once('=')
                    .map_or(value.as_str(), |(name, _)| name);
                names.contains(&name.strip_suffix('+').unwrap_or(name))
            })
        })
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
