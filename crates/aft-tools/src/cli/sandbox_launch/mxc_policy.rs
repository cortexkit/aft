use aft::config::SandboxMode;
use aft_db::sandbox_profile::{SandboxProfile, CARGO_HOME_FILES};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) enum Egress {
    Allow,
    #[cfg(any(test, feature = "test-hooks"))]
    Deny,
}

impl Egress {
    fn action(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            #[cfg(any(test, feature = "test-hooks"))]
            Self::Deny => "deny",
        }
    }
}

/// Compile the shared profile to the filesystem, network and UI sections of
/// the MXC 1.0 ProcessContainer request. The caller adds the process section.
pub(super) fn compile(
    profile: &SandboxProfile,
    egress: Egress,
) -> Result<Option<Value>, serde_json::Error> {
    if profile.mode == SandboxMode::Off {
        return Ok(None);
    }
    let data = &profile.data_policy;
    let mut hard_denies = profile
        .read_deny
        .iter()
        .chain(&profile.keychain_deny)
        .chain(&profile.deny_prefixes)
        .cloned()
        .collect::<BTreeSet<_>>();
    // The shared profile uses a filename prefix for Cargo. MXC has no prefix
    // selectors. Deny both supported names plus the aliases resolved during
    // credential discovery; grant only Cargo's cache directories and files.
    let cargo_homes = profile
        .deny_prefixes
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == "credentials"))
        .filter_map(|path| {
            hard_denies.insert(path.with_file_name("credentials.toml"));
            path.parent()
        })
        .collect::<Vec<_>>();

    let write_candidates = profile
        .write_allow_roots()
        .into_iter()
        .map(Path::to_path_buf)
        .chain(profile.writable_files.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut rw = write_candidates
        .iter()
        .filter(|path| !hard_denies.iter().any(|deny| under(path, deny)))
        .filter(|path| !profile.write_deny.iter().any(|deny| under(path, deny)))
        .filter(|path| {
            !profile.write_deny_nested.iter().any(|deny| {
                under(path, deny) && (profile.mode != SandboxMode::Standard || under(deny, path))
            })
        })
        .filter(|path| within_private_exception(path, &data.deny, &data.write_allow))
        .filter(|path| {
            cargo_homes
                .iter()
                .all(|home| cargo_write_allowed(path, home, &profile.writable_files))
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    let ro = profile
        .read_allow
        .iter()
        .chain(&data.read_allow)
        .chain(&data.read_files)
        .filter(|path| !hard_denies.iter().any(|deny| under(path, deny)))
        .filter(|path| {
            within_private_exception(
                path,
                &data.deny,
                data.read_allow.iter().chain(&data.read_files),
            )
        })
        .chain(
            profile
                .write_deny
                .iter()
                .chain(&profile.write_deny_nested)
                .filter(|path| {
                    // A checkout can be a read/write carve-out inside a
                    // private store. Keep its write restrictions without granting
                    // reads anywhere the checkout exception doesn't already cover.
                    write_candidates.iter().any(|grant| under(path, grant))
                        && !hard_denies.iter().any(|deny| under(path, deny))
                        && (!data.deny.iter().any(|deny| under(path, deny))
                            || (rw.iter().any(|grant| under(path, grant))
                                && within_private_exception(path, &data.deny, &data.read_allow)))
                }),
        )
        .cloned()
        .collect::<BTreeSet<_>>();
    // Give an explicit write grant priority over an identical ordinary read
    // grant. Mandatory write denies have already removed any such write grant.
    let mut ro = ro
        .into_iter()
        .filter(|path| {
            !rw.iter()
                .any(|grant| under(path, grant) && under(grant, path))
        })
        .collect::<BTreeSet<_>>();
    for home in cargo_homes {
        if rw.iter().any(|path| under(home, path))
            && !hard_denies.iter().any(|deny| under(home, deny))
            && within_private_exception(home, &data.deny, &data.read_allow)
        {
            ro.insert(home.to_path_buf());
        }
    }
    // A data-store deny overrides a broad ancestor grant but must not be
    // duplicated as an exact read or write grant, even with casing differences.
    let denied = hard_denies
        .into_iter()
        .chain(data.deny.iter().cloned())
        .collect::<BTreeSet<_>>();
    rw.retain(|grant| {
        !denied
            .iter()
            .any(|deny| under(grant, deny) && under(deny, grant))
    });
    ro.retain(|grant| {
        !denied
            .iter()
            .any(|deny| under(grant, deny) && under(deny, grant))
    });

    let ports = profile
        .loopback_tcp_connect_deny
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    Ok(Some(json!({
        "version": "1.0.0",
        "containment": "processcontainer",
        "filesystem": {
            "readwritePaths": serde_json::to_value(rw)?,
            "readonlyPaths": serde_json::to_value(ro)?,
            "deniedPaths": serde_json::to_value(denied)?,
        },
        "network": {
            "egress": {
                "default": egress.action(),
                "deny": if ports.is_empty() { vec![] } else { vec![json!({
                    "to": [{"cidr": "127.0.0.0/8"}, {"cidr": "::1/128"}],
                    "ports": ports.into_iter().map(|port| json!({"protocol": "tcp", "port": port})).collect::<Vec<_>>(),
                })] },
            },
            "ingress": {"default": "deny", "hostLoopback": "allow"},
        },
        "ui": {"disable": false},
    })))
}

/// Give a local-secret call's container the random capability that its own agent
/// pipe admits. Windows checks a container's token against the pipe separately
/// from the user's, so without this the call's own ssh can't open the pipe. The
/// name opens nothing else, and a call without local secrets adds no section.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn grant_call_capability(request: &mut Value, capability: Option<&str>) {
    if let Some(name) = capability {
        request["processContainer"] = json!({"capabilities": [name]});
    }
}

/// Let the shell use a working directory granted back inside a denied directory.
///
/// ProcessContainer honours a read/write grant beneath a denied directory, but
/// PowerShell then starts with no current location: it cannot resolve a working
/// directory whose ancestor is denied, so `$PWD` is empty and `.\program` fails.
/// `cmd.exe` is unaffected. Replace each denied ancestor of the working
/// directory's grant with denies of existing children outside its carve-outs.
/// The ancestors themselves stay ungranted.
///
/// The rewrite is skipped while another grant covers one of those ancestors,
/// because lifting the deny would then expose the ancestor through that grant.
/// Open paths down to explicit writable roots such as the shared Git store,
/// without opening ancestors of the separate task temp or exact-file grants.
/// Entries created in an ancestor after launch get only the access its own
/// permissions give.
///
/// The same applies to each explicit writable root. A worker's checkout keeps
/// its Git store in the project's main folder, which is denied; Git looks at
/// every folder on the way to the store and stops at a denied one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn open_denied_ancestors(
    filesystem: &mut Value,
    cwd: &Path,
    writable_roots: &[PathBuf],
) -> std::io::Result<()> {
    open_denied_ancestors_of(filesystem, cwd, writable_roots)?;
    for root in writable_roots {
        open_denied_ancestors_of(filesystem, root, writable_roots)?;
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn open_denied_ancestors_of(
    filesystem: &mut Value,
    path: &Path,
    writable_roots: &[PathBuf],
) -> std::io::Result<()> {
    let list = |field: &str| -> std::io::Result<BTreeSet<PathBuf>> {
        serde_json::from_value(filesystem[field].clone()).map_err(std::io::Error::other)
    };
    let rw = list("readwritePaths")?;
    let ro = list("readonlyPaths")?;
    let mut denied = list("deniedPaths")?;
    let Some(grant) = rw
        .iter()
        .filter(|grant| under(path, grant))
        .max_by_key(|grant| grant.components().count())
    else {
        return Ok(());
    };
    let Some(top) = denied
        .iter()
        .filter(|deny| under(grant, deny) && !under(deny, grant))
        .min_by_key(|deny| deny.components().count())
    else {
        return Ok(());
    };
    // Spell the ancestors as the grant does so the child entries match it.
    let ancestors = grant
        .ancestors()
        .skip(1)
        .take_while(|ancestor| under(ancestor, top))
        .collect::<Vec<_>>();
    if ancestors.iter().any(|ancestor| {
        rw.iter()
            .chain(&ro)
            .any(|other| other != grant && under(ancestor, other))
    }) {
        return Ok(());
    }
    let Some(top_dir) = ancestors.last() else {
        return Ok(());
    };
    let open_paths = rw
        .iter()
        .filter(|path| {
            *path == grant
                || writable_roots
                    .iter()
                    .any(|root| under(path, root) && under(root, path))
        })
        .collect::<Vec<_>>();
    let mut pending = vec![top_dir.to_path_buf()];
    let mut children = Vec::new();
    while let Some(ancestor) = pending.pop() {
        for entry in std::fs::read_dir(ancestor)? {
            let child = entry?.path();
            if rw.iter().chain(&ro).any(|path| under(&child, path)) {
                continue;
            }
            if open_paths.iter().any(|path| under(path, &child)) {
                pending.push(child);
            } else {
                children.push(child);
            }
        }
    }
    denied.retain(|deny| !(under(grant, deny) && !under(deny, grant)));
    denied.extend(children);
    filesystem["deniedPaths"] = serde_json::to_value(denied).map_err(std::io::Error::other)?;
    Ok(())
}

fn within_private_exception<'a>(
    path: &Path,
    denies: &[PathBuf],
    exceptions: impl IntoIterator<Item = &'a PathBuf> + Clone,
) -> bool {
    denies.iter().all(|deny| {
        !under(path, deny)
            || (!under(deny, path)
                && exceptions.clone().into_iter().any(|allow| {
                    path.starts_with(allow) && under(allow, deny) && !under(deny, allow)
                }))
    })
}

fn cargo_write_allowed(path: &Path, home: &Path, writable_files: &[PathBuf]) -> bool {
    // The credential floor keeps original spellings as well as canonical ones.
    // Compare cache paths the same way so an alias cannot cancel a valid grant.
    !under(path, home)
        || ["registry", "git"]
            .iter()
            .any(|child| under(path, &home.join(child)))
        || (writable_files.iter().any(|file| file == path)
            && CARGO_HOME_FILES.iter().any(|name| {
                let file = home.join(name);
                under(path, &file) && under(&file, path)
            }))
}

#[cfg(windows)]
use aft_base::policy_path::contains_resolved as under;

#[cfg(not(windows))]
fn under(path: &Path, parent: &Path) -> bool {
    // Let Unix fixtures exercise Windows' case-insensitive ASCII path aliases.
    let mut components = path.components();
    parent.components().all(|expected| {
        components.next().is_some_and(|actual| {
            actual
                .as_os_str()
                .eq_ignore_ascii_case(expected.as_os_str())
        })
    })
}

#[cfg(test)]
mod tests;
