//! Handler for the `git_conflicts` command: discover and parse merge conflict regions.
//!
//! Auto-discovers conflicted files via `git ls-files --unmerged`, parses `<<<<<<<`/`=======`/`>>>>>>>`
//! markers, and returns line-numbered conflict regions with surrounding context — the same format
//! agents see from `read`, but only the conflict areas.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

mod render;
use render::{render_conflicts, FileSection};

#[cfg(test)]
mod git_tests;

/// Number of context lines to show before and after each conflict block.
const CONTEXT_LINES: usize = 3;
const MIN_MARKER_WIDTH: usize = 7;

/// A single parsed conflict region within a file.
struct ConflictRegion {
    /// 1-based line number of the `<<<<<<<` marker.
    start_line: usize,
    /// 1-based line number of the `>>>>>>>` marker.
    end_line: usize,
    base_marker: Option<usize>,
    separator: Option<usize>,
}

#[derive(serde::Serialize)]
struct ConflictSpan {
    start_line: usize,
    end_line: usize,
    ours_lines: usize,
    theirs_lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_lines: Option<usize>,
}

impl ConflictRegion {
    fn ours(&self) -> Range<usize> {
        self.start_line + 1..self.base_marker.or(self.separator).unwrap_or(self.end_line)
    }

    fn theirs(&self) -> Range<usize> {
        self.separator.map_or(self.end_line, |line| line + 1)..self.end_line
    }

    fn base(&self) -> Option<Range<usize>> {
        self.base_marker
            .map(|line| line + 1..self.separator.unwrap_or(self.end_line))
    }

    fn span(&self) -> ConflictSpan {
        ConflictSpan {
            start_line: self.start_line,
            end_line: self.end_line,
            ours_lines: self.ours().len(),
            theirs_lines: self.theirs().len(),
            base_lines: self.base().map(|lines| lines.len()),
        }
    }
}

fn path_error(path: &Path, error: io::Error) -> String {
    if error.kind() == ErrorKind::NotFound {
        format!("this folder doesn't exist: {}", path.display())
    } else {
        format!("couldn't resolve path {}: {error}", path.display())
    }
}

fn git_run_error(command: &str, working_dir: &Path, error: io::Error) -> String {
    if error.kind() == ErrorKind::NotFound {
        // The folder can disappear after validation but before the child starts.
        return match crate::bounded_io::metadata(working_dir) {
            Ok(_) => "git wasn't found".to_string(),
            Err(error) => path_error(working_dir, error),
        };
    }
    format!("failed to run {command}: {error}")
}

/// Resolve the git toplevel containing `base_path`, which may be a file or directory.
fn git_toplevel(base_path: &Path) -> Result<PathBuf, String> {
    let metadata = crate::bounded_io::metadata(base_path).map_err(|e| path_error(base_path, e))?;
    let working_dir = if metadata.is_file() {
        base_path.parent().unwrap_or(base_path)
    } else {
        base_path
    };
    if !crate::developer_tools::git_usable() {
        return Err(crate::developer_tools::MISSING_DEVELOPER_TOOLS_REASON.to_string());
    }
    let stdout = match crate::git_probe::toplevel_in_directory(working_dir) {
        Ok(stdout) => stdout,
        Err(crate::git_probe::ProbeError::Spawn(error)) => {
            return Err(git_run_error("git", working_dir, error));
        }
        Err(crate::git_probe::ProbeError::Failed { kind, output }) => {
            if kind == crate::git_probe::FailureKind::NotRepository {
                return Err("not a git repository".to_string());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git rev-parse failed: {}", stderr.trim()));
        }
    };

    let toplevel = String::from_utf8_lossy(&stdout).trim().to_string();
    if toplevel.is_empty() {
        return Err("git rev-parse returned an empty toplevel".to_string());
    }

    Ok(PathBuf::from(toplevel))
}

/// Construct a filesystem path from Git's raw NUL-delimited pathname bytes.
///
/// Git's normal line-oriented output C-quotes names containing non-ASCII or
/// control characters, so that representation must never be used to open files.
fn path_from_git_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
    }

    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Find the part of the worktree this request can sweep. An explicit path can
/// select another repository, but approval for that path doesn't cover its siblings.
fn sweep_scope(toplevel: &Path, base_path: &Path, project_root: &Path) -> Result<PathBuf, String> {
    let canonicalize = |path: &Path| {
        crate::bounded_io::canonicalize(path).map_err(|error| path_error(path, error))
    };
    let toplevel = canonicalize(toplevel)?;
    let base_path = canonicalize(base_path)?;
    let project_root = crate::bounded_io::canonicalize(project_root)
        .or_else(|error| {
            if error.kind() != ErrorKind::NotFound {
                return Err(error);
            }
            // An explicit target can still exist after project_root is deleted.
            // Resolve the missing root for containment, not for I/O.
            crate::bounded_io::run(project_root, None, move |root| {
                crate::policy_path::canonicalize_lenient(&root).ok_or(error)
            })
        })
        .map_err(|error| path_error(project_root, error))?;
    // An explicit path can narrow the sweep without lifting the project boundary.
    if let Ok(relative) = project_root.strip_prefix(&toplevel) {
        if !base_path.starts_with(&project_root) {
            return Ok(relative.to_path_buf());
        }
    }
    base_path
        .strip_prefix(&toplevel)
        .map(Path::to_path_buf)
        .map_err(|_| "not a git repository".to_string())
}

fn literal_git_pathspec(relative: &Path) -> OsString {
    let mut pathspec = OsString::from(":(top,literal)");
    for (i, component) in relative.iter().enumerate() {
        // Git uses forward slashes in pathspecs even on Windows.
        if i != 0 {
            pathspec.push("/");
        }
        pathspec.push(component);
    }
    pathspec
}

/// Find index-unmerged files, then tracked files with possible conflict markers.
/// Returns the Git toplevel, unique file paths relative to that toplevel, the
/// subset reported by Git as index-unmerged paths, and an error when scanning
/// tracked files for additional conflict markers was incomplete.
fn discover_conflicted_files(
    base_path: &Path,
    project_root: &Path,
) -> Result<(PathBuf, Vec<PathBuf>, HashSet<PathBuf>, Option<String>), String> {
    let toplevel = git_toplevel(base_path)?;
    let scope = sweep_scope(&toplevel, base_path, project_root)?;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    let mut unmerged_files = HashSet::new();
    let rule_deny = crate::context::confinement::read_deny::current()
        .filter(|deny| deny.rule_filter().is_some());

    let output =
        match crate::git_probe::probe_in_directory(&toplevel, &["ls-files", "--unmerged", "-z"]) {
            Ok(stdout) => stdout,
            Err(crate::git_probe::ProbeError::Spawn(error)) => {
                return Err(if rule_deny.is_some() {
                    "git could not list unmerged files".into()
                } else {
                    git_run_error("git", &toplevel, error)
                });
            }
            Err(crate::git_probe::ProbeError::Failed { kind, output }) => {
                if kind == crate::git_probe::FailureKind::NotRepository {
                    return Err("not a git repository".to_string());
                }
                if rule_deny.is_some() {
                    return Err("git could not list unmerged files".into());
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("git ls-files failed: {}", stderr.trim()));
            }
        };

    for record in output.split(|byte| *byte == b'\0') {
        // Format: "<mode> <hash> <stage>\t<filename>\0"
        if let Some(tab_pos) = record.iter().position(|byte| *byte == b'\t') {
            let path = path_from_git_bytes(&record[tab_pos + 1..]);
            if !path.starts_with(&scope)
                || rule_deny
                    .as_ref()
                    .is_some_and(|deny| deny.leaves_out_target(&toplevel.join(&path)))
            {
                continue;
            }
            unmerged_files.insert(path.clone());
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
    }

    if let Some(deny) = rule_deny {
        // Git's marker sweep reads the working tree. Enumerate names first
        // so the sweep never opens files this call's read rules exclude.
        let sweep_error =
            sweep_readable_tracked_files(&toplevel, &scope, &deny, &mut seen, &mut files)
                .then(|| "git grep marker sweep failed".to_owned());
        sort_conflicted_files(&mut files, &unmerged_files);
        return Ok((toplevel, files, unmerged_files, sweep_error));
    }

    let mut grep = crate::git_probe::command();
    grep.args(["grep", "-z", "-lE", r"^(<{7,} |>{7,} )"])
        .current_dir(&toplevel);
    if !scope.as_os_str().is_empty() {
        // Filter before Git opens any worktree files, not just its returned names.
        grep.arg("--").arg(literal_git_pathspec(&scope));
    }
    let mut sweep_error = None;
    match crate::git_probe::supervised_output(&mut grep) {
        Ok(grep_output) => {
            let status = grep_output.status.code();
            if status == Some(0) {
                for filename in grep_output.stdout.split(|byte| *byte == b'\0') {
                    if filename.is_empty() {
                        continue;
                    }
                    let path = path_from_git_bytes(filename);
                    if seen.insert(path.clone()) {
                        files.push(path);
                    }
                }
            }

            let stderr = String::from_utf8_lossy(&grep_output.stderr);
            if !stderr.trim().is_empty() {
                sweep_error = Some(format!("git grep marker sweep: {}", stderr.trim()));
            } else if !matches!(status, Some(0) | Some(1)) {
                let status = status
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "terminated by signal".to_string());
                sweep_error = Some(format!("git grep marker sweep failed with status {status}"));
            }
        }
        Err(error) => {
            sweep_error = Some(git_run_error("git grep marker sweep", &toplevel, error));
        }
    }

    sort_conflicted_files(&mut files, &unmerged_files);
    Ok((toplevel, files, unmerged_files, sweep_error))
}

fn sort_conflicted_files(files: &mut [PathBuf], unmerged_files: &HashSet<PathBuf>) {
    files.sort_by(|a, b| {
        unmerged_files
            .contains(b)
            .cmp(&unmerged_files.contains(a))
            .then_with(|| a.cmp(b))
    });
}

fn sweep_readable_tracked_files(
    root: &Path,
    scope: &Path,
    deny: &aft_base::read_deny::ReadDeny,
    seen: &mut HashSet<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> bool {
    let Ok(tracked) = crate::git_probe::probe_in_directory(root, &["ls-files", "--cached", "-z"])
    else {
        return true;
    };
    let mut incomplete = false;
    for raw in tracked
        .split(|byte| *byte == b'\0')
        .filter(|raw| !raw.is_empty())
    {
        let path = path_from_git_bytes(raw);
        if !path.starts_with(scope) || seen.contains(&path) {
            continue;
        }
        let file = root.join(&path);
        if deny.leaves_out_target(&file) {
            continue;
        }
        match crate::bounded_io::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        }
        match crate::bounded_io::read(&file) {
            Ok(content)
                if content
                    .split(|byte| *byte == b'\n')
                    .any(has_possible_marker) =>
            {
                seen.insert(path.clone());
                files.push(path);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => incomplete = true,
        }
    }
    incomplete
}

fn has_possible_marker(line: &[u8]) -> bool {
    let Some(marker @ (b'<' | b'>')) = line.first() else {
        return false;
    };
    let width = line.iter().take_while(|byte| *byte == marker).count();
    width >= 7 && line.get(width) == Some(&b' ')
}

/// Parse a file's content and find all conflict regions and their side boundaries.
///
/// Git uses the same marker width throughout a conflict. Track one candidate
/// per width so an unclosed opener neither hides a later conflict nor causes the
/// rest of the file to be scanned again.
fn find_conflict_regions(content: &str) -> Vec<ConflictRegion> {
    find_conflict_regions_with_visit(content, || {})
}

fn find_conflict_regions_with_visit(
    content: &str,
    mut visit_line: impl FnMut(),
) -> Vec<ConflictRegion> {
    let mut candidates: Vec<ConflictRegion> = Vec::new();
    let mut open_by_width = HashMap::new();
    for (idx, line) in content.lines().enumerate() {
        visit_line();
        let Some(marker @ ('<' | '>' | '|' | '=')) = line.chars().next() else {
            continue;
        };
        let width = marker_width(line, marker);
        if width < MIN_MARKER_WIDTH {
            continue;
        }
        let line_num = idx + 1; // 1-based
        if marker == '<' {
            // A new opener invalidates any still-open candidate of its width.
            open_by_width.insert(width, candidates.len());
            candidates.push(ConflictRegion {
                start_line: line_num,
                end_line: line_num, // Unchanged unless a complete conflict closes.
                base_marker: None,
                separator: None,
            });
            continue;
        }
        let Some(&candidate) = open_by_width.get(&width) else {
            continue;
        };
        let region = &mut candidates[candidate];
        match marker {
            '>' => {
                open_by_width.remove(&width);
                if region.separator.is_some() {
                    region.end_line = line_num;
                }
            }
            '|' if region.separator.is_none() && region.base_marker.is_none() => {
                region.base_marker = Some(line_num);
            }
            '=' if region.separator.is_none() && line.len() == width => {
                region.separator = Some(line_num);
            }
            _ => {}
        }
    }

    // Keep complete conflicts in opener order, not closer order. Any opener
    // inside an accepted conflict is part of that conflict's content.
    let mut last_end = 0;
    candidates.retain(|region| {
        if region.start_line > last_end && region.end_line > region.start_line {
            last_end = region.end_line;
            true
        } else {
            false
        }
    });
    candidates
}

/// Number of leading `marker` characters on `line`.
fn marker_width(line: &str, marker: char) -> usize {
    line.len() - line.trim_start_matches(marker).len()
}

/// Handle a `git_conflicts` request.
///
/// No params required. Auto-discovers conflicted files via git and returns
/// line-numbered conflict regions with context.
///
/// Returns text output with conflict regions formatted like `read` output.
pub fn handle_git_conflicts(ctx: &AppContext, req: &RawRequest) -> Response {
    let project_root = match &ctx.config().project_root {
        Some(root) => std::path::PathBuf::from(root),
        None => std::env::current_dir().unwrap_or_default(),
    };
    let context_lines = req
        .params
        .get("context_lines")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(CONTEXT_LINES);
    let requested_path = req
        .params
        .get("path")
        .or_else(|| {
            req.params
                .get("params")
                .and_then(|params| params.get("path"))
        })
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let discovery_base = if let Some(path) = requested_path {
        let path = PathBuf::from(path);
        let path = if path.is_relative() {
            project_root.join(path)
        } else {
            path
        };
        match ctx.validate_read_path(&req.id, req.session(), &path) {
            Ok(path) => path,
            Err(resp) => return resp,
        }
    } else {
        project_root.clone()
    };

    // Discover conflicted files
    let (git_toplevel, mut files, mut unmerged_files, mut sweep_error) =
        match discover_conflicted_files(&discovery_base, &project_root) {
            Ok(result) => result,
            Err(e) => {
                if requested_path.is_some() && e == "not a git repository" {
                    return Response::error(
                        &req.id,
                        "not_a_git_repository",
                        format!(
                            "path is not inside a git repository: {}",
                            discovery_base.display()
                        ),
                    );
                }
                return Response::error(&req.id, "git_error", e);
            }
        };
    if let Some(deny) = crate::context::confinement::read_deny::current() {
        // Git lists every conflicted file of the repository, so the ones the
        // request may not read are left out here instead of refusing the call.
        files.retain(|file| {
            !crate::context::confinement::read_deny::leaves_out_target(&git_toplevel.join(file))
        });
        unmerged_files.retain(|file| files.contains(file));
        if sweep_error.is_some() && !deny.below(&git_toplevel).is_empty() {
            // Git's own message can name the file it could not read.
            sweep_error = Some("git grep marker sweep failed".to_string());
        }
    }
    let checked_root = git_toplevel.to_string_lossy().to_string();

    if files.is_empty() {
        let text = if sweep_error.is_some() {
            format!(
                "No merge conflicts found, but the marker sweep was incomplete — see sweep_error.\nChecked repo root: {}",
                checked_root
            )
        } else {
            format!(
                "No merge conflicts found.\nChecked repo root: {}",
                checked_root
            )
        };
        let mut data = serde_json::json!({
            "text": text,
            "file_count": 0,
            "conflict_count": 0,
            "unmerged_count": unmerged_files.len(),
            "checked_root": checked_root,
            "files": [],
        });
        if let Some(sweep_error) = sweep_error {
            if let Some(data) = data.as_object_mut() {
                data.insert("complete".to_string(), serde_json::json!(false));
                data.insert("sweep_error".to_string(), serde_json::json!(sweep_error));
            }
        }
        return Response::success(&req.id, data);
    }

    let mut sections = Vec::new();
    let mut files_with_regions = Vec::new();
    let mut total_conflicts = 0;
    let mut files_with_conflicts = 0;
    let mut possible_regions = 0;
    let mut skipped_files = Vec::new();

    for file_path in &files {
        let unmerged = unmerged_files.contains(file_path);
        let full_path = git_toplevel.join(file_path);
        let validated_path = match ctx.validate_read_path(&req.id, req.session(), &full_path) {
            Ok(path) => path,
            Err(resp) => return resp,
        };
        let display_path = file_path.display().to_string();

        // Read file content
        let content = match aft_base::call_places::read_to_string(&validated_path) {
            Ok(c) => c,
            Err(e) => {
                // Keep the existing diagnostic in the text while also exposing
                // index-unmerged read failures as a structured partial result.
                sections.push(FileSection::diagnostic(format!(
                    "── {display_path} [error: {e}] ──"
                )));
                if unmerged {
                    skipped_files.push(serde_json::json!({
                        "file": display_path,
                        "reason": format!("read_error: {}", e),
                    }));
                }
                continue;
            }
        };

        // Find conflict regions
        let regions = find_conflict_regions(&content);
        crate::tool_progress::report();
        if regions.is_empty() {
            let reason = if unmerged {
                "unmerged — no conflict markers found"
            } else {
                "no complete marker region found"
            };
            sections.push(FileSection::diagnostic(format!(
                "── {display_path} [{reason}] ──"
            )));
            continue;
        }

        if unmerged {
            total_conflicts += regions.len();
            files_with_conflicts += 1;
        } else {
            possible_regions += regions.len();
        }

        files_with_regions.push(serde_json::json!({
            "file": display_path,
            "unmerged": unmerged,
            "regions": regions.iter().map(ConflictRegion::span).collect::<Vec<_>>(),
        }));
        sections.push(FileSection::from_regions(
            &display_path,
            &content,
            &regions,
            context_lines,
            unmerged,
        ));
    }

    // Put incomplete-scan warnings in the first line so readers and automated tools
    // do not mistake a partial conflict scan for a complete result.
    let mut gap_summaries = Vec::new();
    if !skipped_files.is_empty() {
        let skipped_count = skipped_files.len();
        gap_summaries.push(format!(
            "{} unmerged file{} unreadable — see skipped_files",
            skipped_count,
            if skipped_count == 1 { "" } else { "s" },
        ));
    }
    if sweep_error.is_some() {
        gap_summaries.push("marker sweep incomplete — see sweep_error".to_string());
    }
    let gap_summary = if gap_summaries.is_empty() {
        String::new()
    } else {
        format!(" ({})", gap_summaries.join("; "))
    };
    let unmerged_count = unmerged_files.len();
    let file_suffix = if unmerged_count == 1 { "" } else { "s" };
    let region_suffix = if total_conflicts == 1 { "" } else { "s" };
    let summary = if unmerged_count == 0 {
        "No merge conflicts found.".to_string()
    } else if unmerged_count == files_with_conflicts {
        format!("{unmerged_count} file{file_suffix}, {total_conflicts} conflict{region_suffix}")
    } else {
        format!("{unmerged_count} unmerged file{file_suffix}, {total_conflicts} conflict region{region_suffix}")
    };
    let header = format!("{summary}{gap_summary}\nChecked repo root: {checked_root}\n\n");
    let possible_count = sections.len() - unmerged_count;
    let possible_header = (possible_count > 0).then(|| {
        let file_suffix = if possible_count == 1 { "" } else { "s" };
        let region_suffix = if possible_regions == 1 { "" } else { "s" };
        format!("Possible leftover conflict markers: {possible_count} file{file_suffix}, {possible_regions} region{region_suffix}\n\n")
    });

    let (text, envelope) = render_conflicts(
        &header,
        sections,
        possible_header
            .as_deref()
            .map(|text| (unmerged_count, text)),
    );

    let mut data = serde_json::json!({
        "text": text,
        "file_count": files_with_conflicts,
        "conflict_count": total_conflicts,
        "unmerged_count": unmerged_files.len(),
        "checked_root": checked_root,
        "files": files_with_regions,
    });
    if let Some(data) = data.as_object_mut() {
        if let Some(envelope) = envelope {
            data.insert(
                "lines_list_envelope".to_string(),
                serde_json::json!(envelope),
            );
        }
        if !skipped_files.is_empty() {
            data.insert("complete".to_string(), serde_json::json!(false));
            data.insert(
                "skipped_files".to_string(),
                serde_json::json!(skipped_files),
            );
        }
        if let Some(sweep_error) = sweep_error {
            data.insert("complete".to_string(), serde_json::json!(false));
            data.insert("sweep_error".to_string(), serde_json::json!(sweep_error));
        }
    }

    Response::success(&req.id, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::config::Config;
    use crate::context::default_language_provider_factory;
    use crate::protocol::RawRequest;

    fn format_file_conflicts(
        path: &str,
        content: &str,
        regions: &[ConflictRegion],
        context_lines: usize,
    ) -> String {
        render_conflicts(
            "",
            vec![FileSection::from_regions(
                path,
                content,
                regions,
                context_lines,
                true,
            )],
            None,
        )
        .0
    }

    /// With a relative PATH entry, `git` must still be found relative to the
    /// project folder, where this probe has always started its child.
    #[cfg(unix)]
    #[test]
    fn relative_path_entry_finds_git_from_the_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        crate::git_probe::write_stub_git_for_test(&dir.path().join("bin"), "/stub-toplevel");
        let path = crate::git_probe::relative_bin_path_for_test();
        let toplevel = crate::git_probe::with_child_env_for_test(&[("PATH", &path)], || {
            git_toplevel(dir.path())
        })
        .unwrap();
        assert_eq!(toplevel, PathBuf::from("/stub-toplevel"));
    }

    /// A repository with a corrupt HEAD makes Git print its ordinary "not a git
    /// repository" message. That is damaged metadata, not proof of absence.
    #[test]
    fn corrupt_repository_metadata_is_a_git_failure_not_absence() {
        assert!(crate::developer_tools::git_usable());
        let dir = tempfile::tempdir().unwrap();
        crate::git_probe::init_repository_with_corrupt_head_for_test(dir.path());
        let error = git_toplevel(dir.path()).unwrap_err();
        assert!(error.starts_with("git rev-parse failed:"), "{error}");
    }

    #[test]
    fn test_find_conflict_regions_basic() {
        let content = r#"line 1
line 2
<<<<<<< HEAD
our change
=======
their change
>>>>>>> upstream/dev
line 8
"#;
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 3);
        assert_eq!(regions[0].end_line, 7);
    }

    #[test]
    fn test_find_conflict_regions_multiple() {
        let content = r#"line 1
<<<<<<< HEAD
ours 1
=======
theirs 1
>>>>>>> dev
line 7
line 8
<<<<<<< HEAD
ours 2
=======
theirs 2
>>>>>>> dev
line 14
"#;
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].start_line, 2);
        assert_eq!(regions[0].end_line, 6);
        assert_eq!(regions[1].start_line, 9);
        assert_eq!(regions[1].end_line, 13);
    }

    #[test]
    fn test_find_conflict_regions_diff3() {
        let content = r#"before
<<<<<<< HEAD
our code
||||||| base
base code
=======
their code
>>>>>>> upstream
after
"#;
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 2);
        assert_eq!(regions[0].end_line, 8);
    }

    #[test]
    fn test_find_conflict_regions_exact_marker_width_preserves_ours_underline() {
        let content = format!(
            "<<<<<<< HEAD\nTitle\n========\n{}=======\nreplacement\n>>>>>>> branch\n",
            "old text\n".repeat(45)
        );
        let regions = find_conflict_regions(&content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].separator, Some(49));
        let output = format_file_conflicts("page.txt", &content, &regions, 0);
        assert!(output.contains("── Lines 1-51 (ours: 47 lines, theirs: 1 line) ──"));
        assert!(output.contains("   3: ========\n"));
        assert!(output.contains("  49: =======\n  50: replacement\n"));
    }

    #[test]
    fn test_find_conflict_regions_exact_marker_width_matches_diff3() {
        let content = concat!(
            "<<<<<<<<< HEAD\n",
            "ours\n",
            "========\n",
            "==========\n",
            "||||||| not the base\n",
            "|||||||||| not the base\n",
            ">>>>>>> not the end\n",
            ">>>>>>>>>> not the end\n",
            "||||||||| base\n",
            "ancestor\n",
            "=========\n",
            "theirs\n",
            ">>>>>>>>> branch\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].end_line, 13);
        assert_eq!(regions[0].base_marker, Some(9));
        assert_eq!(regions[0].separator, Some(11));
        let output = format_file_conflicts("diff3.txt", content, &regions, 0);
        assert!(output.contains("── Lines 1-13 (ours: 7 lines, theirs: 1 line, base: 1 line) ──"));
    }

    #[test]
    fn test_find_conflict_regions_wider_opener_inside_ours_is_content() {
        let content = concat!(
            "before\n",
            "<<<<<<< HEAD\n",
            "<<<<<<<< example\n",
            "ours\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> branch\n",
            "after\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 2);
        assert_eq!(regions[0].separator, Some(5));
        assert_eq!(regions[0].end_line, 7);
        let output = format_file_conflicts("example.txt", content, &regions, 0);
        assert!(output.contains("── Lines 2-7 (ours: 2 lines, theirs: 1 line) ──"));
        assert!(output.contains("   3: <<<<<<<< example\n"));
    }

    #[test]
    fn test_find_conflict_regions_wider_markers_inside_theirs_are_content() {
        let content = concat!(
            "<<<<<<< HEAD\n",
            "ours\n",
            "=======\n",
            "<<<<<<<<< nested example\n",
            "theirs\n",
            ">>>>>>>>> nested example\n",
            ">>>>>>> branch\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 1);
        assert_eq!(regions[0].separator, Some(3));
        assert_eq!(regions[0].end_line, 7);
        let output = format_file_conflicts("example.txt", content, &regions, 0);
        assert!(output.contains("── Lines 1-7 (ours: 1 line, theirs: 3 lines) ──"));
    }

    #[test]
    fn test_find_conflict_regions_prefers_first_complete_opener_over_overlaps() {
        let content = concat!(
            "<<<<<<< HEAD\n",
            "<<<<<<<< nested example\n",
            "========\n",
            ">>>>>>>> nested example\n",
            "=======\n",
            "<<<<<<<<< overlapping example\n",
            "=========\n",
            ">>>>>>> branch\n",
            ">>>>>>>>> overlapping example\n",
            "<<<<<<< HEAD\n",
            "=======\n",
            ">>>>>>> branch\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].start_line, 1);
        assert_eq!(regions[0].separator, Some(5));
        assert_eq!(regions[0].end_line, 8);
        assert_eq!(regions[1].start_line, 10);
        assert_eq!(regions[1].end_line, 12);
    }

    #[test]
    fn test_find_conflict_regions_stray_wider_opener_does_not_hide_later_conflict() {
        let content = concat!(
            "<<<<<<<< example\n",
            "intro\n",
            "<<<<<<< HEAD\n",
            "ours\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> branch\n",
            "after\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 3);
        assert_eq!(regions[0].separator, Some(5));
        assert_eq!(regions[0].end_line, 7);
    }

    #[test]
    fn test_find_conflict_regions_wider_opener_and_closer_without_separator_are_content() {
        // The eight-wide pair has no eight-wide separator, so it is not a
        // conflict and must not absorb the real seven-wide one between them.
        let content = concat!(
            "<<<<<<<< example\n",
            "<<<<<<< HEAD\n",
            "<<<<<<<< nested example\n",
            "ours\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> branch\n",
            ">>>>>>>> example\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 2);
        assert_eq!(regions[0].separator, Some(5));
        assert_eq!(regions[0].end_line, 7);
    }

    #[test]
    fn test_find_conflict_regions_unclosed_opener_before_conflict_is_content() {
        let content = concat!(
            "<<<<<<< stray\n",
            "text\n",
            "<<<<<<< HEAD\n",
            "ours\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> branch\n",
            "<<<<<<< dangling\n",
        );
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, 3);
        assert_eq!(regions[0].end_line, 7);
    }

    #[test]
    fn test_find_conflict_regions_does_not_rescan_after_stray_openers() {
        let mut content = String::new();
        for width in 8..264 {
            content.push_str(&"<".repeat(width));
            content.push_str(" example\n");
        }
        content.push_str(&"ordinary text\n".repeat(4096));
        content.push_str("<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n");

        let line_count = content.lines().count();
        let mut visits = 0;
        let regions = find_conflict_regions_with_visit(&content, || visits += 1);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start_line, line_count - 4);
        assert_eq!(regions[0].end_line, line_count);
        assert!(
            visits <= 2 * line_count,
            "visited {visits} lines while scanning {line_count} input lines"
        );
    }

    #[test]
    fn test_find_conflict_regions_none() {
        let content = "no conflicts here\njust normal code\n";
        let regions = find_conflict_regions(content);
        assert_eq!(regions.len(), 0);
    }

    #[test]
    fn test_format_file_conflicts() {
        let content = r#"line 1
line 2
line 3
<<<<<<< HEAD
our change
=======
their change
>>>>>>> upstream/dev
line 9
line 10
line 11"#;
        let regions = find_conflict_regions(content);
        let output = format_file_conflicts("src/foo.ts", content, &regions, 3);

        assert!(output.contains("── src/foo.ts [1 conflict] ──"));
        assert!(output.contains("   1: line 1"));
        assert!(output.contains("   4: <<<<<<< HEAD"));
        assert!(output.contains("   5: our change"));
        assert!(output.contains("   6: ======="));
        assert!(output.contains("   7: their change"));
        assert!(output.contains("   8: >>>>>>> upstream/dev"));
        assert!(output.contains("  11: line 11"));
    }

    #[test]
    fn test_format_file_conflicts_context_clamp() {
        // Conflict at the very start of file — context shouldn't go negative
        let content = r#"<<<<<<< HEAD
ours
=======
theirs
>>>>>>> dev
line 6"#;
        let regions = find_conflict_regions(content);
        let output = format_file_conflicts("start.ts", content, &regions, 3);

        assert!(output.contains("   1: <<<<<<< HEAD"));
        assert!(output.contains("   6: line 6"));
    }

    #[test]
    fn conflicts_path_accepts_file_inside_repo() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let repo = std::fs::canonicalize(temp.path()).expect("canonicalize temp repo");
        let file = repo.join("conflicted.txt");
        std::fs::write(
            &file,
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n",
        )
        .expect("write conflicted file");

        let init = crate::effective_path::new_command("git")
            .build()
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .expect("run git init");
        assert!(init.success(), "git init failed: {init}");
        let add = crate::effective_path::new_command("git")
            .build()
            .args(["add", "conflicted.txt"])
            .current_dir(&repo)
            .status()
            .expect("run git add");
        assert!(add.success(), "git add failed: {add}");

        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(repo),
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "conflicts-file-path".to_string(),
            command: "git_conflicts".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "path": file }),
        };

        let response = handle_git_conflicts(&ctx, &req);

        assert!(
            response.success,
            "a file path inside the repo should select that repo: {:?}",
            response.data
        );
        assert_eq!(response.data["file_count"], 0);
        assert_eq!(response.data["conflict_count"], 0);
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("conflicted.txt [1 marker region]"));
    }

    #[test]
    fn test_format_plural_conflicts() {
        let content = r#"<<<<<<< HEAD
a
=======
b
>>>>>>> dev
middle
<<<<<<< HEAD
c
=======
d
>>>>>>> dev"#;
        let regions = find_conflict_regions(content);
        let output = format_file_conflicts("multi.ts", content, &regions, 1);

        assert!(output.contains("[2 conflicts]"));
    }
}
