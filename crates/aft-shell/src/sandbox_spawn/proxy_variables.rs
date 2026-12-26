//! The company proxy for commands in the sandbox.
//!
//! A sandboxed command gets only a few of AFT's own environment variables. Without the
//! proxy variables it couldn't reach the internet in a network that needs a proxy, so
//! these are handed on too, but never with a name and password in them: the sandbox is
//! there to keep logins away from the command. If none of them is set, the command gets
//! the proxy from the network settings of macOS or Windows, as AFT itself does.

use std::collections::HashMap;
use std::ffi::OsString;
use std::net::Ipv6Addr;
use std::process::Command;

use super::{ChildEnvironment, SpawnPlan};
use aft_base::system_proxy::{self, ProxyForCommands};

const PROXY: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];
const EXCEPTIONS: [&str; 2] = ["NO_PROXY", "no_proxy"];

/// The names that AFT may set for a command. One that the request sets itself, in
/// either spelling, is the request's: programs differ in which spelling they prefer.
fn names(request: &HashMap<String, String>) -> impl Iterator<Item = &'static str> + '_ {
    PROXY
        .into_iter()
        .chain(EXCEPTIONS)
        // Windows doesn't tell the two spellings apart.
        .filter(|name| !cfg!(windows) || name.starts_with(|c: char| c.is_ascii_uppercase()))
        .filter(|name| !request.keys().any(|key| key.eq_ignore_ascii_case(name)))
}

/// What a sandbox leaves open of the local network.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalNetwork {
    Open,
    /// The Windows sandbox closes it, except for this computer itself.
    Closed,
}

/// [`add_in`] for a command without a system sandbox around it.
pub(crate) fn add(environment: &mut ChildEnvironment, request: &HashMap<String, String>) {
    add_in(environment, request, LocalNetwork::Open);
}

/// [`add_in`] for a command that the system's sandbox holds.
pub(crate) fn add_for_launcher(
    environment: &mut ChildEnvironment,
    request: &HashMap<String, String>,
) {
    let local_network = if cfg!(windows) {
        LocalNetwork::Closed
    } else {
        LocalNetwork::Open
    };
    add_in(environment, request, local_network);
}

/// Adds the proxy variables of AFT's own environment, without name and password, or
/// the proxy from the computer's network settings if AFT has no such variable.
fn add_in(
    environment: &mut ChildEnvironment,
    request: &HashMap<String, String>,
    local_network: LocalNetwork,
) {
    let removed = crate::shell_env_provider::removals(request);
    let is_removed = |name: &str| removed.iter().any(|key| key.eq_ignore_ascii_case(name));
    for name in names(request).filter(|name| !is_removed(name)) {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        if EXCEPTIONS.contains(&name) {
            environment.insert(name.into(), value);
        } else if let Some(address) = value.to_str().and_then(without_sign_in) {
            environment.insert(name.into(), OsString::from(address));
        }
    }

    // One variable is enough: whoever sets or removes one has decided about the proxy.
    let is_decided = |name: &str| {
        is_removed(name)
            || request.keys().any(|key| key.eq_ignore_ascii_case(name))
            || own_value(name).is_some()
    };
    if !PROXY.into_iter().any(is_decided) {
        add_from_system(
            environment,
            names(request).filter(|name| !is_removed(name)),
            local_network,
        );
    }
}

/// A variable of AFT's own. An empty one counts as not set, as for AFT's connections.
fn own_value(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.to_string_lossy().trim().is_empty())
}

/// HTTP and HTTPS each get their own proxy from the system. `ALL_PROXY` would also
/// mean connections that the system names no proxy for.
fn add_from_system(
    environment: &mut ChildEnvironment,
    names: impl Iterator<Item = &'static str>,
    local_network: LocalNetwork,
) {
    let Some(system) = system_proxy::current() else {
        return;
    };
    // A proxy that the sandbox closes helps nobody, but its address would break the
    // commands that reach the internet without it.
    let open = |proxy: &Option<ProxyForCommands>| {
        let proxy = proxy.as_ref()?;
        let is_closed = proxy.in_local_network && local_network == LocalNetwork::Closed;
        (!is_closed).then(|| OsString::from(&proxy.address))
    };
    let (http, https) = (open(&system.http), open(&system.https));
    if http.is_none() && https.is_none() {
        return;
    }
    for name in names {
        let value = match name {
            "HTTP_PROXY" | "http_proxy" => http.clone(),
            "HTTPS_PROXY" | "https_proxy" => https.clone(),
            "NO_PROXY" | "no_proxy" => {
                // AFT's own exceptions count for the system's proxy, too.
                let own = own_value(name).or_else(|| EXCEPTIONS.into_iter().find_map(own_value));
                let mut all = own.map_or_else(OsString::new, |mut own| {
                    own.push(",");
                    own
                });
                all.push(&system.exceptions);
                Some(all)
            }
            _ => None,
        };
        if let Some(value) = value {
            environment.insert(name.into(), value);
        }
    }
}

/// Takes out what [`add_in`] has added.
pub(crate) fn remove(environment: &mut ChildEnvironment, request: &HashMap<String, String>) {
    let names: Vec<_> = names(request).collect();
    environment.retain(|key, _| !names.iter().any(|name| key.eq_ignore_ascii_case(name)));
}

/// The command's environment for a build server, without the proxy of this computer's
/// network. The build server stands in another one.
pub(crate) fn environment_for_build_server(
    plan: &SpawnPlan,
    request: &HashMap<String, String>,
) -> ChildEnvironment {
    let mut environment = super::approved_environment_for_plan(plan, request);
    remove(&mut environment, request);
    environment
}

/// [`remove`] for a command that uses AFT's own proxy for Git. Git would leave that
/// proxy out for the servers in `NO_PROXY`, and then it has no login. A command
/// outside the sandbox keeps what it inherits.
pub(crate) fn remove_from_command(
    plan: &SpawnPlan,
    command: &mut Command,
    request: &HashMap<String, String>,
) {
    if !matches!(plan.policy(), SpawnPlan::Unsandboxed) {
        for name in names(request) {
            command.env_remove(name);
        }
    }
}

/// The proxy's address without everything before the `@`, or `None` if the value can't
/// be read as an address. Only parts that were understood are written again, so a login
/// in an odd spelling can't slip through.
fn without_sign_in(value: &str) -> Option<String> {
    let value = value.trim();
    let (scheme, rest) = match value.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, value),
    };
    let is_known = |scheme: &str| {
        [
            "http", "https", "socks", "socks4", "socks4a", "socks5", "socks5h",
        ]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
    };
    if !scheme.is_none_or(is_known) {
        return None;
    }
    // The last sign, because people forget to encode one in a password.
    let place = rest.rsplit_once('@').map_or(rest, |(_, place)| place);
    let place = place.split(['/', '?', '#']).next()?;
    let (host, port) = match place.strip_prefix('[') {
        Some(rest) => {
            let (address, port) = rest.split_once(']')?;
            address.parse::<Ipv6Addr>().ok()?;
            (format!("[{address}]"), port)
        }
        None => {
            let end = place.find(':').unwrap_or(place.len());
            let (name, port) = place.split_at(end);
            let is_name = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
            if name.is_empty() || !name.bytes().all(is_name) {
                return None;
            }
            (name.to_owned(), port)
        }
    };
    let port = match port.strip_prefix(':') {
        Some(digits) if digits.bytes().all(|byte| byte.is_ascii_digit()) => {
            let port = digits.parse::<u16>().ok().filter(|port| *port != 0)?;
            format!(":{port}")
        }
        None if port.is_empty() => String::new(),
        _ => return None,
    };
    let scheme = scheme.map(|scheme| format!("{scheme}://"));
    Some(format!("{}{host}{port}", scheme.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::test_proxy::alone;
    use std::ffi::OsStr;

    #[test]
    fn an_address_loses_its_sign_in_and_nothing_unreadable_is_kept() {
        for (value, expected) in [
            ("http://proxy.test:8080", "http://proxy.test:8080"),
            (
                "http://name:secret@proxy.test:8080/",
                "http://proxy.test:8080",
            ),
            (
                "HTTP://NAME:SECRET@Proxy.Test:8080",
                "HTTP://Proxy.Test:8080",
            ),
            (
                "http://na%40me:se%3Acret%2F@proxy.test",
                "http://proxy.test",
            ),
            ("name:secret@proxy.test:8080", "proxy.test:8080"),
            ("proxy.test:8080", "proxy.test:8080"),
            (
                "socks5h://name:secret@proxy.test:1080",
                "socks5h://proxy.test:1080",
            ),
            ("http://name:se@cr/et@10.0.0.7:3128", "http://10.0.0.7:3128"),
            (
                "http://name:secret@[2001:db8::7]:3128",
                "http://[2001:db8::7]:3128",
            ),
            (" http://name@proxy.test:80 ", "http://proxy.test:80"),
            (
                "http://proxy.test:80/?key=secret#secret",
                "http://proxy.test:80",
            ),
        ] {
            assert_eq!(without_sign_in(value).as_deref(), Some(expected), "{value}");
        }
        for value in [
            "",
            "http://",
            "http://name:secret@",
            // The sign before the host is encoded, so where the login ends isn't clear.
            "http://name:secret%40proxy.test:8080",
            "http://name:secret:proxy.test:8080",
            "name:secret://proxy.test",
            "secret://proxy.test",
            "http://proxy.test:secret",
            "http://proxy.test:+80",
            "http://proxy.test:0",
            "http://proxy.test:65536",
            "http://name secret proxy.test",
            "http://[secret]:80",
            "http://[2001:db8::7]secret",
        ] {
            assert_eq!(without_sign_in(value), None, "{value}");
        }
    }

    #[test]
    fn a_sandboxed_command_gets_the_proxy_of_afts_environment() {
        if !alone("sandbox_spawn::proxy_variables::tests::a_sandboxed_command_gets_the_proxy_of_afts_environment")
        {
            return;
        }
        system_proxy::set_for_test(None);
        let run = |request: &HashMap<String, String>| {
            let plan = SpawnPlan::Unenforced {
                mode: crate::config::SandboxMode::Credentials,
                worker_gh_fence: false,
            };
            let environment = super::super::isolated_environment_for_plan(&plan, request).unwrap();
            let value = |name: &str| {
                let value = environment.get(OsStr::new(name))?;
                Some(value.to_str().unwrap().to_owned())
            };
            ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"].map(value)
        };
        let nothing = HashMap::new();
        assert_eq!(run(&nothing), [const { None }; 4]);

        std::env::set_var("HTTPS_PROXY", "http://name:secret@proxy.test:8080");
        std::env::set_var("HTTP_PROXY", "http://name:secret%40proxy.test:8080");
        std::env::set_var("NO_PROXY", "a.test, *.b.test;10.0.0.0/8");
        assert_eq!(
            run(&nothing),
            [
                Some("http://proxy.test:8080".into()),
                None,
                None,
                Some("a.test, *.b.test;10.0.0.0/8".into())
            ]
        );
        // What the command's own settings say counts, in every spelling.
        let own = HashMap::from([("https_proxy".to_owned(), "http://own.test:1".to_owned())]);
        assert_eq!(run(&own)[0], None);

        #[cfg(unix)]
        {
            std::env::set_var("https_proxy", "name:secret@lower.test:8080");
            let mut environment = ChildEnvironment::new();
            add(&mut environment, &nothing);
            let lower = environment.get(OsStr::new("https_proxy"));
            assert_eq!(lower, Some(&OsString::from("lower.test:8080")));
            let all = format!("{environment:?}");
            assert!(!all.contains("secret"), "{all}");
            remove(&mut environment, &nothing);
            assert!(environment.is_empty(), "{environment:?}");
        }
    }

    fn from_system(address: &str, in_local_network: bool) -> system_proxy::SystemProxies {
        let proxy = |scheme: &str| ProxyForCommands {
            address: format!("{scheme}://{address}"),
            in_local_network,
        };
        system_proxy::SystemProxies {
            http: Some(proxy("socks5h")),
            https: Some(proxy("http")),
            exceptions: "localhost,.corp.test".into(),
        }
    }

    const NAMES: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"];

    fn values(environment: &ChildEnvironment) -> [Option<&str>; 4] {
        NAMES.map(|name| environment.get(OsStr::new(name))?.to_str())
    }

    fn added(request: &HashMap<String, String>, network: LocalNetwork) -> ChildEnvironment {
        let mut environment = ChildEnvironment::new();
        add_in(&mut environment, request, network);
        environment
    }

    const FROM_SYSTEM: [Option<&str>; 4] = [
        Some("http://proxy.test:8080"),
        Some("socks5h://proxy.test:8080"),
        None,
        Some("localhost,.corp.test"),
    ];

    #[test]
    fn without_variables_a_sandboxed_command_gets_the_proxy_of_the_computers_settings() {
        if !alone("sandbox_spawn::proxy_variables::tests::without_variables_a_sandboxed_command_gets_the_proxy_of_the_computers_settings")
        {
            return;
        }
        system_proxy::set_for_test(Some(from_system("proxy.test:8080", false)));
        let nothing = HashMap::new();
        let sandboxed = SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Credentials,
            worker_gh_fence: false,
        };
        let environment =
            super::super::isolated_environment_for_plan(&sandboxed, &nothing).unwrap();
        assert_eq!(values(&environment), FROM_SYSTEM);
        #[cfg(unix)]
        for name in NAMES {
            let lower = name.to_ascii_lowercase();
            assert_eq!(
                environment.get(OsStr::new(&lower)),
                environment.get(OsStr::new(name)),
                "{lower}"
            );
        }

        // A build server stands in another network.
        let environment = environment_for_build_server(&sandboxed, &nothing);
        assert_eq!(values(&environment), [None; 4]);
        // A command outside the sandbox inherits AFT's variables, and nothing else.
        let mut command = Command::new("true");
        super::super::apply_sandbox_environment(&SpawnPlan::Unsandboxed, &mut command, &nothing);
        assert_eq!(command.get_envs().count(), 0);

        // A change of the settings counts for the next command.
        system_proxy::set_for_test(None);
        assert!(added(&nothing, LocalNetwork::Open).is_empty());
    }

    #[test]
    fn whoever_sets_or_removes_a_proxy_variable_gets_nothing_from_the_system() {
        if !alone("sandbox_spawn::proxy_variables::tests::whoever_sets_or_removes_a_proxy_variable_gets_nothing_from_the_system")
        {
            return;
        }
        system_proxy::set_for_test(Some(from_system("proxy.test:8080", false)));
        let nothing = HashMap::new();
        let request = |name: &str, value: &str| HashMap::from([(name.into(), value.into())]);
        for own in [
            request("https_proxy", "http://own.test:1"),
            request("ALL_PROXY", ""),
            request(crate::shell_env_provider::REMOVALS_ENV, r#"["HTTP_PROXY"]"#),
        ] {
            assert!(added(&own, LocalNetwork::Open).is_empty(), "{own:?}");
        }
        // The command's own exceptions replace only those of the system.
        let environment = added(&request("no_proxy", "own.test"), LocalNetwork::Open);
        let mut expected = FROM_SYSTEM;
        expected[3] = None;
        assert_eq!(values(&environment), expected);

        // AFT's own exceptions count for the system's proxy too, in both spellings.
        std::env::set_var("NO_PROXY", "a.test");
        let environment = added(&nothing, LocalNetwork::Open);
        expected[3] = Some("a.test,localhost,.corp.test");
        assert_eq!(values(&environment), expected);
        #[cfg(unix)]
        assert_eq!(
            environment.get(OsStr::new("no_proxy")),
            environment.get(OsStr::new("NO_PROXY"))
        );

        // An empty variable counts as not set. One that can't be handed on is set.
        std::env::set_var("HTTP_PROXY", " ");
        assert_eq!(values(&added(&nothing, LocalNetwork::Open)), expected);
        std::env::set_var("HTTP_PROXY", "http://name:secret%40proxy.test:8080");
        assert_eq!(
            values(&added(&nothing, LocalNetwork::Open)),
            [None, None, None, Some("a.test")]
        );
    }

    #[test]
    fn a_proxy_that_the_sandbox_closes_is_not_handed_on() {
        if !alone("sandbox_spawn::proxy_variables::tests::a_proxy_that_the_sandbox_closes_is_not_handed_on")
        {
            return;
        }
        let nothing = HashMap::new();
        system_proxy::set_for_test(Some(from_system("10.0.0.7:8080", true)));
        assert!(added(&nothing, LocalNetwork::Closed).is_empty());
        assert!(!added(&nothing, LocalNetwork::Open).is_empty());
        system_proxy::set_for_test(Some(from_system("proxy.test:8080", false)));
        assert_eq!(values(&added(&nothing, LocalNetwork::Closed)), FROM_SYSTEM);
    }
}
