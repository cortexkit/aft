use std::fs;

use tokio::net::TcpStream;

use crate::document_tools_test::{office, slides, xlsx_with_rows, W};

use super::super::module_process::Module;
use super::*;

#[derive(Clone, Copy, Debug)]
enum Document {
    Word,
    Excel,
}

const DOCUMENTS: [Document; 2] = [Document::Word, Document::Excel];

impl Document {
    fn name(self) -> &'static str {
        match self {
            Self::Word => "notes.docx",
            Self::Excel => "notes.xlsx",
        }
    }

    fn line(self, text: &str) -> String {
        match self {
            Self::Word => text.into(),
            Self::Excel => format!("| 1 | {text} |"),
        }
    }

    fn appended(self) -> &'static str {
        match self {
            Self::Word => "Appendix beacon.",
            Self::Excel => "| 3 | Appendix beacon. |",
        }
    }

    fn bytes(self, text: &str, formatted: bool) -> Vec<u8> {
        self.bytes_with_tail(text, "Orange lantern.", formatted)
    }

    fn bytes_with_tail(self, text: &str, tail: &str, formatted: bool) -> Vec<u8> {
        match self {
            Self::Word => {
                let style = if formatted {
                    "<w:rPr><w:b/></w:rPr>"
                } else {
                    ""
                };
                office(
                    "wordprocessingml.document",
                    &format!(
                        r#"<w:document xmlns:w="{W}"><w:body>
                        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Field notes</w:t></w:r></w:p>
                        <w:p><w:r>{style}<w:t>{text}</w:t></w:r></w:p>
                        <w:p><w:r><w:t>{tail}</w:t></w:r></w:p>
                        </w:body></w:document>"#
                    ),
                    &[],
                )
            }
            Self::Excel => {
                let style = if formatted {
                    r#" ht="37" customHeight="1""#
                } else {
                    ""
                };
                xlsx_with_rows(&format!(
                    r#"<row r="1"{style}><c r="A1" t="inlineStr"><is><t>{text}</t></is></c></row>
                       <row r="2"><c r="A2" t="inlineStr"><is><t>{tail}</t></is></c></row>"#
                ))
            }
        }
    }

    fn assert_formatting(self, bytes: &[u8]) {
        use std::io::{Cursor, Read};
        let (part, style) = match self {
            Self::Word => ("content/main.xml", "<w:b/>"),
            Self::Excel => ("xl/worksheets/sheet1.xml", r#"ht="37""#),
        };
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        archive
            .by_name(part)
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains(style), "office save was overwritten: {xml}");
    }
}

const BEFORE: &str = "A violet compass.";
const AFTER: &str = "A golden compass.";

struct Session {
    stream: TcpStream,
    _module: Module,
    _home: tempfile::TempDir,
    root: tempfile::TempDir,
    corr: u64,
}

impl Session {
    async fn start(harness: &str, config: Value, seed: impl FnOnce(&Path)) -> Self {
        Self::start_at(mutations::project_with_history(), harness, config, seed).await
    }

    async fn start_at(
        root: tempfile::TempDir,
        harness: &str,
        config: Value,
        seed: impl FnOnce(&Path),
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        seed(root.path());
        let storage = home.path().join("storage");
        fs::create_dir(&storage).unwrap();
        let (module, mut stream) = Module::start(home.path(), root.path(), &storage, "60000").await;
        let hashline = config["edit_mode"] == "hashline";
        bind_chat_configured(
            &mut stream,
            root.path(),
            CH,
            410,
            harness,
            "head",
            "personal-test",
            config,
        )
        .await;
        if hashline {
            request_head_catalog(&mut stream, CH, 411).await;
        }
        Self {
            stream,
            _module: module,
            _home: home,
            root,
            corr: 410,
        }
    }

    /// The last lines that AFT logged, for a failure that only says what is missing.
    #[cfg(unix)]
    fn log_tail(&self) -> String {
        let logs = fs::read_dir(self._home.path().join("storage/logs"));
        let text: String = logs
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| fs::read_to_string(file.path()).ok())
            .collect();
        let lines: Vec<_> = text.lines().collect();
        lines[lines.len().saturating_sub(80)..].join("\n")
    }

    async fn send(&mut self, tool: &str, args: Value) -> u64 {
        self.corr += 2;
        send(&mut self.stream, self.corr, tool, args, None).await;
        self.corr
    }

    async fn ask(&mut self, corr: u64, permission: &str) -> (u64, Value) {
        let (reverse, ask) = question(&mut self.stream).await;
        assert_eq!(ask["in_reply_to"], corr, "{ask}");
        assert_eq!(ask["call_key"], format!("personal-{corr}"), "{ask}");
        assert_eq!(ask["permission"], permission, "{ask}");
        (reverse, ask)
    }

    async fn reply(&mut self, corr: u64, success: bool) -> Frame {
        // A second question instead of the terminal reply fails here.
        let frame = terminal(&mut self.stream, corr).await;
        assert_eq!(
            tool_result_is_error(&frame),
            !success,
            "{}",
            tool_result_text(&frame)
        );
        frame
    }

    async fn read(&mut self, doc: Document) -> String {
        let corr = self.send("read", json!({"path":doc.name()})).await;
        let (ask, _) = self.ask(corr, "read").await;
        allow(&mut self.stream, ask).await;
        tool_result_text(&self.reply(corr, true).await)
    }

    async fn no_history(&mut self) {
        let corr = self.send("safety", json!({"op":"undo"})).await;
        let frame = self.reply(corr, false).await;
        let body = tool_result_body(&frame).to_string();
        assert!(
            body.to_lowercase().contains("no undo") || body.contains("no_undo_history"),
            "{body}"
        );
    }

    async fn finish(&mut self) {
        send_connection_goodbye(&mut self.stream).await;
    }
}

fn assert_diff(ask: &Value, doc: Document, fragments: &[&str]) {
    assert_path(ask, doc);
    let diff = ask["metadata"]["diff"]
        .as_str()
        .unwrap_or_else(|| panic!("missing document diff: {ask}"));
    for fragment in fragments {
        assert!(diff.contains(fragment), "missing {fragment:?} in {diff}");
    }
}

fn assert_path(ask: &Value, doc: Document) {
    assert_question_path(ask, doc.name());
}

fn assert_question_path(ask: &Value, name: &str) {
    assert!(
        ask["patterns"].as_array().unwrap().iter().any(|path| {
            path.as_str()
                .is_some_and(|path| Path::new(path).ends_with(name))
        }),
        "{ask}"
    );
}

fn replace(old: &str, new: &str) -> Value {
    json!({"oldString":old,"newString":new})
}

#[derive(Clone, Copy, Debug)]
enum Edit {
    One,
    Batch,
    Append,
    Patch,
    MixedPatch,
    Tags,
}

impl Edit {
    async fn arguments(self, session: &mut Session, doc: Document) -> (&'static str, Value) {
        let name = doc.name();
        let before = doc.line(BEFORE);
        let after = doc.line(AFTER);
        match self {
            Self::One => (
                "edit",
                json!({"path":name,"edits":[replace("violet","golden")]}),
            ),
            Self::Batch => (
                "edit",
                json!({"path":name,"edits":[replace("violet","golden"), replace("Orange","Teal")]}),
            ),
            Self::Append => (
                "edit",
                json!({"path":name,"appendContent":format!("{}\n", doc.appended())}),
            ),
            Self::Patch | Self::MixedPatch => {
                let side = if matches!(self, Self::MixedPatch) {
                    "*** Update File: side.txt\n@@\n-side before\n+side after\n"
                } else {
                    ""
                };
                (
                    "patch",
                    json!({"patchText":format!("*** Begin Patch\n{side}*** Update File: {name}\n@@\n-{before}\n+{after}\n*** End Patch")}),
                )
            }
            Self::Tags => {
                let read = session.read(doc).await;
                let header = read
                    .lines()
                    .find(|line| {
                        line.strip_prefix('[')
                            .and_then(|line| line.strip_suffix(']'))
                            .and_then(|line| line.rsplit_once('#'))
                            .is_some_and(|(path, _)| Path::new(path).ends_with(name))
                    })
                    .unwrap_or_else(|| panic!("missing line tag: {read}"));
                let line = read
                    .lines()
                    .find(|line| line.ends_with(&before))
                    .unwrap_or_else(|| panic!("missing {before}: {read}"));
                let digits: String = line
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                let number: usize = digits
                    .parse()
                    .unwrap_or_else(|_| panic!("missing line number: {line}"));
                (
                    "edit",
                    json!({"patch":format!("{header}\nPUT {number}:\n+{after}\n")}),
                )
            }
        }
    }

    fn assert_question(self, ask: &Value, doc: Document) {
        if matches!(self, Self::Tags) {
            assert_path(ask, doc);
            assert_eq!(ask["metadata"]["surface"], "hashline", "{ask}");
            assert_diff(
                ask,
                doc,
                &[
                    &format!("-{}", doc.line(BEFORE)),
                    &format!("+{}", doc.line(AFTER)),
                ],
            );
        } else if matches!(self, Self::Append) {
            assert_diff(ask, doc, &[&format!("+{}", doc.appended())]);
        } else {
            assert_diff(
                ask,
                doc,
                &[
                    &format!("-{}", doc.line(BEFORE)),
                    &format!("+{}", doc.line(AFTER)),
                ],
            );
        }
        if matches!(self, Self::Batch) {
            assert_diff(ask, doc, &["Orange lantern.", "Teal lantern."]);
        }
        if matches!(self, Self::MixedPatch) {
            assert_diff(ask, doc, &["-side before", "+side after"]);
            assert!(
                ask["patterns"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("side.txt")),
                "{ask}"
            );
        }
    }
}

fn assert_unchanged(path: &Path, bytes: &[u8], side: &Path) {
    assert!(
        fs::read(path).unwrap() == bytes,
        "{} changed before approval",
        path.display()
    );
    assert_eq!(fs::read_to_string(side).unwrap(), "side before\n");
}

async fn exercise_edit(edit: Edit, harness: &str) {
    let mut config = minimal_bind_doc();
    if matches!(edit, Edit::Tags) {
        config["edit_mode"] = json!("hashline");
    }
    let mut session = Session::start(harness, config, |_| {}).await;
    let side = session.root.path().join("side.txt");
    fs::write(&side, "side before\n").unwrap();
    for doc in DOCUMENTS {
        let path = session.root.path().join(doc.name());
        let original = doc.bytes(BEFORE, false);
        fs::write(&path, &original).unwrap();
        let (tool, args) = edit.arguments(&mut session, doc).await;
        let lock = session.root.path().join(format!("~${}", doc.name()));
        fs::write(&lock, "").unwrap();
        let blocked = session.send(tool, args.clone()).await;
        let reply = session.reply(blocked, false).await;
        assert!(
            tool_result_text(&reply).contains("is open in"),
            "{edit:?} {doc:?}: {}",
            tool_result_text(&reply)
        );
        assert_unchanged(&path, &original, &side);
        fs::remove_file(lock).unwrap();
        session.no_history().await;
        for (action, outcome) in [
            ("decline", "rejected"),
            ("cancel", "rejected"),
            ("stop", ""),
            ("accept", "allowed"),
        ] {
            let corr = session.send(tool, args.clone()).await;
            let (reverse, ask) = session.ask(corr, "edit").await;
            edit.assert_question(&ask, doc);
            assert_unchanged(&path, &original, &side);
            match action {
                "stop" => {
                    mutations::stop_pending(&mut session.stream, corr, reverse, false).await;
                    allow(&mut session.stream, reverse).await;
                }
                "accept" => {
                    allow(&mut session.stream, reverse).await;
                    session.reply(corr, true).await;
                    break;
                }
                _ => {
                    send_bash_elicitation_reply(
                        &mut session.stream,
                        CH,
                        reverse,
                        answer(action, outcome, "deny"),
                    )
                    .await;
                    session.reply(corr, false).await;
                }
            }
            assert_unchanged(&path, &original, &side);
            session.no_history().await;
        }
        assert!(
            fs::read(&path).unwrap() != original,
            "{edit:?} did not save {doc:?}"
        );
        let read = session.read(doc).await;
        let expected = if matches!(edit, Edit::Append) {
            doc.appended()
        } else {
            AFTER
        };
        assert!(read.contains(expected), "{edit:?} {doc:?}: {read}");
        if matches!(edit, Edit::Batch) {
            assert!(read.contains("Teal lantern."), "{read}");
        }
        assert_eq!(
            fs::read_to_string(&side).unwrap(),
            if matches!(edit, Edit::MixedPatch) {
                "side after\n"
            } else {
                "side before\n"
            }
        );
        let corr = session.send("safety", json!({"op":"undo"})).await;
        let (reverse, _) = session.ask(corr, "edit").await;
        allow(&mut session.stream, reverse).await;
        session.reply(corr, true).await;
        assert_unchanged(&path, &original, &side);
        session.no_history().await;
    }
    session.finish().await;
}

#[tokio::test]
async fn personal_document_one_edit() {
    exercise_edit(Edit::One, "opencode").await;
}

#[tokio::test]
async fn personal_document_many_edits() {
    exercise_edit(Edit::Batch, "pi").await;
}

#[tokio::test]
async fn personal_document_tags_previews_more_than_one_file() {
    let mut config = minimal_bind_doc();
    config["edit_mode"] = json!("hashline");
    let mut session = Session::start("opencode", config, |_| {}).await;
    let mut patch = String::new();
    for doc in DOCUMENTS {
        fs::write(
            session.root.path().join(doc.name()),
            doc.bytes(BEFORE, false),
        )
        .unwrap();
        let (_, args) = Edit::Tags.arguments(&mut session, doc).await;
        patch.push_str(args["patch"].as_str().unwrap());
    }
    let corr = session.send("edit", json!({"patch":patch})).await;
    let (reverse, ask) = session.ask(corr, "edit").await;
    for doc in DOCUMENTS {
        assert_diff(
            &ask,
            doc,
            &[
                &format!("-{}", doc.line(BEFORE)),
                &format!("+{}", doc.line(AFTER)),
            ],
        );
        assert_eq!(
            fs::read(session.root.path().join(doc.name())).unwrap(),
            doc.bytes(BEFORE, false)
        );
    }
    allow(&mut session.stream, reverse).await;
    session.reply(corr, true).await;
    session.finish().await;
}

#[tokio::test]
async fn personal_document_append() {
    exercise_edit(Edit::Append, "opencode").await;
}

#[tokio::test]
async fn personal_document_patch() {
    exercise_edit(Edit::Patch, "opencode").await;
}

#[tokio::test]
async fn personal_document_mixed_patch() {
    exercise_edit(Edit::MixedPatch, "pi").await;
}

#[tokio::test]
async fn personal_document_line_tags() {
    exercise_edit(Edit::Tags, "opencode").await;
}

#[tokio::test]
async fn personal_document_stale_edit_checks_visible_and_format_only_saves() {
    let mut session = Session::start("opencode", minimal_bind_doc(), |_| {}).await;
    let side = session.root.path().join("side.txt");
    fs::write(&side, "side before\n").unwrap();
    for doc in DOCUMENTS {
        let path = session.root.path().join(doc.name());
        for edit in [
            Edit::One,
            Edit::Batch,
            Edit::Append,
            Edit::Patch,
            Edit::MixedPatch,
        ] {
            for visible_change in [true, false] {
                let original = doc.bytes(BEFORE, false);
                fs::write(&path, &original).unwrap();
                let (tool, args) = edit.arguments(&mut session, doc).await;
                let corr = session.send(tool, args).await;
                let (first, ask) = session.ask(corr, "edit").await;
                edit.assert_question(&ask, doc);
                assert_unchanged(&path, &original, &side);

                let tail = if visible_change {
                    "Orange lantern from Office."
                } else {
                    "Orange lantern."
                };
                let saved = doc.bytes_with_tail(BEFORE, tail, true);
                assert!(saved != original);
                fs::write(&path, &saved).unwrap();
                allow(&mut session.stream, first).await;
                let (second, retry) = session.ask(corr, "edit").await;
                assert_ne!(first, second);
                assert_diff(&retry, doc, &[tail]);
                assert_eq!(
                    retry["metadata"]["diff"] != ask["metadata"]["diff"],
                    visible_change,
                    "{edit:?} {doc:?}: first: {ask}; second: {retry}"
                );
                assert_unchanged(&path, &saved, &side);
                allow(&mut session.stream, second).await;
                session.reply(corr, true).await;
                let read = session.read(doc).await;
                let expected = if matches!(edit, Edit::Append) {
                    doc.appended()
                } else {
                    AFTER
                };
                assert!(read.contains(expected), "{edit:?} {doc:?}: {read}");
                let expected_tail = if matches!(edit, Edit::Batch) {
                    tail.replace("Orange", "Teal")
                } else {
                    tail.to_string()
                };
                assert!(read.contains(&expected_tail), "{edit:?} {doc:?}: {read}");
                doc.assert_formatting(&fs::read(&path).unwrap());
                let corr = session.send("safety", json!({"op":"undo"})).await;
                let (undo, _) = session.ask(corr, "edit").await;
                allow(&mut session.stream, undo).await;
                session.reply(corr, true).await;
                assert_unchanged(&path, &saved, &side);
                session.no_history().await;
            }
        }
    }
    session.finish().await;
}

#[tokio::test]
async fn personal_document_stale_line_tags_require_another_read() {
    let mut config = minimal_bind_doc();
    config["edit_mode"] = json!("hashline");
    let mut session = Session::start("opencode", config, |_| {}).await;
    for doc in DOCUMENTS {
        let path = session.root.path().join(doc.name());
        for text in ["A violet compass from Office.", BEFORE] {
            fs::write(&path, doc.bytes(BEFORE, false)).unwrap();
            let (tool, args) = Edit::Tags.arguments(&mut session, doc).await;
            let corr = session.send(tool, args).await;
            let (first, ask) = session.ask(corr, "edit").await;
            Edit::Tags.assert_question(&ask, doc);
            let saved = doc.bytes(text, true);
            fs::write(&path, &saved).unwrap();
            allow(&mut session.stream, first).await;
            let reply = session.reply(corr, false).await;
            let message = tool_result_text(&reply);
            assert!(message.contains("Read it again"), "{doc:?}: {message}");
            assert!(fs::read(&path).unwrap() == saved);
            session.no_history().await;
        }
    }
    session.finish().await;
}

#[tokio::test]
async fn personal_document_refusals_do_not_ask() {
    let mut session = Session::start("opencode", minimal_bind_doc(), |_| {}).await;
    for doc in DOCUMENTS {
        let path = session.root.path().join(doc.name());
        let original = doc.bytes(BEFORE, false);
        fs::write(&path, &original).unwrap();
        let lock = session.root.path().join(format!("~${}", doc.name()));
        fs::write(&lock, "").unwrap();
        let (tool, args) = Edit::One.arguments(&mut session, doc).await;
        let corr = session.send(tool, args).await;
        let reply = session.reply(corr, false).await;
        assert!(
            tool_result_text(&reply).contains("is open in"),
            "{}",
            tool_result_text(&reply)
        );
        fs::remove_file(lock).unwrap();
        let (old, new, marker) = match doc {
            Document::Word => ("# Field notes", "Field notes", "existing heading"),
            Document::Excel => ("| 1 |", "| 8 |", "row"),
        };
        let corr = session
            .send(
                "edit",
                json!({"path":doc.name(),"edits":[replace(old,new)]}),
            )
            .await;
        let reply = session.reply(corr, false).await;
        assert!(
            tool_result_text(&reply).contains(marker),
            "{}",
            tool_result_text(&reply)
        );
        assert!(fs::read(&path).unwrap() == original);
    }
    let slide = slides();
    let path = session.root.path().join("unsupported.pptx");
    fs::write(&path, &slide).unwrap();
    let corr = session
        .send(
            "edit",
            json!({"path":"unsupported.pptx","appendContent":"Not allowed\n"}),
        )
        .await;
    let reply = session.reply(corr, false).await;
    assert!(
        tool_result_text(&reply).contains("can read this file, but not change it yet"),
        "{}",
        tool_result_text(&reply)
    );
    assert!(fs::read(path).unwrap() == slide);
    session.no_history().await;
    session.finish().await;
}

async fn history_operation(op: &str) {
    let mut session = Session::start("opencode", minimal_bind_doc(), |_| {}).await;
    for doc in DOCUMENTS.map(Some).into_iter().chain([None]) {
        let name = doc.map_or("notes.txt", Document::name);
        let path = session.root.path().join(name);
        let original = doc.map_or_else(
            || BEFORE.as_bytes().to_vec(),
            |doc| doc.bytes(BEFORE, false),
        );
        fs::write(&path, &original).unwrap();
        if op == "restore" {
            let corr = session
                .send(
                    "safety",
                    json!({"op":"checkpoint","name":name,"files":[name]}),
                )
                .await;
            session.reply(corr, true).await;
        }
        let corr = session
            .send(
                "edit",
                json!({"path":name,"edits":[replace("violet","golden")]}),
            )
            .await;
        let (reverse, _) = session.ask(corr, "edit").await;
        allow(&mut session.stream, reverse).await;
        session.reply(corr, true).await;
        let edited = fs::read(&path).unwrap();
        let args = if op == "restore" {
            json!({"op":op,"name":name})
        } else {
            json!({"op":op})
        };
        if doc.is_some() {
            let lock = session.root.path().join(format!("~${name}"));
            fs::write(&lock, "").unwrap();
            let blocked = session.send("safety", args.clone()).await;
            let reply = session.reply(blocked, false).await;
            assert!(
                tool_result_text(&reply).contains("is open in"),
                "{op} {name}: {}",
                tool_result_text(&reply)
            );
            assert!(fs::read(&path).unwrap() == edited);
            fs::remove_file(lock).unwrap();
        }
        let saved = doc.map_or_else(
            || b"A golden compass from the editor.".to_vec(),
            |doc| doc.bytes(AFTER, true),
        );
        assert!(saved != edited);
        let mut history_checkpoint = None;
        for action in ["decline", "cancel", "stop", "accept"] {
            let corr = session.send("safety", args.clone()).await;
            let (reverse, ask) = session.ask(corr, "edit").await;
            assert_question_path(&ask, name);
            if op == "restore" {
                assert_eq!(ask["metadata"]["checkpoint"], name, "{ask}");
            } else {
                assert_eq!(ask["metadata"]["operation"], "undo", "{ask}");
            }
            let diff = ask["metadata"]["diff"]
                .as_str()
                .expect("history edit preview");
            assert!(
                diff.lines()
                    .any(|line| line.starts_with('-') && line.contains("golden")),
                "{op} {name}: {diff}"
            );
            assert!(
                diff.lines()
                    .any(|line| line.starts_with('+') && line.contains("violet")),
                "{op} {name}: {diff}"
            );
            assert!(fs::read(&path).unwrap() == edited);
            match action {
                "stop" => mutations::stop_pending(&mut session.stream, corr, reverse, false).await,
                "accept" => {
                    fs::write(&path, &saved).unwrap();
                    allow(&mut session.stream, reverse).await;
                    let (again, request) = session.ask(corr, "edit").await;
                    assert_ne!(again, reverse);
                    assert!(request["metadata"]["diff"].is_string());
                    assert_eq!(fs::read(&path).unwrap(), saved);
                    allow(&mut session.stream, again).await;
                    let reply = session.reply(corr, true).await;
                    let text = tool_result_text(&reply);
                    history_checkpoint = text
                        .split_once("saved as checkpoint '")
                        .and_then(|(_, tail)| tail.split_once('\''))
                        .map(|(name, _)| name.to_owned());
                    assert!(
                        history_checkpoint.is_some(),
                        "{op} {name} lost its recovery checkpoint: {text}"
                    );
                    break;
                }
                _ => {
                    send_bash_elicitation_reply(
                        &mut session.stream,
                        CH,
                        reverse,
                        answer(action, "rejected", "deny"),
                    )
                    .await;
                    session.reply(corr, false).await;
                }
            }
            assert!(fs::read(&path).unwrap() == edited);
        }
        assert!(
            fs::read(&path).unwrap() == original,
            "{op} did not restore {doc:?}"
        );
        if op == "undo" {
            session.no_history().await;
        }
        let recovery = session
            .send(
                "safety",
                json!({"op":"restore","name":history_checkpoint.unwrap()}),
            )
            .await;
        let (reverse, ask) = session.ask(recovery, "edit").await;
        assert_question_path(&ask, name);
        assert!(fs::read(&path).unwrap() == original);
        allow(&mut session.stream, reverse).await;
        session.reply(recovery, true).await;
        assert!(
            fs::read(&path).unwrap() == saved,
            "{op} {name} lost the editor's save"
        );
    }
    session.finish().await;
}

#[tokio::test]
async fn personal_document_undo() {
    history_operation("undo").await;
}

#[tokio::test]
async fn personal_document_checkpoint_restore() {
    history_operation("restore").await;
}

#[tokio::test]
async fn personal_document_read_rules() {
    let mut session = Session::start_at(
        tempfile::tempdir().unwrap(),
        "opencode",
        minimal_bind_doc(),
        |root| {
            for doc in DOCUMENTS {
                fs::write(
                    root.join(doc.name()),
                    doc.bytes("Private heliotrope expedition.", false),
                )
                .unwrap();
                fs::write(
                    root.join(format!("public-{}", doc.name())),
                    doc.bytes("Public heliotrope expedition.", false),
                )
                .unwrap();
            }
        },
    )
    .await;
    let rules = read_rules::rules(&[("notes.docx", "deny"), ("notes.xlsx", "deny")]);
    for doc in DOCUMENTS {
        let hidden = doc.name();
        let public = format!("public-{hidden}");
        let symbol = match doc {
            Document::Word => "Field notes",
            Document::Excel => "Budget",
        };
        let address = match doc {
            Document::Word => symbol,
            Document::Excel => "Budget!A1:A2",
        };
        for (tool, allowed, denied, witness) in [
            (
                "read",
                json!({"path":public}),
                json!({"path":hidden}),
                "Public heliotrope expedition.",
            ),
            (
                "outline",
                json!({"target":public}),
                json!({"target":hidden}),
                symbol,
            ),
            (
                "zoom",
                json!({"target":public,"symbols":address}),
                json!({"target":hidden,"symbols":address}),
                "Public heliotrope expedition.",
            ),
        ] {
            for (args, is_closed) in [(allowed, false), (denied, true)] {
                session.corr += 2;
                let corr = session.corr;
                read_rules::submit(
                    &mut session.stream,
                    CH,
                    corr,
                    tool,
                    args,
                    Some(rules.clone()),
                )
                .await;
                let (reverse, ask) = question(&mut session.stream).await;
                assert_eq!(ask["in_reply_to"], corr, "{ask}");
                assert_eq!(ask["call_key"], format!("read-rules-{corr}"), "{ask}");
                assert_eq!(ask["permission"], "read", "{ask}");
                assert_eq!(
                    ask["patterns"],
                    json!([if is_closed { hidden } else { &public }]),
                    "{ask}"
                );
                if is_closed {
                    send_bash_elicitation_reply(
                        &mut session.stream,
                        CH,
                        reverse,
                        answer("decline", "denied_by_rule", "deny"),
                    )
                    .await;
                } else {
                    allow(&mut session.stream, reverse).await;
                }
                let frame = session.reply(corr, !is_closed).await;
                let reply = tool_result_body(&frame).to_string();
                assert!(
                    !reply.contains("Private heliotrope expedition."),
                    "{tool}: {reply}"
                );
                if is_closed {
                    assert!(!reply.contains(symbol), "{tool}: {reply}");
                } else {
                    assert!(reply.contains(witness), "{tool}: {reply}");
                }
            }
        }
    }
    for (tool, args) in [
        ("grep", json!({"path":".","pattern":"heliotrope"})),
        ("search", json!({"path":".","pattern":"heliotrope"})),
        ("outline", json!({"target":".","files":true})),
    ] {
        let baseline = session.send(tool, args.clone()).await;
        let (replies, _) = read_rules::answers(&mut session.stream, &[baseline]).await;
        let baseline = tool_result_body(&replies[0]).to_string();
        let hidden = baseline
            .replace("public-notes.docx", "")
            .replace("public-notes.xlsx", "");
        assert!(
            hidden.contains("notes.docx") && hidden.contains("notes.xlsx"),
            "{tool} without read rules: {baseline}"
        );
        session.corr += 2;
        let corr = session.corr;
        read_rules::submit(
            &mut session.stream,
            CH,
            corr,
            tool,
            args,
            Some(rules.clone()),
        )
        .await;
        let (replies, asks) = read_rules::answers(&mut session.stream, &[corr]).await;
        let reply = tool_result_body(&replies[0]).to_string();
        assert!(!tool_result_is_error(&replies[0]), "{tool}: {reply}");
        let without_public = reply
            .replace("public-notes.docx", "")
            .replace("public-notes.xlsx", "");
        assert!(
            reply.contains("public-notes.docx") && reply.contains("public-notes.xlsx"),
            "{tool}: {reply}"
        );
        for secret in ["notes.docx", "notes.xlsx", "Private heliotrope expedition."] {
            assert!(!without_public.contains(secret), "{tool}: {reply}");
            let ask_text = format!("{asks:?}")
                .replace("public-notes.docx", "")
                .replace("public-notes.xlsx", "");
            assert!(!ask_text.contains(secret), "{tool}: {asks:?}");
        }
    }
    session.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn personal_document_read_rules_hide_meaning_results() {
    let embedder =
        crate::semantic_migration_test::service::Embedder::start("openai_compatible", false);
    let mut config = embedder.settings("openai_compatible");
    config["semantic"]["documents"] = json!("provider");
    let mut session = Session::start_at(tempfile::tempdir().unwrap(), "opencode", config, |root| {
        for doc in DOCUMENTS {
            fs::write(
                root.join(doc.name()),
                doc.bytes("Private heliotrope expedition.", false),
            )
            .unwrap();
            fs::write(
                root.join(format!("public-{}", doc.name())),
                doc.bytes("Public heliotrope expedition.", false),
            )
            .unwrap();
        }
    })
    .await;
    // The test provider maps these unrelated words to the same vector as the
    // passages. None of the query words are in the documents.
    let args = json!({"path":".", "query":"quasar zephyr basalt"});
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let corr = session.send("search", args.clone()).await;
        let (replies, _) = read_rules::answers(&mut session.stream, &[corr]).await;
        let baseline = tool_result_text(&replies[0]);
        let hidden_hits = baseline
            .replace("public-notes.docx", "")
            .replace("public-notes.xlsx", "");
        if hidden_hits.contains("notes.docx") && hidden_hits.contains("notes.xlsx") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "document meaning search never returned both documents: {baseline}\n{}",
            session.log_tail()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    session.corr += 2;
    let corr = session.corr;
    let rules = read_rules::rules(&[("notes.docx", "deny"), ("notes.xlsx", "deny")]);
    read_rules::submit(&mut session.stream, CH, corr, "search", args, Some(rules)).await;
    let (replies, asks) = read_rules::answers(&mut session.stream, &[corr]).await;
    let reply = tool_result_body(&replies[0]).to_string();
    assert!(!tool_result_is_error(&replies[0]), "{reply}");
    assert!(
        reply.contains("public-notes.docx") && reply.contains("public-notes.xlsx"),
        "{reply}"
    );
    let returned = format!("{reply} {asks:?}")
        .replace("public-notes.docx", "")
        .replace("public-notes.xlsx", "");
    for secret in ["notes.docx", "notes.xlsx", "Private heliotrope expedition."] {
        assert!(!returned.contains(secret), "{returned}");
    }
    session.finish().await;
}
