//! What a module does in chats: the manifest's optional `hooks` list.
//!
//! A module that reads messages, changes them, sees what tools return or stops
//! a tool call says so here before the person allows it. The names are those of
//! the public `step-transform-provider/v2` contract. They stay open strings: a
//! newer module may run on an older service, so an entry with an unknown name
//! or member is kept as it stands and the reader decides.
//!
//! A list with a wrong shape is kept as *malformed*, never as an absent or
//! shortened list. A reader must be able to say that it can't read what the
//! module declared, instead of taking the module for one that does nothing.

use std::fmt;

use serde::{ser::SerializeMap, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// Maximum number of entries in a module's `hooks` list.
pub const MAX_HOOK_ENTRIES: usize = 32;

/// Maximum number of tool names in one entry.
pub const MAX_HOOK_TOOLS: usize = 256;

/// Maximum length in bytes of a hook, phase, op or tool name.
pub const MAX_HOOK_NAME_BYTES: usize = 128;

/// A user message, before the model reads it.
pub const PRE_USER: &str = "pre_user";
/// An answer of the assistant, once it is complete.
pub const POST_ASSISTANT: &str = "post_assistant";
/// A tool call, before it runs.
pub const PRE_TOOL: &str = "pre_tool";
/// What a tool returned, before the model reads it.
pub const POST_TOOL: &str = "post_tool";

/// On `pre_tool`: may change the input of the call.
pub const PHASE_MUTATE: &str = "mutate";
/// On `pre_tool`: may stop the call.
pub const PHASE_VALIDATE: &str = "validate";
/// On `pre_tool`: may ask the person whether the call should run.
pub const PHASE_APPROVE: &str = "approve";

/// Adds text in front.
pub const OP_PREPEND: &str = "prepend";
/// Adds text at the end.
pub const OP_APPEND: &str = "append";
/// Replaces the text.
pub const OP_REPLACE: &str = "replace";
/// Replaces the structured part of a tool's result. Needs `reads_structured`.
pub const OP_REPLACE_STRUCTURED: &str = "replace_structured";

/// The chat goes on without the module when it isn't running.
pub const UNAVAILABLE_PASS: &str = "pass";
/// What the entry covers is refused while the module isn't running.
pub const UNAVAILABLE_REFUSE: &str = "refuse";

/// The longest reason that a malformed marker can carry.
const MAX_REASON_BYTES: usize = 256;

/// The member that marks a list which can't be read.
const MALFORMED: &str = "malformed";

/// Why a `hooks` list can't be read. The text names the place and the rule,
/// never the declared value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleHooksError(String);

impl ModuleHooksError {
    fn new(place: &str, rule: impl fmt::Display) -> Self {
        Self(format!("{place} {rule}"))
    }

    /// The reason as shown in the catalog and in the service's log.
    pub fn reason(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModuleHooksError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModuleHooksError {}

/// One entry of the `hooks` list.
///
/// The constructors check what they build, and the fields can only be read, so
/// a module can't declare an entry with a wrong shape:
///
/// ```
/// use subc_protocol::hooks::{HookEntry, ModuleHooks, PHASE_VALIDATE, UNAVAILABLE_PASS};
///
/// let hooks = ModuleHooks::new(vec![
///     HookEntry::pre_user(&["replace"])?.with_on_unavailable(UNAVAILABLE_PASS)?,
///     HookEntry::post_tool_reading_structured(&["replace", "replace_structured"])?,
///     // An empty list of operations means that the module only reads.
///     HookEntry::post_tool(&[])?.with_tools(&["bash"])?,
///     HookEntry::pre_tool(PHASE_VALIDATE)?,
/// ])?;
/// assert_eq!(hooks.entries().unwrap().len(), 4);
/// # Ok::<(), subc_protocol::hooks::ModuleHooksError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookEntry {
    hook: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ops: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reads_structured: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_unavailable: Option<String>,
    #[serde(flatten)]
    unknown_members: Map<String, Value>,
}

impl HookEntry {
    /// Takes part before the model reads a user message. Empty `ops` only read.
    pub fn pre_user(ops: &[&str]) -> Result<Self, ModuleHooksError> {
        Self::build(PRE_USER, None, Some(ops), None)
    }

    /// Takes part when an answer of the assistant is complete. Empty `ops` only read.
    pub fn post_assistant(ops: &[&str]) -> Result<Self, ModuleHooksError> {
        Self::build(POST_ASSISTANT, None, Some(ops), None)
    }

    /// Takes part when a tool returned something, and gets the text of the
    /// result. Empty `ops` only read. Covers every tool unless
    /// [`Self::with_tools`] names some.
    pub fn post_tool(ops: &[&str]) -> Result<Self, ModuleHooksError> {
        Self::build(POST_TOOL, None, Some(ops), None)
    }

    /// Like [`Self::post_tool`], and the module also gets the data that a tool
    /// returns for programs (`structuredContent`), which can hold more than the
    /// text. [`OP_REPLACE_STRUCTURED`] is allowed only here.
    pub fn post_tool_reading_structured(ops: &[&str]) -> Result<Self, ModuleHooksError> {
        Self::build(POST_TOOL, None, Some(ops), Some(true))
    }

    /// Takes part before a tool call runs, in one phase. A module that needs
    /// two phases declares two entries. Covers every tool unless
    /// [`Self::with_tools`] names some.
    pub fn pre_tool(phase: &str) -> Result<Self, ModuleHooksError> {
        Self::build(PRE_TOOL, Some(phase), None, None)
    }

    /// Narrows an entry on `pre_tool` or `post_tool` to the named tools.
    pub fn with_tools(mut self, tools: &[&str]) -> Result<Self, ModuleHooksError> {
        self.tools = Some(owned(tools));
        self.check("entry")?;
        Ok(self)
    }

    /// Says what happens while the module isn't running: [`UNAVAILABLE_PASS`]
    /// or [`UNAVAILABLE_REFUSE`]. Without it, `refuse` applies, except on
    /// `post_assistant`, which always passes and can't declare `refuse`.
    pub fn with_on_unavailable(mut self, policy: &str) -> Result<Self, ModuleHooksError> {
        self.on_unavailable = Some(policy.to_owned());
        self.check("entry")?;
        Ok(self)
    }

    fn build(
        hook: &str,
        phase: Option<&str>,
        ops: Option<&[&str]>,
        reads_structured: Option<bool>,
    ) -> Result<Self, ModuleHooksError> {
        let entry = Self {
            hook: hook.to_owned(),
            phase: phase.map(str::to_owned),
            ops: ops.map(owned),
            tools: None,
            reads_structured,
            on_unavailable: None,
            unknown_members: Map::new(),
        };
        entry.check("entry")?;
        Ok(entry)
    }

    /// The hook's name; may be one that this version doesn't know.
    pub fn hook(&self) -> &str {
        &self.hook
    }

    /// The phase, present on every `pre_tool` entry; an open string.
    pub fn phase(&self) -> Option<&str> {
        self.phase.as_deref()
    }

    /// What the module may do with the text; open strings. An empty list means
    /// that it only reads. Absent on `pre_tool`.
    pub fn ops(&self) -> Option<&[String]> {
        self.ops.as_deref()
    }

    /// The tools that the entry covers. `None` means every tool.
    pub fn tools(&self) -> Option<&[String]> {
        self.tools.as_deref()
    }

    /// Whether the module also gets the data that a tool returns for programs,
    /// which can hold more than the text. An entry that leaves it out means
    /// `false`; serializing keeps which of the two was declared.
    pub fn reads_structured(&self) -> bool {
        self.reads_structured == Some(true)
    }

    /// What happens while the module isn't running, as declared; an open
    /// string. `None` means [`UNAVAILABLE_REFUSE`], except on `post_assistant`,
    /// where it always means [`UNAVAILABLE_PASS`].
    pub fn on_unavailable(&self) -> Option<&str> {
        self.on_unavailable.as_deref()
    }

    /// Members that this version doesn't know, as declared. If there are any,
    /// the entry may mean more than the other members say.
    pub fn unknown_members(&self) -> &Map<String, Value> {
        &self.unknown_members
    }

    fn from_value(value: Value, place: &str) -> Result<Self, ModuleHooksError> {
        let Value::Object(mut members) = value else {
            return Err(ModuleHooksError::new(place, "must be an object"));
        };
        let hook = take_string(&mut members, "hook", place)?
            .ok_or_else(|| ModuleHooksError::new(&format!("{place}.hook"), "is required"))?;
        let entry = Self {
            hook,
            phase: take_string(&mut members, "phase", place)?,
            ops: take_names(&mut members, "ops", place)?,
            tools: take_names(&mut members, "tools", place)?,
            reads_structured: take_bool(&mut members, "reads_structured", place)?,
            on_unavailable: take_string(&mut members, "on_unavailable", place)?,
            unknown_members: members,
        };
        entry.check(place)?;
        Ok(entry)
    }

    /// The rules for a hook that this version doesn't know are the types and
    /// the bounds alone: only its own contract says which members belong to it.
    fn check(&self, place: &str) -> Result<(), ModuleHooksError> {
        let fail = |member: &str, rule: &str| {
            Err(ModuleHooksError::new(&format!("{place}.{member}"), rule))
        };
        check_name(&self.hook, &format!("{place}.hook"))?;
        for (member, name) in [
            ("phase", &self.phase),
            ("on_unavailable", &self.on_unavailable),
        ] {
            if let Some(name) = name {
                check_name(name, &format!("{place}.{member}"))?;
            }
        }
        for (member, names) in [("ops", &self.ops), ("tools", &self.tools)] {
            for name in names.iter().flatten() {
                check_name(name, &format!("{place}.{member}"))?;
            }
        }
        if let Some(tools) = &self.tools {
            if tools.is_empty() {
                return fail("tools", "must not be empty; leave it out for every tool");
            }
            if tools.len() > MAX_HOOK_TOOLS {
                return Err(ModuleHooksError::new(
                    &format!("{place}.tools"),
                    format_args!("has {} names, more than {MAX_HOOK_TOOLS}", tools.len()),
                ));
            }
        }
        let (takes_phase, takes_tools) = match self.hook.as_str() {
            PRE_USER | POST_ASSISTANT => (false, false),
            POST_TOOL => (false, true),
            PRE_TOOL => (true, true),
            _ => return Ok(()),
        };
        match (takes_phase, &self.phase) {
            (true, None) => return fail("phase", "is required on pre_tool"),
            (false, Some(_)) => return fail("phase", "belongs only on pre_tool"),
            _ => {}
        }
        // A `pre_tool` entry says by its phase what it may do.
        match (takes_phase, &self.ops) {
            (true, Some(_)) => return fail("ops", "doesn't belong on pre_tool"),
            (false, None) => {
                return fail("ops", "is required; an empty list means that it only reads")
            }
            _ => {}
        }
        if !takes_tools && self.tools.is_some() {
            return fail("tools", "belongs only on pre_tool and post_tool");
        }
        let takes_structured = self.hook == POST_TOOL;
        if !takes_structured && self.reads_structured.is_some() {
            return fail("reads_structured", "belongs only on post_tool");
        }
        let replaces_structured = self
            .ops
            .iter()
            .flatten()
            .any(|op| op == OP_REPLACE_STRUCTURED);
        if replaces_structured && !self.reads_structured() {
            return fail(
                "ops",
                if takes_structured {
                    "has replace_structured, which needs reads_structured: true"
                } else {
                    "has replace_structured, which belongs only on post_tool"
                },
            );
        }
        if self.hook == POST_ASSISTANT && self.on_unavailable.as_deref() == Some(UNAVAILABLE_REFUSE)
        {
            return fail("on_unavailable", "can't be refuse on post_assistant");
        }
        Ok(())
    }
}

/// A module's `hooks` declaration: a list that can be read, or the reason why
/// it can't.
///
/// On the wire it is the list as declared, or `{"malformed": "<reason>"}` in
/// the same place. Decoding never fails, so a broken list costs neither the
/// module its registration nor a reader the rest of the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleHooks(Result<Vec<HookEntry>, ModuleHooksError>);

impl ModuleHooks {
    /// Declares a list. An empty one says that the module takes no part in
    /// chats, while a manifest without `hooks` says nothing about it.
    pub fn new(entries: Vec<HookEntry>) -> Result<Self, ModuleHooksError> {
        check_entry_count(entries.len())?;
        for (index, entry) in entries.iter().enumerate() {
            if let Some(first) = entries[..index].iter().position(|other| other == entry) {
                return Err(ModuleHooksError::new(
                    &format!("hooks[{index}]"),
                    format_args!("is the same as hooks[{first}]"),
                ));
            }
        }
        Ok(Self(Ok(entries)))
    }

    /// The declared entries. An error means that the module declared something
    /// that can't be read: leave the module out and say so, and don't treat it
    /// as one that declared nothing.
    pub fn entries(&self) -> Result<&[HookEntry], &ModuleHooksError> {
        self.0.as_deref()
    }

    /// Reads a list as declared, or the marker that stands for one that
    /// couldn't be read before.
    pub fn from_value(value: Value) -> Self {
        match value {
            Value::Array(entries) => Self::from_entries(entries).unwrap_or_else(|e| Self(Err(e))),
            value => Self(Err(marked_reason(&value)
                .unwrap_or_else(|| ModuleHooksError::new("hooks", "must be a list")))),
        }
    }

    fn from_entries(values: Vec<Value>) -> Result<Self, ModuleHooksError> {
        // Checked first, so that an oversized list isn't compared entry by entry.
        check_entry_count(values.len())?;
        Self::new(
            values
                .into_iter()
                .enumerate()
                .map(|(index, value)| HookEntry::from_value(value, &format!("hooks[{index}]")))
                .collect::<Result<_, _>>()?,
        )
    }
}

impl Serialize for ModuleHooks {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Ok(entries) => entries.serialize(serializer),
            Err(error) => {
                let mut marker = serializer.serialize_map(Some(1))?;
                marker.serialize_entry(MALFORMED, error.reason())?;
                marker.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ModuleHooks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from_value)
    }
}

/// Reads an optional `hooks` member. Serde would take `null` for a missing
/// member, but a module that sent `null` did declare something unreadable.
///
/// Use it with `#[serde(default, deserialize_with = "...")]`.
pub fn deserialize_present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ModuleHooks>, D::Error> {
    ModuleHooks::deserialize(deserializer).map(Some)
}

/// A module can send the marker itself, so its text is taken over only if it
/// is short plain ASCII that is safe to show and to log.
fn marked_reason(value: &Value) -> Option<ModuleHooksError> {
    let reason = value.get(MALFORMED)?.as_str()?;
    let plain = reason.bytes().all(|byte| matches!(byte, b' '..=b'~'));
    (!reason.is_empty() && reason.len() <= MAX_REASON_BYTES && plain)
        .then(|| ModuleHooksError(reason.to_owned()))
}

fn check_entry_count(count: usize) -> Result<(), ModuleHooksError> {
    if count > MAX_HOOK_ENTRIES {
        return Err(ModuleHooksError::new(
            "hooks",
            format_args!("has {count} entries, more than {MAX_HOOK_ENTRIES}"),
        ));
    }
    Ok(())
}

fn check_name(name: &str, place: &str) -> Result<(), ModuleHooksError> {
    if name.is_empty() {
        return Err(ModuleHooksError::new(place, "has an empty name"));
    }
    if name.len() > MAX_HOOK_NAME_BYTES {
        return Err(ModuleHooksError::new(
            place,
            format_args!(
                "has a name of {} bytes, more than {MAX_HOOK_NAME_BYTES}",
                name.len()
            ),
        ));
    }
    Ok(())
}

fn take_string(
    members: &mut Map<String, Value>,
    member: &str,
    place: &str,
) -> Result<Option<String>, ModuleHooksError> {
    match members.remove(member) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ModuleHooksError::new(
            &format!("{place}.{member}"),
            "must be a string",
        )),
    }
}

fn take_bool(
    members: &mut Map<String, Value>,
    member: &str,
    place: &str,
) -> Result<Option<bool>, ModuleHooksError> {
    match members.remove(member) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(value)),
        Some(_) => Err(ModuleHooksError::new(
            &format!("{place}.{member}"),
            "must be true or false",
        )),
    }
}

fn take_names(
    members: &mut Map<String, Value>,
    member: &str,
    place: &str,
) -> Result<Option<Vec<String>>, ModuleHooksError> {
    let Some(value) = members.remove(member) else {
        return Ok(None);
    };
    let Value::Array(names) = value else {
        return Err(ModuleHooksError::new(
            &format!("{place}.{member}"),
            "must be a list of names",
        ));
    };
    names
        .into_iter()
        .map(|name| match name {
            Value::String(name) => Ok(name),
            _ => Err(ModuleHooksError::new(
                &format!("{place}.{member}"),
                "must be a list of names",
            )),
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}
