//! The local names that hold the value `trace_data` follows, as its walk
//! passes assignments, declarations and the ends of blocks.

use std::collections::HashMap;
use std::ops::ControlFlow;

use tree_sitter::Node;

use super::{
    find_child_by_kind, function_container, is_identifier_reference, trace_node_text,
    tracked_reference_approximation,
};

/// Each name that holds the value, with whether it does so only approximately.
#[derive(Debug, Default)]
pub(super) struct TrackedBindings {
    approximate_by_name: HashMap<String, bool>,
    /// For each block around the walk, innermost last, the names declared in
    /// it and what each meant outside: `None` when it did not hold the value.
    scopes: Vec<HashMap<String, Option<bool>>>,
    /// The followed name while it is a local that has no value yet.
    awaited: Option<AwaitedLocal>,
    /// The followed name while it belongs to an inner function, as its local or
    /// its parameter, and the id of that function. Outside it the name means
    /// something else.
    ends_with: Option<(usize, String)>,
}

/// A local whose value the walk follows from where the function gives it one.
#[derive(Debug)]
struct AwaitedLocal {
    name: String,
    /// The id of the assignment or declaration that gives it that value.
    definition: usize,
    /// The id of the inner function it is a local of, if it is one.
    inner_function: Option<usize>,
    approximate: bool,
}

/// What gives a local its value; see [`local_definition`].
pub(super) struct LocalDefinition<'tree> {
    /// The assignment or declaration.
    node: Node<'tree>,
    /// The id of the function inside the searched one that the name is a
    /// local of, if it is one.
    inner_function: Option<usize>,
}

impl TrackedBindings {
    /// Follows `name` from the start of the walk, as a parameter or a name from
    /// outside the function needs it. With a `definition` `name` is a local,
    /// followed from that node on.
    pub(super) fn with_origin(
        name: &str,
        approximate: bool,
        definition: Option<LocalDefinition<'_>>,
    ) -> Self {
        let mut bindings = Self::default();
        match definition {
            Some(definition) => {
                bindings.awaited = Some(AwaitedLocal {
                    name: name.to_string(),
                    definition: definition.node.id(),
                    inner_function: definition.inner_function,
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
            self.ends_with = local
                .inner_function
                .map(|function| (function, local.name.clone()));
            self.track(local.name, local.approximate || may_be_skipped);
        }
    }

    /// Ends the followed local once the walk has passed `node`, if that is the
    /// inner function it belongs to.
    pub(super) fn leave_function(&mut self, node: Node<'_>) {
        if let Some((_, name)) = self
            .ends_with
            .take_if(|(function, _)| *function == node.id())
        {
            self.kill(&name);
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

    pub(super) fn overwrite(&mut self, name: &str, may_be_skipped: bool) {
        if may_be_skipped {
            // The assignment may not run, so an earlier value can survive.
            if let Some(approximate) = self.approximate_by_name.get_mut(name) {
                *approximate = true;
            }
        } else {
            self.kill(name);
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

    /// The followed name is the parameter of the callback with the id
    /// `function`: entering that callback must not end it, leaving it does.
    pub(super) fn follow_callback_parameter(&mut self, function: usize, name: &str) {
        self.ends_with = Some((function, name.to_string()));
    }

    /// Notes the parameters of `function` inside the searched one.
    pub(super) fn shadow_parameters(&mut self, function: Node<'_>, source: &str) {
        for name in parameter_names(function, source) {
            let followed =
                matches!(&self.ends_with, Some((id, own)) if *id == function.id() && *own == name);
            if !followed {
                self.shadow(&name);
            }
        }
    }

    /// Applies the assignment or declaration `node` once its right side has
    /// run. `carried` is the text of the target that took the followed value,
    /// and whether only approximately: a name, or a pattern whose names each
    /// take a part. Whatever the other names held is gone.
    pub(super) fn assign(
        &mut self,
        node: Node<'_>,
        source: &str,
        carried: Option<(String, bool)>,
        control_flow_uncertain: bool,
    ) {
        let declares = declares_in_block(node);
        let names = assigned_names(node, source, declares);
        // Read before any name changes: a value can use the names it replaces.
        let mut parts = HashMap::new();
        if let (Some(_), Some((target, Some(value)))) = (&carried, target_and_value(node)) {
            self.follow_parts(target, value, source, &mut parts);
        }
        if declares {
            for name in &names {
                self.declare(name);
            }
        }
        for name in names {
            if let Some(approximate) = parts.get(&name) {
                self.track(name, *approximate || control_flow_uncertain);
            } else if declares {
                if !format_string_reads(node, source, &name) {
                    self.kill(&name);
                }
            } else {
                self.overwrite(&name, control_flow_uncertain);
            }
        }
        if let Some((binding, approximate)) = carried {
            self.track(binding, approximate);
        }
        self.pass(node, control_flow_uncertain && !declares);
    }

    /// Adds to `parts` each name of `pattern` that takes the followed value
    /// from `value`, with whether it does so only approximately.
    fn follow_parts(
        &self,
        pattern: Node<'_>,
        value: Node<'_>,
        source: &str,
        parts: &mut HashMap<String, bool>,
    ) {
        if let Some(pairs) = matching_elements(pattern, value) {
            for (pattern, value) in pairs {
                self.follow_parts(pattern, value, source, parts);
            }
            return;
        }
        let Some(approximate) = tracked_reference_approximation(value, source, self) else {
            return;
        };
        let mut names = Vec::new();
        pattern_names(pattern, source, &mut names);
        let takes_all = matches!(
            pattern.kind(),
            "identifier" | "variable_name" | "mut_pattern" | "ref_pattern"
        );
        for name in names {
            if takes_all {
                parts.insert(name, approximate);
            } else if self.approximation(&name).is_some() {
                // The source does not show which name takes which part. One
                // that held the followed value may have been given it again.
                parts.insert(name, true);
            }
        }
    }
}

/// The elements of `pattern` with those of `value` they take, when both are
/// written out one by one: `(a, b) = (1, x)`.
fn matching_elements<'tree>(
    pattern: Node<'tree>,
    value: Node<'tree>,
) -> Option<Vec<(Node<'tree>, Node<'tree>)>> {
    let both_listed = matches!(
        pattern.kind(),
        "tuple_pattern"
            | "tuple_expression"
            | "expression_list"
            | "pattern_list"
            | "list_pattern"
            | "array_pattern"
            | "left_assignment_list"
    ) && matches!(
        value.kind(),
        "tuple_expression"
            | "expression_list"
            | "tuple"
            | "list"
            | "array"
            | "right_assignment_list"
    );
    if !both_listed {
        return None;
    }
    let (names, values) = (elements(pattern)?, elements(value)?);
    (names.len() == values.len()).then(|| names.into_iter().zip(values).collect())
}

/// The elements of a list in the source. `None` when their positions are
/// unknown, because one of them stands for any number of elements, or is left
/// out, as in `[, second]`.
fn elements(list: Node<'_>) -> Option<Vec<Node<'_>>> {
    let mut elements = Vec::new();
    let mut after_comma = true;
    for child in list.children(&mut list.walk()) {
        match child.kind() {
            "(" | ")" | "[" | "]" => {}
            _ if child.is_extra() => {}
            "," if after_comma => return None,
            "," => after_comma = true,
            "remaining_field_pattern"
            | "rest_pattern"
            | "rest_assignment"
            | "list_splat_pattern"
            | "list_splat"
            | "parenthesized_list_splat"
            | "splat_argument"
            | "spread_element" => return None,
            _ => {
                after_comma = false;
                elements.push(child);
            }
        }
    }
    Some(elements)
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
///
/// A name that `function` never uses itself is looked for in the functions
/// inside it. A callback has no name to ask about, so its locals are asked for
/// with the name of the function around it. When several callbacks have a local
/// of that name, the first one's is taken.
pub(super) fn local_definition<'tree>(
    function: Node<'tree>,
    source: &str,
    name: &str,
) -> Option<LocalDefinition<'tree>> {
    first_definition(function, source, name).break_value()?
}

/// As [`first_use`], going on into the functions inside `function`.
fn first_definition<'tree>(
    function: Node<'tree>,
    source: &str,
    name: &str,
) -> ControlFlow<Option<LocalDefinition<'tree>>> {
    if let ControlFlow::Break(definition) = first_use(function, source, name, false) {
        return ControlFlow::Break(definition.map(|node| LocalDefinition {
            node,
            inner_function: None,
        }));
    }
    let mut inner = Vec::new();
    inner_functions(function, &mut inner);
    for function in inner {
        let ControlFlow::Break(mut definition) = first_definition(function, source, name) else {
            continue;
        };
        if let Some(definition) = &mut definition {
            let local = definition.inner_function.is_none()
                && (assignment_declares(definition.node) || declares(function, source, name));
            if local {
                definition.inner_function = Some(function.id());
            }
        }
        return ControlFlow::Break(definition);
    }
    ControlFlow::Continue(())
}

/// The id of the callback inside the function at `node` whose parameter `name`
/// is, if the name doesn't mean something else there before. As with a
/// callback's locals, the function around it is the one to ask about.
pub(super) fn callback_with_parameter(node: Node<'_>, source: &str, name: &str) -> Option<usize> {
    let mut inner = Vec::new();
    let function = if is_function(node) {
        node
    } else {
        inner_functions(node, &mut inner);
        inner.first().copied().unwrap_or(node)
    };
    if has_parameter(function, source, name) {
        return None;
    }
    first_function_with_parameter(function, source, name)
        .break_value()
        .flatten()
}

fn first_function_with_parameter(
    function: Node<'_>,
    source: &str,
    name: &str,
) -> ControlFlow<Option<usize>> {
    if first_use(function, source, name, false).is_break() {
        return ControlFlow::Break(None);
    }
    let mut inner = Vec::new();
    inner_functions(function, &mut inner);
    for function in inner {
        if has_parameter(function, source, name) {
            return ControlFlow::Break(Some(function.id()));
        }
        first_function_with_parameter(function, source, name)?;
    }
    ControlFlow::Continue(())
}

fn has_parameter(function: Node<'_>, source: &str, name: &str) -> bool {
    parameter_names(function, source)
        .iter()
        .any(|parameter| parameter == name)
}

/// Adds the functions below `node` to `found`, without those inside them.
fn inner_functions<'tree>(node: Node<'tree>, found: &mut Vec<Node<'tree>>) {
    for child in node.children(&mut node.walk()) {
        if is_function(child) {
            found.push(child);
        } else {
            inner_functions(child, found);
        }
    }
}

pub(super) fn is_function(node: Node<'_>) -> bool {
    function_container(node.kind())
        || ["parameters", "parameter"]
            .iter()
            .any(|field| node.child_by_field_name(field).is_some())
}

/// A nested function's parameter bindings, excluding type and default values.
pub(super) fn parameter_names(function: Node<'_>, source: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(parameters) = function
        .child_by_field_name("parameters")
        .or_else(|| function.child_by_field_name("parameter"))
    {
        pattern_names(parameters, source, &mut names);
    }
    names
}

/// Whether the assignment `node` makes its target a local of the function
/// around it without a declaration, as in Python, Ruby and PHP.
fn assignment_declares(node: Node<'_>) -> bool {
    node.kind() == "assignment"
        || node
            .child_by_field_name("left")
            .is_some_and(|target| target.kind() == "variable_name")
}

/// Whether `function` declares `name` itself, not in a function inside it.
fn declares(function: Node<'_>, source: &str, name: &str) -> bool {
    function.children(&mut function.walk()).any(|child| {
        let names = match child.kind() {
            "let_declaration" | "short_var_declaration" | "variable_declarator" => {
                assigned_names(child, source, true)
            }
            "local_variable_declaration" => luau_declared_names(child, source),
            _ => Vec::new(),
        };
        names.iter().any(|declared| declared == name)
            || !is_function(child) && declares(child, source, name)
    })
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
    // A Rust import names an item, not a local variable.
    if node.kind() == "use_declaration" {
        return ControlFlow::Continue(());
    }
    if names_binding(node) && &source[node.byte_range()] == name {
        return ControlFlow::Break(None);
    }
    let is_function = is_function(node);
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

/// The target of the assignment or declaration `node`, and the value it is
/// given, if any.
fn target_and_value(node: Node<'_>) -> Option<(Node<'_>, Option<Node<'_>>)> {
    let (target, value) = match node.kind() {
        "let_declaration" => ("pattern", "value"),
        "variable_declarator" => ("name", "value"),
        "short_var_declaration" | "assignment_expression" | "assignment" => ("left", "right"),
        "local_variable_declaration" => {
            return crate::luau::local_pair(node).map(|(name, value)| (name, Some(value)));
        }
        "assignment_statement" => {
            return crate::luau::single_assignment_pair(node)
                .map(|(name, value)| (name, Some(value)));
        }
        _ => return None,
    };
    Some((
        node.child_by_field_name(target)?,
        node.child_by_field_name(value),
    ))
}

/// The names `node` gives a new value.
fn assigned_names(node: Node<'_>, source: &str, declares: bool) -> Vec<String> {
    let mut names = Vec::new();
    let Some((target, value)) = target_and_value(node) else {
        return names;
    };
    match node.kind() {
        "assignment_expression" | "assignment" => {
            if is_identifier_reference(target) {
                names.push(trace_node_text(target, source));
            } else if matches!(
                target.kind(),
                "tuple_expression"
                    | "tuple_pattern"
                    | "pattern_list"
                    | "list_pattern"
                    | "array_pattern"
                    | "object_pattern"
                    | "left_assignment_list"
            ) {
                pattern_names(target, source, &mut names);
            }
        }
        "local_variable_declaration" | "assignment_statement" => {
            names.push(trace_node_text(target, source));
        }
        // `var name;` leaves the value an earlier `var name` gave it.
        "variable_declarator" if !declares && value.is_none() => {}
        _ => pattern_names(target, source, &mut names),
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

/// Collects the names a pattern gives a value.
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
        // An assignment to a part of something leaves the names in it alone.
        "attribute"
        | "subscript"
        | "member_expression"
        | "subscript_expression"
        | "field_expression"
        | "index_expression"
        | "unary_expression"
        | "element_reference"
        | "call"
        | "call_expression" => return,
        _ => {}
    }
    let mut cursor = pattern.walk();
    if cursor.goto_first_child() {
        loop {
            // The type of a struct pattern, the key a property is read from
            // and the default of an absent one bind nothing.
            let parameter_default = cursor.field_name() == Some("value")
                && matches!(
                    pattern.kind(),
                    "required_parameter"
                        | "optional_parameter"
                        | "default_parameter"
                        | "typed_default_parameter"
                );
            if !parameter_default && !matches!(cursor.field_name(), Some("type" | "key" | "right"))
            {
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
