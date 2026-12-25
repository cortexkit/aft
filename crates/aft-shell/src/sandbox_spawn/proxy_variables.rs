//! The company proxy for commands in the sandbox.
//!
//! A sandboxed command gets only a few of AFT's own environment variables. Without the
//! proxy variables it couldn't reach the internet in a network that needs a proxy, so
//! these are handed on too, but never with a name and password in them: the sandbox is
//! there to keep logins away from the command.

use std::collections::HashMap;
use std::ffi::OsString;
use std::net::Ipv6Addr;
use std::process::Command;

use super::{ChildEnvironment, SpawnPlan};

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

/// Adds the proxy variables of AFT's own environment, without name and password.
pub(crate) fn add(environment: &mut ChildEnvironment, request: &HashMap<String, String>) {
    let removed = crate::shell_env_provider::removals(request);
    for name in names(request) {
        if removed.iter().any(|key| key.eq_ignore_ascii_case(name)) {
            continue;
        }
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        if EXCEPTIONS.contains(&name) {
            environment.insert(name.into(), value);
        } else if let Some(address) = value.to_str().and_then(without_sign_in) {
            environment.insert(name.into(), OsString::from(address));
        }
    }
}

/// Takes out what [`add`] has added.
pub(crate) fn remove(environment: &mut ChildEnvironment, request: &HashMap<String, String>) {
    let names: Vec<_> = names(request).collect();
    environment.retain(|key, _| !names.iter().any(|name| key.eq_ignore_ascii_case(name)));
}

/// The command's environment for a build server, without the proxy of this computer's
/// network. The build server stands in another one.
#[cfg(unix)]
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
}
