//! Shared rules for commands that can ask to start a program outside the sandbox.

mod call;
mod data;
mod environment;
mod places;

pub use call::{harmless_call, CallRule, GlobalOptions, Only, Subcommand};
pub use data::PROGRAMS;
pub use environment::{EnvName, EnvRules, EnvironmentDecision, PointingKind, PointingName};
pub use places::{Location, LocationBase, LoginPlace, ServicePlace};

use std::{ffi::OsStr, path::Path};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Group {
    CodeHosts,
    Clouds,
    Infrastructure,
    Hosting,
    PasswordManagers,
    Publishing,
    ContainersAndVms,
    Mac,
    Linux,
    Administrator,
    Agents,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Broad {
    AnyFolder,
    WholeLogin,
    RunsProjectCode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutsideStore {
    None,
    MacKeychain,
    Possible,
}

#[derive(Clone, Copy, Debug)]
pub struct Invocation {
    pub name: &'static str,
    pub calls: CallRule,
    pub global_options: GlobalOptions,
    pub sign_in: &'static [Subcommand],
    /// The shim can bypass the client for arguments that cannot ask.
    pub fast_path: bool,
}

#[derive(Debug)]
pub struct Program {
    pub primary: Invocation,
    pub alias: Option<Invocation>,
    pub group: Group,
    pub own_logins: &'static [LoginPlace],
    /// Names of other rows whose own login places this program can use.
    pub uses_logins: &'static [&'static str],
    pub outside_store: OutsideStore,
    pub env: EnvRules,
    /// Calls that create a user namespace when run rootless on Linux.
    pub own_namespace: Option<CallRule>,
    pub privileged: bool,
    pub broad: &'static [Broad],
    pub service_places: &'static [ServicePlace],
    pub failure_hints: &'static [&'static str],
}

impl Program {
    pub fn offers_always(&self) -> bool {
        !self.privileged && self.group != Group::Publishing
    }

    pub fn login_places(&self) -> impl Iterator<Item = &'static LoginPlace> + '_ {
        self.own_logins.iter().chain(
            self.uses_logins
                .iter()
                .filter_map(|name| lookup(name))
                .flat_map(|entry| entry.program.own_logins),
        )
    }

    /// A login-store override is also a pointer. A program whose command sets
    /// an XDG directory must not switch to the default login store when it
    /// starts outside the sandbox.
    pub fn pointing_kind(&self, name: &str) -> Option<PointingKind> {
        if self.env.is_carrying(name) {
            return None;
        }
        self.env.pointing_kind(name).or_else(|| {
            self.login_places()
                .flat_map(|place| place.overrides)
                .find_map(|location| match location.base {
                    LocationBase::Env(key) if key == name => Some(PointingKind::Path),
                    LocationBase::EnvList(key) if key == name => Some(PointingKind::PathList),
                    LocationBase::UnixEndpoint(key) if key == name => Some(PointingKind::Endpoint),
                    _ => None,
                })
        })
    }

    pub fn can_skip_without_login(&self, macos: bool) -> bool {
        (!self.own_logins.is_empty() || !self.uses_logins.is_empty())
            && self.service_places.is_empty()
            && match self.outside_store {
                OutsideStore::None => true,
                OutsideStore::MacKeychain => !macos,
                OutsideStore::Possible => false,
            }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ProgramEntry {
    pub program: &'static Program,
    pub invocation: &'static Invocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginDecision {
    InsideCarrying,
    InsidePointing,
    InsideNoLogin,
    AskWithPointers,
    Ask,
}

impl ProgramEntry {
    pub fn asks_for_call(self, args: &[impl AsRef<str>]) -> bool {
        let has_sockets = self
            .program
            .service_places
            .iter()
            .any(ServicePlace::is_socket);
        !harmless_call(args, has_sockets) && self.invocation.calls.asks(self.invocation, args)
    }

    pub fn is_sign_in(self, args: &[impl AsRef<str>]) -> bool {
        self.invocation.is_sign_in(args)
    }

    /// Applies only after call classification and environment rules leave the
    /// answer open. `login_exists` checks metadata, not credential contents.
    pub fn skip_without_login(
        self,
        args: &[impl AsRef<str>],
        macos: bool,
        login_exists: impl FnMut(&LoginPlace) -> bool,
    ) -> bool {
        self.program.can_skip_without_login(macos)
            && !self.is_sign_in(args)
            && !self.needs_own_namespace(args)
            && !self.program.login_places().any(login_exists)
    }

    /// Whether a rootless call needs to create a Linux user namespace.
    pub fn needs_own_namespace(self, args: &[impl AsRef<str>]) -> bool {
        cfg!(target_os = "linux")
            && self.program.own_namespace.is_some_and(|rule| {
                self.invocation.global_options.has_command(args) && rule.asks(self.invocation, args)
            })
    }

    /// Once the call and user setting permit asking, check the command's
    /// environment before looking for a saved login. A pointer decision is
    /// final even if a different, default login exists.
    pub fn login_decision<'a>(
        self,
        args: &[impl AsRef<str>],
        names: impl IntoIterator<Item = (&'a str, Option<&'a OsStr>)>,
        cwd: &Path,
        macos: bool,
        closed_and_exists: impl FnMut(&Path) -> bool,
        login_exists: impl FnMut(&LoginPlace) -> bool,
    ) -> LoginDecision {
        match self
            .program
            .env
            .decide_with_pointers(names, cwd, closed_and_exists, |name| {
                self.program.pointing_kind(name)
            }) {
            EnvironmentDecision::InsideCarrying => LoginDecision::InsideCarrying,
            EnvironmentDecision::InsidePointing => LoginDecision::InsidePointing,
            EnvironmentDecision::AskWithPointers => LoginDecision::AskWithPointers,
            EnvironmentDecision::NoOverride => {
                if self.skip_without_login(args, macos, login_exists) {
                    LoginDecision::InsideNoLogin
                } else {
                    LoginDecision::Ask
                }
            }
        }
    }
}

/// A name is a primary invocation or a particular second entry, not both.
pub fn lookup(name: &str) -> Option<ProgramEntry> {
    PROGRAMS.iter().find_map(|program| {
        std::iter::once(&program.primary)
            .chain(program.alias.iter())
            .find(|entry| entry.name == name)
            .map(|invocation| ProgramEntry {
                program,
                invocation,
            })
    })
}

#[cfg(test)]
mod tests;
