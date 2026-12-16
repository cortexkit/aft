use super::indirect_reads::{program_family, short_values, BSD_TAR_SHORT_VALUES};
use super::option_key;

#[derive(Clone, Copy)]
pub(super) enum Driver {
    Clang,
    Gnu,
    Compiler,
    Linker,
    Preprocessor,
    Assembler,
}

impl Driver {
    pub(super) fn for_program(program: &str) -> Option<Self> {
        // Installs can add a target prefix or a version suffix, including
        // on the canonical executable behind a link named cc or clang.
        let matches = |family: &[&str]| family.iter().any(|base| driver_name(program, base));
        if matches(&["clang", "clang++", "clang-cl", "clang-cpp"]) {
            Some(Self::Clang)
        } else if matches(&["c++", "cc", "g++", "gcc", "gfortran"]) {
            Some(Self::Gnu)
        } else if matches(&["swiftc", "javac", "rustc", "flang", "flang-new"]) {
            Some(Self::Compiler)
        } else if matches(&["cpp", "cc1", "cc1plus"]) {
            Some(Self::Preprocessor)
        } else if matches(&["as"]) {
            Some(Self::Assembler)
        } else if matches(&[
            "ld", "ld.bfd", "ld.gold", "ld.lld", "ld64", "ld64.lld", "lld", "lld-link", "mold",
        ]) {
            Some(Self::Linker)
        } else {
            None
        }
    }

    pub(super) fn indirect_input(self, word: &str) -> bool {
        let name = word.split_once('=').map_or(word, |(name, _)| name);
        match self {
            Self::Clang | Self::Gnu | Self::Linker => {
                matches!(name, "-filelist" | "--filelist")
                    || linker_script(name, matches!(self, Self::Linker))
                    || (matches!(self, Self::Gnu) && matches!(name, "-specs" | "--specs"))
                    || (matches!(self, Self::Clang)
                        && matches!(
                            name,
                            "--config" | "--config-user-dir" | "--config-system-dir"
                        ))
            }
            _ => false,
        }
    }

    pub(super) fn loader_option(self, option: &str) -> bool {
        matches!(self, Self::Linker | Self::Clang)
            && matches!(option, "-rpath" | "-install_name" | "--rpath")
    }
}

fn driver_name(program: &str, base: &str) -> bool {
    program.match_indices(base).any(|(start, _)| {
        let suffix = &program[start + base.len()..];
        let version = suffix.strip_prefix('-').unwrap_or(suffix);
        (start == 0 || program[..start].ends_with('-'))
            && (suffix.is_empty()
                || (version.starts_with(|c: char| c.is_ascii_digit())
                    && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')))
    })
}

fn linker_script(name: &str, linker: bool) -> bool {
    if matches!(
        name,
        "-Ttext" | "-Tdata" | "-Tbss" | "-Ttext-segment" | "-Trodata-segment" | "-Tldata-segment"
    ) {
        return false;
    }
    name.starts_with("-T")
        || matches!(name, "--script" | "--default-script" | "-dT")
        || (linker
            && matches!(
                name,
                "-script" | "-default-script" | "-c" | "--mri-script" | "-mri-script"
            ))
}

#[derive(Default)]
pub(super) struct Forwarded<'a> {
    linker: Vec<&'a str>,
    preprocessor: Vec<&'a str>,
    assembler: Vec<&'a str>,
}

impl<'a> Forwarded<'a> {
    pub(super) fn collect(
        &mut self,
        word: &'a str,
        words: &mut impl Iterator<Item = &'a str>,
    ) -> bool {
        if let Some(value) = word.strip_prefix("--for-linker=") {
            self.linker.push(value);
        } else if let Some((target, list)) = word.split_once(',') {
            let args = match target {
                "-Wl" => &mut self.linker,
                "-Wp" => &mut self.preprocessor,
                "-Wa" => &mut self.assembler,
                _ => return false,
            };
            args.extend(list.split(','));
        } else {
            let args = match word {
                "-Xlinker" | "--for-linker" => &mut self.linker,
                "-Xpreprocessor" => &mut self.preprocessor,
                "-Xassembler" => &mut self.assembler,
                _ => return false,
            };
            args.extend(words.next());
        }
        true
    }

    pub(super) fn streams(&self) -> [(Driver, &[&str]); 3] {
        [
            (Driver::Linker, &self.linker),
            (Driver::Preprocessor, &self.preprocessor),
            (Driver::Assembler, &self.assembler),
        ]
    }
}

pub(super) fn loader_token(value: &str) -> bool {
    ["@executable_path/", "@loader_path/", "@rpath/"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
}

pub(super) fn driver_value(word: &str) -> Option<&str> {
    let short = word.strip_prefix('-')?;
    if let Some(value) = named_value(short) {
        return Some(value);
    }
    if !short.starts_with('-') {
        if let Some(value) = joined_compiler_value(short).or_else(|| {
            let first = short.chars().next()?;
            "BDFILTUo".contains(first).then(|| &short[1..])
        }) {
            if !value.starts_with('-') {
                return Some(value);
            }
        }
    }
    // Unknown spellings do not have a known boundary. A pathname marker
    // immediately following an option-shaped name starts a possible value.
    let body = short.strip_prefix('-').unwrap_or(short);
    let start = body.find(|c: char| !option_name_byte(c))?;
    let value = &body[start..];
    (start != 0
        && (value.starts_with(['/', '~'])
            || value == ".."
            || value.starts_with("../")
            || value.starts_with("./")))
    .then_some(value)
}

fn option_name_byte(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

pub(super) fn attached(program: &str, short: &str, mut check: impl FnMut(&str)) {
    let family = program_family(program);
    if let Some(value) = named_value(short) {
        check(value);
    } else if let Some(values) = short_values(family) {
        if let Some(value) = bundled_value(short, values) {
            check(value);
        }
        // GNU and BSD tar disagree about which letters take a value.
        if matches!(program, "tar" | "bsdtar") {
            if let Some(value) = bundled_value(short, BSD_TAR_SHORT_VALUES) {
                check(value);
            }
        }
    } else if let Some(value) = joined_compiler_value(short).or_else(|| {
        // The generic check keeps review coverage for tools like make and
        // cmake without guessing at multi-letter option boundaries.
        short
            .chars()
            .next()?
            .is_ascii_alphabetic()
            .then(|| &short[1..])
    }) {
        check(value);
    }
}

fn bundled_value<'a>(short: &'a str, value_letters: &str) -> Option<&'a str> {
    // The first option taking a value consumes the rest of the bundle.
    let (at, flag) = short
        .char_indices()
        .find(|(_, flag)| value_letters.contains(*flag))?;
    Some(&short[at + flag.len_utf8()..])
}

fn named_value(short: &str) -> Option<&str> {
    let (key, value) = short.split_once(['=', ':'])?;
    option_key(key).then_some(value)
}

fn joined_compiler_value(short: &str) -> Option<&str> {
    // Multi-letter compiler options can also be forwarded by build tools.
    // Match the longest applicable spelling before the single-letter form.
    [
        "iwithprefixbefore",
        "iwithprefix",
        "include-pch",
        "iframework",
        "idirafter",
        "isysroot",
        "isystem",
        "imacros",
        "include",
        "iprefix",
        "iquote",
        "MF",
        "MJ",
    ]
    .into_iter()
    .find_map(|option| short.strip_prefix(option))
}
