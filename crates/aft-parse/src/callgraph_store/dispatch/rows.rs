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
//! holds the keys of all its rows together, as one shared [`KeyLists`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::{
    rust_receiver_shape, view::MethodGroup, MethodHint, Protected, Resolution, Resolver, Target,
    TypeHint,
};

/// The keys one lookup recorded.
type Keys = Arc<[String]>;

/// A name looked up as a type from a file declaring methods or bases.
pub(super) struct TypeLookup {
    pub(super) found: Option<FoundType>,
    keys: Keys,
}

pub(super) struct FoundType {
    pub(super) file: String,
    pub(super) name: String,
    hash: u64,
    interface: bool,
    /// The type's position among its file's types.
    index: usize,
}

impl TypeLookup {
    /// The type's file and name.
    pub(super) fn at(&self) -> Option<(String, String)> {
        let found = self.found.as_ref()?;
        Some((found.file.clone(), found.name.clone()))
    }

    pub(super) fn is_interface(&self) -> bool {
        self.found.as_ref().is_some_and(|found| found.interface)
    }
}

/// Something a method leads to, indexed by [`Indexed`].
trait LeadsTo {
    /// The (file, name) of the type and its [`type_hash`].
    fn leads_to(&self) -> Option<(&str, &str, u64)>;
}

/// Tells types apart faster than their paths and names, which mostly begin
/// alike.
fn type_hash(file: &str, name: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    (file, name).hash(&mut hasher);
    hasher.finish()
}

impl LeadsTo for Arc<TypeLookup> {
    fn leads_to(&self) -> Option<(&str, &str, u64)> {
        let found = self.found.as_ref()?;
        Some((&found.file, &found.name, found.hash))
    }
}

/// The types above one a file declares.
struct Above {
    /// The key of looking the type up in its own file, declared or not.
    declared: Keys,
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
    hash: u64,
    keys: Keys,
}

impl LeadsTo for Arc<ScopeLookup> {
    fn leads_to(&self) -> Option<(&str, &str, u64)> {
        let (file, name, _) = self.found.as_ref()?;
        Some((file, name, self.hash))
    }
}

/// Values by the type they lead to, each type's in the order given.
struct Indexed<T>(Vec<(u64, T)>);

impl<T: LeadsTo> Indexed<T> {
    fn of(values: impl Iterator<Item = T>) -> Self {
        let mut values = values
            .filter_map(|value| Some((value.leads_to()?.2, value)))
            .collect::<Vec<_>>();
        values.sort_by_key(|(hash, _)| *hash);
        Self(values)
    }

    fn at<'s>(&'s self, file: &'s str, name: &'s str) -> impl Iterator<Item = &'s T> + 's {
        let hash = type_hash(file, name);
        let start = self.0.partition_point(|(each, _)| *each < hash);
        self.0[start..]
            .iter()
            .take_while(move |(each, _)| *each == hash)
            .map(|(_, value)| value)
            // Different types may share a hash.
            .filter(move |value| {
                let found = value.leads_to();
                found.is_some_and(|(at, called, _)| at == file && called == name)
            })
    }
}

/// The key lists several rows recorded, each once with how often it was
/// recorded. One key may be in several lists.
struct KeyLists(Vec<(Keys, u32)>);

impl KeyLists {
    fn of<'k>(lists: impl Iterator<Item = &'k Keys>) -> Arc<Self> {
        let mut lists = lists
            .filter(|keys| !keys.is_empty())
            .map(|keys| (Arc::clone(keys), 1))
            .collect::<Vec<_>>();
        // Lookups are shared, so equal lists are mostly one allocation.
        lists.sort_unstable_by_key(|(keys, _)| keys.as_ptr());
        lists.dedup_by(|(each, count), (kept, total)| {
            let same = Arc::ptr_eq(each, kept);
            if same {
                *total += *count;
            }
            same
        });
        Arc::new(Self(lists))
    }

    /// The position of `keys` and how often it was recorded.
    fn position(&self, keys: &Keys) -> Option<(usize, u32)> {
        let at = self
            .0
            .binary_search_by_key(&keys.as_ptr(), |(each, _)| each.as_ptr())
            .ok()?;
        Some((at, self.0[at].1))
    }
}

/// The dependency keys recorded so far: single ones, and the key lists of
/// whole indexes without those, given by position, that were not read.
#[derive(Default)]
pub(super) struct Recorded {
    single: BTreeSet<String>,
    lists: Vec<(Arc<KeyLists>, BTreeSet<usize>)>,
}

impl Recorded {
    pub(super) fn insert(&mut self, key: String) {
        self.single.insert(key);
    }

    pub(super) fn extend(&mut self, keys: impl IntoIterator<Item = String>) {
        self.single.extend(keys);
    }

    fn insert_lists(&mut self, lists: &Arc<KeyLists>, unread: BTreeSet<usize>) {
        // One call visits several types and reads the same rows for each.
        match self
            .lists
            .iter_mut()
            .find(|(known, _)| Arc::ptr_eq(known, lists))
        {
            Some((_, known)) => known.retain(|list| unread.contains(list)),
            None => self.lists.push((Arc::clone(lists), unread)),
        }
    }

    pub(super) fn into_keys(self) -> BTreeSet<String> {
        if self.lists.is_empty() {
            return self.single;
        }
        let read = self.lists.iter().flat_map(|(lists, unread)| {
            let lists = lists.0.iter().enumerate();
            lists.filter(move |(at, _)| !unread.contains(at))
        });
        read.flat_map(|(_, (keys, _))| keys.iter().cloned())
            .chain(self.single)
            .collect()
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

/// Rows by the type they belong to.
struct Owned<L> {
    keys: Arc<KeyLists>,
    by_type: Indexed<OwnedRow<L>>,
}

struct OwnedRow<L> {
    owner: L,
    row: usize,
}

impl<L: LeadsTo> LeadsTo for OwnedRow<L> {
    fn leads_to(&self) -> Option<(&str, &str, u64)> {
        self.owner.leads_to()
    }
}

impl<L: LeadsTo> Owned<L> {
    fn of(rows: Vec<OwnedRow<L>>, keys: impl Fn(&L) -> &Keys) -> Self {
        Self {
            keys: KeyLists::of(rows.iter().map(|row| keys(&row.owner))),
            by_type: Indexed::of(rows.into_iter()),
        }
    }
}

/// Rows that a call through an interface or open type may dispatch to.
struct Dispatched {
    rows: Vec<DispatchedRow>,
    keys: Arc<KeyLists>,
    /// The first stage at which each row leads to a type.
    reached: Indexed<Reached>,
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

impl LeadsTo for Reached {
    fn leads_to(&self) -> Option<(&str, &str, u64)> {
        self.at.leads_to()
    }
}

impl DispatchedRow {
    /// The keys of each lookup a search for a type makes, in order: the
    /// trait, the owner in its own file, then every step above it.
    fn stages(&self) -> impl Iterator<Item = Option<&Keys>> {
        std::iter::once(self.trait_type.as_ref().map(|found| &found.keys))
            .chain([Some(&self.above.declared)])
            .chain(self.above.steps.iter().map(|step| Some(&step.keys)))
    }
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
    owners: OnceMap<(String, Shapes), Owned<Arc<TypeLookup>>>,
    /// Rust methods with a body, by whether they are associated functions.
    scoped: OnceMap<bool, Owned<Arc<ScopeLookup>>>,
    dispatched: OnceMap<(String, Shapes), Dispatched>,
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

    fn recording_keys<T>(&self, work: impl FnOnce() -> T) -> (T, Keys) {
        let (value, keys) = self.recording(work);
        (value, keys.into_iter().collect())
    }

    fn record(&self, keys: &[String]) {
        self.recorded.borrow_mut().extend(keys.iter().cloned());
    }

    /// A lookup of `name` in `file`, kept for the next one. Recorded
    /// projections are such lookups already, so nothing is kept over them.
    fn kept_lookup<V>(
        &self,
        file: &str,
        name: &str,
        of: impl Fn(&mut FileRows) -> &mut HashMap<String, Arc<V>>,
        make: impl FnOnce() -> V,
    ) -> Arc<V> {
        if self.projections().is_some() {
            return Arc::new(make());
        }
        self.rows.lookup(file, name, of, make)
    }

    /// [`Resolver::project_type`] for a name in a file declaring methods or
    /// bases, without recording its keys.
    fn type_lookup(&self, file: &str, name: &str) -> Arc<TypeLookup> {
        self.kept_lookup(
            file,
            name,
            |rows| &mut rows.types,
            || {
                let (found, keys) = self.project_type_apart(file, name);
                let found = found.map(|(type_file, ty)| {
                    let index = self.lookup(&type_file).and_then(|parse| {
                        let mut types = parse.dispatch.types.iter();
                        types.position(|each| std::ptr::eq(each, ty))
                    });
                    FoundType {
                        hash: type_hash(&type_file, &ty.name),
                        name: ty.name.clone(),
                        interface: ty.interface,
                        index: index.expect("a projected type is one of its file's"),
                        file: type_file,
                    }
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
        self.kept_lookup(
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
                    hash: found
                        .as_ref()
                        .map_or(0, |(file, symbol, _)| type_hash(file, symbol)),
                    found,
                    scoped,
                    keys,
                }
            },
        )
    }

    fn above(&self, file: &str, group: MethodGroup<'a>, owner: &str) -> Arc<Above> {
        self.kept_lookup(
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

    /// The types above the one `file` declares as `owner`, recording what
    /// finding them all read.
    pub(super) fn row_above(
        &self,
        file: &str,
        group: MethodGroup<'a>,
        owner: &str,
    ) -> BTreeSet<(String, String)> {
        let above = self.above(file, group, owner);
        self.record(&above.declared);
        for step in &above.steps {
            self.record(&step.keys);
        }
        above.steps.iter().filter_map(|step| step.at()).collect()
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
            let rows = rows
                .in_language(language)
                .filter(|(_, (.., method))| shapes.admits(method))
                .map(|(row, (file, _, method))| OwnedRow {
                    owner: self.type_lookup(file, &method.owner),
                    row,
                });
            Owned::of(rows.collect(), |owner| &owner.keys)
        });
        self.recorded
            .borrow_mut()
            .insert_lists(&owned.keys, BTreeSet::new());
        let rows = owned.by_type.at(file, owner);
        rows.map(|each| each.row).collect()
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
        let owned = rows.scoped.get(associated, || {
            let rows = rows
                .in_language("rust")
                .filter(|(_, (.., method))| {
                    method.has_body && rust_receiver_shape(&method.shape) == Some(!associated)
                })
                .map(|(row, (file, _, method))| OwnedRow {
                    owner: self.scope_lookup(file, &method.owner),
                    row,
                });
            Owned::of(rows.collect(), |owner| &owner.keys)
        });
        self.recorded
            .borrow_mut()
            .insert_lists(&owned.keys, BTreeSet::new());
        let rows = owned.by_type.at(file, owner);
        rows.map(|each| (each.row, each.owner.scoped)).collect()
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
        let reached = dispatched.reached.at(file, base).collect::<Vec<_>>();
        let mut unread = BTreeMap::<usize, u32>::new();
        for hit in &reached {
            let stages = dispatched.rows[hit.dispatched].stages();
            let later = stages.skip(hit.stage + 1).flatten();
            for (list, _) in later.filter_map(|keys| dispatched.keys.position(keys)) {
                *unread.entry(list).or_default() += 1;
            }
        }
        // Another row may have read the same list.
        unread.retain(|list, count| dispatched.keys.0[*list].1 == *count);
        self.recorded
            .borrow_mut()
            .insert_lists(&dispatched.keys, unread.into_keys().collect());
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
        let keys = KeyLists::of(members.iter().flat_map(DispatchedRow::stages).flatten());
        let mut reached = Vec::<Reached>::new();
        for (dispatched, member) in members.iter().enumerate() {
            let first = reached.len();
            let steps = member.above.steps.iter().enumerate();
            let above = steps.map(|(step, at)| (step + 2, at));
            for (stage, at) in member.trait_type.iter().map(|at| (0, at)).chain(above) {
                if at.found.is_some()
                    && !reached[first..]
                        .iter()
                        .any(|each| each.leads_to() == at.leads_to())
                {
                    reached.push(Reached {
                        at: Arc::clone(at),
                        dispatched,
                        stage,
                    });
                }
            }
        }
        Dispatched {
            rows: members,
            keys,
            reached: Indexed::of(reached.into_iter()),
        }
    }

    test_support_visibility! {
    /// The answer for a call of `member` on a receiver of unknown type: every
    /// method of that name in `language` is protected, and those an interface
    /// or a trait may lead to are targets.
    pub(super) fn unknown(&self, language: &str, member: &str) -> Resolution {
            self.depend(super::dependency::unknown(language, member));
            let rows = self.methods_named(member);
            let any = rows.in_language(language).next().is_some();
            let mut targets = BTreeSet::new();
            if !["go", "python"].contains(&language) {
                // The key above covers which methods are abstract; what that
                // follows from is for the files declaring them to record.
                self.recording(|| {
                    let mut symbols = HashSet::new();
                    for (row, (file, _, method)) in rows.in_language(language) {
                        // Only the first method of a symbol says whether it is abstract.
                        if symbols.insert((file, &method.symbol))
                            && self.is_abstract(file, language, member, method)
                        {
                            targets.insert(rows.target(row, "name_match"));
                        }
                    }
                });
            }
            Resolution {
                targets,
                protected: Protected::all_named(language, member),
                unresolved: usize::from(any),
                external: usize::from(!any),
                ..Resolution::default()
            }
        }
    }

    /// The file and symbol of every method `protected` stands for.
    #[cfg(any(test, feature = "test-support"))]
    pub fn protected_methods(&self, protected: &Protected) -> BTreeSet<(String, String)> {
        match protected {
            Protected::None => BTreeSet::new(),
            Protected::Inline(methods) => methods.clone(),
            Protected::AllNamed { language, name } => self
                .methods_named(name)
                .in_language(language)
                .map(|(_, (file, _, method))| (file.clone(), method.symbol.clone()))
                .collect(),
        }
    }

    pub(super) fn is_abstract(
        &self,
        file: &str,
        language: &str,
        member: &str,
        method: &MethodHint,
    ) -> bool {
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

/// The rows worked out so far, for resolvers over the same source on several
/// threads: each lookup is made once instead of once per thread.
#[derive(Clone, Default)]
pub struct SharedRows<'a>(pub(super) Arc<Rows<'a>>);
