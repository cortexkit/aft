//! GraphQL documents that `gh api` reads from a file: `-F query=@file` and
//! `--input file`.
//!
//! The file is read here as `gh` reads it a moment later. Whoever can swap it in
//! between can call the API without the shim, too.

use std::io::Read as _;

use super::*;

/// No document that only reads is this long.
const LONGEST_FILE: u64 = 1_048_576;

/// Admit only documents consisting entirely of query operations, in the command
/// line or in a file. Standard input and unknown argv forms cannot establish
/// that the actual document sent by gh is the one inspected here, so they fail
/// closed.
pub(super) fn graphql_query_is_read_only(args: &[OsString]) -> bool {
    match api_rules::inline_graphql_queries(args) {
        Some(queries) => queries.into_iter().all(graphql_document_is_read_only),
        None => documents(args)
            .is_some_and(|texts| texts.iter().all(|text| graphql_document_is_read_only(text))),
    }
}

/// The documents of the call where at least one comes from a file, or `None`
/// if one can't be read, and with it anything else the shim doesn't know.
fn documents(args: &[OsString]) -> Option<Vec<String>> {
    let mut inline: Vec<OsString> = Vec::new();
    let mut found = Vec::new();
    let mut input = None;
    let mut index = 0;
    while index < args.len() {
        let value = args[index].to_str()?;
        index += 1;
        if let Some(file) = value.strip_prefix("--input=") {
            input = Some(input.map_or(file, |_| ""));
            continue;
        }
        if value == "--input" {
            let file = args.get(index)?.to_str()?;
            index += 1;
            input = Some(input.map_or(file, |_| ""));
            continue;
        }
        let (field, separate) = match value {
            "-F" | "--field" => (args.get(index)?.to_str()?, true),
            _ => {
                let joined = value.strip_prefix("--field=");
                let short = || {
                    value
                        .strip_prefix("-F")
                        .map(|v| v.strip_prefix('=').unwrap_or(v))
                };
                (joined.or_else(short).unwrap_or_default(), false)
            }
        };
        if let Some(file) = field.strip_prefix("query=@") {
            found.push(text(file)?);
            index += usize::from(separate);
            continue;
        }
        inline.push(args[index - 1].clone());
        if separate {
            inline.push(args[index].clone());
            index += 1;
        }
    }
    if let Some(file) = input {
        // Then `gh` sends the file and puts all fields into the address.
        let body: serde_json::Map<String, Value> = serde_json::from_str(&text(file)?).ok()?;
        found.push(body.get("query")?.as_str()?.to_string());
    }
    if found.is_empty() {
        return None;
    }
    // The other arguments must be known ones, and may bring documents, too. A
    // document of its own lets the check for them pass where there is none.
    inline.extend(["-f".into(), "query={a}".into()]);
    let queries = api_rules::inline_graphql_queries(&inline)?;
    found.extend(queries.into_iter().map(str::to_string));
    Some(found)
}

/// A plain file's text. Reading standard input would take it away from `gh`.
fn text(file: &str) -> Option<String> {
    let path = Path::new(file);
    if file == "-" || path.starts_with("/dev") || path.starts_with("/proc") {
        return None;
    }
    let kind = fs::metadata(path).ok()?;
    if !kind.is_file() || kind.len() > LONGEST_FILE {
        return None;
    }
    let mut text = String::new();
    let file = fs::File::open(path).ok()?;
    file.take(LONGEST_FILE + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= LONGEST_FILE).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_from_a_file_is_read_as_gh_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let read = file("read.graphql", "query Q { viewer { login } }");
        let write = file("write.graphql", "mutation { addStar(input: {}) { a } }");
        let body = file("read.json", r#"{"query":"{ viewer { login } }"}"#);
        let change = file("write.json", r#"{"query":"mutation { a }"}"#);
        let twice = file(
            "twice.json",
            r#"{"query":"{ a }","query":"mutation { a }"}"#,
        );
        let batch = file("batch.json", r#"[{"query":"{ a }"}]"#);
        let long = file("long.graphql", &format!("{{ a }}{}", " ".repeat(1_100_000)));
        let reads = |tail: &[&str]| {
            let args: Vec<_> = ["api", "graphql"]
                .iter()
                .chain(tail)
                .map(OsString::from)
                .collect();
            graphql_query_is_read_only(&args)
        };
        let field = |file: &str| format!("query=@{file}");
        for tail in [
            &["-F", &field(&read)][..],
            &["--field", &field(&read), "--jq", ".data", "--paginate"],
            &[&format!("-F{}", field(&read))],
            &[&format!("-F={}", field(&read)), "-f", "name=value"],
            &[&format!("--field={}", field(&read)), "-F", "n=1"],
            &["--input", &body],
            &[&format!("--input={body}"), "-i"],
        ] {
            assert!(reads(tail), "{tail:?}");
        }
        let folder = dir.path().to_str().unwrap();
        for tail in [
            &["-F", &field(&write)][..],
            &["-F", &field(&read), "-f", "query=mutation { a }"],
            &["-F", &field(&read), "-F", &field(&write)],
            // Not a typed field: `gh` sends the text itself.
            &["-f", &field(&read)],
            &["-F", &field(&read), "--brand-new"],
            &["-F", &field(&read), "-F", "query[a]=b"],
            &["-F", "query=@-"],
            &["-F", "query=@/dev/stdin"],
            &["-F", &field(&long)],
            &["-F", &field(folder)],
            &["-F", &field("missing")],
            &["--input", &change],
            &["--input", &twice],
            &["--input", &batch],
            &["--input", "-"],
            &["--input", &read],
            &["--input", &body, "--input", &body],
            &["--input", &body, "-F", &field(&write)],
            &["--input"],
        ] {
            assert!(!reads(tail), "{tail:?}");
        }
    }
}
