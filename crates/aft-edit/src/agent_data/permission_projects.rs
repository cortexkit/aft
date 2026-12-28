use std::path::{Path, PathBuf};

use aft_base::project_permission::{registered_id, ProjectIndex, ProjectLookup};
use cortexkit_project_identity::{BindingStatus, Presence, ResolveReply, Via};
use serde::Deserialize;

use super::transport::EntorhinalRegistry;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Enumerate {
    projects: Vec<Project>,
    generation: i64,
    incarnation: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    project_id: String,
    implicit: bool,
    roots: Vec<PathBuf>,
    root_records: Option<Vec<Root>>,
}

// The published root type predates the optional relocation history field.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Root {
    root: PathBuf,
    #[serde(default)]
    replaced_roots: Vec<PathBuf>,
}

impl Enumerate {
    fn into_index(self) -> ProjectIndex {
        let mut index = ProjectIndex::default();
        for project in self
            .projects
            .into_iter()
            .filter(|project| !project.implicit)
        {
            for root in project.roots {
                index.add_root(&project.project_id, root, Vec::new());
            }
            for record in project.root_records.into_iter().flatten() {
                index.add_root(&project.project_id, record.root, record.replaced_roots);
            }
        }
        index
    }
}

pub fn index(connection: PathBuf) -> Option<ProjectIndex> {
    EntorhinalRegistry::for_permissions(connection)
        .enumerate_for_permissions::<Enumerate>()
        .ok()
        .map(Enumerate::into_index)
}

pub fn lookup(connection: Option<PathBuf>, path: &Path) -> ProjectLookup {
    let Some(connection) = connection else {
        return ProjectLookup::Standalone;
    };
    let registry = EntorhinalRegistry::for_permissions(connection);
    let Ok(reply) = registry.resolve_for_permissions(path) else {
        return ProjectLookup::Unavailable;
    };
    let Ok(projects) = registry.enumerate_for_permissions::<Enumerate>() else {
        return ProjectLookup::Unavailable;
    };
    resolved(reply, projects)
}

fn resolved(reply: ResolveReply, projects: Enumerate) -> ProjectLookup {
    if reply.gone
        || reply.generation != projects.generation
        || reply.incarnation != projects.incarnation
        || matches!(
            reply.binding_status,
            Presence::Present(Some(BindingStatus::Replaced | BindingStatus::Retired))
        )
    {
        return ProjectLookup::Unavailable;
    }
    let worktree_of = match reply.via {
        Via::Worktree => match reply.worktree_of {
            Some(root) => Some(PathBuf::from(root)),
            None => return ProjectLookup::Unavailable,
        },
        Via::Containment => match (reply.source_root, reply.matched_root) {
            (Presence::Present(Some(source)), Presence::Present(Some(matched)))
                if source != matched =>
            {
                Some(PathBuf::from(source))
            }
            _ => None,
        },
        Via::Root | Via::Walk | Via::Implicit => None,
        _ => return ProjectLookup::Unavailable,
    };
    ProjectLookup::Resolved {
        id: registered_id(Some(&reply.project_id)).map(str::to_owned),
        worktree_of,
        index: projects.into_index(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_project_worktree_resolves_to_the_relocated_checkout() {
        let reply = serde_json::from_str(
            r#"{
            "via":"worktree", "worktreeOf":"/work/orchard-2027", "projectId":"pj-0123456789abcdef",
            "canonicalRoot":"/work/linked", "gone":false, "generation":3,
            "incarnation":"0123456789abcdef", "workspaceId":null, "workspaceRoot":null, "projectName":null
        }"#,
        )
        .unwrap();
        let projects = serde_json::from_str::<cortexkit_project_identity::Outcome<Enumerate>>(
            include_str!("../../tests/fixtures/agent_data/project-relocate-v1/enumerate.json"),
        )
        .unwrap();
        let cortexkit_project_identity::Outcome::Success(projects) = projects else {
            panic!("the enumeration fixture must be a successful reply");
        };
        let lookup = resolved(reply, projects.result);
        assert_eq!(lookup.id(), Some("pj-0123456789abcdef"));
        assert_eq!(lookup.worktree_of(), Some(Path::new("/work/orchard-2027")));
        assert_eq!(
            lookup.legacy_binding(Path::new("/work/orchard"), None),
            Some("pj-0123456789abcdef")
        );
    }
}
