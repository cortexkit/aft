use super::Owner;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

type Projects = HashMap<PathBuf, HashMap<String, usize>>;
static PROJECTS: LazyLock<RwLock<Projects>> = LazyLock::new(RwLock::default);

/// Keeps the authenticated project ID available to background work only for
/// the lifetime of the installed route, not for queued jobs that cloned it.
#[derive(Debug)]
pub struct ProjectStamp {
    root: PathBuf,
    project_id: String,
}

pub fn track_project(root: &Path, project_id: &str) -> ProjectStamp {
    let stamp = ProjectStamp {
        root: root.into(),
        project_id: project_id.into(),
    };
    *PROJECTS
        .write()
        .entry(stamp.root.clone())
        .or_default()
        .entry(stamp.project_id.clone())
        .or_default() += 1;
    stamp
}

impl Drop for ProjectStamp {
    fn drop(&mut self) {
        let mut projects = PROJECTS.write();
        if let Some(ids) = projects.get_mut(&self.root) {
            if let Some(count) = ids.get_mut(&self.project_id) {
                *count -= 1;
                if *count == 0 {
                    ids.remove(&self.project_id);
                }
            }
            if ids.is_empty() {
                projects.remove(&self.root);
            }
        }
    }
}

pub fn background_owner(root: Option<&Path>) -> Owner {
    let project_id = root.and_then(|root| {
        let projects = PROJECTS.read();
        let ids = projects.get(root)?;
        // A shared index is not attributable when active routes disagree.
        (ids.len() == 1).then(|| ids.keys().next().expect("one project ID").clone())
    });
    Owner {
        agent_id: None,
        project_id,
    }
}
