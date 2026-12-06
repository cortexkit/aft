use super::{scalar, Known, Word, Words};

/// Exact spellings only. An option's arity determines which argv word is
/// still subject to option parsing, so an unknown switch cannot be skipped.
#[derive(Clone, Copy)]
pub(super) struct Options {
    pub switches: &'static str,
    pub values: &'static str,
    pub long_switches: &'static [&'static str],
    pub long_values: &'static [&'static str],
    pub optional_long: &'static [&'static str],
    pub attached_long: &'static [&'static str],
    pub numeric_short: bool,
    pub optional_numeric_short: &'static str,
    pub terminal_scalar_short: &'static str,
    pub refuse_boolean_values: bool,
    pub checked_short: &'static str,
    pub checked_long: &'static [&'static str],
    pub validate: fn(&str) -> Known<()>,
}

impl Options {
    pub const EMPTY: Self = Self::new("", "", &[], &[]);

    pub const fn new(
        switches: &'static str,
        values: &'static str,
        long_switches: &'static [&'static str],
        long_values: &'static [&'static str],
    ) -> Self {
        Self {
            switches,
            values,
            long_switches,
            long_values,
            optional_long: &[],
            attached_long: &[],
            numeric_short: false,
            optional_numeric_short: "",
            terminal_scalar_short: "",
            refuse_boolean_values: false,
            checked_short: "",
            checked_long: &[],
            validate: |_| Err(()),
        }
    }

    pub fn check(self, args: Words<'_>) -> Known<()> {
        self.check_operands(args, |_| Ok(()))
    }

    pub fn check_operands(
        self,
        args: Words<'_>,
        check_operand: impl Fn(&Word) -> Known<()>,
    ) -> Known<()> {
        self.check_operands_and_values(args, check_operand, |_, value| (self.validate)(value))
    }

    pub fn check_operands_and_values(
        self,
        mut args: Words<'_>,
        check_operand: impl Fn(&Word) -> Known<()>,
        mut check_value: impl FnMut(&str, &str) -> Known<()>,
    ) -> Known<()> {
        while let Some((arg, rest)) = args.split_first() {
            if arg.as_deref() == Some("--") {
                return rest.iter().try_for_each(check_operand);
            }
            if !self.take_option_with(&mut args, &mut check_value)? {
                check_operand(arg)?;
                args = rest;
            }
        }
        Ok(())
    }

    pub fn take_leading(self, args: &mut Words<'_>) -> Known<()> {
        while self.take_option(args)? {}
        Ok(())
    }

    /// Consume one option with its value, or leave a known operand untouched.
    /// `--` is left to callers since its meaning depends on the subcommand.
    pub fn take_option(self, args: &mut Words<'_>) -> Known<bool> {
        self.take_option_with(args, &mut |_, value| (self.validate)(value))
    }

    fn take_option_with(
        self,
        args: &mut Words<'_>,
        check_value: &mut impl FnMut(&str, &str) -> Known<()>,
    ) -> Known<bool> {
        let Some((arg, rest)) = args.split_first() else {
            return Ok(false);
        };
        let literal = arg.as_deref();
        let text = literal.or_else(|| arg.scalar_prefix()).ok_or(())?;
        if literal.is_none() && matches!(text, "" | "-" | "--") {
            return Err(());
        }
        if !text.starts_with('-') || matches!(text, "-" | "--") {
            return Ok(false);
        }
        *args = rest;

        if let Some(long) = text.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if self.checked_long.contains(&name) {
                literal.ok_or(())?;
                check_value(name, value_or_next(args, value, true)?.ok_or(())?)?;
            } else if self.long_values.contains(&name) {
                if literal.is_none() {
                    // The equals sign fixes the option name and value boundary.
                    value.ok_or(())?;
                } else {
                    value_or_next(args, value, false)?;
                }
            } else if !(self.long_switches.contains(&name) && value.is_none() && literal.is_some()
                || self.optional_long.contains(&name) && (value.is_some() || literal.is_some())
                || self.attached_long.contains(&name) && value.is_some())
            {
                return Err(());
            } else if self.long_switches.contains(&name) {
                self.check_boolean_value(args)?;
            }
        } else {
            let short = &text[1..];
            if self.numeric_short && literal.is_some() && short.bytes().all(|b| b.is_ascii_digit())
            {
                return Ok(true);
            }
            for (index, flag) in short.char_indices() {
                let tail = &short[index + flag.len_utf8()..];
                let value = (!tail.is_empty()).then_some(tail);
                if self.optional_numeric_short.contains(flag) {
                    literal.ok_or(())?;
                    if let Some(value) = value {
                        if !digits(value) {
                            return Err(());
                        }
                    } else if args.first().and_then(Word::as_deref).is_some_and(digits) {
                        *args = &args[1..];
                    }
                    return Ok(true);
                }
                if self.checked_short.contains(flag) {
                    literal.ok_or(())?;
                    check_value(
                        &short[index..index + flag.len_utf8()],
                        value_or_next(args, value, true)?.ok_or(())?,
                    )?;
                    return Ok(true);
                }
                if self.values.contains(flag) {
                    if literal.is_none() {
                        // With no fixed suffix, an empty expansion would expose
                        // the next word as the option's value instead.
                        if value.is_none()
                            && !(args.is_empty()
                                && index == 0
                                && self.terminal_scalar_short.contains(flag))
                        {
                            return Err(());
                        }
                    } else {
                        value_or_next(args, value, false)?;
                    }
                    return Ok(true);
                }
                if !self.switches.contains(flag) {
                    return Err(());
                }
            }
            literal.ok_or(())?;
            self.check_boolean_value(args)?;
        }
        Ok(true)
    }

    fn check_boolean_value(self, args: Words<'_>) -> Known<()> {
        // npm can consume a following `true` or `false` as the switch value.
        if self.refuse_boolean_values
            && matches!(
                args.first().and_then(Word::as_deref),
                Some("true" | "false")
            )
        {
            return Err(());
        }
        Ok(())
    }
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn value_or_next<'a>(
    args: &mut Words<'a>,
    attached: Option<&'a str>,
    literal: bool,
) -> Known<Option<&'a str>> {
    if attached.is_some() {
        return Ok(attached);
    }
    let word = scalar(args, 0)?;
    let value = word.as_deref();
    if literal && value.is_none() {
        return Err(());
    }
    *args = &args[1..];
    Ok(value)
}
