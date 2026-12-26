//! The local names that hold the value `trace_data` follows, as its walk
//! passes assignments, declarations and the ends of blocks.

use std::collections::HashMap;
use std::ops::ControlFlow;

use tree_sitter::Node;

use super::{find_child_by_kind, function_container, is_identifier_reference, trace_node_text};

/// Each name that holds the value, with whether it does so only approximately.
#[derive(Debug, Default)]
pub(super) struct TrackedBindings {
    approximate_by_name: HashMap<String, bool>,
    /// For each block around the walk, innermost last, the names declared in
    /// it and what each meant outside: `None` when it did not hold the value.
    scopes: Vec<HashMap<String, Option<bool>>>,
    /// The followed name while it is a local that has no value yet.
    awaited: Option<AwaitedLocal>,
}

/// A local whose value the walk follows from where the function gives it one.
#[derive(Debug)]
struct AwaitedLocal {
    name: String,
    /// The id of the assignment or declaration that gives it that value.
    definition: usize,
    approximate: bool,
}

impl TrackedBindings {
    /// Follows `name` from the start of the walk, as a parameter or a name from
    /// outside the function needs it. With a `definition` (see
    /// [`local_definition`]) `name` is a local, followed from that node on.
    pub(super) fn with_origin(name: &str, approximate: bool, definition: Option<Node<'_>>) -> Self {
        let mut bindings = Self::default();
        match definition {
            Some(definition) => {
                bindings.awaited = Some(AwaitedLocal {
                    name: name.to_string(),
                    definition: definition.id(),
                    approximate,
                });
            }
            None => bindings.track(name.to_string(), approximate),
        }
        bindings
    }

    /// Follows the awaited local once the walk has passed `node`, if that is
    /// what gives it its value. `may_be_skipped` says the node might not run.
    pub(super) fn pass(&mut self, node: Node<'_>, may_be_skipped: bool) {
        if let Some(local) = self.awaited.take_if(|local| local.definition == node.id()) {
            self.track(local.name, local.approximate || may_be_skipped);
        }
    }

    pub(super) fn approximation(&self, name: &str) -> Option<bool> {
        self.approximate_by_name.get(name).copied()
    }

    pub(super) fn track(&mut self, name: String, approximate: bool) {
        self.approximate_by_name.insert(name, approximate);
    }

    pub(super) fn kill(&mut self, name: &str) {
        self.approximate_by_name.remove(name);
    }

    fn mark_approximate(&mut self, name: &str) {
        if let Some(approximate) = self.approximate_by_name.get_mut(name) {
            *approximate = true;
        }
    }

    pub(super) fn enter_block(&mut self) {
        self.scopes.push(HashMap::new());
    }

    /// Names the block declared mean again what they meant before it.
    pub(super) fn leave_block(&mut self) {
        for (name, outer) in self.scopes.pop().unwrap_or_default() {
            match outer {
                Some(approximate) => self.track(name, approximate),
                None => self.kill(&name),
            }
        }
    }

    /// Notes that the block around the walk declares `name`. The name keeps
    /// its state until the caller says what the declaration gives it.
    fn declare(&mut self, name: &str) {
        let outer = self.approximation(name);
        if let Some(scope) = self.scopes.last_mut() {
            scope.entry(name.to_string()).or_insert(outer);
        }
    }

    /// Notes that the block around the walk declares `name` with a value that
    /// is not the followed one.
    pub(super) fn shadow(&mut self, name: &str) {
        self.declare(name);
        self.kill(name);
    }

    /// Applies the assignment or declaration `node` once its right side has
    /// run. `carried` is the binding that took the followed value, and whether
    /// only approximately; without it, whatever the names held is gone.
    pub(super) fn assign(
        &mut self,
        node: Node<'_>,
        source: &str,
        carried: Option<(String, bool)>,
        control_flow_uncertain: bool,
    ) {
        let declares = declares_in_block(node);
        let names = assigned_names(node, source, declares);
        if declares {
            for name in &names {
                self.declare(name);
            }
        }
        if let Some((binding, approximate)) = carried {
            self.track(binding, approximate);
            return;
        }
        for name in names {
            if declares {
                if !format_string_reads(node, source, &name) {
                    self.kill(&name);
                }
            } else if control_flow_uncertain {
                // Because an assignment inside a conditional or loop may be skipped,
                // retain the previously tracked path and mark subsequent uses as approximate.
                self.mark_approximate(&name);
            } else {
                self.kill(&name);
            }
        }
        self.pass(node, control_flow_uncertain && !declares);
    }
}

/// Whether nodes of this kind end the life of the names declared in them. An
/// `if`, `for` or `switch` can declare names in its header.
pub(super) fn declaration_scope(kind: &str) -> bool {
    matches!(
        kind,
        "block"
            | "statement_block"
            | "constructor_body"
            | "switch_block"
            | "switch_body"
            | "switch_section"
            | "do_statement"
            | "repeat_statement"
            | "if_statement"
            | "for_statement"
            | "expression_switch_statement"
            | "type_switch_statement"
            | "expression_case"
            | "type_case"
            | "default_case"
            | "communication_case"
    )
}

/// Whether `node` declares its names for the block around it. JavaScript's
/// `var` belongs to the whole function instead, so it acts as an assignment.
fn declares_in_block(node: Node<'_>) -> bool {
    match node.kind() {
        "let_declaration" | "short_var_declaration" | "local_variable_declaration" => true,
        "variable_declarator" => node
            .parent()
            .and_then(|declaration| declaration.child(0))
            .is_none_or(|keyword| keyword.kind() != "var"),
        _ => false,
    }
}

/// The assignment or declaration that first gives `name` a value in the
/// function at `function`, if `name` is a local of it. `None` for a name that
/// is read before that: a parameter, or one the function takes from outside.
pub(super) fn local_definition<'tree>(
    function: Node<'tree>,
    source: &str,
    name: &str,
) -> Option<Node<'tree>> {
    first_use(function, source, name, false).break_value()?
}

/// Looks for the first use of `name` at and below `node`, in the order the
/// code runs. Breaks with the node that gives it a value, or with `None` when
/// something else names it first. Functions inside the one searched
/// (`in_function`) are left out: they can stand before a name they use has its
/// value, and have locals of their own.
fn first_use<'tree>(
    node: Node<'tree>,
    source: &str,
    name: &str,
    in_function: bool,
) -> ControlFlow<Option<Node<'tree>>> {
    if names_binding(node) && &source[node.byte_range()] == name {
        return ControlFlow::Break(None);
    }
    let is_function = function_container(node.kind())
        || ["parameters", "parameter"]
            .iter()
            .any(|field| node.child_by_field_name(field).is_some());
    if is_function && in_function {
        return ControlFlow::Continue(());
    }
    let in_function = in_function || is_function;

    let (names, value) = match node.kind() {
        "local_variable_declaration" => (
            luau_declared_names(node, source),
            find_child_by_kind(node, "expression_list"),
        ),
        "assignment_statement" => (
            crate::luau::assignment_pairs(node)
                .into_iter()
                .map(|(target, _)| trace_node_text(target, source))
                .collect(),
            find_child_by_kind(node, "expression_list"),
        ),
        _ => (
            assigned_names(node, source, true),
            node.child_by_field_name("value")
                .or_else(|| node.child_by_field_name("right")),
        ),
    };
    if let Some(value) = value {
        first_use(value, source, name, in_function)?;
    }
    if names.iter().any(|assigned| assigned == name) {
        // `let name;` leaves it to a later assignment to give the value.
        return match value {
            Some(_) => ControlFlow::Break(Some(node)),
            None => ControlFlow::Continue(()),
        };
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if value.is_none_or(|value| value.id() != child.id()) {
            first_use(child, source, name, in_function)?;
        }
    }
    ControlFlow::Continue(())
}

/// Whether `node` is a name that reads or declares a binding.
fn names_binding(node: Node<'_>) -> bool {
    match node.kind() {
        "shorthand_property_identifier_pattern" | "shorthand_field_identifier" => true,
        // `call(name=1)` names a parameter of the function it calls.
        "identifier"
            if node.parent().is_some_and(|parent| {
                parent.kind() == "keyword_argument"
                    && parent
                        .child_by_field_name("name")
                        .is_some_and(|keyword| keyword.id() == node.id())
            }) =>
        {
            false
        }
        _ => is_identifier_reference(node),
    }
}

/// The names `node` gives a new value.
fn assigned_names(node: Node<'_>, source: &str, declares: bool) -> Vec<String> {
    let mut names = Vec::new();
    match node.kind() {
        "let_declaration" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                pattern_names(pattern, source, &mut names);
            }
        }
        "short_var_declaration" => {
            if let Some(left) = node.child_by_field_name("left") {
                pattern_names(left, source, &mut names);
            }
        }
        // `var name;` leaves the value an earlier `var name` gave it.
        "variable_declarator" if declares || node.child_by_field_name("value").is_some() => {
            if let Some(name) = node.child_by_field_name("name") {
                pattern_names(name, source, &mut names);
            }
        }
        "local_variable_declaration" => {
            if let Some((name, _)) = crate::luau::local_pair(node) {
                names.push(trace_node_text(name, source));
            }
        }
        "assignment_statement" => {
            if let Some((name, _)) = crate::luau::single_assignment_pair(node) {
                names.push(trace_node_text(name, source));
            }
        }
        "assignment_expression" | "assignment" => names.extend(
            node.child_by_field_name("left")
                .filter(|target| is_identifier_reference(*target))
                .map(|target| trace_node_text(target, source)),
        ),
        _ => {}
    }
    names
}

/// The names of a Luau declaration that gives several names their values.
pub(super) fn luau_declared_names(node: Node<'_>, source: &str) -> Vec<String> {
    let Some(bindings) = find_child_by_kind(node, "binding_list") else {
        return Vec::new();
    };
    let mut cursor = bindings.walk();
    bindings
        .named_children(&mut cursor)
        .filter_map(|binding| binding.child_by_field_name("name"))
        .map(|name| trace_node_text(name, source))
        .collect()
}

/// Collects the names a declaration's pattern binds.
fn pattern_names(pattern: Node<'_>, source: &str, names: &mut Vec<String>) {
    match pattern.kind() {
        "identifier"
        | "shorthand_property_identifier_pattern"
        | "shorthand_field_identifier"
        | "variable_name" => {
            names.push(trace_node_text(pattern, source));
            return;
        }
        // A path names a type or a constant.
        "scoped_identifier" | "scoped_type_identifier" | "macro_invocation" => return,
        _ => {}
    }
    let mut cursor = pattern.walk();
    if cursor.goto_first_child() {
        loop {
            // The type of a struct pattern, the key a property is read from
            // and the default of an absent one bind nothing.
            if !matches!(cursor.field_name(), Some("type" | "key" | "right")) {
                pattern_names(cursor.node(), source, names);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Whether the initializer of a Rust `let name` names the binding it replaces
/// only inside a macro's format string, as `let name = format!("<{name}>")`
/// does. The syntax tree shows no reference there.
fn format_string_reads(node: Node<'_>, source: &str, name: &str) -> bool {
    node.kind() == "let_declaration"
        && node
            .child_by_field_name("value")
            .is_some_and(|value| macro_string_reads(value, false, source, name))
}

fn macro_string_reads(node: Node<'_>, in_macro: bool, source: &str, name: &str) -> bool {
    if matches!(node.kind(), "string_literal" | "raw_string_literal") {
        let text = &source[node.byte_range()];
        let opened = format!("{{{name}");
        return in_macro
            && text.match_indices(&opened).any(|(at, _)| {
                !text[..at].ends_with('{') && text[at + opened.len()..].starts_with(['}', ':'])
            });
    }
    let in_macro = in_macro || node.kind() == "macro_invocation";
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| macro_string_reads(child, in_macro, source, name));
    found
}
