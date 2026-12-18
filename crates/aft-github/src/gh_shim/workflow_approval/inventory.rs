use super::{preflight::Preflight, rename_guard, runners::Labels};
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
pub(super) enum Owner {
    User,
    Organization,
}

#[derive(Deserialize)]
pub(super) struct Runner {
    id: u64,
    pub(super) name: String,
    runner_group_id: Option<u64>,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

impl Runner {
    pub(super) fn could_run(&self, requirements: &Labels) -> bool {
        // Labels are case-insensitive. Ignore status and busy: both can change
        // while the job is queued. Treat expression alternatives independently
        // so correlations between matrix values cannot hide a possible match.
        requirements.iter().all(|alternatives| {
            self.labels.iter().any(|label| {
                alternatives
                    .iter()
                    .any(|required| label.name.eq_ignore_ascii_case(required))
            })
        })
    }
}

#[derive(Deserialize)]
struct Group {
    id: u64,
}

pub(super) fn read(reader: &Preflight, repo: &str, owner: Owner) -> Result<Vec<Runner>, String> {
    // The operator must keep runner scale sets out of this repository's reach:
    // the REST runner lists do not enumerate idle scale sets. Revisit this
    // check before adding a scale set to the organization.
    let mut available = list_runners(reader, &format!("repos/{repo}/actions/runners"))?;
    if owner == Owner::Organization {
        let (org, name) = repo
            .split_once('/')
            .ok_or("expected an organization repository")?;
        let actions = format!("orgs/{org}/actions");
        // GitHub resolves the repository-access rules (including selected
        // repositories and inherited groups) for this filter. Workflow-specific
        // restrictions can only make this conservative inventory smaller.
        let groups = reader.pages::<Group>(
            &format!(
                "{actions}/runner-groups?visible_to_repository={}",
                rename_guard::segment(name)
            ),
            "runner_groups",
            None,
            |group| group.id,
        )?;
        let allowed: BTreeSet<_> = groups.iter().map(|group| group.id).collect();
        for runner in list_runners(reader, &format!("{actions}/runners"))? {
            if runner
                .runner_group_id
                .is_none_or(|id| id == 0 || allowed.contains(&id))
            {
                available.push(runner);
            }
        }
        // Include group members separately: the organization list describes
        // runners configured in the organization, not necessarily inherited ones.
        for group in groups {
            available.extend(list_runners(
                reader,
                &format!("{actions}/runner-groups/{}/runners", group.id),
            )?);
        }
    }
    Ok(available)
}

fn list_runners(reader: &Preflight, path: &str) -> Result<Vec<Runner>, String> {
    reader
        .pages(path, "runners", None, |runner: &Runner| runner.id)
        .map_err(|reason| format!("could not verify self-hosted runner inventory: {reason}"))
}
