use super::*;
use crate::test_proxy::alone;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

#[test]
fn exceptions_of_the_system_become_no_proxy_as_far_as_it_can_say_them() {
    for (system, expected) in [
        ("*.corp.example", Some(".corp.example")),
        (".corp.example", Some(".corp.example")),
        ("Intranet.Corp.Example.", Some("intranet.corp.example")),
        ("*corp.example", Some("corp.example")),
        ("intranet", Some("intranet")),
        ("build.example:8443", Some("build.example:8443")),
        ("203.0.113.7", Some("203.0.113.7")),
        ("169.254/16", Some("169.254.0.0/16")),
        ("203.0.113.0/24", Some("203.0.113.0/24")),
        ("192.168.*", Some("192.168.0.0/16")),
        ("10.1.*.*", Some("10.1.0.0/16")),
        ("172.16.5.*", Some("172.16.5.0/24")),
        ("[2001:db8::7]", Some("2001:db8::7")),
        ("2001:db8::7", Some("2001:db8::7")),
        // Nothing in NO_PROXY means these.
        ("<local>", None),
        ("<-loopback>", None),
        ("https://secure.example", None),
        ("web*.example", None),
        ("10.1*", None),
        ("*", None),
        ("*.", None),
        ("", None),
        ("a.example:port", None),
        ("10.0.0.0/33", None),
        ("10.0.0.0.0/8", None),
        // One of these would stop some programs from starting.
        ("fc00::/7", None),
        ("[2001:db8::7]:80", None),
    ] {
        assert_eq!(exception(system).as_deref(), expected, "{system}");
    }

    let local = ALWAYS_DIRECT.join(",");
    assert_eq!(no_proxy(""), local);
    // What macOS has out of the box adds nothing.
    assert_eq!(no_proxy("*.local,169.254/16"), local);
    assert_eq!(
        no_proxy("*.corp.example;<local>; 11.* a.example,A.example"),
        format!("{local},.corp.example,11.0.0.0/8,a.example")
    );
}

#[test]
fn a_command_gets_the_address_that_afts_own_connections_use() {
    if !alone("system_proxy::tests::a_command_gets_the_address_that_afts_own_connections_use") {
        return;
    }
    // A test can't change the system's settings, but a proxy looks the same from both
    // sources.
    for (setting, expected) in [
        ("proxy.test:8080", Some("http://proxy.test:8080")),
        (
            "http://name:secret@proxy.test",
            Some("http://proxy.test:80"),
        ),
        ("socks5://10.0.0.7", Some("socks5h://10.0.0.7:1080")),
        (
            "http://[2001:db8::7]:3128",
            Some("http://[2001:db8::7]:3128"),
        ),
        ("socks4://proxy.test:1080", None),
        ("http://proxy.test:port", None),
    ] {
        std::env::set_var("ALL_PROXY", setting);
        let proxy = for_target("https", "example.com", 443).unwrap();
        let address = for_commands(&proxy).map(|proxy| proxy.address);
        assert_eq!(address.as_deref(), expected, "{setting}");
    }
    // A proxy from a variable is handed on as a variable, not as the system's.
    std::env::set_var("ALL_PROXY", "proxy.test:8080");
    assert_eq!(read(), Ok(None));
}

#[test]
fn only_another_computer_with_a_private_address_is_in_the_local_network() {
    for (host, expected) in [
        ("10.0.0.7", true),
        ("192.168.1.1", true),
        ("169.254.1.1", true),
        ("fd00::7", true),
        ("fe80::7", true),
        // The sandbox of Windows leaves this computer open.
        ("127.0.0.1", false),
        ("::1", false),
        ("203.0.113.7", false),
        ("2001:db8::7", false),
    ] {
        assert_eq!(is_in_local_network(host, 8080), expected, "{host}");
    }
}

fn proxies(address: &str) -> SystemProxies {
    SystemProxies {
        http: None,
        https: Some(ProxyForCommands {
            address: address.into(),
            in_local_network: false,
        }),
        exceptions: String::new(),
    }
}

#[test]
fn many_commands_share_one_reading_and_a_later_one_sees_the_change() {
    let count = Arc::new(AtomicUsize::new(0));
    let cache = |fresh| {
        let count = count.clone();
        let reader = move || {
            let number = count.fetch_add(1, Ordering::SeqCst);
            Ok(Some(proxies(&format!("http://proxy{number}.test:80"))))
        };
        Cache::new(Box::new(reader), fresh, Duration::from_secs(60))
    };
    let same = cache(Duration::from_secs(3600));
    for _ in 0..5 {
        assert_eq!(*same.current().unwrap(), proxies("http://proxy0.test:80"));
    }
    assert_eq!(count.load(Ordering::SeqCst), 1);

    let old = cache(Duration::ZERO);
    assert_eq!(*old.current().unwrap(), proxies("http://proxy1.test:80"));
    old.current();
    wait_for_reading(&old);
    assert_eq!(
        *lock(&old.state).known.clone().unwrap(),
        proxies("http://proxy2.test:80")
    );

    // The proxy itself comes from a cache that is up to 30 seconds old.
    assert!(FRESH + Duration::from_secs(30) <= Duration::from_secs(60));
}

fn wait_for_reading(cache: &Cache) {
    let (_state, timed_out) = cache
        .ended
        .wait_timeout_while(lock(&cache.state), Duration::from_secs(5), |state| {
            state.running
        })
        .unwrap();
    assert!(!timed_out.timed_out());
}

#[test]
fn a_failed_reading_keeps_the_last_proxy_and_a_switched_off_proxy_goes() {
    let readings = Mutex::new(vec![
        Ok(None),
        Err("no answer".to_owned()),
        Ok(Some(proxies("http://proxy.test:80"))),
    ]);
    let reader = move || lock(&readings).pop().unwrap_or_else(|| panic!("no more"));
    let cache = Cache::new(Box::new(reader), Duration::ZERO, Duration::from_secs(60));
    let expected = Some(Arc::new(proxies("http://proxy.test:80")));
    assert_eq!(cache.current(), expected);
    cache.current();
    wait_for_reading(&cache);
    assert_eq!(lock(&cache.state).known, expected);
    cache.current();
    wait_for_reading(&cache);
    assert_eq!(lock(&cache.state).known, None);
    // A panic ends the reading too, instead of holding every later command.
    assert_eq!(cache.current(), None);
    wait_for_reading(&cache);
}

#[test]
fn a_system_that_never_answers_holds_up_only_the_first_command() {
    let (answer, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    let reader = move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let _ = lock(&wait).recv();
        Ok(Some(proxies("http://proxy.test:80")))
    };
    let limit = Duration::from_millis(200);
    let cache = Cache::new(Box::new(reader), Duration::from_secs(3600), limit);
    let started = Instant::now();
    assert_eq!(cache.current(), None);
    assert!(started.elapsed() >= limit);
    for _ in 0..5 {
        assert_eq!(cache.current(), None);
    }
    // The five calls together didn't wait for even one more limit each.
    assert!(started.elapsed() < 5 * limit, "{:?}", started.elapsed());
    assert_eq!(count.load(Ordering::SeqCst), 1);

    drop(answer);
    let deadline = Instant::now() + Duration::from_secs(60);
    while cache.current().is_none() {
        assert!(Instant::now() < deadline, "the late answer was lost");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_second_command_does_not_wait_behind_the_first() {
    let (release, wait) = mpsc::channel::<()>();
    let (entered, started) = mpsc::channel();
    let wait = Mutex::new(wait);
    let cache = Cache::new(
        Box::new(move || {
            entered.send(()).unwrap();
            lock(&wait).recv().unwrap();
            Ok(Some(proxies("http://proxy.test:80")))
        }),
        Duration::from_secs(3600),
        Duration::from_secs(60),
    );
    let first = cache.clone();
    let first = std::thread::spawn(move || first.current());
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let (answer, result) = mpsc::channel();
    let later = std::thread::spawn(move || answer.send(cache.current()).unwrap());
    let previous = result.recv_timeout(Duration::from_secs(2));
    release.send(()).unwrap();
    later.join().unwrap();
    assert_eq!(previous.unwrap(), None);
    assert_eq!(
        *first.join().unwrap().unwrap(),
        proxies("http://proxy.test:80")
    );
}

#[test]
fn startup_and_stale_refresh_read_in_the_background() {
    let (release, wait) = mpsc::channel::<()>();
    let (entered, started) = mpsc::channel();
    let wait = Mutex::new(wait);
    let count = AtomicUsize::new(0);
    let cache = Cache::new(
        Box::new(move || {
            let number = count.fetch_add(1, Ordering::SeqCst);
            entered.send(number).unwrap();
            lock(&wait).recv().unwrap();
            Ok(Some(proxies(&format!("http://proxy{number}.test:80"))))
        }),
        Duration::from_secs(3600),
        Duration::from_secs(60),
    );
    cache.refresh();
    assert_eq!(started.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    release.send(()).unwrap();
    wait_for_reading(&cache);
    let first = cache.current().unwrap();
    lock(&cache.state).last_ended = Some(Instant::now() - Duration::from_secs(3601));

    let lookup = cache.clone();
    let (answer, result) = mpsc::channel();
    let command = std::thread::spawn(move || answer.send(lookup.current()).unwrap());
    assert_eq!(started.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
    let previous = result.recv_timeout(Duration::from_secs(2));
    release.send(()).unwrap();
    command.join().unwrap();
    assert_eq!(previous.unwrap(), Some(first));
    wait_for_reading(&cache);
    assert_eq!(*cache.current().unwrap(), proxies("http://proxy1.test:80"));
}

/// The settings differ from computer to computer, but reading them has to work.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn the_exceptions_of_this_computer_can_be_read() {
    let list = system_exceptions().unwrap();
    println!("the exceptions of this computer: {list:?}");
}
