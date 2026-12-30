//! Host-only read rules for one personal search call.

use super::*;
use aft_base::read_deny::{ReadDeny, RuleFilter};
use aft_base::read_rules::RuleList;
use serde::Deserialize;
use serde_json::value::RawValue;

pub(super) const CAPABILITY: &str = "read-rules/v1";

#[derive(Clone)]
pub(super) enum CallRules {
    Unknown,
    Known(RuleFilter),
}

impl CallRules {
    pub(super) fn admit(
        frame: &Frame,
        envelope: &Value,
        identity: &RouteIdentity,
    ) -> Result<Option<Self>, subc_protocol::ErrorBody> {
        let Some(tool) = envelope["name"]
            .as_str()
            .filter(|_| envelope.get("read_rules").is_some())
        else {
            return Ok(None);
        };
        let tool = tool.strip_prefix("aft_").unwrap_or(tool);
        if !matches!(
            tool,
            "grep"
                | "glob"
                | "search"
                | "outline"
                | "zoom"
                | "callgraph"
                | "inspect"
                | "conflicts"
                | "ast_search"
                | "ast_replace"
        ) {
            return Ok(None);
        }
        if !identity.personal_permissions() {
            return Err(invalid());
        }
        // Decode the member from its original bytes: the limit is a wire
        // limit, and decoding through Value would silently collapse duplicate
        // keys before the rule validator sees them.
        #[derive(Deserialize)]
        struct Member<'a> {
            #[serde(borrow)]
            read_rules: &'a RawValue,
        }
        let member: Member<'_> = serde_json::from_slice(&frame.body).map_err(|_| invalid())?;
        Ok(Some(
            match RuleList::parse(member.read_rules).map_err(|_| invalid())? {
                RuleList::Unknown => Self::Unknown,
                RuleList::Known(compiled) => Self::Known(RuleFilter::new(
                    compiled,
                    &identity.project_root,
                    identity.root.as_path(),
                    matches!(tool, "glob" | "outline" | "zoom"),
                )),
            },
        ))
    }

    pub(super) fn install(&self, ctx: &AppContext) -> Option<aft_db::read_fence::ReadDenyGuard> {
        let Self::Known(rules) = self else {
            return None;
        };
        let config = ctx.config();
        aft_db::read_fence::carry_read_deny(Some(ReadDeny::with_rule_filter(
            &config.sandbox.read_deny,
            &aft_base::read_deny::home_folder(),
            rules.clone(),
        )))
    }

    pub(super) fn filter(&self) -> Option<&RuleFilter> {
        match self {
            Self::Known(rules) => Some(rules),
            Self::Unknown => None,
        }
    }

    pub(super) fn check_named(&self, request: &RawRequest) -> Option<Response> {
        let Self::Known(rules) = self else {
            return None;
        };
        let params = &request.params;
        let key = match request.command.as_str() {
            "grep" | "search" | "glob" | "git_conflicts" => "path",
            "ast_search" | "ast_replace" => "paths",
            _ => return None,
        };
        let paths = params[key].as_str().into_iter().chain(
            params[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
        paths
            .map(Path::new)
            .any(|path| closes_named(rules, path))
            .then(|| declined(&request.id))
    }

    pub(super) fn check_dispatched_paths(&self, request: &RawRequest) -> Option<Response> {
        self.check_named(request).or_else(|| {
            // These handlers check each target separately so an inaccessible
            // link does not discard the other entries of a named batch.
            if matches!(request.command.as_str(), "outline" | "zoom") {
                return None;
            }
            let rules = self.filter()?;
            personal_permissions::read_rule_paths(request)
                .into_iter()
                .map(Path::new)
                .filter(|path| {
                    path.is_absolute() && !aft_base::network_share::outside_allowance(path)
                })
                .any(|path| {
                    resolved(path).is_none_or(|target| rules.closes_followed(path, &target))
                })
                .then(|| declined(&request.id))
        })
    }

    pub(super) fn disclose(&self, result: &mut ToolCallResult) {
        if !result.response.success {
            return;
        }
        let (detail, note) = match self {
            Self::Unknown => (json!("unknown"), "This agent's read rules couldn't be checked, so files that they close may be in this result.".to_owned()),
            Self::Known(rules) => {
                let (omitted, ask) = rules.counts();
                if omitted == 0 { return; }
                let noun = if omitted == 1 { "file" } else { "files" };
                let note = match (omitted, ask) {
                    (_, 0) => format!("{omitted} {noun} left out by read rules."),
                    (1, _) => format!("{omitted} {noun} left out by read rules; you can read it by its name, after the person agrees."),
                    _ => format!("{omitted} {noun} left out by read rules; you can read {ask} of them by name, after the person agrees."),
                };
                (json!({"omitted": omitted, "ask": ask}), note)
            }
        };
        result.response.data["read_rules"] = detail;
        if !result.text.is_empty() {
            result.text.push('\n');
        }
        result.text.push_str(&note);
    }
}

fn invalid() -> subc_protocol::ErrorBody {
    cortexkit_role_tool_provider::errors::invalid_request(
        "read_rules",
        "This agent's read rules can't be applied, so nothing was searched.",
    )
}

pub(super) fn declined(id: &str) -> Response {
    Response::error(id, "access_declined", "Permission denied.")
}

pub(super) fn closes_named(rules: &RuleFilter, path: &Path) -> bool {
    if aft_base::network_share::outside_allowance(path) {
        return rules.closes_named(path, path);
    }
    resolved(path).is_none_or(|target| rules.closes_named(path, &target))
}

fn resolved(path: &Path) -> Option<PathBuf> {
    aft_base::bounded_io::with_private_read_diagnostics(|| {
        aft_base::bounded_io::run(path, None, |path| {
            Ok(aft_base::policy_path::policy_path(&path))
        })
        .ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_read_rules_survive_the_structured_retention_projection() {
        let encoded = RawValue::from_string(
            r#"{"version":1,"rules":[{"resource":"*","effect":"deny"}]}"#.into(),
        )
        .unwrap();
        let RuleList::Known(compiled) = RuleList::parse(&encoded).unwrap() else {
            unreachable!()
        };
        let root = Path::new(".");
        let filter = RuleFilter::new(compiled, root, root, false);
        filter.note(Path::new("denied.txt"), aft_base::read_rules::Effect::Deny);
        filter.note(Path::new("ask.txt"), aft_base::read_rules::Effect::Ask);

        for (rules, expected) in [
            (CallRules::Known(filter), json!({"omitted":2,"ask":1})),
            (CallRules::Unknown, json!("unknown")),
        ] {
            let mut result = ToolCallResult {
                response: Response::success("read-rules-test", json!({})),
                text: "Grep results".into(),
            };
            rules.disclose(&mut result);
            let frame = super::super::wire::build_tool_response_frame_with_limit(
                PROTOCOL_VERSION,
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Interactive, false),
                &result,
                super::super::wire::ToolResponsePolicy::for_retention(),
                64 * 1024,
            )
            .unwrap();
            let body: Value = serde_json::from_slice(frame.body()).unwrap();
            let body = body.get("result").unwrap_or(&body);
            assert_eq!(body["structuredContent"]["read_rules"], expected, "{body}");
            assert!(
                !body.to_string().contains("denied.txt") && !body.to_string().contains("ask.txt")
            );
        }
    }
}
