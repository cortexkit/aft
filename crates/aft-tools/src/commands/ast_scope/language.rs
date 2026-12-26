use std::path::Path;
use std::time::Instant;

use ast_grep_core::tree_sitter::{LanguageExt, StrDoc};
use ast_grep_core::{AstGrep, Pattern};

use crate::ast_grep_lang::systemverilog::{HdlDocument, SystemVerilogLang};
use crate::ast_grep_lang::AstGrepLang::{self, *};
use crate::context::AppContext;
use crate::error::AftError;
use crate::protocol::Response;

const HDL: &str = "systemverilog";
const PATTERN_PATH: &str = "<SystemVerilog pattern>.sv";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AstLanguage {
    Linked(AstGrepLang),
    SystemVerilog,
}

use AstLanguage::{Linked, SystemVerilog as Downloaded};

// Canonical tool names only; the command dispatch also accepts aliases.
const AST_LANGUAGES: &[(&str, AstLanguage)] = &[
    ("typescript", Linked(TypeScript)),
    ("tsx", Linked(Tsx)),
    ("javascript", Linked(JavaScript)),
    ("python", Linked(Python)),
    ("rust", Linked(Rust)),
    ("go", Linked(Go)),
    ("c", Linked(C)),
    ("cpp", Linked(Cpp)),
    ("cuda", Linked(Cuda)),
    ("metal", Linked(Metal)),
    ("zig", Linked(Zig)),
    ("csharp", Linked(CSharp)),
    ("solidity", Linked(Solidity)),
    ("scss", Linked(Scss)),
    ("vue", Linked(Vue)),
    ("json", Linked(Json)),
    ("java", Linked(Java)),
    ("ruby", Linked(Ruby)),
    ("kotlin", Linked(Kotlin)),
    ("swift", Linked(Swift)),
    ("php", Linked(Php)),
    ("lua", Linked(Lua)),
    ("perl", Linked(Perl)),
    ("pascal", Linked(Pascal)),
    ("r", Linked(R)),
    ("groovy", Linked(Groovy)),
    ("objc", Linked(ObjC)),
    ("nix", Linked(Nix)),
    ("systemverilog", Downloaded),
];

pub(crate) fn unsupported_language(id: &str, command: &str, name: &str) -> Response {
    let supported = AST_LANGUAGES
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    Response::error(
        id,
        "invalid_request",
        format!("{command}: unsupported language '{name}'. Supported: {supported}"),
    )
}

pub(crate) enum AstDocument {
    Linked(AstGrep<StrDoc<AstGrepLang>>),
    SystemVerilog(HdlDocument),
}

impl AstLanguage {
    pub(crate) fn from_str(lang: &str) -> Option<Self> {
        if lang.eq_ignore_ascii_case(HDL) {
            Some(Self::SystemVerilog)
        } else {
            AstGrepLang::from_str(lang).map(Self::Linked)
        }
    }

    pub(crate) fn linked(&self) -> Option<&AstGrepLang> {
        match self {
            Self::Linked(lang) => Some(lang),
            Self::SystemVerilog => None,
        }
    }

    pub(crate) fn is_hdl(&self) -> bool {
        matches!(self, Self::SystemVerilog)
    }

    pub(crate) fn matches_path(&self, path: &Path) -> bool {
        match self {
            Self::Linked(lang) => lang.matches_path(path),
            Self::SystemVerilog => crate::grammar::manifest_for_path(path)
                .is_some_and(|manifest| manifest.language == HDL),
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.is_hdl().then(|| {
            let limit =
                crate::grammar::parse_deadline(HDL).expect("SystemVerilog has a parse deadline");
            let deadline = Instant::now() + limit;
            aft_base::work_deadline::current().map_or(deadline, |outer| deadline.min(outer))
        })
    }

    pub(crate) fn compile_hdl(
        &self,
        id: &str,
        ctx: &AppContext,
        source: &str,
    ) -> Result<(SystemVerilogLang, Pattern), Response> {
        let path = Path::new(PATTERN_PATH);
        let compile = || {
            crate::grammar::configure(&ctx.config());
            let registry = crate::grammar::registry(HDL).expect("SystemVerilog manifest entry");
            let grammar = crate::bounded_io::with_grammar_preparation(path, || registry.request())
                .map_err(|error| io_error(path, error))??;
            let lang = SystemVerilogLang::new(grammar);
            let pattern = lang.compile_pattern(source)?;
            Ok::<_, AftError>((lang, pattern))
        };
        let (lang, pattern) = compile().map_err(|error| {
            if aft_base::work_deadline::expired() {
                hdl_timeout_response(id)
            } else {
                crate::data_layer::grammar::error_response_for_path(id, &error, path)
            }
        })?;
        let Some(pattern) = pattern else {
            return Err(Response::error(id, "invalid_pattern", "A SystemVerilog pattern must parse as one design unit, module member, or procedural statement."));
        };
        Ok((lang, pattern))
    }

    pub(crate) fn document(
        &self,
        hdl: Option<&SystemVerilogLang>,
        path: &Path,
        source: &str,
    ) -> Result<Option<AstDocument>, AftError> {
        match self {
            Self::Linked(lang) => Ok(Some(AstDocument::Linked(lang.ast_grep(source)))),
            Self::SystemVerilog => hdl
                .expect("prepared SystemVerilog grammar")
                .parse_document(path, source)
                .map(|doc| doc.map(AstDocument::SystemVerilog)),
        }
    }
}

pub(crate) fn within_deadline<T>(
    deadline: Option<Instant>,
    work: impl FnOnce() -> T,
) -> Result<T, aft_base::work_deadline::WorkDeadlineExceeded> {
    if let Some(deadline) = deadline {
        aft_base::work_deadline::run(deadline, work)
    } else {
        Ok(work())
    }
}

pub(crate) fn hdl_timeout_response(id: &str) -> Response {
    Response::error_with_data(
        id,
        "analysis_timeout",
        "SystemVerilog AST analysis exceeded the work deadline.",
        serde_json::json!({"complete": false}),
    )
}

pub(crate) fn io_error(path: &Path, error: std::io::Error) -> AftError {
    AftError::IoError {
        path: path.display().to_string(),
        message: error.to_string(),
    }
}

pub(crate) fn hdl_gap(path: &Path, error: &AftError) -> serde_json::Value {
    let mut gap = error.to_error_json();
    gap["file"] = serde_json::json!(path.display().to_string());
    gap["reason"] = error.code().into();
    gap
}

pub(crate) fn hdl_timeout_gap(path: &Path) -> serde_json::Value {
    serde_json::json!({"file":path.display().to_string(),"reason":"analysis_timeout","code":"analysis_timeout","message":"SystemVerilog AST analysis exceeded the work deadline."})
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn ast_inventory_lists_each_dispatch_language_once() {
        let mut names = BTreeSet::new();
        for (name, expected) in AST_LANGUAGES {
            assert!(names.insert(name), "duplicate AST language name {name}");
            assert_eq!(
                AstLanguage::from_str(name).as_ref(),
                Some(expected),
                "{name}"
            );
        }
        for lang in AstGrepLang::ALL {
            assert_eq!(
                AST_LANGUAGES
                    .iter()
                    .filter(|(_, variant)| variant.linked() == Some(lang))
                    .count(),
                1,
                "the Rust inventory must name {lang:?} exactly once"
            );
        }
    }
}
