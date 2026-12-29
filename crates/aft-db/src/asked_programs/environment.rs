use std::ffi::OsStr;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvName {
    Exact(&'static str),
    Prefix(&'static str),
}

impl EnvName {
    pub fn matches(self, name: &str) -> bool {
        match self {
            Self::Exact(exact) => name == exact,
            Self::Prefix(prefix) => name.starts_with(prefix),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointingKind {
    Path,
    PathList,
    /// A Unix socket path or `unix://` URI, or an `ssh://` endpoint.
    Endpoint,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointingName {
    pub name: &'static str,
    pub kind: PointingKind,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EnvRules {
    pub carrying: &'static [EnvName],
    pub pointing: &'static [PointingName],
    pub choosing: &'static [&'static str],
    pub inherits: &'static [EnvRules],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvironmentDecision {
    NoOverride,
    InsideCarrying,
    InsidePointing,
    AskWithPointers,
}

impl EnvRules {
    pub const NONE: Self = Self {
        carrying: &[],
        pointing: &[],
        choosing: &[],
        inherits: &[],
    };

    pub fn is_carrying(&self, name: &str) -> bool {
        self.carrying.iter().any(|rule| rule.matches(name))
            || self.inherits.iter().any(|rule| rule.is_carrying(name))
    }

    pub fn pointing_kind(&self, name: &str) -> Option<PointingKind> {
        self.pointing
            .iter()
            .find(|rule| rule.name == name)
            .map(|rule| rule.kind)
            .or_else(|| {
                self.inherits
                    .iter()
                    .find_map(|rule| rule.pointing_kind(name))
            })
    }

    pub fn is_choosing(&self, name: &str) -> bool {
        self.choosing.contains(&name) || self.inherits.iter().any(|rule| rule.is_choosing(name))
    }

    /// Use the command's final set of names, excluding removals and inherited
    /// base names not set by the command. A present name can have no value in
    /// the request (carrying names in particular never send their values).
    /// `closed_and_exists` checks an absolute path against this command's
    /// sandbox, including aliases. It must not infer closure from the presence
    /// of the pointing name itself.
    pub fn decide<'a>(
        &self,
        names: impl IntoIterator<Item = (&'a str, Option<&'a OsStr>)>,
        cwd: &Path,
        closed_and_exists: impl FnMut(&Path) -> bool,
    ) -> EnvironmentDecision {
        self.decide_with_pointers(names, cwd, closed_and_exists, |name| {
            self.pointing_kind(name)
        })
    }

    pub(super) fn decide_with_pointers<'a>(
        &self,
        names: impl IntoIterator<Item = (&'a str, Option<&'a OsStr>)>,
        cwd: &Path,
        mut closed_and_exists: impl FnMut(&Path) -> bool,
        point: impl Fn(&str) -> Option<PointingKind>,
    ) -> EnvironmentDecision {
        let mut pointers = Vec::new();
        for (name, value) in names {
            if self.is_carrying(name) {
                return EnvironmentDecision::InsideCarrying;
            }
            if let Some(kind) = point(name) {
                pointers.push((kind, value));
            }
        }
        if pointers.is_empty() {
            return EnvironmentDecision::NoOverride;
        }
        let mut closed = |path: &Path| {
            !path.as_os_str().is_empty()
                && if path.is_absolute() {
                    closed_and_exists(path)
                } else {
                    closed_and_exists(&cwd.join(path))
                }
        };
        if pointers.into_iter().all(|(kind, value)| {
            value.is_some_and(|value| match kind {
                PointingKind::Path => closed(Path::new(value)),
                PointingKind::PathList => {
                    !value.is_empty() && std::env::split_paths(value).all(|path| closed(&path))
                }
                PointingKind::Endpoint => {
                    ssh_endpoint(value) || unix_endpoint(value).is_some_and(&mut closed)
                }
            })
        }) {
            EnvironmentDecision::AskWithPointers
        } else {
            EnvironmentDecision::InsidePointing
        }
    }
}

fn ssh_endpoint(value: &OsStr) -> bool {
    value
        .to_str()
        .and_then(|value| value.strip_prefix("ssh://"))
        .is_some_and(|rest| {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let host = authority.rsplit('@').next().unwrap_or_default();
            !host.is_empty()
                && !host.starts_with(':')
                && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
        })
}

pub(super) fn unix_endpoint(value: &OsStr) -> Option<&Path> {
    let path = Path::new(
        value
            .to_str()
            .and_then(|s| s.strip_prefix("unix://"))
            .map_or(value, OsStr::new),
    );
    path.is_absolute().then_some(path)
}
