//! Stands in for the person's `gh.exe`. It writes down what it was started with
//! and passes standard input on.

use std::ffi::OsStr;
use std::io::{Read, Write};

/// Every UTF-16 unit as a number, so nothing is lost in the record.
fn units(text: &OsStr) -> String {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<_> = text.encode_wide().map(|unit| unit.to_string()).collect();
    format!("[{}]", units.join(","))
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Which name a repository has today: the same.
    let words: Vec<_> = args.iter().filter_map(|arg| arg.to_str()).collect();
    if let ["api", endpoint, "--hostname", "github.com", "--jq", ".full_name"] = words[..] {
        println!("{}", endpoint.trim_start_matches("repos/"));
        return;
    }
    if let Some(record) = std::env::var_os("GH_SHIM_TEST_RECORD") {
        let words: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(record)
            .unwrap();
        file.write_all(format!("{}\n", words.join(" ")).as_bytes())
            .unwrap();
    }
    if let Some(record) = std::env::var_os("GH_SHIM_TEST_UNITS") {
        let args: Vec<_> = args.iter().map(|arg| units(arg)).collect();
        std::fs::write(record, format!("[{}]", args.join(","))).unwrap();
    }
    if std::env::var_os("GH_SHIM_TEST_STDIN").is_some() {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        std::io::stdout().write_all(&input).unwrap();
        eprintln!("warning");
    }
    let code = std::env::var("GH_SHIM_TEST_EXIT").map_or(73, |code| code.parse().unwrap());
    std::process::exit(code);
}
