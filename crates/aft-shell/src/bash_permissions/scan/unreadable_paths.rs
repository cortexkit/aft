//! Paths that can still be checked when the shell parse has trustworthy word
//! boundaries but the readability check could not model the whole line.

use super::super::{
    created_links, descriptor_aliases, folder_options, function_scope, heredoc, heredoc_args,
    indirect::{self, ShellSyntax},
    readability, redirect_args,
};
use super::{
    basename, cd_operands, cd_words, collect_redirect_targets_with, external_target, file_operands,
    literal_path_target, node_text, permission_tree, program_name, redirect_operation,
    same_external_target, CdWord, ExecutableNames, Part, PathArgTarget, ReadExemption,
    RedirectTarget, FILE_COMMANDS, LINK_MAKERS,
};
use crate::access_policy::{AccessGrant, AccessOperation};
use crate::bash_parse::decode_literal_word;
use std::path::Path;
use tree_sitter::Node;

pub(super) struct Recovery<'a> {
    pub(super) project_root: &'a Path,
    pub(super) read_exemption: Option<ReadExemption<'a>>,
    pub(super) names: ExecutableNames,
}

impl Recovery<'_> {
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
    ) -> Vec<AccessGrant> {
        let nodes = heredoc::preorder(root);
        if nodes
            .iter()
            .any(|&node| readability::locale_quote(node, source))
        {
            return Vec::new();
        }
        let mut targets: Vec<AccessGrant> = Vec::new();
        let mut report = |target, operation, exemption| {
            let PathArgTarget::Path(path) = target else {
                return;
            };
            let Some(grant) = external_target(self.project_root, &path, operation, exemption)
            else {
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
                return Vec::new();
            };
            let Some(head) = command
                .child_by_field_name("name")
                .and_then(|node| decode_literal_word(node_text(source, node)))
            else {
                continue;
            };
            args.extend(heredoc_args.get(&command).into_iter().flatten().copied());
            let words: Vec<_> = args.iter().map(|&node| node_text(source, node)).collect();
            if may_enable_aliases(&head, &words) {
                return Vec::new();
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
                let parts = parts();
                if let Some(words) = cd_words(&parts) {
                    if let [CdWord::Literal(path), ..] = cd_operands(&words) {
                        report(literal_path_target(path, None), AccessOperation::Read, None);
                    }
                }
            } else if head == "pushd" && syntax == ShellSyntax::Bash {
                let path = match words.as_slice() {
                    [path] => Some(path),
                    [stop, path] if decode_literal_word(stop).as_deref() == Some("--") => {
                        Some(path)
                    }
                    _ => None,
                };
                if let Some(path) = path {
                    report(literal_word_target(path), AccessOperation::Read, None);
                }
            } else if FILE_COMMANDS.contains(&program.as_ref()) && program != "cd" {
                let exemption = (program == "cat").then_some(self.read_exemption).flatten();
                for (word, operation) in file_operands(&program, &parts(), &words, None) {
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
                }
            }
            for folder in folder_options::write_folders_for_refusal(&program, &words) {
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
            if let Some(readable) = readability::check_command(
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
                    for target in self.delegated_targets(script, syntax, depth + 1) {
                        report(PathArgTarget::Path(target.path), target.operation, None);
                    }
                }
            }
        }

        for node in nodes
            .into_iter()
            .filter(|node| node.kind() == "file_redirect")
        {
            collect_redirect_targets_with(source, node, &literal_word_target, &mut |target| {
                if let RedirectTarget::Path {
                    path,
                    input_only,
                    descriptor,
                } = target
                {
                    let reads_only = input_only && !descriptor_aliases::reopens(descriptor);
                    report(
                        PathArgTarget::Path(path),
                        redirect_operation(reads_only),
                        self.read_exemption,
                    );
                }
            });
        }
        targets
    }

    fn delegated_targets(
        &self,
        script: &indirect::Script,
        syntax: ShellSyntax,
        depth: usize,
    ) -> Vec<AccessGrant> {
        if depth > indirect::MAX_DEPTH {
            return Vec::new();
        }
        let Some((tree, repaired)) = permission_tree(&script.code) else {
            return Vec::new();
        };
        let source = repaired.as_deref().unwrap_or(&script.code);
        let root = tree.root_node();
        let syntax = script.syntax.unwrap_or(syntax);
        if !readability::trusted_boundaries(root, source, syntax) {
            return Vec::new();
        }
        let Some((commands, heredoc_args)) = heredoc_args::permission_commands(root) else {
            return Vec::new();
        };
        self.known_targets(
            root,
            source,
            &commands,
            &heredoc_args,
            syntax,
            script.input_tail,
            depth,
        )
    }
}

fn may_enable_aliases(head: &str, words: &[&str]) -> bool {
    let args = match head {
        "shopt" => words,
        "builtin" | "command" => match words.split_first() {
            Some((head, rest)) if decode_literal_word(head).as_deref() == Some("shopt") => rest,
            _ => return false,
        },
        _ => return false,
    };
    // Unknown options could enable aliases, changing how Bash parses later
    // words. An ordinary alias definition does not enable them on its own.
    args.iter().any(|word| {
        decode_literal_word(word)
            .as_deref()
            .is_none_or(|word| word == "expand_aliases")
    })
}

pub(super) fn literal_word_target(raw: &str) -> PathArgTarget {
    decode_literal_word(raw).map_or(PathArgTarget::None, |text| literal_path_target(&text, None))
}
