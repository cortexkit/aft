//! The method-call rules as they were before [`super::rows`]: each reads the
//! file of every method of a name again for every call. Tests resolve the
//! same calls both ways and compare the answers and the recorded keys.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    receiver_projection, rust_receiver_shape, Protected, Resolution, ResolutionKey, Resolver,
    SiteHint, Target, TypeHint, TEMPLATE_SELF_RECEIVER,
};

// The shape census classifies calls by the current rules' exits only.
macro_rules! census_exit {
    ($resolver:expr, $exit:literal, $answer:expr) => {
        $answer
    };
}

static COMPARING: AtomicUsize = AtomicUsize::new(0);
static COMPARED: AtomicUsize = AtomicUsize::new(0);
static COMPARED_HITS: AtomicUsize = AtomicUsize::new(0);
static COMPARED_PROJECTED: AtomicUsize = AtomicUsize::new(0);

/// While one exists, every resolver of the process resolves each call by the
/// old rules too and panics when they differ.
pub struct ComparingOldRules(());

impl ComparingOldRules {
    #[must_use]
    pub fn start() -> Self {
        COMPARING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }

    /// Calls compared since the process started: all of them, those answered
    /// from recorded projections, and those answered from a memo.
    #[must_use]
    pub fn compared() -> [usize; 3] {
        [&COMPARED, &COMPARED_PROJECTED, &COMPARED_HITS].map(|count| count.load(Ordering::SeqCst))
    }
}

impl Drop for ComparingOldRules {
    fn drop(&mut self) {
        COMPARING.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn comparing() -> bool {
    COMPARING.load(Ordering::Relaxed) > 0
}

impl Resolver<'_> {
    /// `site`'s answer, checked against the old rules'.
    pub(super) fn compared_with_old_rules(&self, file: &str, site: &SiteHint) -> Resolution {
        let (answer, keys) = self.recording(|| self.resolve_nonstatic_rows(file, site));
        self.compare(file, site, false, &answer, &keys);
        self.recorded.borrow_mut().extend(keys);
        answer
    }

    /// Checks an answer a memo kept under `key` against what the old rules
    /// give for `site` itself.
    pub(super) fn compare_hit(
        &self,
        file: &str,
        site: &SiteHint,
        key: &ResolutionKey,
        answer: &Resolution,
        keys: &BTreeSet<String>,
    ) {
        self.compare(file, site, key.static_receiver.is_some(), answer, keys);
        COMPARED_HITS.fetch_add(1, Ordering::Relaxed);
    }

    fn compare(
        &self,
        file: &str,
        site: &SiteHint,
        with_static: bool,
        answer: &Resolution,
        keys: &BTreeSet<String>,
    ) {
        #[cfg(feature = "callgraph-shape-census")]
        let exit = self.census_exit.get();
        let visits = self.file_visits.get();
        let (old_answer, old_keys) = self.recording(|| {
            with_static
                .then(|| self.resolve_static(file, site))
                .flatten()
                .unwrap_or_else(|| self.old_resolve_nonstatic(file, site))
        });
        self.file_visits.set(visits);
        #[cfg(feature = "callgraph-shape-census")]
        self.census_exit.set(exit);
        let (mut answer, mut old_answer) = (answer.clone(), old_answer);
        assert_eq!(
            self.protected_methods(&answer.protected),
            self.protected_methods(&old_answer.protected),
            "{file}: what {site:?} protects"
        );
        answer.protected = Protected::None;
        old_answer.protected = Protected::None;
        assert_eq!(answer, old_answer, "{file}: the answer for {site:?}");
        // The keys naming methods replace those of the methods' own lookups.
        let new = keys
            .iter()
            .filter(|key| {
                !["m:", "u:", "mo:", "ms:"]
                    .iter()
                    .any(|kind| key.starts_with(kind))
            })
            .filter(|key| !old_keys.contains(*key))
            .collect::<Vec<_>>();
        assert!(new.is_empty(), "{file}: {site:?} recorded {new:?}");
        COMPARED.fetch_add(1, Ordering::Relaxed);
        if self.projections().is_some() {
            COMPARED_PROJECTED.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn old_methods(&self, file: &str, owner: &str, name: &str, associated: bool) -> Vec<Target> {
        let language = self.known_file(file).language();
        self.methods_named(name)
            .iter()
            .filter(|(method_file, p, m)| {
                p.language() == language
                    && (language != "rust"
                        || associated
                        || rust_receiver_shape(&m.shape) != Some(false))
                    && self
                        .project_type(method_file, &m.owner)
                        .is_some_and(|(f, t)| f == file && t.name == owner)
            })
            .map(|(method_file, _, m)| Target {
                file: method_file.clone(),
                symbol: m.symbol.clone(),
                provenance: "exact",
            })
            .collect()
    }

    fn old_nearest(
        &self,
        file: &str,
        ty: &TypeHint,
        name: &str,
        seen: &mut BTreeSet<(String, String)>,
        associated: bool,
    ) -> Vec<Target> {
        if !seen.insert((file.to_string(), ty.name.clone())) {
            return Vec::new();
        }
        let direct = self.old_methods(file, &ty.name, name, associated);
        if !direct.is_empty() {
            return direct;
        }
        let mut frontier = ty
            .bases
            .iter()
            .filter_map(|base| self.project_type(file, base))
            .collect::<Vec<_>>();
        while !frontier.is_empty() {
            let mut hits = Vec::new();
            let mut next = Vec::new();
            for (file, ty) in frontier {
                if !seen.insert((file.clone(), ty.name.clone())) {
                    continue;
                }
                hits.extend(self.old_methods(&file, &ty.name, name, associated));
                next.extend(
                    ty.bases
                        .iter()
                        .filter_map(|base| self.project_type(&file, base)),
                );
            }
            if !hits.is_empty() {
                return hits;
            }
            frontier = next;
        }
        Vec::new()
    }

    fn old_subtype(
        &self,
        file: &str,
        ty: &TypeHint,
        base_file: &str,
        base: &str,
        seen: &mut BTreeSet<(String, String)>,
    ) -> bool {
        if !seen.insert((file.to_string(), ty.name.clone())) {
            return false;
        }
        ty.bases
            .iter()
            .filter_map(|b| self.project_type(file, b))
            .any(|(f, t)| {
                (f == base_file && t.name == base) || self.old_subtype(&f, t, base_file, base, seen)
            })
    }

    fn old_python_super(&self, file: &str, owner: &str, member: &str) -> Resolution {
        let Some((owner_file, ty)) = self.project_type(file, owner) else {
            return self.old_unknown("python", member);
        };
        let mro = match self.projections() {
            Some(projections) => self.replay_mro(projections, file, owner),
            None => self.python_mro(&owner_file, ty, &mut BTreeSet::new(), &mut BTreeMap::new()),
        };
        let Some(mro) = mro else {
            return self.old_unknown("python", member);
        };
        for (base_file, base) in mro.into_iter().skip(1) {
            if base.starts_with("@unknown:") {
                // An unindexed base is not evidence of a project receiver.
                // Keep the call external instead of marking every project initializer live.
                return Resolution {
                    external: 1,
                    ..Resolution::default()
                };
            }
            if base_file.is_empty() {
                continue;
            }
            let targets = self.old_methods(&base_file, &base, member, false);
            if !targets.is_empty() {
                return Resolution {
                    targets: targets.into_iter().collect(),
                    ..Resolution::default()
                };
            }
        }
        Resolution {
            external: 1,
            ..Resolution::default()
        }
    }

    fn old_cpp_type_match(
        &self,
        file: &str,
        caller: Option<&str>,
        receiver: &str,
        member: &str,
    ) -> Resolution {
        let exact = format!("{receiver}::{member}");
        let nested = format!("::{exact}");
        let targets = self
            .methods_named(member)
            .iter()
            .filter(|(candidate_file, candidate, method)| {
                candidate.language() == "cpp"
                    && (method.symbol == exact || method.symbol.ends_with(&nested))
                    && !(candidate_file.as_str() == file && caller == Some(method.symbol.as_str()))
            })
            .map(|(candidate_file, _, method)| Target {
                file: candidate_file.clone(),
                symbol: method.symbol.clone(),
                provenance: super::super::super::PROVENANCE_TYPE_MATCH,
            })
            .collect::<BTreeSet<_>>();
        match targets.len() {
            0 => Resolution {
                external: 1,
                ..Resolution::default()
            },
            1 => Resolution {
                targets,
                ..Resolution::default()
            },
            _ => Resolution {
                unresolved: 1,
                ..Resolution::default()
            },
        }
    }

    fn old_unknown(&self, language: &str, member: &str) -> Resolution {
        // Through `methods_named`, which reads the source when there is one:
        // a resolver over a source holds no files of its own.
        let protected: BTreeSet<_> = self
            .methods_named(member)
            .iter()
            .filter(|(_, parse, _)| parse.language() == language)
            .map(|(file, _, method)| (file.clone(), method.symbol.clone()))
            .collect();
        if ["go", "python"].contains(&language) {
            return Resolution {
                unresolved: usize::from(!protected.is_empty()),
                external: usize::from(protected.is_empty()),
                protected: Protected::Inline(protected),
                ..Resolution::default()
            };
        }
        let targets = protected
            .iter()
            .filter(|(file, symbol)| {
                let parse = self.known_file(file);
                parse
                    .methods_named_here(member)
                    .into_iter()
                    .find(|m| &m.symbol == symbol)
                    .is_some_and(|m| {
                        m.trait_name.is_some()
                            || self.project_type(file, &m.owner).is_some_and(|(_, t)| {
                                t.interface
                                    || t.bases.iter().any(|base| {
                                        self.project_type(file, base)
                                            .is_some_and(|(_, b)| b.interface)
                                    })
                            })
                            || language == "go" && self.go_interface_requires(&m.name, &m.shape)
                    })
            })
            .map(|(file, symbol)| Target {
                file: file.clone(),
                symbol: symbol.clone(),
                provenance: "name_match",
            })
            .collect();
        Resolution {
            targets,
            unresolved: usize::from(!protected.is_empty()),
            external: usize::from(protected.is_empty()),
            protected: Protected::Inline(protected),
            ..Resolution::default()
        }
    }

    pub fn old_resolve_nonstatic(&self, file: &str, site: &SiteHint) -> Resolution {
        let ordinary = self.old_resolve_nonstatic_legacy(file, site);
        if !ordinary.targets.is_empty()
            || site.dynamic
            || !self
                .lookup(file)
                .is_some_and(|parse| parse.language == "rust")
        {
            return ordinary;
        }
        match self.old_resolve_rust_scope_exact(file, site) {
            Some(target) => census_exit!(
                self,
                "exact",
                Resolution {
                    targets: BTreeSet::from([target]),
                    ..Resolution::default()
                }
            ),
            None => ordinary,
        }
    }

    fn old_resolve_rust_scope_exact(&self, file: &str, site: &SiteHint) -> Option<Target> {
        let member = site.member.as_deref()?;
        let receiver = site.receiver.as_deref()?;
        if receiver.starts_with(TEMPLATE_SELF_RECEIVER) {
            return None;
        }
        let projection = receiver_projection("rust", receiver, member);
        let scoped_receiver = self.rust_scope_type(file, &projection);
        let (type_file, ty, interface) = scoped_receiver
            .clone()
            .or_else(|| self.rust_type_identity(file, &projection))?;
        if interface {
            return None;
        }
        let associated = self.associated_site(file, site.ordinal);
        let mut inherent = BTreeMap::new();
        let mut traits = BTreeMap::new();
        let methods = self.methods_named(member);
        for (candidate, facts, method) in methods.iter() {
            if facts.language() != "rust"
                || !method.has_body
                || rust_receiver_shape(&method.shape) != Some(!associated)
            {
                continue;
            }
            let scoped_owner = self.rust_scope_type(candidate, &method.owner);
            let owner = scoped_owner
                .clone()
                .or_else(|| self.rust_type_identity(candidate, &method.owner));
            if !owner.is_some_and(|(owner_file, owner, _)| owner_file == type_file && owner == ty) {
                continue;
            }
            let mut scoped = scoped_receiver.is_some() || scoped_owner.is_some();
            let targets = if let Some(trait_name) = &method.trait_name {
                let scoped_trait = self.rust_scope_type(candidate, trait_name);
                let Some((trait_file, declaration, interface)) = scoped_trait
                    .clone()
                    .or_else(|| self.rust_type_identity(candidate, trait_name))
                else {
                    continue;
                };
                let local_name = trait_name.rsplit("::").next().unwrap_or(trait_name);
                let scoped_at_site = self.rust_scope_type(file, local_name);
                if !interface
                    || !scoped_at_site
                        .clone()
                        .or_else(|| self.rust_type_identity(file, local_name))
                        .is_some_and(|(scope_file, scope_ty, _)| {
                            scope_file == trait_file && scope_ty == declaration
                        })
                {
                    continue;
                }
                scoped |= scoped_trait.is_some() || scoped_at_site.is_some();
                &mut traits
            } else {
                &mut inherent
            };
            targets.insert((candidate.as_str(), method.symbol.as_str()), scoped);
        }
        let targets = if inherent.is_empty() {
            traits
        } else {
            inherent
        };
        if targets.len() != 1 {
            return None;
        }
        let ((candidate, symbol), scoped) = targets.into_iter().next()?;
        scoped.then(|| Target {
            file: candidate.into(),
            symbol: symbol.into(),
            provenance: "exact",
        })
    }

    fn old_resolve_nonstatic_legacy(&self, file: &str, site: &SiteHint) -> Resolution {
        let parse = self.lookup(file).expect("resolved file has facts");
        if site.dynamic {
            return census_exit!(
                self,
                "dynamic",
                Resolution {
                    dynamic: 1,
                    ..Resolution::default()
                }
            );
        }
        let Some(member) = &site.member else {
            return census_exit!(self, "missing_member", Resolution::default());
        };
        if parse.language == "go" && parse.dispatch.go_package.is_none() {
            return census_exit!(self, "unknown_go_package", self.old_unknown("go", member));
        }
        let Some(receiver) = &site.receiver else {
            return census_exit!(self, "unknown", self.old_unknown(&parse.language, member));
        };
        if parse.language == "rust" {
            if let Some(symbol) = receiver.strip_prefix(TEMPLATE_SELF_RECEIVER) {
                return census_exit!(
                    self,
                    "rust_template_self",
                    Resolution {
                        targets: BTreeSet::from([Target {
                            file: file.to_string(),
                            symbol: symbol.to_string(),
                            provenance: "name_match",
                        }]),
                        ..Resolution::default()
                    }
                );
            }
        }
        if parse.language == "cpp" {
            return census_exit!(
                self,
                "cpp_type_match",
                self.old_cpp_type_match(file, site.caller.as_deref(), receiver, member)
            );
        }
        if parse.language == "python" {
            if let Some(owner) = receiver.strip_prefix("@super:") {
                return census_exit!(
                    self,
                    "python_super",
                    self.old_python_super(file, owner, member)
                );
            }
        }
        let projection = receiver_projection(&parse.language, receiver, member);
        let Some((type_file, ty)) = self.project_type(file, &projection) else {
            return census_exit!(
                self,
                "missing_type",
                Resolution {
                    external: 1,
                    ..Resolution::default()
                }
            );
        };
        let associated = parse.language == "rust" && self.associated_site(file, site.ordinal);
        let mut exact = self.old_nearest(&type_file, ty, member, &mut BTreeSet::new(), associated);
        if parse.language == "rust" {
            // An older method shape may not distinguish an instance method from
            // an associated function. Keep it live without an exact edge.
            if !associated
                && exact.iter().any(|target| {
                    self.known_file(&target.file)
                        .methods_named_here(member)
                        .into_iter()
                        .find(|method| method.symbol == target.symbol)
                        .is_some_and(|method| rust_receiver_shape(&method.shape).is_none())
                })
            {
                return census_exit!(
                    self,
                    "rust_legacy_shape",
                    Resolution {
                        unresolved: 1,
                        protected: Protected::Inline(
                            self.methods_named(member)
                                .iter()
                                .filter(|(_, parse, _)| parse.language() == "rust")
                                .map(|(file, _, method)| (file.clone(), method.symbol.clone()))
                                .collect()
                        ),
                        ..Resolution::default()
                    }
                );
            }
            let methods = self
                .known_file(&type_file)
                .methods_named_here(member)
                .into_iter()
                .filter(|m| {
                    m.owner == ty.name
                        && m.name == *member
                        && (associated || rust_receiver_shape(&m.shape) != Some(false))
                })
                .collect::<Vec<_>>();
            let inherent = methods
                .iter()
                .filter(|m| m.trait_name.is_none())
                .collect::<Vec<_>>();
            if !inherent.is_empty() {
                exact = inherent
                    .iter()
                    .map(|m| Target {
                        file: type_file.clone(),
                        symbol: m.symbol.clone(),
                        provenance: "exact",
                    })
                    .collect();
            } else if !ty.interface {
                exact.retain(|target| {
                    let Some(method) = self
                        .known_file(&target.file)
                        .methods_named_here(member)
                        .into_iter()
                        .find(|m| m.symbol == target.symbol)
                    else {
                        return false;
                    };
                    let trait_name = method.trait_name.as_deref().unwrap_or(&method.owner);
                    if site
                        .caller
                        .as_deref()
                        .and_then(|name| name.rsplit_once("::"))
                        .map(|(scope, _)| scope)
                        == method.symbol.rsplit_once("::").map(|(scope, _)| scope)
                    {
                        return true;
                    }
                    let Some((trait_file, declaration)) =
                        self.project_type(&target.file, trait_name)
                    else {
                        return false;
                    };
                    let caller_name = trait_name.rsplit("::").next().unwrap_or(trait_name);
                    self.project_type(file, caller_name).is_some_and(
                        |(caller_file, caller_trait)| {
                            caller_file == trait_file && caller_trait.name == declaration.name
                        },
                    )
                });
                if exact.len() > 1 {
                    return census_exit!(
                        self,
                        "unknown_rust_ambiguous",
                        self.old_unknown(&parse.language, member)
                    );
                }
            }
        }
        if parse.language == "go" && exact.len() > 1 {
            return census_exit!(
                self,
                "unknown_go_ambiguous",
                self.old_unknown(&parse.language, member)
            );
        }
        let mut targets = exact
            .into_iter()
            .filter(|target| {
                parse.language != "go"
                    || file.ends_with("_test.go")
                    || !target.file.ends_with("_test.go")
            })
            .collect::<BTreeSet<_>>();
        if ty.interface || (!ty.closed && !["rust", "go"].contains(&parse.language.as_str())) {
            for (candidate_file, candidate, method) in self.methods_named(member).iter() {
                let (candidate_file, candidate, method) = (candidate_file, *candidate, *method);
                if candidate.language() != parse.language {
                    continue;
                }
                if parse.language == "go" && candidate.go_package().is_none() {
                    continue;
                }
                if parse.language == "rust"
                    && !associated
                    && rust_receiver_shape(&method.shape) != Some(true)
                {
                    continue;
                }
                {
                    let implements = method.trait_name.as_deref().is_some_and(|name| {
                        self.project_type(candidate_file, name)
                            .is_some_and(|(f, t)| f == type_file && t.name == ty.name)
                    }) || candidate
                        .owner_type(self, candidate_file, &method.owner)
                        .is_some_and(|sub| {
                            self.old_subtype(
                                candidate_file,
                                sub,
                                &type_file,
                                &ty.name,
                                &mut BTreeSet::new(),
                            )
                        })
                        || (parse.language == "go" && ty.interface && {
                            let required = self
                                .known_file(&type_file)
                                .go_methods()
                                .iter()
                                .filter(|m| m.owner == ty.name)
                                .map(|m| (m.name.as_str(), m.shape.as_str()))
                                .collect::<BTreeSet<_>>();
                            !required.is_empty() && candidate.implements(&method.owner, &required)
                        });
                    if implements && !(candidate_file == &type_file && method.owner == ty.name) {
                        targets.insert(Target {
                            file: candidate_file.clone(),
                            symbol: method.symbol.clone(),
                            provenance: "dispatch",
                        });
                    }
                }
            }
        }
        let external = usize::from(targets.is_empty());
        let answer = Resolution {
            targets,
            external,
            ..Resolution::default()
        };
        answer
    }
}
