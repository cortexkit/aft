pub(super) const SSH_FLAGS: &str = "46AaCfGgKkMNnqsTtVvXxYy";
pub(super) const SSH_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// Visit SSH options on either side of the destination, stopping at `--` or the
/// remote command. Use `-o IdentityFile` in the probe so `ssh -G` lists the
/// original key even when the sandbox prevents ssh from reading it.
pub(super) fn rewrite(
    argv: &mut Vec<String>,
    for_config: bool,
    substitute: impl Fn(&str) -> Option<String>,
) -> bool {
    let mut changed = false;
    let mut at = 1;
    let mut host_seen = false;
    'options: while let Some(word) = argv.get(at) {
        if word == "--" {
            break;
        }
        let Some(flags) = word.strip_prefix('-').filter(|flags| !flags.is_empty()) else {
            if host_seen {
                break;
            }
            host_seen = true;
            at += 1;
            continue;
        };
        for (offset, flag) in flags.char_indices() {
            if SSH_FLAGS.contains(flag) {
                continue;
            }
            if !SSH_WITH_VALUE.contains(flag) {
                break 'options;
            }
            let prefix_end = 1 + offset + flag.len_utf8();
            let joined = prefix_end < word.len();
            let value_at = at + usize::from(!joined);
            let Some(value) = argv.get(value_at) else {
                break 'options;
            };
            let value = if joined { &word[prefix_end..] } else { value };
            if let Some(replacement) = (flag == 'i').then(|| substitute(value)).flatten() {
                changed = true;
                if for_config {
                    argv[at].truncate(prefix_end - 1);
                    argv[at].push('o');
                    if joined {
                        argv.insert(at + 1, replacement);
                    } else {
                        argv[value_at] = replacement;
                    }
                    at += 2;
                    continue 'options;
                }
                if joined {
                    argv[at].truncate(prefix_end);
                    argv[at].push_str(&replacement);
                } else {
                    argv[value_at] = replacement;
                }
            }
            at = value_at + 1;
            continue 'options;
        }
        at += 1;
    }
    changed
}
