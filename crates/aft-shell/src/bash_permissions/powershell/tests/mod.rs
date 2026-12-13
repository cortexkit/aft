// Ported from OpenCode (packages/core/test/shell-scan/powershell-{syntax,safety,runtime}.test.ts, 5b84793fac).
// Copyright (c) 2025 opencode. MIT License; see ../../../../THIRD-PARTY-NOTICES.txt.

use super::{scan, Opaque, ScannedCommand};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{io::Write, path::PathBuf, process::Stdio};

#[derive(Deserialize)]
struct Fixture {
    input: String,
    expected: Value,
    #[serde(default)]
    supported: bool,
}

fn fixtures(jsonl: &str) -> impl Iterator<Item = Fixture> + '_ {
    jsonl
        .lines()
        .filter(|line| !line.starts_with("//"))
        .map(|line| serde_json::from_str(line).expect("valid OpenCode fixture"))
}

fn upstream_shape(result: Result<Vec<ScannedCommand>, Opaque>) -> Value {
    match result {
        Ok(commands) => {
            let commands: Vec<Value> = commands
                .into_iter()
                .map(|command| {
                    let command = command.into_text().expect("UTF-8 fixture resource");
                    let mut value = json!({
                        "resource": command.resource,
                        "words": command.words,
                        "rawWords": command.raw_words,
                        "wordEnds": command.word_ends,
                    });
                    if command.statement_head {
                        value["statementHead"] = true.into();
                    }
                    value
                })
                .collect();
            json!({"kind": "scanned", "commands": commands})
        }
        Err(reason) => json!({"kind": "opaque", "reason": match reason {
            Opaque::InvalidStructure => "invalid-structure",
            Opaque::InvalidRedirect => "invalid-redirect",
            Opaque::UnterminatedEscape => "unterminated-escape",
            Opaque::UnterminatedQuote => "unterminated-quote",
            Opaque::DynamicCommandName => "dynamic-command-name",
        }}),
    }
}

fn assert_upstream(fixtures: impl Iterator<Item = Fixture>) {
    for Fixture {
        input,
        expected,
        supported,
    } in fixtures
    {
        let result = scan(&input);
        if supported {
            assert!(result.is_ok(), "supported input: {input:?}");
        }
        assert_eq!(upstream_shape(result), expected, "input: {input:?}");
    }
}

#[test]
fn opencode_syntax() {
    assert_upstream(fixtures(include_str!("syntax.jsonl")));
}

#[test]
fn opencode_safety() {
    assert_upstream(fixtures(include_str!("safety.jsonl")));
    assert!(matches!(
        scan(&format!("Write-Output {}", "x".repeat(64 * 1024))),
        Err(Opaque::InvalidStructure)
    ));
}

#[test]
fn opencode_runtime_fixtures() {
    assert_upstream(fixtures(include_str!("runtime.jsonl")));
}

#[test]
fn retains_unpaired_utf16_escapes_in_lexical_words() {
    let commands = scan("Write-Output `u{d800}").unwrap();
    assert_eq!(commands[0].words[1], [0xd800]);
    assert!(commands.into_iter().next().unwrap().into_text().is_none());
}

fn oracle_binary() -> Option<PathBuf> {
    std::env::var_os("SHELL_SCAN_PWSH")
        .map(PathBuf::from)
        .or_else(|| which::which("pwsh").ok())
}

/// The reader's cmdlet table in the line format `cmdlet_oracle.ps1` prints.
fn cmdlet_table_lines() -> Vec<String> {
    use super::cmdlets::{Ty, BY_PROPERTY, BY_VALUE, MANDATORY, REMAINING};
    let mut lines = Vec::new();
    // `mkdir` is a function only in Windows sessions.
    for cmdlet in super::cmdlet_table::CMDLETS
        .iter()
        .filter(|cmdlet| cmdlet.name != "mkdir")
    {
        lines.push(format!("{}|{}", cmdlet.name, cmdlet.sets.join(",")));
        for param in cmdlet.params.iter().filter(|param| !param.extra) {
            let mut slots = Vec::new();
            for set in 0..cmdlet.sets.len() {
                let Some(&(_, position, flags)) =
                    param.slots.iter().find(|slot| slot.0 & (1 << set) != 0)
                else {
                    continue;
                };
                let flags: String = [
                    (MANDATORY, 'M'),
                    (BY_VALUE, 'V'),
                    (BY_PROPERTY, 'P'),
                    (REMAINING, 'R'),
                ]
                .into_iter()
                .filter(|(bit, _)| flags & bit != 0)
                .map(|(_, letter)| letter)
                .collect();
                slots.push(format!("{set}:{position}:{flags}"));
            }
            let ty = match param.ty {
                Ty::Flag => "Flag",
                Ty::Script => "Script",
                Ty::Object => "Object",
                Ty::Text => "Text",
            };
            lines.push(format!(
                "  {}|{}|{ty}|{}",
                param.name,
                param.aliases.join(","),
                slots.join(";")
            ));
        }
    }
    lines
}

#[test]
fn cmdlet_table_matches_pwsh() {
    let Some(pwsh) = oracle_binary() else {
        eprintln!("skipped PowerShell cmdlet table oracle: pwsh not found");
        return;
    };
    let names: Vec<_> = super::cmdlet_table::CMDLETS
        .iter()
        .map(|cmdlet| cmdlet.name)
        .filter(|name| *name != "mkdir")
        .collect();
    let mut child = std::process::Command::new(pwsh)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("cmdlet_oracle.ps1"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start PowerShell cmdlet oracle");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(&serde_json::to_vec(&names).unwrap())
        .expect("send cmdlet names");
    let output = child.wait_with_output().expect("wait for cmdlet oracle");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 oracle output");
    let mut live: Vec<String> = stdout.lines().map(str::to_owned).collect();
    let verbs = live.pop().expect("verb line");
    let verbs = verbs.strip_prefix("verbs|").expect("verb line");
    let missing: Vec<_> = verbs
        .split(',')
        .filter(|verb| {
            !super::heads::approved_verbs()
                .iter()
                .any(|known| known.eq_ignore_ascii_case(verb))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "verbs missing from the reader: {missing:?}"
    );
    assert_eq!(live, cmdlet_table_lines());
    println!(
        "cmdlet table matches pwsh for {} cmdlets ({} lines)",
        names.len(),
        live.len()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn review_two_runtime_oracle() {
    let Some(pwsh) = oracle_binary() else {
        eprintln!("skipped PowerShell permission runtime oracle: pwsh not found");
        return;
    };
    let output = std::process::Command::new(pwsh)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("review_two_oracle.ps1"),
        ])
        .output()
        .expect("start PowerShell permission runtime oracle");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let proof = String::from_utf8(output.stdout).expect("UTF-8 oracle output");
    assert!(
        proof.contains("11 PowerShell permission observations"),
        "{proof}"
    );
    println!("{}", proof.trim());
}

#[test]
fn opencode_runtime_oracle() {
    #[derive(Deserialize)]
    struct OracleCommand {
        name: Option<String>,
        text: String,
    }
    #[derive(Deserialize)]
    struct OracleResult {
        source: String,
        commands: Vec<OracleCommand>,
        errors: Vec<String>,
        executed: Vec<String>,
    }

    let Some(pwsh) = oracle_binary() else {
        eprintln!("skipped OpenCode's PowerShell parser oracle: pwsh not found");
        return;
    };
    let fixtures: Vec<_> = fixtures(include_str!("runtime.jsonl")).collect();
    let sources: Vec<_> = fixtures
        .iter()
        .map(|fixture| fixture.input.as_str())
        .collect();
    let mut child = std::process::Command::new(pwsh)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("oracle.ps1"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start PowerShell oracle");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(&serde_json::to_vec(&sources).unwrap())
        .expect("send fixtures");
    let output = child
        .wait_with_output()
        .expect("wait for PowerShell oracle");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let results: Vec<OracleResult> =
        serde_json::from_slice(&output.stdout).expect("read PowerShell oracle results");
    assert_eq!(results.len(), fixtures.len());

    let mut scanned = 0;
    let mut executed = 0;
    let mut failures = Vec::new();
    for (result, fixture) in results.into_iter().zip(fixtures) {
        assert_eq!(result.source, fixture.input);
        let scan = scan(&result.source);
        if fixture.supported {
            assert!(
                result.errors.is_empty(),
                "{:?}: {:?}",
                result.source,
                result.errors
            );
            assert!(scan.is_ok(), "{:?}", result.source);
        }
        let Ok(commands) = scan else { continue };
        if !result.errors.is_empty() {
            continue;
        }
        scanned += 1;
        executed += result.executed.len();
        for expected in result.commands {
            if let Some(name) = expected.name {
                if !commands.iter().any(|command| {
                    String::from_utf16(&command.words[0])
                        .is_ok_and(|word| word.eq_ignore_ascii_case(&name))
                        && command.resource == expected.text.trim()
                }) {
                    failures.push(format!(
                        "{:?}: missed parser command {:?}",
                        result.source, expected.text
                    ));
                }
            }
        }
        for name in result.executed {
            if !commands.iter().any(|command| {
                String::from_utf16(&command.words[0])
                    .is_ok_and(|word| word.eq_ignore_ascii_case(&name))
            }) {
                failures.push(format!(
                    "{:?}: missed executed command {name}",
                    result.source
                ));
            }
        }
    }
    assert!(
        scanned > 100 && executed > 100,
        "scanned {scanned} fixtures, observed {executed} probe executions"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
