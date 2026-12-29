use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Error {
    Text(String),
    Parse(serde_json::Value),
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Text(message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

/// The production signed-card probe never calls `request`: an absent grammar
/// fails the probe instead of opening a network connection.
pub fn run(args: Vec<OsString>) -> Result<(), Error> {
    let mut args = args.into_iter();
    match args.next() {
        Some(flag) if flag == "--storage-dir" => {}
        Some(flag) => {
            return Err(format!("expected --storage-dir before {}", flag.to_string_lossy()).into())
        }
        None => return Err("missing --storage-dir".into()),
    }
    let storage = PathBuf::from(args.next().ok_or("--storage-dir needs a value")?);
    if !storage.is_absolute() {
        return Err("--storage-dir must be absolute".into());
    }
    let mut file = None;
    #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
    let (mut download, mut parallel) = (false, false);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--file") if file.is_none() => {
                file = Some(PathBuf::from(args.next().ok_or("--file needs a value")?));
            }
            #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
            Some("--download") => download = true,
            #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
            Some("--parallel") => parallel = true,
            _ => {
                return Err(format!(
                    "unexpected grammar smoke argument: {}",
                    flag.to_string_lossy()
                )
                .into())
            }
        }
    }
    #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
    if parallel && file.is_none() {
        return Err("parallel grammar smoke requires --file".into());
    }
    let mut config = aft::config::Config {
        storage_dir: Some(storage),
        cache_dir_opt_out: true,
        ..Default::default()
    };
    if let Some(warning) = aft::root_cache::prepare_cache_root(&mut config) {
        return Err(warning.message.into());
    }
    aft::grammar::configure(&config);
    let registry =
        aft::grammar::registry("luau").ok_or("Luau grammar is missing from the manifest")?;
    #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
    if download {
        let _ = registry.request();
        if !registry.wait_until_settled(std::time::Duration::from_secs(40)) {
            return Err("grammar smoke download timed out".into());
        }
    }
    let tree = if let Some(file) = file {
        #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
        if parallel {
            use rayon::prelude::*;
            let trees = rayon::ThreadPoolBuilder::new()
                .num_threads(8)
                .build()
                .map_err(|e| e.to_string())?
                .install(|| {
                    (0..32)
                        .into_par_iter()
                        .map(|_| parse_file(&file))
                        .collect::<Result<Vec<_>, _>>()
                })?;
            let first = trees[0].root_node().to_sexp();
            if trees.iter().any(|tree| tree.root_node().to_sexp() != first) {
                return Err("parallel grammar smoke trees differ".into());
            }
        }
        parse_file(&file)?
    } else {
        aft::parser::parse_luau_source(
            std::path::Path::new("<grammar-smoke>"),
            "local function f() return 1 end",
        )
        .map_err(|error| Error::Parse(error.to_error_json()))?
    };
    if tree.root_node().has_error() || tree.root_node().kind() != "chunk" {
        return Err("grammar smoke parse failed".into());
    }
    let mut result = serde_json::json!({
        "language": "luau", "engine_target": aft::grammar::engine_target("luau").map_err(|error| error.message)?, "hash": registry.identity(), "compile_ms": registry.compile_ms(),
        "tree": tree.root_node().to_sexp(), "test_seams": cfg!(feature = "test-hooks"),
    });
    #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
    {
        result["compile_count"] = registry.compile_count().into();
    }
    #[cfg(not(all(feature = "test-hooks", feature = "wasm-grammars")))]
    let _ = &mut result;
    cortexkit_cli_output::write_all(format!("{result}\n").as_bytes())
        .map_err(|error| format!("could not write the result: {error}").into())
}

fn parse_file(file: &std::path::Path) -> Result<tree_sitter::Tree, Error> {
    let (tree, language) = aft::parser::FileParser::new()
        .with_dynamic_languages(true)
        .parse_cloned(file)
        .map_err(|error| Error::Parse(error.to_error_json()))?;
    if language != aft::parser::LangId::Luau {
        return Err("grammar smoke requires a Luau file".into());
    }
    Ok(tree)
}
