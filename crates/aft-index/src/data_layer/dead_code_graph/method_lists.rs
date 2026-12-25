//! The methods of one name and language in a view's call graph: what an
//! unknown receiver keeps alive.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::Mutex;

use super::CallGraphFiles;
use crate::callgraph_store::join::dispatch::Protected;

/// One file's methods: its language, and each name's symbols in the order the
/// file declares them, each once.
pub(crate) struct FileMethods {
    pub(crate) language: String,
    pub(crate) names: BTreeMap<String, Vec<String>>,
}

/// The file and symbol of each method of one name and language.
type Named = Arc<[(String, String)]>;

/// The files read and the lists made so far, each once: thousands of files
/// may call the same name.
#[derive(Default)]
pub(crate) struct MethodLists {
    files: Mutex<HashMap<String, Arc<FileMethods>>>,
    named: Mutex<HashMap<(String, String), Named>>,
}

impl MethodLists {
    /// The methods `path` declares.
    ///
    /// # Errors
    ///
    /// When its stored rows cannot be read.
    pub(crate) fn of_file(
        &self,
        source: &(impl CallGraphFiles + ?Sized),
        path: &str,
    ) -> Result<Arc<FileMethods>, String> {
        if let Some(known) = self.files.lock().get(path) {
            return Ok(Arc::clone(known));
        }
        let declared = source.declared_methods(path)?;
        let mut names = BTreeMap::<String, Vec<String>>::new();
        for row in declared.rows {
            let symbols = names.entry(row.name).or_default();
            if !symbols.contains(&row.symbol) {
                symbols.push(row.symbol);
            }
        }
        let methods = Arc::new(FileMethods {
            language: declared.language,
            names,
        });
        Ok(Arc::clone(
            self.files.lock().entry(path.to_string()).or_insert(methods),
        ))
    }

    /// Calls `each` with the file and symbol of every method `protected`
    /// stands for, each once.
    ///
    /// # Errors
    ///
    /// When the stored rows of a file declaring one cannot be read.
    pub(crate) fn for_each(
        &self,
        source: &(impl CallGraphFiles + ?Sized),
        protected: &Protected,
        mut each: impl FnMut(&str, &str),
    ) -> Result<(), String> {
        match protected {
            Protected::None => {}
            Protected::Inline(methods) => {
                for (file, symbol) in methods {
                    each(file, symbol);
                }
            }
            Protected::AllNamed { language, name } => {
                for (file, symbol) in self.named(source, language, name)?.iter() {
                    each(file, symbol);
                }
            }
        }
        Ok(())
    }

    fn named(
        &self,
        source: &(impl CallGraphFiles + ?Sized),
        language: &str,
        name: &str,
    ) -> Result<Named, String> {
        let key = (language.to_string(), name.to_string());
        if let Some(known) = self.named.lock().get(&key) {
            return Ok(Arc::clone(known));
        }
        let mut list = Vec::new();
        for file in source.files_with_method(name)? {
            let methods = self.of_file(source, &file)?;
            if methods.language == language {
                let symbols = methods.names.get(name).into_iter().flatten();
                list.extend(symbols.map(|symbol| (file.clone(), symbol.clone())));
            }
        }
        Ok(Arc::clone(
            self.named.lock().entry(key).or_insert(list.into()),
        ))
    }
}
