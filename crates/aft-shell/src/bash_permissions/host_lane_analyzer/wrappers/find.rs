use super::{FindAction, Invocation, Operands, Refusal, Word};

pub(super) fn actions(invocation: Invocation<'_>) -> Result<Vec<Invocation<'_>>, Refusal> {
    let args = invocation.args;
    if args.iter().any(|word| word.glob) {
        return Err(Refusal::FindGlob);
    }
    // An outer find can replace a word with an action delimiter or a
    // predicate, so no argument of a nested find can contain its placeholder.
    if invocation.find_action.is_some() && args.iter().any(|word| word.text.contains("{}")) {
        return Err(Refusal::FindSubstitution);
    }
    let mut pos = 0;
    while args
        .get(pos)
        .is_some_and(|word| matches!(word.text.as_str(), "-H" | "-L" | "-P"))
    {
        pos += 1;
    }
    while args.get(pos).is_some_and(|word| {
        !word.text.starts_with('-') && !matches!(word.text.as_str(), "(" | ")" | "!")
    }) {
        pos += 1;
    }

    let mut children = Vec::new();
    let mut expect_primary = pos < args.len();
    let mut groups = 0;
    while let Some(word) = args.get(pos) {
        pos += 1;
        match word.text.as_str() {
            "(" => {
                groups += 1;
                expect_primary = true;
            }
            ")" if groups > 0 && !expect_primary => groups -= 1,
            "!" | "-not" => expect_primary = true,
            "-a" | "-and" | "-o" | "-or" | "," if !expect_primary => expect_primary = true,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let plus = matches!(word.text.as_str(), "-exec" | "-execdir");
                let directory = if matches!(word.text.as_str(), "-execdir" | "-okdir")
                    || invocation.find_action == Some(FindAction::MatchDirectory)
                {
                    FindAction::MatchDirectory
                } else {
                    FindAction::CallerDirectory
                };
                let (action, consumed) = exec_clause(&args[pos..], plus, directory)?;
                children.push(action);
                pos += consumed;
                expect_primary = false;
            }
            // Operands of these predicates are data, even when they happen to
            // equal an action name. Unlisted predicates are not assumed to be
            // zero-operand expressions.
            "-name" | "-iname" | "-path" | "-ipath" | "-regex" | "-iregex" | "-lname"
            | "-ilname" | "-type" | "-xtype" | "-size" | "-perm" | "-user" | "-uid" | "-group"
            | "-gid" | "-inum" | "-links" | "-newer" | "-anewer" | "-cnewer" | "-mtime"
            | "-atime" | "-ctime" | "-mmin" | "-amin" | "-cmin" | "-maxdepth" | "-mindepth"
            | "-fstype" | "-samefile" | "-printf" => {
                args.get(pos).ok_or(Refusal::WrapperGrammar)?;
                pos += 1;
                expect_primary = false;
            }
            "-true" | "-false" | "-empty" | "-nouser" | "-nogroup" | "-depth" | "-xdev"
            | "-mount" | "-print" | "-print0" | "-ls" | "-prune" | "-quit" => {
                expect_primary = false;
            }
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    if expect_primary || groups != 0 {
        return Err(Refusal::WrapperGrammar);
    }
    Ok(children)
}

fn exec_clause(
    args: &[Word],
    plus: bool,
    directory: FindAction,
) -> Result<(Invocation<'_>, usize), Refusal> {
    let end = args
        .iter()
        .enumerate()
        .position(|(i, word)| {
            word.text == ";" || (plus && word.text == "+" && i > 0 && args[i - 1].text == "{}")
        })
        .ok_or(Refusal::WrapperGrammar)?;
    let action = Operands {
        rest: &args[..end],
        find_action: Some(directory),
    }
    .program()?;
    Ok((action, end + 1))
}
