//! The method rows of each file ([`DeclaredMethods`]) as an engine works
//! them out again, and which calls a change of them reaches.

use super::*;
use crate::callgraph_store::join::dispatch::declared::{ChangedRows, DeclaredMethods};

impl Resolutions {
    /// The method rows `path`'s resolution holds, read without decoding the
    /// rest of it. `None` for a path without a resolution.
    ///
    /// # Errors
    ///
    /// When the resolution cannot be read: a file whose earlier rows are
    /// unknown must not pass for one that declared no methods.
    pub(crate) fn declared(
        &self,
        path: &str,
    ) -> Result<Option<DeclaredMethods>, ManifestJoinError> {
        let Some(slot) = self.map.get(path) else {
            return Ok(None);
        };
        let read = match (slot.value.get(), &slot.source) {
            (Some(value), _) => value.as_ref().map(|file| file.methods.clone()),
            (None, ResolutionSource::Stored(stored)) => stored.declared_of(path),
            (None, ResolutionSource::Encoded(encoded)) => encoded.declared().ok(),
            (None, ResolutionSource::Memory) => None,
        };
        read.map(Some).ok_or_else(|| unreadable(path))
    }
}

pub(crate) fn unreadable(path: &str) -> ManifestJoinError {
    ManifestJoinError::Parse(format!("stored resolution of {path} could not be read"))
}

impl MethodCallInputs {
    /// The rows of the methods each of `paths` declares, from the current
    /// inputs. Inputs computed on the way are kept for later updates.
    pub(in crate::data_layer) fn declared_methods(
        &mut self,
        inputs: &CheckoutInputs,
        resolved: &(dyn ResolutionLookup + Sync),
        paths: &[&String],
        guard: Option<&RefreshMemory>,
    ) -> Result<Vec<(String, DeclaredMethods)>, UpdateError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let source = SiteSource::new(inputs, resolved, self, guard)?;
        let declared = {
            let lookups = SharedRows::default();
            let chunk = paths
                .len()
                .div_ceil(rayon::current_num_threads() * 4)
                .max(1);
            let carry = crate::alloc_trace::carry();
            paths
                .par_chunks(chunk)
                .map(|chunk| {
                    let _label = carry.enter();
                    let resolver = Resolver::over(&source).with_shared_rows(&lookups);
                    chunk
                        .iter()
                        .map(|path| {
                            guard.file()?;
                            let declared = resolver.declared_methods(path);
                            Ok(((*path).clone(), declared.ok_or_else(|| unreadable(path))?))
                        })
                        .collect::<Result<Vec<_>, UpdateError>>()
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        source.take_error()?;
        for (path, file) in source.into_loaded(guard)? {
            self.files.insert(path, file);
        }
        Ok(declared.into_iter().flatten().collect())
    }

    /// Adds to `changed` the key of each unknown receiver's answer that said
    /// there was no method of a name and no longer does, or the reverse.
    pub(crate) fn add_first_and_last(&self, inputs: &CheckoutInputs, changed: &mut ChangedRows) {
        for ((language, name), files) in &changed.declaring {
            let elsewhere = self.files_with_method(name).into_iter().any(|file| {
                !files.contains_key(&file)
                    && inputs.parses.read(&file).is_some_and(|(_, parse)| {
                        // A file can be listed for another name whose hash is
                        // the same.
                        parse.language == *language
                            && parse
                                .dispatch
                                .methods
                                .iter()
                                .any(|method| method.name == *name)
                    })
            });
            // A file listed neither here nor elsewhere had no such method
            // before and has none now.
            let after = files.values().any(|declares| *declares);
            let before = files.values().any(|declares| !*declares);
            if !elsewhere && before != after {
                changed.keys.insert(dependency::unknown(language, name));
            }
        }
    }

    /// Every file that declares a method `name`, in path order. May list a
    /// few that declare none.
    pub(super) fn files_with_method(&self, name: &str) -> BTreeSet<String> {
        let mut files = self.stored_files(aft_store::graph::TermKind::MethodName, name);
        if let Some(own) = self.methods.get(name) {
            files.extend(own.iter().cloned());
        }
        files
    }

    /// The stored files filed under `term` that are not filed in memory.
    pub(super) fn stored_files(
        &self,
        kind: aft_store::graph::TermKind,
        term: &str,
    ) -> BTreeSet<String> {
        self.stored
            .as_ref()
            .map(|stored| {
                stored
                    .files_recording(kind, term.as_bytes())
                    .into_iter()
                    .filter(|file| !self.own.contains(file))
                    .collect()
            })
            .unwrap_or_default()
    }
}
