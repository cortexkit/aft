//! One row per declared method: what the method-call rules read about it.
//!
//! A row is the method's facts ([`MethodHint`]) and the lookups made from the
//! file that declares it, whose answers no caller influences:
//!
//! | Part | Lookup |
//! |---|---|
//! | owner | [`Resolver::project_type`] of the raw owner name |
//! | trait | [`Resolver::project_type`] of the raw trait name |
//! | scoped owner and trait | the Rust scope binding of that name, else its projection |
//! | above | every type the bases lead to, starting at the type the file itself declares under the raw owner name |
//! | abstract | whether an unknown receiver may reach the method through an interface or a trait |
//!
//! These walks differ on purpose. An inherent Rust `impl` in a file that does
//! not declare its type has an owner but nothing above it, for example.
//!
//! [`Rows`] keeps each lookup once per declaring file. [`NamedRows`] groups
//! the rows of one method name and indexes them by the types they lead to,
//! so a rule finds its methods without going through all of that name.
//!
//! Every lookup keeps the dependency keys it recorded. A calling file still
//! records the keys of each candidate a rule considers, so an index also
//! holds the keys of all its rows together, as one shared [`KeyUnion`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::{
    rust_receiver_shape, view::MethodGroup, MethodHint, Resolution, Resolver, Target, TypeHint,
};

type Key = Arc<str>;

/// A name looked up as a type from a file declaring methods or bases.
pub(super) struct TypeLookup {
    pub(super) found: Option<FoundType>,
    keys: Box<[Key]>,
}

pub(super) struct FoundType {
    pub(super) file: String,
    pub(super) name: String,
    interface: bool,
    /// The type's position among its file's types.
    index: usize,
}

impl TypeLookup {
    /// The found type as (file, name), or empty names when there is none.
    fn at(&self) -> (&str, &str) {
        self.found
            .as_ref()
            .map_or(("", ""), |found| (found.file.as_str(), found.name.as_str()))
    }
}

/// The types above one a file declares.
struct Above {
    /// The key of looking the type up in its own file, declared or not.
    declared: Box<[Key]>,
    /// Each base looked up, in the order a depth-first search asks for them,
    /// a type's bases once. A search for one type stops at the first step
    /// that finds it and reads none of the later ones.
    steps: Vec<Arc<TypeLookup>>,
}

/// A name of a Rust file looked up in its scope and, when the scope binds
/// nothing, as a type.
pub(super) struct ScopeLookup {
    /// File, symbol, and whether it is a trait.
    pub(super) found: Option<(String, String, bool)>,
    /// Whether the scope bound the name.
    pub(super) scoped: bool,
    keys: Box<[Key]>,
}

/// The keys several rows recorded, each with how often it was recorded, in
/// key order.
pub(super) struct KeyUnion(Box<[(Key, u32)]>);

impl KeyUnion {
    fn of<'k>(keys: impl Iterator<Item = &'k Key>) -> Arc<Self> {
        let mut keys = keys.cloned().collect::<Vec<_>>();
        keys.sort_unstable();
        let mut counted = Vec::<(Key, u32)>::new();
        for key in keys {
            match counted.last_mut() {
                Some((last, count)) if *last == key => *count += 1,
                _ => counted.push((key, 1)),
            }
        }
        Arc::new(Self(counted.into()))
    }

    fn count(&self, key: &Key) -> u32 {
        self.0
            .binary_search_by(|(each, _)| each.cmp(key))
            .map_or(0, |at| self.0[at].1)
    }
}

/// The dependency keys recorded so far: single ones, and whole unions with
/// the keys of each that were not read.
#[derive(Default)]
pub(super) struct Recorded {
    single: BTreeSet<String>,
    unions: Vec<(Arc<KeyUnion>, BTreeSet<Key>)>,
}

impl Recorded {
    pub(super) fn insert(&mut self, key: String) {
        self.single.insert(key);
    }

    pub(super) fn extend(&mut self, keys: impl IntoIterator<Item = String>) {
        self.single.extend(keys);
    }

    fn insert_union(&mut self, keys: &Arc<KeyUnion>, mut omitted: BTreeSet<Key>) {
        // One call visits several types and reads the same rows for each.
        match self
            .unions
            .iter_mut()
            .find(|(known, _)| Arc::ptr_eq(known, keys))
        {
            Some((_, known)) => known.retain(|key| omitted.contains(key)),
            None => {
                omitted.retain(|key| keys.count(key) > 0);
                self.unions.push((Arc::clone(keys), omitted));
            }
        }
    }

    pub(super) fn into_keys(self) -> BTreeSet<String> {
        if self.unions.is_empty() {
            return self.single;
        }
        let mut keys = Vec::new();
        for (union, omitted) in &self.unions {
            keys.extend(
                union
                    .0
                    .iter()
                    .filter(|(key, _)| omitted.is_empty() || !omitted.contains(key))
                    .map(|(key, _)| key.to_string()),
            );
        }
        keys.extend(self.single);
        keys.into_iter().collect()
    }
}

/// Which receiver shapes of Rust methods a rule considers. Methods of other
/// languages have no such shape and all count as [`Self::Any`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Shapes {
    Any,
    /// Instance methods and those whose shape does not say.
    NotStatic,
    Instance,
}

impl Shapes {
    pub(super) fn of(language: &str, associated: bool, otherwise: Self) -> Self {
        if language != "rust" || associated {
            Self::Any
        } else {
            otherwise
        }
    }

    pub(super) fn admits(self, method: &MethodHint) -> bool {
        match self {
            Self::Any => true,
            Self::NotStatic => rust_receiver_shape(&method.shape) != Some(false),
            Self::Instance => rust_receiver_shape(&method.shape) == Some(true),
        }
    }
}

/// Rows by the type they belong to, sorted by it and then in row order.
pub(super) struct Owned<L> {
    keys: Arc<KeyUnion>,
    by_type: Vec<(Arc<L>, usize)>,
}

/// Rows that a call through an interface or open type may dispatch to.
pub(super) struct Dispatched {
    rows: Vec<DispatchedRow>,
    keys: Arc<KeyUnion>,
    /// The first stage at which each row leads to a type, sorted by the type
    /// and then in row order.
    reached: Vec<Reached>,
}

struct DispatchedRow {
    row: usize,
    trait_type: Option<Arc<TypeLookup>>,
    above: Arc<Above>,
}

struct Reached {
    at: Arc<TypeLookup>,
    /// Its position in [`Dispatched::rows`].
    dispatched: usize,
    stage: usize,
}

impl DispatchedRow {
    /// The keys of each lookup a search for a type makes, in order: the
    /// trait, the owner in its own file, then every step above it.
    fn stages(&self) -> impl Iterator<Item = &[Key]> {
        let trait_type = self.trait_type.as_ref();
        std::iter::once(trait_type.map_or(&[][..], |found| &found.keys[..]))
            .chain([&self.above.declared[..]])
            .chain(self.above.steps.iter().map(|step| &step.keys[..]))
    }
}

/// An unknown receiver's answer, with the keys of the rows it read.
struct Unknown {
    answer: Resolution,
    keys: Arc<KeyUnion>,
}

/// Values made on first use, by one thread while the others wait.
struct OnceMap<K, V>(Mutex<BTreeMap<K, Arc<OnceLock<Arc<V>>>>>);

impl<K: Ord, V> OnceMap<K, V> {
    fn get(&self, key: K, make: impl FnOnce() -> V) -> Arc<V> {
        let slot = Arc::clone(lock(&self.0).entry(key).or_default());
        Arc::clone(slot.get_or_init(|| Arc::new(make())))
    }
}

impl<K, V> Default for OnceMap<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

test_support_visibility! {
/// The methods of one name with their files: in path order, each file's in
/// file order.
pub(super) type Methods<'a> = Vec<(String, MethodGroup<'a>, &'a MethodHint)>;
}

test_support_visibility! {
/// The rows of every method of one name, and the indexes the rules read.
/// The indexes are the same whichever resolver over the files makes them.
#[derive(Default)]
pub(super) struct NamedRows<'a> {
    methods: Methods<'a>,
    owners: OnceMap<(String, Shapes), Owned<TypeLookup>>,
    /// Rust methods with a body, by whether they are associated functions.
    scoped: OnceMap<bool, Owned<ScopeLookup>>,
    dispatched: OnceMap<(String, Shapes), Dispatched>,
    unknown: OnceMap<String, Unknown>,
}
}

impl<'a> std::ops::Deref for NamedRows<'a> {
    type Target = Methods<'a>;

    fn deref(&self) -> &Methods<'a> {
        &self.methods
    }
}

impl<'a> NamedRows<'a> {
    pub(super) fn new(methods: Methods<'a>) -> Self {
        debug_assert!(
            methods.is_sorted_by(|(a, ..), (b, ..)| a <= b),
            "methods are listed in path order"
        );
        Self {
            methods,
            ..Self::default()
        }
    }

    /// The methods `file` declares.
    pub(super) fn of_file(&self, file: &str) -> impl Iterator<Item = &'a MethodHint> + '_ {
        let start = self
            .methods
            .partition_point(|(each, ..)| each.as_str() < file);
        let end = start + self.methods[start..].partition_point(|(each, ..)| each == file);
        self.methods[start..end]
            .iter()
            .map(|(_, _, method)| *method)
    }

    /// The first method of `file` with `symbol`.
    pub(super) fn first(&self, file: &str, symbol: &str) -> Option<&'a MethodHint> {
        self.of_file(file).find(|method| method.symbol == symbol)
    }

    pub(super) fn target(&self, row: usize, provenance: &'static str) -> Target {
        let (file, _, method) = &self.methods[row];
        Target {
            file: file.clone(),
            symbol: method.symbol.clone(),
            provenance,
        }
    }

    fn in_language<'r>(
        &'r self,
        language: &'r str,
    ) -> impl Iterator<Item = (usize, &'r (String, MethodGroup<'a>, &'a MethodHint))> {
        self.methods
            .iter()
            .enumerate()
            .filter(move |(_, (_, group, _))| group.language() == language)
    }
}

/// The lookups made from one file.
#[derive(Default)]
struct FileRows {
    types: HashMap<String, Arc<TypeLookup>>,
    above: HashMap<String, Arc<Above>>,
    scopes: HashMap<String, Arc<ScopeLookup>>,
}

/// The rows resolvers over the same files have worked out.
#[derive(Default)]
pub(super) struct Rows<'a> {
    files: Mutex<HashMap<String, FileRows>>,
    names: Mutex<HashMap<String, Arc<NamedRows<'a>>>>,
}

impl<'a> Rows<'a> {
    pub(super) fn named(&self, member: &str) -> Option<Arc<NamedRows<'a>>> {
        lock(&self.names).get(member).cloned()
    }

    /// Keeps `rows` for `member`, or returns those another thread kept.
    pub(super) fn keep(&self, member: &str, rows: Arc<NamedRows<'a>>) -> Arc<NamedRows<'a>> {
        Arc::clone(lock(&self.names).entry(member.to_string()).or_insert(rows))
    }

    /// The lookup of `name` in `file` from the map `of` picks. Two threads
    /// may both make it; the answers are equal and the first is kept.
    fn lookup<V>(
        &self,
        file: &str,
        name: &str,
        of: impl Fn(&mut FileRows) -> &mut HashMap<String, Arc<V>>,
        make: impl FnOnce() -> V,
    ) -> Arc<V> {
        if let Some(rows) = lock(&self.files).get_mut(file) {
            if let Some(found) = of(rows).get(name) {
                return Arc::clone(found);
            }
        }
        let made = Arc::new(make());
        let mut files = lock(&self.files);
        let rows = files.entry(file.to_string()).or_default();
        Arc::clone(of(rows).entry(name.to_string()).or_insert(made))
    }
}

impl<'a> Resolver<'a> {
    /// What `work` returns and the keys it records, which this resolver does
    /// not record.
    pub(super) fn recording<T>(&self, work: impl FnOnce() -> T) -> (T, BTreeSet<String>) {
        let outer = self.recorded.take();
        let value = work();
        let keys = self.recorded.replace(outer).into_keys();
        (value, keys)
    }

    fn recording_keys<T>(&self, work: impl FnOnce() -> T) -> (T, Box<[Key]>) {
        let (value, keys) = self.recording(work);
        (value, keys.into_iter().map(Key::from).collect())
    }

    fn record(&self, keys: &[Key]) {
        self.recorded
            .borrow_mut()
            .extend(keys.iter().map(|key| key.to_string()));
    }

    /// [`Resolver::project_type`] for a name in a file declaring methods or
    /// bases, without recording its keys.
    fn type_lookup(&self, file: &str, name: &str) -> Arc<TypeLookup> {
        self.rows.lookup(
            file,
            name,
            |rows| &mut rows.types,
            || {
                let (found, keys) = self.recording_keys(|| {
                    self.project_type(file, name).map(|(type_file, ty)| {
                        let index = self.lookup(&type_file).and_then(|parse| {
                            let types = parse.dispatch.types.iter();
                            types.into_iter().position(|each| std::ptr::eq(each, ty))
                        });
                        FoundType {
                            name: ty.name.clone(),
                            interface: ty.interface,
                            index: index.expect("a projected type is one of its file's"),
                            file: type_file,
                        }
                    })
                });
                TypeLookup { found, keys }
            },
        )
    }

    /// The type of `file`'s `name`, as [`Resolver::project_type`] answers and
    /// records it, for a name of a declaring file.
    pub(super) fn row_type(&self, file: &str, name: &str) -> Arc<TypeLookup> {
        let lookup = self.type_lookup(file, name);
        self.record(&lookup.keys);
        lookup
    }

    fn hint(&self, found: &FoundType) -> &'a TypeHint {
        let parse = self.lookup(&found.file).expect("a found type has a file");
        &parse.dispatch.types[found.index]
    }

    /// `name` of the Rust file `file` in its scope, else as a type, recording
    /// what the lookup read.
    pub(super) fn row_scope(&self, file: &str, name: &str) -> Arc<ScopeLookup> {
        let lookup = self.scope_lookup(file, name);
        self.record(&lookup.keys);
        lookup
    }

    fn scope_lookup(&self, file: &str, name: &str) -> Arc<ScopeLookup> {
        self.rows.lookup(
            file,
            name,
            |rows| &mut rows.scopes,
            || {
                let ((found, scoped), keys) = self.recording_keys(|| {
                    let scoped = self.rust_scope_type(file, name);
                    let is_scoped = scoped.is_some();
                    let found = scoped.or_else(|| self.rust_type_identity(file, name));
                    (found, is_scoped)
                });
                ScopeLookup {
                    found,
                    scoped,
                    keys,
                }
            },
        )
    }

    fn above(&self, file: &str, group: MethodGroup<'a>, owner: &str) -> Arc<Above> {
        self.rows.lookup(
            file,
            owner,
            |rows| &mut rows.above,
            || {
                let (declared_type, declared) =
                    self.recording_keys(|| group.owner_type(self, file, owner));
                let mut steps = Vec::new();
                if let Some(ty) = declared_type {
                    self.walk_bases(file, ty, &mut HashSet::new(), &mut steps);
                }
                Above { declared, steps }
            },
        )
    }

    fn walk_bases(
        &self,
        file: &str,
        ty: &'a TypeHint,
        seen: &mut HashSet<(String, String)>,
        steps: &mut Vec<Arc<TypeLookup>>,
    ) {
        if !seen.insert((file.to_string(), ty.name.clone())) {
            return;
        }
        for base in &ty.bases {
            let step = self.type_lookup(file, base);
            steps.push(Arc::clone(&step));
            if let Some(found) = &step.found {
                self.walk_bases(&found.file, self.hint(found), seen, steps);
            }
        }
    }

    /// Records every key of `keys` but `omitted`.
    fn record_union(&self, keys: &Arc<KeyUnion>, omitted: BTreeSet<Key>) {
        self.recorded.borrow_mut().insert_union(keys, omitted);
    }

    /// The rows of `rows` in `language` with one of `shapes` whose owner is
    /// the type `owner` of `file`, recording what every owner lookup read.
    pub(super) fn owned_rows(
        &self,
        rows: &NamedRows<'a>,
        language: &str,
        shapes: Shapes,
        file: &str,
        owner: &str,
    ) -> Vec<usize> {
        let owned = rows.owners.get((language.to_string(), shapes), || {
            let mut by_type = rows
                .in_language(language)
                .filter(|(_, (.., method))| shapes.admits(method))
                .map(|(row, (file, _, method))| (self.type_lookup(file, &method.owner), row))
                .collect::<Vec<_>>();
            let keys = KeyUnion::of(by_type.iter().flat_map(|(lookup, _)| &lookup.keys));
            by_type.retain(|(lookup, _)| lookup.found.is_some());
            by_type.sort_by(|(a, _), (b, _)| a.at().cmp(&b.at()));
            Owned { keys, by_type }
        });
        self.record_union(&owned.keys, BTreeSet::new());
        same_type(&owned.by_type, (file, owner), |(lookup, _)| lookup.at())
            .iter()
            .map(|(_, row)| *row)
            .collect()
    }

    /// The Rust rows with a body, associated functions or not, whose owner is
    /// `owner` of `file` by scope or else by type, each with whether the
    /// scope says so. Records what every owner lookup read.
    pub(super) fn scoped_rows(
        &self,
        rows: &NamedRows<'a>,
        associated: bool,
        file: &str,
        owner: &str,
    ) -> Vec<(usize, bool)> {
        fn at(lookup: &ScopeLookup) -> (&str, &str) {
            let found = lookup.found.as_ref();
            found.map_or(("", ""), |(file, name, _)| (file.as_str(), name.as_str()))
        }
        let owned = rows.scoped.get(associated, || {
            let mut by_type = rows
                .in_language("rust")
                .filter(|(_, (.., method))| {
                    method.has_body && rust_receiver_shape(&method.shape) == Some(!associated)
                })
                .map(|(row, (file, _, method))| (self.scope_lookup(file, &method.owner), row))
                .collect::<Vec<_>>();
            let keys = KeyUnion::of(by_type.iter().flat_map(|(lookup, _)| &lookup.keys));
            by_type.retain(|(lookup, _)| lookup.found.is_some());
            by_type.sort_by(|(a, _), (b, _)| at(a).cmp(&at(b)));
            Owned { keys, by_type }
        });
        self.record_union(&owned.keys, BTreeSet::new());
        same_type(&owned.by_type, (file, owner), |(lookup, _)| at(lookup))
            .iter()
            .map(|(lookup, row)| (*row, lookup.scoped))
            .collect()
    }

    /// The rows of `rows` in `language` with one of `shapes` that implement
    /// or extend the type `base` of `file`: through their trait, or because
    /// it is above the type their file declares. `also` may add one that
    /// does neither. Records what looking for the type read, which for a row
    /// that leads to it ends there.
    pub(super) fn dispatched_rows(
        &self,
        rows: &NamedRows<'a>,
        language: &str,
        shapes: Shapes,
        file: &str,
        base: &str,
        mut also: impl FnMut(MethodGroup<'a>, &MethodHint) -> bool,
    ) -> Vec<usize> {
        let dispatched = rows.dispatched.get((language.to_string(), shapes), || {
            self.dispatched(rows, language, shapes)
        });
        let reached = same_type(&dispatched.reached, (file, base), |reached| reached.at.at());
        let mut unread = BTreeMap::<&Key, u32>::new();
        for hit in reached {
            let stages = dispatched.rows[hit.dispatched].stages();
            for key in stages.skip(hit.stage + 1).flatten() {
                *unread.entry(key).or_default() += 1;
            }
        }
        // Another row may have read the same key.
        let omitted = unread
            .into_iter()
            .filter(|(key, count)| dispatched.keys.count(key) == *count)
            .map(|(key, _)| Arc::clone(key))
            .collect();
        self.record_union(&dispatched.keys, omitted);
        let mut reached = reached.iter().map(|hit| hit.dispatched).peekable();
        dispatched
            .rows
            .iter()
            .enumerate()
            .filter(|(index, each)| {
                reached.next_if_eq(index).is_some() || {
                    let (_, group, method) = &rows.methods[each.row];
                    also(*group, method)
                }
            })
            .map(|(_, each)| each.row)
            .collect()
    }

    fn dispatched(&self, rows: &NamedRows<'a>, language: &str, shapes: Shapes) -> Dispatched {
        let members = rows
            .in_language(language)
            .filter(|(_, (_, group, method))| {
                (language != "go" || group.go_package().is_some()) && shapes.admits(method)
            })
            .map(|(row, (file, group, method))| DispatchedRow {
                row,
                trait_type: method
                    .trait_name
                    .as_deref()
                    .map(|name| self.type_lookup(file, name)),
                above: self.above(file, *group, &method.owner),
            })
            .collect::<Vec<_>>();
        let keys = KeyUnion::of(members.iter().flat_map(DispatchedRow::stages).flatten());
        let mut reached = Vec::<Reached>::new();
        for (dispatched, member) in members.iter().enumerate() {
            let first = reached.len();
            let steps = member.above.steps.iter().enumerate();
            let above = steps.map(|(step, at)| (step + 2, at));
            for (stage, at) in member.trait_type.iter().map(|at| (0, at)).chain(above) {
                if at.found.is_some()
                    && !reached[first..].iter().any(|each| each.at.at() == at.at())
                {
                    reached.push(Reached {
                        at: Arc::clone(at),
                        dispatched,
                        stage,
                    });
                }
            }
        }
        reached.sort_by(|a, b| a.at.at().cmp(&b.at.at()));
        Dispatched {
            rows: members,
            keys,
            reached,
        }
    }

    test_support_visibility! {
    /// The answer for a call of `member` on a receiver of unknown type: every
    /// method of that name is protected, and those an interface or a trait
    /// may lead to are targets.
    pub(super) fn unknown(&self, language: &str, member: &str) -> Resolution {
            let rows = self.methods_named(member);
            let unknown = rows
                .unknown
                .get(language.to_string(), || self.unknown_answer(&rows, language, member));
            self.record_union(&unknown.keys, BTreeSet::new());
            unknown.answer.clone()
        }
    }

    fn unknown_answer(&self, rows: &NamedRows<'a>, language: &str, member: &str) -> Unknown {
        let mut protected = BTreeSet::new();
        let mut targets = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for (row, (file, _, method)) in rows.in_language(language) {
            // Only the first method of a symbol says whether it is abstract.
            if !protected.insert((file.clone(), method.symbol.clone()))
                || ["go", "python"].contains(&language)
            {
                continue;
            }
            let (is_abstract, read) =
                self.recording_keys(|| self.is_abstract(file, language, member, method));
            keys.extend(read);
            if is_abstract {
                targets.insert(rows.target(row, "name_match"));
            }
        }
        Unknown {
            keys: KeyUnion::of(keys.iter()),
            answer: Resolution {
                targets,
                unresolved: usize::from(!protected.is_empty()),
                external: usize::from(protected.is_empty()),
                protected,
                ..Resolution::default()
            },
        }
    }

    fn is_abstract(&self, file: &str, language: &str, member: &str, method: &MethodHint) -> bool {
        self.depend(super::dependency::file(file));
        method.trait_name.is_some()
            || self
                .row_type(file, &method.owner)
                .found
                .as_ref()
                .is_some_and(|owner| {
                    owner.interface
                        || self.hint(owner).bases.iter().any(|base| {
                            // From the method's file, wherever the owner is.
                            let base = self.row_type(file, base);
                            base.found.as_ref().is_some_and(|base| base.interface)
                        })
                })
            || language == "go" && self.go_interface_requires(member, &method.shape)
    }
}

/// The part of `sorted`, which is sorted by the types `at` names, about the
/// type `wanted`: (file, name).
fn same_type<'s, T>(
    sorted: &'s [T],
    wanted: (&str, &str),
    at: impl Fn(&T) -> (&str, &str),
) -> &'s [T] {
    let start = sorted.partition_point(|each| at(each) < wanted);
    let len = sorted[start..].partition_point(|each| at(each) == wanted);
    &sorted[start..start + len]
}

/// The rows worked out so far, for resolvers over the same source on several
/// threads: each lookup is made once instead of once per thread.
#[derive(Clone, Default)]
pub struct SharedRows<'a>(pub(super) Arc<Rows<'a>>);
