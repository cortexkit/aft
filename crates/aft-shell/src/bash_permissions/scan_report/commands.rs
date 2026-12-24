//! The commands of a report, each followed by the commands that it starts.

use std::collections::HashMap;
use std::ops::Range;

use super::super::indirect::Script;
use super::MAX_ENTRIES;

/// A command of the line, or one that a command of the line starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The command as written, with its redirects.
    pub text: String,
    /// Its words after quote removal. `None` for a word that is known only
    /// when the line runs, and for the whole when the scanner can't split the
    /// command into words.
    pub argv: Option<Vec<Option<String>>>,
}

impl Command {
    /// What this command takes from the text that a report can hold. Each word
    /// counts for a few bytes more than its text, because a line can have very
    /// many empty or unknown words.
    fn size(&self) -> usize {
        let words = self.argv.iter().flatten();
        let words = words.map(|word| word.as_ref().map_or(0, String::len) + 4);
        self.text.len() + words.sum::<usize>()
    }
}

/// How a launcher spells the code it starts for the scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Spelling {
    /// The code is a list of words of the launcher's own line. A command in
    /// their `$( )` runs before the launcher and is a command of that line.
    pub(super) argv: bool,
    /// The code ends with a word that stands for the launcher's input.
    pub(super) input_tail: bool,
    /// The code starts with `time` in quotes that nobody wrote.
    pub(super) quoted_time: bool,
}

/// The code that the scan reads now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Code {
    Line,
    /// The code with the number `script` of the command `starter`.
    Script {
        starter: usize,
        script: usize,
    },
}

struct Entry {
    command: Command,
    /// The commands that this one starts.
    starts: Vec<usize>,
}

pub(super) struct Commands {
    entries: Vec<Entry>,
    line: Vec<usize>,
    /// The commands of each code by their place in it, to find a command again
    /// when the scan follows what it starts. The scan can read a line several
    /// times, always with the same commands.
    known: HashMap<Code, HashMap<Range<usize>, usize>>,
    /// `None` in code whose commands the report doesn't list.
    here: Option<(Code, Spelling)>,
}

impl Commands {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
            line: Vec::new(),
            known: HashMap::new(),
            here: Some((Code::Line, Spelling::default())),
        }
    }

    /// Whether the scan has read the commands of the line.
    pub(super) fn read(&self) -> bool {
        self.known.contains_key(&Code::Line)
    }

    /// Start the commands of the code that the scan reads now. `None` when the
    /// report has them already or doesn't list them.
    pub(super) fn begin(&mut self) -> Option<Spelling> {
        let (code, spelling) = self.here?;
        if self.known.contains_key(&code) {
            return None;
        }
        self.known.insert(code, HashMap::new());
        Some(spelling)
    }

    /// Add `command`, found at `place` in the code that the scan reads now.
    /// Returns `false` when the report is full.
    pub(super) fn add(
        &mut self,
        place: Range<usize>,
        command: Command,
        text_left: &mut usize,
    ) -> bool {
        let Some((code, _)) = self.here else {
            return true;
        };
        let size = command.size();
        if self.entries.len() >= MAX_ENTRIES || size > *text_left {
            return false;
        }
        *text_left -= size;
        let index = self.entries.len();
        self.entries.push(Entry {
            command,
            starts: Vec::new(),
        });
        match code {
            Code::Line => self.line.push(index),
            Code::Script { starter, .. } => self.entries[starter].starts.push(index),
        }
        self.known.entry(code).or_default().insert(place, index);
        true
    }

    /// The scan goes on in the code `script`, the one with the number `number`
    /// that the command at `place` starts. Returns what [`Self::leave`] needs.
    pub(super) fn enter(&mut self, place: Range<usize>, number: usize, script: &Script) -> Outer {
        let starter = self
            .here
            .and_then(|(code, _)| self.known.get(&code)?.get(&place).copied());
        let inner = starter.map(|starter| {
            let code = Code::Script {
                starter,
                script: number,
            };
            let spelling = Spelling {
                argv: script.argv,
                input_tail: script.input_tail,
                quoted_time: script.quoted_argv_time,
            };
            (code, spelling)
        });
        Outer(std::mem::replace(&mut self.here, inner))
    }

    pub(super) fn leave(&mut self, outer: Outer) {
        self.here = outer.0;
    }

    /// The commands in the order of the line, each before those it starts.
    pub(super) fn list(self) -> Vec<Command> {
        let mut entries: Vec<Option<Entry>> = self.entries.into_iter().map(Some).collect();
        let mut list = Vec::with_capacity(entries.len());
        let mut pending: Vec<usize> = self.line.into_iter().rev().collect();
        while let Some(index) = pending.pop() {
            if let Some(entry) = entries[index].take() {
                pending.extend(entry.starts.into_iter().rev());
                list.push(entry.command);
            }
        }
        list
    }
}

/// The code that the scan read before it followed a launcher.
pub(super) struct Outer(Option<(Code, Spelling)>);
