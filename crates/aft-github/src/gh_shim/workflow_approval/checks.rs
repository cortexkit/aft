use super::{
    refuse, repo_route, starts_with_ignore_ascii_case, with_path_segments, RefusalCode, API_VALUES,
};
use crate::gh_shim::api_rules::{has_http_scheme, inline_graphql_queries};
use apollo_parser::{cst, cst::CstNode, Parser};
use std::ffi::OsString;

const CHECKS_REFUSAL: &str = "check run and check suite rerequests are refused: the shim cannot verify the head repository; use gh run rerun for a same-repository Actions run";
const OPAQUE_GRAPHQL: &str = "GraphQL request refused: give inspectable inline query fields so the shim can rule out check rerequests";

pub(super) fn refuse_rest_rerequest(api_args: &[OsString]) -> Option<i32> {
    api_args[1..]
        .iter()
        .filter_map(|arg| arg.to_str())
        .any(is_checks_rerequest)
        .then(|| refuse(RefusalCode::WorkflowApprovalRefused, CHECKS_REFUSAL))
}

pub(super) fn refuse_graphql_rerequest(args: &[OsString], api_args: &[OsString]) -> Option<i32> {
    if !targets_graphql(api_args) {
        return None;
    }
    let reason = graphql_refusal(args, api_args)?;
    Some(refuse(RefusalCode::WorkflowApprovalRefused, reason))
}

fn is_checks_rerequest(endpoint: &str) -> bool {
    with_path_segments(endpoint, |segments| match segments {
        [prefix @ .., kind, _, operation]
            if (kind.eq_ignore_ascii_case("check-suites")
                || kind.eq_ignore_ascii_case("check-runs"))
                && starts_with_ignore_ascii_case(operation, "rerequest") =>
        {
            repo_route(prefix).is_some()
        }
        _ => false,
    })
    .unwrap_or(false)
}

fn targets_graphql(api_args: &[OsString]) -> bool {
    let mut args = api_args[1..].iter();
    let mut options = true;
    while let Some(raw) = args.next() {
        let Some(arg) = raw.to_str() else { continue };
        if options && arg == "--" {
            options = false;
        } else if options
            && (matches!(arg, "--hostname" | "--repo" | "-R" | "--config-dir")
                || API_VALUES
                    .iter()
                    .any(|&(long, short)| arg == long || (!short.is_empty() && arg == short)))
        {
            args.next();
        } else if with_path_segments(arg, |segments| match segments {
            [graphql] => graphql.eq_ignore_ascii_case("graphql"),
            [api, graphql] => {
                api.eq_ignore_ascii_case("api") && graphql.eq_ignore_ascii_case("graphql")
            }
            [scheme, _, graphql] if has_http_scheme(scheme) => {
                graphql.eq_ignore_ascii_case("graphql")
            }
            [scheme, _, .., api, graphql] if has_http_scheme(scheme) => {
                api.eq_ignore_ascii_case("api") && graphql.eq_ignore_ascii_case("graphql")
            }
            _ => false,
        }) == Some(true)
        {
            return true;
        }
    }
    false
}

fn graphql_refusal(args: &[OsString], api_args: &[OsString]) -> Option<&'static str> {
    if args.len() != api_args.len() || args[0] != "api" {
        return Some(OPAQUE_GRAPHQL);
    }
    let Some(queries) = inline_graphql_queries(args) else {
        return Some(OPAQUE_GRAPHQL);
    };
    for query in queries {
        let parsed = Parser::new(query).parse();
        if parsed.errors().next().is_some() {
            return Some(OPAQUE_GRAPHQL);
        }
        let document = parsed.document();
        let mut operations = document
            .definitions()
            .filter_map(|definition| match definition {
                cst::Definition::OperationDefinition(operation) => Some(operation),
                _ => None,
            })
            .peekable();
        if operations.peek().is_none() {
            return Some(OPAQUE_GRAPHQL);
        }
        if operations.any(|operation| {
            operation
                .operation_type()
                .is_some_and(|kind| kind.mutation_token().is_some())
        }) && document
            .syntax()
            .descendants()
            .filter_map(cst::Field::cast)
            .any(|field| {
                // Field names are independent of aliases, and visiting the
                // document includes fields supplied via fragments.
                field.name().is_some_and(|name| {
                    let name = name.text();
                    name.as_str().starts_with("rerequestCheck")
                        || name.as_str().starts_with("rerunCheck")
                })
            })
        {
            return Some(CHECKS_REFUSAL);
        }
    }
    None
}
