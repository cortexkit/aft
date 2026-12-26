//! The proxy from the network settings of macOS or Windows, for commands that learn
//! about a proxy only from environment variables.
//!
//! AFT's own connections ask for each server (see [`crate::outbound_proxy`]). A
//! variable has to hold for every server, so this takes the proxy that AFT itself uses
//! for an ordinary address on the internet, and the settings' exceptions as far as
//! `NO_PROXY` can express them. A proxy script (PAC) could name another proxy for each
//! address. AFT doesn't run scripts, so if there is only a script, there is no proxy
//! here either.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::outbound_proxy::{for_target, Proxy, ProxyKind, ProxySource};

/// How long a reading counts before the next command requests a refresh.
const FRESH: Duration = Duration::from_secs(30);
/// How long the first command may wait for the startup reading.
const LIMIT: Duration = Duration::from_millis(250);

/// What AFT treats as local for its own connections, whatever the settings say.
/// Without these entries a command's request to its own test server would go to the
/// proxy. IPv6 networks are missing on purpose, see [`exception`].
const ALWAYS_DIRECT: [&str; 10] = [
    "localhost",
    ".localhost",
    ".local",
    "127.0.0.1",
    "::1",
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
];

/// The proxies for programs that read variables. At least one of the two is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemProxies {
    /// For `HTTP_PROXY`.
    pub http: Option<ProxyForCommands>,
    /// For `HTTPS_PROXY`.
    pub https: Option<ProxyForCommands>,
    /// For `NO_PROXY`.
    pub exceptions: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyForCommands {
    /// Such as `http://proxy.example:8080`, always without name and password.
    pub address: String,
    /// Whether it is another computer in the local network. Found out only on Windows,
    /// whose sandbox closes that network.
    pub in_local_network: bool,
}

fn cache() -> Option<&'static Arc<Cache>> {
    static CACHE: OnceLock<Arc<Cache>> = OnceLock::new();
    cfg!(any(target_os = "macos", windows))
        .then(|| CACHE.get_or_init(|| Cache::new(Box::new(read), FRESH, LIMIT)))
}

/// Start reading system proxy settings without waiting for them.
pub fn prime() {
    if let Some(cache) = cache() {
        cache.refresh();
    }
}

/// The last known settings, or `None` if unknown or no proxy is set. Only the
/// first call may wait for the initial reading. Stale settings refresh in the
/// background while commands continue using the last answer.
pub fn current() -> Option<Arc<SystemProxies>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(proxies) = lock(&FOR_TEST).clone() {
        return proxies.map(Arc::new);
    }
    cache()?.current()
}

#[cfg(any(test, feature = "test-support"))]
static FOR_TEST: Mutex<Option<Option<SystemProxies>>> = Mutex::new(None);

/// Replaces the computer's settings for the rest of this process. Call it only in a
/// test that runs in a process of its own, see [`crate::test_proxy::alone`].
#[cfg(any(test, feature = "test-support"))]
pub fn set_for_test(proxies: Option<SystemProxies>) {
    *lock(&FOR_TEST) = Some(proxies);
}

/// The error is a text for the log.
type Reading = Result<Option<SystemProxies>, String>;

fn read() -> Reading {
    let proxy = |scheme, port| {
        let proxy = for_target(scheme, "example.com", port)?;
        (proxy.source() == ProxySource::System).then(|| for_commands(&proxy))?
    };
    let (http, https) = (proxy("http", 80), proxy("https", 443));
    if http.is_none() && https.is_none() {
        return Ok(None);
    }
    Ok(Some(SystemProxies {
        http,
        https,
        exceptions: no_proxy(&system_exceptions()?),
    }))
}

/// `None` if programs can't use the proxy or AFT can't read its address.
fn for_commands(proxy: &Proxy) -> Option<ProxyForCommands> {
    let place = proxy.address();
    let address = place.to_string();
    let address = match place.kind() {
        ProxyKind::Http | ProxyKind::Https => address,
        // With `socks5h` the proxy finds the servers' addresses. In a network that
        // needs a proxy, the command often can't.
        ProxyKind::Socks5 => address.replacen("socks5://", "socks5h://", 1),
        _ => return None,
    };
    Some(ProxyForCommands {
        address,
        in_local_network: cfg!(windows) && is_in_local_network(place.host(), place.port()),
    })
}

/// Whether every address of `host` belongs to the local network. This computer itself
/// doesn't count: the Windows sandbox leaves it open.
fn is_in_local_network(host: &str, port: u16) -> bool {
    let is_local = |address: IpAddr| match address.to_canonical() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    let Ok(addresses) = (host, port).to_socket_addrs() else {
        return false;
    };
    let mut addresses = addresses.peekable();
    addresses.peek().is_some() && addresses.all(|address| is_local(address.ip()))
}

/// The value of `NO_PROXY` for a list of exceptions as macOS or Windows has it.
fn no_proxy(system: &str) -> String {
    let mut all: Vec<String> = ALWAYS_DIRECT.map(str::to_owned).to_vec();
    for part in system.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        match exception(part) {
            Some(entry) if !all.contains(&entry) => all.push(entry),
            _ => {}
        }
    }
    all.join(",")
}

/// One exception as programs understand it in `NO_PROXY`, or `None` if it can't be
/// said there: a rule for only `http` or `https`, a `*` in the middle of a name, and
/// "all names without a dot".
///
/// A name in `NO_PROXY` always includes the names below it, so a rule for exactly one
/// name becomes a little wider. An entry with a port stays as it is; programs that
/// don't know ports there ignore it.
fn exception(part: &str) -> Option<String> {
    let part = part.to_ascii_lowercase();
    let part = part.strip_suffix('/').unwrap_or(&part);
    if let Some((address, bits)) = part.split_once('/') {
        return ipv4_network(address, bits.parse().ok()?);
    }
    let address = part.strip_prefix('[').and_then(|p| p.strip_suffix(']'));
    if let Ok(address) = address.unwrap_or(part).parse::<Ipv6Addr>() {
        return Some(address.to_string());
    }
    let (host, port) = match part.split_once(':') {
        Some((host, port)) => (host, Some(port.parse::<u16>().ok()?)),
        None => (part, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if port.is_none() {
        if let Some(network) = ipv4_pattern(host) {
            return Some(network);
        }
    }
    // `*.corp.example` is `.corp.example` there. `*corp.example` also means names like
    // `mycorp.example`, which can't be said; the rest of it can.
    let host = host.strip_prefix('*').unwrap_or(host);
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if !host.bytes().all(is_name) || host.bytes().all(|byte| byte == b'.') {
        return None;
    }
    Some(match port {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// `169.254` with 16 bits, as macOS shortens it, or a whole address. An IPv6 network
/// gives `None`: Python's `httpx` fails at its start if one stands in `NO_PROXY`, so
/// that entry would break more than it helps.
fn ipv4_network(address: &str, bits: u8) -> Option<String> {
    let mut octets = [0; 4];
    for (at, part) in address.split('.').enumerate() {
        *octets.get_mut(at)? = part.parse().ok()?;
    }
    (bits <= 32).then(|| format!("{}/{bits}", Ipv4Addr::from(octets)))
}

/// Windows writes networks as patterns, such as `192.168.*` or `10.1.*.*`.
fn ipv4_pattern(host: &str) -> Option<String> {
    let start = host.trim_end_matches(".*");
    let parts = start.split('.').count();
    if start.len() == host.len() || host.split('.').count() > 4 {
        return None;
    }
    ipv4_network(start, u8::try_from(parts * 8).ok()?)
}

type Reader = Box<dyn Fn() -> Reading + Send + Sync>;

struct Cache {
    reader: Reader,
    fresh: Duration,
    limit: Duration,
    state: Mutex<State>,
    ended: Condvar,
}

#[derive(Default)]
struct State {
    /// What the last successful reading gave.
    known: Option<Arc<SystemProxies>>,
    last_ended: Option<Instant>,
    running: bool,
    first_command_seen: bool,
    failure_logged: bool,
}

impl Cache {
    fn new(reader: Reader, fresh: Duration, limit: Duration) -> Arc<Self> {
        Arc::new(Self {
            reader,
            fresh,
            limit,
            state: Mutex::default(),
            ended: Condvar::new(),
        })
    }

    fn refresh(self: &Arc<Self>) {
        let start = {
            let mut state = lock(&self.state);
            let fresh = state
                .last_ended
                .is_some_and(|ended| ended.elapsed() < self.fresh);
            if fresh || state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if start {
            self.start_reading();
        }
    }

    fn current(self: &Arc<Self>) -> Option<Arc<SystemProxies>> {
        let deadline = Instant::now() + self.limit;
        let wait_for_startup = {
            let mut state = lock(&self.state);
            !std::mem::replace(&mut state.first_command_seen, true) && state.last_ended.is_none()
        };
        self.refresh();
        let state = lock(&self.state);
        if wait_for_startup {
            let (state, _) = self
                .ended
                .wait_timeout_while(
                    state,
                    deadline.saturating_duration_since(Instant::now()),
                    |state| state.last_ended.is_none(),
                )
                .unwrap_or_else(PoisonError::into_inner);
            return state.known.clone();
        }
        state.known.clone()
    }

    /// Reads on a thread of its own, because the system's service can hang.
    fn start_reading(self: &Arc<Self>) {
        let cache = self.clone();
        let started = std::thread::Builder::new()
            .name("proxy-for-commands".into())
            .spawn(move || {
                // Without this a panic would make the reading count as running forever.
                let reading = catch_unwind(AssertUnwindSafe(|| (cache.reader)()))
                    .unwrap_or_else(|_| Err("the reading panicked".into()));
                cache.finish_reading(reading);
            });
        if let Err(error) = started {
            self.finish_reading(Err(format!("no thread to read them: {error}")));
        }
    }

    /// After an error the last known settings stay. Only the first one is logged.
    fn finish_reading(&self, reading: Reading) {
        let mut state = lock(&self.state);
        let warning = match reading {
            Ok(proxies) => {
                state.known = proxies.map(Arc::new);
                None
            }
            Err(error) => (!std::mem::replace(&mut state.failure_logged, true)).then_some(error),
        };
        state.running = false;
        state.last_ended = Some(Instant::now());
        drop(state);
        self.ended.notify_all();
        if let Some(error) = warning {
            log::warn!("the proxy settings for sandboxed commands couldn't be read: {error}");
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The list of exceptions in the network settings of macOS.
#[cfg(target_os = "macos")]
fn system_exceptions() -> Result<String, String> {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType};
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;

    let settings = SCDynamicStoreBuilder::new("aft-proxy-exceptions")
        .build()
        .ok_or("the configuration service can't be reached")?
        .get_proxies()
        .ok_or("the configuration service gave none")?;
    let list = settings
        .find(CFString::from_static_string("ExceptionsList"))
        .and_then(|list| list.downcast::<CFArray>());
    let Some(list) = list else {
        return Ok(String::new());
    };
    let items = list.iter().filter_map(|item| {
        // SAFETY: the items of a list in a system dictionary are Core Foundation
        // objects. `list` keeps the item alive while this takes its own reference.
        let item = unsafe { CFType::wrap_under_get_rule(*item) };
        Some(item.downcast::<CFString>()?.to_string())
    });
    Ok(items.collect::<Vec<_>>().join(","))
}

/// The list of exceptions in this account's network settings on Windows.
#[cfg(windows)]
fn system_exceptions() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{GlobalFree, ERROR_FILE_NOT_FOUND};
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
    };

    /// Copies the text and gives its memory back. Null counts as empty.
    ///
    /// # Safety
    ///
    /// `text` is null, or it ends with a zero, was allocated with `GlobalAlloc` and
    /// isn't used afterwards.
    unsafe fn take(text: *mut u16) -> String {
        if text.is_null() {
            return String::new();
        }
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let copy = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        GlobalFree(text.cast());
        copy
    }

    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: the function only writes into the structure that it gets.
    if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut config) } == 0 {
        let error = std::io::Error::last_os_error();
        // An account that never had such settings, for example that of a service.
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(String::new());
        }
        return Err(error.to_string());
    }
    // SAFETY: after a success each text is null or ends with a zero and belongs to the
    // caller. Each is taken once.
    let [_, _, exceptions] = unsafe {
        [
            take(config.lpszAutoConfigUrl),
            take(config.lpszProxy),
            take(config.lpszProxyBypass),
        ]
    };
    Ok(exceptions)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn system_exceptions() -> Result<String, String> {
    Ok(String::new())
}

#[cfg(test)]
#[path = "system_proxy_tests.rs"]
mod tests;
