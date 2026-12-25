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

/// The files read so far, each once.
#[derive(Default)]
pub(crate) struct MethodLists(Mutex<HashMap<String, Arc<FileMethods>>>);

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
        if let Some(known) = self.0.lock().get(path) {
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
            self.0.lock().entry(path.to_string()).or_insert(methods),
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
                for file in source.files_with_method(name)? {
                    let methods = self.of_file(source, &file)?;
                    if methods.language == *language {
                        for symbol in methods.names.get(name).into_iter().flatten() {
                            each(&file, symbol);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
