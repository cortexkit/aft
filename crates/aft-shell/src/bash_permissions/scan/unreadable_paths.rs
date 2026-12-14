//! Paths that can still be checked when the shell parse has trustworthy word
//! boundaries but the readability check could not model the whole line.

use super::super::{folder_options, function_scope, heredoc, heredoc_args, redirect_args};
use super::{
    basename, collect_redirect_targets_with, external_target, file_operands, literal_path_target,
    node_text, program_name, redirect_operation, same_external_target, ExecutableNames, Part,
    PathArgTarget, ReadExemption, RedirectTarget, FILE_COMMANDS,
};
use crate::access_policy::{AccessGrant, AccessOperation};
use crate::bash_parse::decode_literal_word;
use std::path::Path;
use tree_sitter::Node;

pub(super) fn known_targets<'tree>(
    root: Node<'tree>,
    source: &str,
    commands: &[Node<'tree>],
    heredoc_args: &heredoc_args::HeredocArgs<'tree>,
    project_root: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    names: ExecutableNames,
) -> Vec<AccessGrant> {
    let mut targets: Vec<AccessGrant> = Vec::new();
    let mut report = |target, operation, exemption| {
        let PathArgTarget::Path(path) = target else {
            return;
        };
        let Some(grant) = external_target(project_root, &path, operation, exemption) else {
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

    let functions = function_scope::names(root, source);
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
        if functions.contains(head.as_str()) || (names.fold_case && !basename(&head).is_ascii()) {
            continue;
        }
        args.extend(heredoc_args.get(&command).into_iter().flatten().copied());
        let words: Vec<_> = args.iter().map(|&node| node_text(source, node)).collect();
        let head = program_name(basename(&head), names);
        if FILE_COMMANDS.contains(&head.as_ref()) {
            let parts: Vec<_> = std::iter::once(head.as_ref())
                .chain(words.iter().copied())
                .map(|text| Part {
                    text: text.to_owned(),
                })
                .collect();
            let exemption = (head == "cat").then_some(read_exemption).flatten();
            for (word, operation) in file_operands(&head, &parts, &words, None) {
                report(word.literal_absolute_target(), operation, exemption);
            }
        }
        for folder in folder_options::write_folders_with_sed_prefix(&head, &words, true) {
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
    }

    let _aliases = super::super::descriptor_aliases::enter(root, source, true);
    for node in heredoc::preorder(root)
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
                let reads_only =
                    input_only && !super::super::descriptor_aliases::reopens(descriptor);
                report(
                    PathArgTarget::Path(path),
                    redirect_operation(reads_only),
                    read_exemption,
                );
            }
        });
    }
    targets
}

pub(super) fn literal_word_target(raw: &str) -> PathArgTarget {
    decode_literal_word(raw).map_or(PathArgTarget::None, |text| literal_path_target(&text, None))
}
