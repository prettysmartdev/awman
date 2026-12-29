//! Serializable config table rows and edit requests.
//!
//! Shared by the global/repo config dialog and the project editor's settings
//! screen (WI 0166). Layer 0: these types carry what Layer 2 decided — row
//! shape, typed values, capabilities, applicability — so a frontend never
//! inspects a key name, reparses display text or decides authority.
//!
//! Three rules hold everywhere:
//!
//! - **Display text is not edit data.** `ConfigShowRow::{global,repo,…}` are
//!   display strings (lists are comma-joined, sensitive values are masked).
//!   The values an editor may send back are the typed JSON in
//!   [`ConfigScopeValues`], which is absent for a sensitive key.
//! - **Capabilities are separate.** [`ConfigRowCapabilities`] names *set*,
//!   *add member* and *remove override* independently, and defaults to none:
//!   a payload that does not carry them offers nothing.
//! - **A structured edit never degrades to comma-separated text.** See
//!   [`ConfigEditValue`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::fields::{self, ConfigKey, KeyShape, ResolvedHeader};

/// A config row's editing behaviour, derived from its key and handed to
/// frontends as data (the TUI's config dialog never inspects key names).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigRowKind {
    #[default]
    Scalar,
    /// The header of a user-named map (`agents.flags`); members are added as
    /// `<child_prefix><name>`.
    MapHeader {
        child_prefix: String,
    },
    /// The header of an additive list (`workflows.dynamic.guidance`).
    /// `child_prefix` is `<list key>.` and only labels entry rows
    /// (`<list key>.<n>`); an entry is **never** written through that path —
    /// list edits are typed arrays at the list key (WI 0166).
    ListHeader {
        child_prefix: String,
    },
    MapEntry,
    ListEntry,
    /// An opaque object, or the header of a map of opaque objects
    /// (`runtime.builtin.imageSource`, `runtime.builtin.images`,
    /// `tui.integrations`). File-edited: it has no child prefix, so it can
    /// never advertise or build an add-member request.
    ObjectHeader,
}

impl ConfigRowKind {
    pub fn child_prefix(&self) -> Option<&str> {
        match self {
            Self::MapHeader { child_prefix } | Self::ListHeader { child_prefix } => {
                Some(child_prefix)
            }
            _ => None,
        }
    }

    /// Whether the row heads a map or list that members/entries follow.
    /// (An `ObjectHeader` is not one: nothing can be added under it.)
    pub fn is_header(&self) -> bool {
        self.child_prefix().is_some()
    }

    pub fn member_shape(&self) -> Option<ConfigRowKind> {
        match self {
            Self::MapHeader { .. } => Some(Self::MapEntry),
            Self::ListHeader { .. } => Some(Self::ListEntry),
            _ => None,
        }
    }

    /// The row kind of a resolved collection header (`fields::resolve_header`).
    pub fn for_header(header: &ResolvedHeader) -> Self {
        match header.shape {
            KeyShape::MapMember => Self::MapHeader {
                child_prefix: format!("{}.", header.path),
            },
            KeyShape::List => Self::ListHeader {
                child_prefix: format!("{}.", header.path),
            },
            _ => Self::ObjectHeader,
        }
    }

    /// The row kind of a concrete leaf row of `key` (not a header).
    pub fn for_leaf(key: &ConfigKey) -> Self {
        match fields::key_shape(key) {
            KeyShape::MapMember => Self::MapEntry,
            KeyShape::Object | KeyShape::ObjectMember => Self::ObjectHeader,
            // A list key is presented as a header plus entries; the other
            // shapes are one scalar row.
            KeyShape::List => Self::ListHeader {
                child_prefix: format!("{}.", key.path),
            },
            KeyShape::Scalar | KeyShape::NestedLeaf | KeyShape::Hidden => Self::Scalar,
        }
    }
}

// ─── Capabilities, applicability and typed values ───────────────────────────

/// Serde helper: omit a field that still holds its default, so rows from a
/// producer that fills nothing keep the wire shape they always had.
pub(crate) fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// What an editor may do with one row in the scope it edits. Decided by
/// Layer 2 and rechecked by the command on save; never an authorization.
/// Defaults to nothing (fail closed for payloads that do not carry it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigRowCapabilities {
    /// Set or edit the row's value (a leaf, or one existing list entry).
    #[serde(default)]
    pub set: bool,
    /// Add a member to a map header/member row, or append an entry to a list
    /// header/entry row. A header can permit this while not being settable.
    #[serde(default)]
    pub add_member: bool,
    /// Remove the override stored in the edited scope. Can be true while
    /// `set` is false (an ignored or process-level value that is stored).
    #[serde(default)]
    pub remove_override: bool,
}

impl ConfigRowCapabilities {
    pub const NONE: Self = Self {
        set: false,
        add_member: false,
        remove_override: false,
    };

    pub fn any(self) -> bool {
        self.set || self.add_member || self.remove_override
    }
}

/// How a row is treated by the editor showing it. Describes the editor's
/// usefulness, not a configuration security boundary: file admissibility is
/// unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigDisposition {
    /// An ordinary leaf, edited inline.
    #[default]
    Editable,
    /// A map or list header, or one of its members/entries.
    Collection,
    /// An opaque object: shown, edited only in the config file.
    FileOnly,
    /// Process/startup configuration with no inline set or add in this
    /// editor (`tui.backend`, `tui.integrations.*`). A stored scalar
    /// override may still be removable.
    Restricted,
    /// Ignored for the candidate's setup source (`skills.setupDir` with
    /// project-owned setup). Visible, never deleted automatically; a stored
    /// override may be removed explicitly.
    IgnoredForSetup,
}

/// The file an object row is edited in, shown to a caller allowed to see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileTarget {
    /// Display path of the config file (`<project folder>/config.json`, or
    /// the selected scope's file). Absent from the row for a caller that may
    /// not see the path.
    pub path: String,
    /// The JSON key inside that file (`runtime.builtin.imageSource`).
    pub json_key: String,
}

/// Editor data for one row beyond its display cells. Every field has a serde
/// default, so a row from an older producer deserializes to "offers nothing".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigRowMeta {
    /// The canonical key of the collection the row belongs to: the map
    /// header path for a map header/member (`agents.flags`), the list key for
    /// a list header/entry (`workflows.dynamic.guidance`). `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// For a list entry row: its **scope-local** position. Row `n` shows, in
    /// each scope's column, that scope's own entry `n`; it is never an index
    /// into the merged effective list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_index: Option<usize>,
    /// What a member's value is called in prompts (`models`, `flags`,
    /// `instruction`, `overlay`), so a frontend labels inputs without
    /// looking at the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_noun: Option<String>,
    #[serde(default)]
    pub capabilities: ConfigRowCapabilities,
    #[serde(default)]
    pub disposition: ConfigDisposition,
    /// Why the row is restricted, ignored or file-only, in user words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The key that replaces this one, for a deprecated key that still works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// Contextual help: where a relative path resolves, which layer wins,
    /// the `workItems.*` precedence exception.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// How to type a value (`comma-separated, or a JSON array such as
    /// ["a,b"]`). Complements the legacy `value_hint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_help: Option<String>,
    /// For a file-only row: the exact file and JSON key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_target: Option<ConfigFileTarget>,
    /// Whether `reason`/`help`/capabilities depend on the project's setup
    /// source or primary repository. When the draft changes either, a
    /// frontend shows these as pending validation until Layer 2 refreshes
    /// them (it never recomputes them itself).
    #[serde(default)]
    pub context_dependent: bool,
}

/// The typed JSON value of one row in each scope, exactly as each file holds
/// it. This — never the display text — is what an editor preloads and sends
/// back. A scope that does not set the key is `None`.
///
/// For a list header the values are that scope's whole array; for a list
/// entry row, that scope's entry at the row's `list_index`.
///
/// A sensitive key carries no typed values at all: a masked placeholder must
/// never become editable source data, and an unmasked secret must never be
/// added to a projection. Build it with [`ConfigScopeValues::for_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigScopeValues {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<Value>,
    /// The merged effective value (for a list: after concatenation and
    /// de-duplication). Read-only context; never an edit source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<Value>,
}

/// The documents typed values are read from.
#[derive(Debug, Clone, Copy)]
pub struct ConfigScopeDocs<'a> {
    pub global: Option<&'a Value>,
    pub project: Option<&'a Value>,
    pub repo: Option<&'a Value>,
    pub effective: Option<&'a Value>,
}

impl ConfigScopeValues {
    /// The typed values at concrete `path` of `key`. Empty for a sensitive
    /// key, whatever the documents hold.
    pub fn for_key(key: &ConfigKey, path: &str, docs: &ConfigScopeDocs<'_>) -> Self {
        if key.sensitive {
            return Self::default();
        }
        let at = |doc: Option<&Value>| {
            doc.and_then(|doc| super::config_json::config_field_json(doc, path))
                .cloned()
        };
        Self {
            global: at(docs.global),
            project: at(docs.project),
            repo: at(docs.repo),
            effective: at(docs.effective),
        }
    }

    /// The entry-row view of a list header's values: each scope's item at
    /// scope-local `index`. The effective list is not positional and is left
    /// out.
    pub fn list_entry(&self, index: usize) -> Self {
        let at = |list: &Option<Value>| {
            list.as_ref()
                .and_then(Value::as_array)
                .and_then(|items| items.get(index))
                .cloned()
        };
        Self {
            global: at(&self.global),
            project: at(&self.project),
            repo: at(&self.repo),
            effective: None,
        }
    }

    /// How many entry rows a list header needs: the longest scope-local
    /// list among the writable scopes (the effective list is not counted).
    pub fn list_rows(&self) -> usize {
        [&self.global, &self.project, &self.repo]
            .into_iter()
            .filter_map(|list| list.as_ref().and_then(Value::as_array).map(Vec::len))
            .max()
            .unwrap_or(0)
    }
}

// ─── Structured edits ───────────────────────────────────────────────────────

/// Which list operation produced a structured list edit. Advisory: it lets a
/// rejected edit reopen on the same input. The command applies `items` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigListOp {
    Append,
    Replace,
    Remove,
}

/// The entry a list edit was about, with the user's text verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigPendingEntry {
    pub op: ConfigListOp,
    /// Scope-local position: of the appended or replaced entry in the new
    /// `items`, or of the removed entry in the previous list.
    pub index: usize,
    /// The text typed for `Append`/`Replace` (empty for `Remove`).
    #[serde(default)]
    pub input: String,
}

/// A whole list for one scope: the complete resulting array, one string per
/// entry, verbatim. Written at the list key (or at a concrete map-member key
/// such as `agents.flags.codex`) as a typed JSON array.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigListEdit {
    pub items: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<ConfigPendingEntry>,
}

/// Why a scope-local list edit could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListEditError {
    #[error("the stored value is not a list of strings; edit it in the config file")]
    NotAStringList,
    #[error("entry {index} does not exist; the list has {len} entries in this scope")]
    IndexOutOfRange { index: usize, len: usize },
}

/// The items of one scope's stored list. A scope that does not set the key
/// (`None`) has no entries; anything but an array of strings is an error
/// rather than something to coerce.
pub fn list_items(current: Option<&Value>) -> Result<Vec<String>, ListEditError> {
    match current {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or(ListEditError::NotAStringList),
        Some(_) => Err(ListEditError::NotAStringList),
    }
}

impl ConfigListEdit {
    /// A whole-list replacement with no entry context (the JSON-array form
    /// of a map member's models or flags).
    pub fn whole(items: Vec<String>) -> Self {
        Self {
            items,
            pending: None,
        }
    }

    /// `current` (one scope's stored list, or `None`) plus `entry` at the
    /// end. Only that scope's list is used: an inherited or effective list is
    /// never copied in.
    pub fn append(current: Option<&Value>, entry: &str) -> Result<Self, ListEditError> {
        let mut items = list_items(current)?;
        items.push(entry.to_owned());
        Ok(Self {
            pending: Some(ConfigPendingEntry {
                op: ConfigListOp::Append,
                index: items.len() - 1,
                input: entry.to_owned(),
            }),
            items,
        })
    }

    /// `current` with the entry at scope-local `index` replaced.
    pub fn replace(
        current: Option<&Value>,
        index: usize,
        entry: &str,
    ) -> Result<Self, ListEditError> {
        let mut items = list_items(current)?;
        let len = items.len();
        *items
            .get_mut(index)
            .ok_or(ListEditError::IndexOutOfRange { index, len })? = entry.to_owned();
        Ok(Self {
            items,
            pending: Some(ConfigPendingEntry {
                op: ConfigListOp::Replace,
                index,
                input: entry.to_owned(),
            }),
        })
    }

    /// `current` without the entry at scope-local `index`. Removing the last
    /// entry leaves an explicit empty list; removing the override is the
    /// separate [`ConfigEditValue::Unset`].
    pub fn remove(current: Option<&Value>, index: usize) -> Result<Self, ListEditError> {
        let mut items = list_items(current)?;
        if index >= items.len() {
            return Err(ListEditError::IndexOutOfRange {
                index,
                len: items.len(),
            });
        }
        items.remove(index);
        Ok(Self {
            items,
            pending: Some(ConfigPendingEntry {
                op: ConfigListOp::Remove,
                index,
                input: String::new(),
            }),
        })
    }

    /// The typed JSON array to store.
    pub fn to_value(&self) -> Value {
        Value::Array(self.items.iter().cloned().map(Value::String).collect())
    }
}

/// What an edit asks for.
///
/// On the wire a raw edit is a plain JSON string — the shape `value` always
/// had — and a structured edit is an object (`{"kind":"list",…}` /
/// `{"kind":"unset"}`). A consumer that only knows the string form fails to
/// decode a structured edit instead of comma-splitting it: structured edits
/// are never silently downgraded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "EditValueWire", into = "EditValueWire")]
pub enum ConfigEditValue {
    /// Text typed for a scalar (or comma-separated) value, parsed by the
    /// command exactly like `config set`.
    Raw(String),
    /// The complete typed list for the edited scope.
    List(ConfigListEdit),
    /// Remove the override from the edited scope and inherit.
    Unset,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum EditValueWire {
    Raw(String),
    Structured(StructuredEditWire),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StructuredEditWire {
    List {
        items: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<ConfigPendingEntry>,
    },
    Unset,
}

impl From<EditValueWire> for ConfigEditValue {
    fn from(wire: EditValueWire) -> Self {
        match wire {
            EditValueWire::Raw(text) => Self::Raw(text),
            EditValueWire::Structured(StructuredEditWire::List { items, pending }) => {
                Self::List(ConfigListEdit { items, pending })
            }
            EditValueWire::Structured(StructuredEditWire::Unset) => Self::Unset,
        }
    }
}

impl From<ConfigEditValue> for EditValueWire {
    fn from(value: ConfigEditValue) -> Self {
        match value {
            ConfigEditValue::Raw(text) => Self::Raw(text),
            ConfigEditValue::List(ConfigListEdit { items, pending }) => {
                Self::Structured(StructuredEditWire::List { items, pending })
            }
            ConfigEditValue::Unset => Self::Structured(StructuredEditWire::Unset),
        }
    }
}

impl ConfigEditValue {
    /// The raw text of a scalar edit; `None` for a structured edit. There is
    /// deliberately no conversion from a list to comma-separated text.
    pub fn as_raw(&self) -> Option<&str> {
        match self {
            Self::Raw(text) => Some(text),
            _ => None,
        }
    }

    /// The text to put back into the input when the edit is reopened: the
    /// raw text, or the pending entry's text. Empty when there is none.
    pub fn pending_input(&self) -> &str {
        match self {
            Self::Raw(text) => text,
            Self::List(list) => list.pending.as_ref().map_or("", |p| p.input.as_str()),
            Self::Unset => "",
        }
    }

    /// A one-line description for messages and logs (JSON for a list; never
    /// something to parse back).
    pub fn describe(&self) -> String {
        match self {
            Self::Raw(text) => text.clone(),
            Self::List(list) => list.to_value().to_string(),
            Self::Unset => "(inherit)".into(),
        }
    }
}

impl From<String> for ConfigEditValue {
    fn from(text: String) -> Self {
        Self::Raw(text)
    }
}

impl From<&str> for ConfigEditValue {
    fn from(text: &str) -> Self {
        Self::Raw(text.to_owned())
    }
}

/// A user edit returned from the config show dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEditRequest {
    /// The canonical key written: a concrete leaf (`agents.flags.codex`) or,
    /// for a list edit, the list key itself (`workflows.dynamic.guidance`).
    /// Never a dotted numeric entry path.
    pub field: String,
    pub value: ConfigEditValue,
    pub global: bool,
}

impl ConfigEditRequest {
    pub fn to_field(field: impl Into<String>, value: impl Into<String>, global: bool) -> Self {
        Self {
            field: field.into(),
            value: ConfigEditValue::Raw(value.into()),
            global,
        }
    }

    /// The complete list for `field` in the selected scope.
    pub fn list(field: impl Into<String>, list: ConfigListEdit, global: bool) -> Self {
        Self {
            field: field.into(),
            value: ConfigEditValue::List(list),
            global,
        }
    }

    /// Remove `field` from the selected scope.
    pub fn unset(field: impl Into<String>, global: bool) -> Self {
        Self {
            field: field.into(),
            value: ConfigEditValue::Unset,
            global,
        }
    }

    /// A new member, named `member`, of the map whose header has `shape`.
    /// `None` for anything but a map header: a list entry is not a member
    /// key, and an object header admits no member.
    pub fn new_member(
        shape: &ConfigRowKind,
        member: &str,
        value: impl Into<ConfigEditValue>,
        global: bool,
    ) -> Option<Self> {
        let ConfigRowKind::MapHeader { child_prefix } = shape else {
            return None;
        };
        Some(Self {
            field: format!("{child_prefix}{member}"),
            value: value.into(),
            global,
        })
    }
}

/// A rejected edit, handed back so the dialog reopens on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigShowRejectedEdit {
    pub field: String,
    /// Display text of the rejected value (the raw text of a scalar edit).
    /// For a structured edit use `edit`; this is never parsed back.
    pub value: String,
    pub global: bool,
    pub reason: String,
    /// The rejected edit itself, typed, so reopening it is lossless. Absent
    /// from an older producer, which only ever rejected raw edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<ConfigEditValue>,
}

impl ConfigShowRejectedEdit {
    /// The rejection of `request` for `reason`.
    pub fn of(request: &ConfigEditRequest, reason: impl Into<String>) -> Self {
        Self {
            field: request.field.clone(),
            value: request.value.describe(),
            global: request.global,
            reason: reason.into(),
            edit: Some(request.value.clone()),
        }
    }

    /// The rejected edit, typed.
    pub fn edit_value(&self) -> ConfigEditValue {
        self.edit
            .clone()
            .unwrap_or_else(|| ConfigEditValue::Raw(self.value.clone()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigShowRow {
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub project_writable: bool,
    pub field: String,
    pub global: String,
    pub repo: String,
    pub effective: String,
    pub read_only: bool,
    /// Whether the value may be written to the global config scope.
    pub global_writable: bool,
    /// Whether the value may be written to the repo config scope.
    pub repo_writable: bool,
    /// Short format hint shown while editing (e.g. "true or false").
    pub value_hint: Option<String>,
    /// The row's shape, carried through from `ConfigFieldRow` so the dialog
    /// can find the map and list headers — and build a new member's field
    /// name from the header's own prefix — without spelling a config path
    /// (WI 0114 F-20).
    pub shape: ConfigRowKind,
    /// Typed per-scope values: the edit source. The string cells above are
    /// display text only (WI 0166).
    #[serde(default, skip_serializing_if = "is_default")]
    pub typed: ConfigScopeValues,
    /// Collection membership, capabilities, applicability and help.
    #[serde(default, skip_serializing_if = "is_default")]
    pub meta: ConfigRowMeta,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Text that every lossy path used to damage.
    const HARD: &[&str] = &[
        "Plan first, then implement",
        "say \"hello\" to 'them'",
        "back\\slash \\n is not a newline",
        "ünïcödé — 日本語 🚀",
        "first line\nsecond line\n",
        "null",
        "  padded  ",
        "[looks, like, json]",
        "--flag=a,b",
    ];

    fn hard() -> Vec<String> {
        HARD.iter().map(|s| (*s).to_string()).collect()
    }

    fn round_trip(request: &ConfigEditRequest) -> ConfigEditRequest {
        let wire = serde_json::to_string(request).unwrap();
        serde_json::from_str(&wire).unwrap()
    }

    #[test]
    fn a_structured_list_request_round_trips_every_entry_verbatim() {
        let request = ConfigEditRequest::list(
            "workflows.dynamic.guidance",
            ConfigListEdit::whole(hard()),
            true,
        );
        let back = round_trip(&request);
        assert_eq!(back, request);
        let ConfigEditValue::List(list) = &back.value else {
            panic!("a list edit must stay a list edit")
        };
        assert_eq!(list.items, hard());
        assert_eq!(list.to_value(), json!(HARD));
        // The literal text `null` is an entry, and is not the unset intent.
        assert_ne!(
            back.value,
            ConfigEditValue::Unset,
            "list text is never an unset"
        );
        assert_eq!(back.value.as_raw(), None);
    }

    #[test]
    fn raw_list_and_unset_are_distinct_on_the_wire() {
        let raw = ConfigEditRequest::to_field("agents.default", "null", false);
        let unset = ConfigEditRequest::unset("agents.default", false);
        let list = ConfigEditRequest::list(
            "overlays",
            ConfigListEdit::whole(vec!["null".into()]),
            false,
        );
        assert_eq!(
            serde_json::to_value(&raw).unwrap(),
            json!({"field": "agents.default", "value": "null", "global": false})
        );
        assert_eq!(
            serde_json::to_value(&unset).unwrap(),
            json!({"field": "agents.default", "value": {"kind": "unset"}, "global": false})
        );
        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            json!({"field": "overlays", "value": {"kind": "list", "items": ["null"]}, "global": false})
        );
        for request in [&raw, &unset, &list] {
            assert_eq!(&round_trip(request), request);
        }
        assert_ne!(raw.value, unset.value);
    }

    #[test]
    fn an_older_payload_is_a_raw_edit_and_an_older_reader_cannot_misread_a_list() {
        // What a frontend before WI 0166 sent.
        let old: ConfigEditRequest = serde_json::from_value(
            json!({"field": "agents.flags.codex", "value": "--a, --b", "global": true}),
        )
        .unwrap();
        assert_eq!(old.value, ConfigEditValue::Raw("--a, --b".into()));

        // What a reader before WI 0166 expected.
        #[derive(Debug, Deserialize)]
        struct OldRequest {
            #[allow(dead_code)]
            value: String,
        }
        let list = ConfigEditRequest::list(
            "workflows.dynamic.guidance",
            ConfigListEdit::whole(hard()),
            false,
        );
        let wire = serde_json::to_string(&list).unwrap();
        assert!(
            serde_json::from_str::<OldRequest>(&wire).is_err(),
            "a structured edit must fail to decode as text rather than be comma-split"
        );
        // Unknown structured kinds and fields are refused, not guessed.
        for bad in [
            json!({"kind": "merge", "items": []}),
            json!({"kind": "list"}),
            json!({"kind": "list", "items": ["a", 1]}),
            json!({"kind": "list", "items": [], "extra": true}),
            json!(["a", "b"]),
            json!(null),
            json!(7),
        ] {
            let payload = json!({"field": "overlays", "value": bad, "global": false});
            assert!(
                serde_json::from_value::<ConfigEditRequest>(payload.clone()).is_err(),
                "{payload}"
            );
        }
    }

    #[test]
    fn scope_local_list_edits_touch_only_the_given_list() {
        let stored = json!(["one", "two, with comma", "three"]);
        let appended = ConfigListEdit::append(Some(&stored), "null").unwrap();
        assert_eq!(appended.items, ["one", "two, with comma", "three", "null"]);
        assert_eq!(
            appended.pending,
            Some(ConfigPendingEntry {
                op: ConfigListOp::Append,
                index: 3,
                input: "null".into()
            })
        );
        // A scope with no list starts from nothing: nothing is inherited.
        assert_eq!(
            ConfigListEdit::append(None, "a, b").unwrap().items,
            ["a, b"]
        );
        let replaced = ConfigListEdit::replace(Some(&stored), 1, "line\nbreak").unwrap();
        assert_eq!(replaced.items, ["one", "line\nbreak", "three"]);
        // Remove the middle entry, then edit what is now at that position.
        let removed = ConfigListEdit::remove(Some(&stored), 1).unwrap();
        assert_eq!(removed.items, ["one", "three"]);
        let next = ConfigListEdit::replace(Some(&removed.to_value()), 1, "3").unwrap();
        assert_eq!(next.items, ["one", "3"]);
        // Removing the last entry leaves an explicit empty list.
        let last = ConfigListEdit::remove(Some(&json!(["only"])), 0).unwrap();
        assert_eq!(last.to_value(), json!([]));
        assert_eq!(
            ConfigListEdit::remove(Some(&stored), 3),
            Err(ListEditError::IndexOutOfRange { index: 3, len: 3 })
        );
        assert_eq!(
            ConfigListEdit::replace(None, 0, "x"),
            Err(ListEditError::IndexOutOfRange { index: 0, len: 0 })
        );
        for not_a_list in [json!("a, b"), json!(["a", 1]), json!({"a": "b"})] {
            assert_eq!(
                ConfigListEdit::append(Some(&not_a_list), "x"),
                Err(ListEditError::NotAStringList)
            );
        }
        // Entries are never trimmed or split.
        for text in HARD {
            let edit = ConfigListEdit::append(Some(&json!([])), text).unwrap();
            assert_eq!(edit.items, [*text]);
            assert_eq!(edit.pending.unwrap().input, *text);
        }
    }

    #[test]
    fn a_rejected_structured_edit_reopens_losslessly() {
        let stored = json!(["keep, this"]);
        let edit =
            ConfigListEdit::append(Some(&stored), "bad \"entry\",\nwith\\everything").unwrap();
        let request = ConfigEditRequest::list("workflows.dynamic.guidance", edit, false);
        let rejected = ConfigShowRejectedEdit::of(&request, "too long");
        let wire = serde_json::to_string(&rejected).unwrap();
        let back: ConfigShowRejectedEdit = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, rejected);
        assert_eq!(back.edit_value(), request.value);
        assert_eq!(
            back.edit_value().pending_input(),
            "bad \"entry\",\nwith\\everything"
        );
        assert_eq!(back.reason, "too long");
        // A rejection from an older producer is a raw edit.
        let old: ConfigShowRejectedEdit = serde_json::from_value(
            json!({"field": "agents.default", "value": "x y", "global": true, "reason": "no"}),
        )
        .unwrap();
        assert_eq!(old.edit_value(), ConfigEditValue::Raw("x y".into()));
        assert_eq!(old.edit_value().pending_input(), "x y");
        assert_eq!(ConfigEditValue::Unset.pending_input(), "");
    }

    #[test]
    fn only_a_map_header_builds_a_member_request() {
        let map = ConfigRowKind::MapHeader {
            child_prefix: "agents.flags.".into(),
        };
        let raw = ConfigEditRequest::new_member(&map, "codex", "--a, --b", true).unwrap();
        assert_eq!(raw.field, "agents.flags.codex");
        assert_eq!(raw.value, ConfigEditValue::Raw("--a, --b".into()));
        let typed = ConfigEditRequest::new_member(
            &map,
            "codex",
            ConfigEditValue::List(ConfigListEdit::whole(vec!["--dir".into(), "a,b".into()])),
            false,
        )
        .unwrap();
        assert_eq!(round_trip(&typed), typed);
        for shape in [
            ConfigRowKind::ListHeader {
                child_prefix: "overlays.".into(),
            },
            ConfigRowKind::ObjectHeader,
            ConfigRowKind::Scalar,
            ConfigRowKind::MapEntry,
            ConfigRowKind::ListEntry,
        ] {
            assert!(ConfigEditRequest::new_member(&shape, "x", "v", false).is_none());
        }
        assert!(!ConfigRowKind::ObjectHeader.is_header());
        assert_eq!(ConfigRowKind::ObjectHeader.child_prefix(), None);
    }

    #[test]
    fn row_kinds_follow_the_shared_shape_policy() {
        let key = |path: &str| fields::CONFIG_KEYS.iter().find(|k| k.path == path).unwrap();
        let header = |path: &str| ConfigRowKind::for_header(&fields::resolve_header(path).unwrap());
        assert_eq!(
            header("agents.flags"),
            ConfigRowKind::MapHeader {
                child_prefix: "agents.flags.".into()
            }
        );
        assert_eq!(
            header("workflows.dynamic.guidance"),
            ConfigRowKind::ListHeader {
                child_prefix: "workflows.dynamic.guidance.".into()
            }
        );
        for object in ["runtime.builtin.images", "tui.integrations"] {
            assert_eq!(header(object), ConfigRowKind::ObjectHeader);
        }
        assert_eq!(
            ConfigRowKind::for_leaf(key("agents.flags.*")),
            ConfigRowKind::MapEntry
        );
        assert_eq!(
            ConfigRowKind::for_leaf(key("runtime.builtin.imageSource")),
            ConfigRowKind::ObjectHeader
        );
        assert_eq!(
            ConfigRowKind::for_leaf(key("runtime.builtin.images.*")),
            ConfigRowKind::ObjectHeader
        );
        assert_eq!(
            ConfigRowKind::for_leaf(key("tui.integrations.*.enabled")),
            ConfigRowKind::Scalar
        );
        assert_eq!(
            ConfigRowKind::for_leaf(key("overlays")),
            ConfigRowKind::ListHeader {
                child_prefix: "overlays.".into()
            }
        );
        // Every project-admissible family maps to a row kind whose add route
        // matches the policy; iterate, no fixed count.
        for row in fields::CONFIG_KEYS
            .iter()
            .filter(|k| fields::is_project_setting(k))
        {
            let Some(path) = fields::header_path(row) else {
                assert!(!ConfigRowKind::for_leaf(row).is_header(), "{}", row.path);
                continue;
            };
            let resolved = fields::resolve_header(path).unwrap();
            let kind = ConfigRowKind::for_header(&resolved);
            assert_eq!(
                kind.is_header(),
                resolved.admits_new_member() || resolved.admits_new_entry(),
                "{path}"
            );
        }
    }

    #[test]
    fn typed_values_are_never_carried_for_a_sensitive_key() {
        let sensitive = fields::CONFIG_KEYS
            .iter()
            .find(|k| k.sensitive)
            .expect("the catalogue has a sensitive key");
        let path = sensitive.path.replace('*', "prod");
        let mut doc = json!({});
        crate::data::config::config_json::set_config_field(&mut doc, &path, json!("s3cr3t-value"));
        let masked = json!({});
        let docs = ConfigScopeDocs {
            global: Some(&doc),
            project: Some(&doc),
            repo: Some(&doc),
            effective: Some(&masked),
        };
        assert_eq!(
            ConfigScopeValues::for_key(sensitive, &path, &docs),
            ConfigScopeValues::default()
        );
        // No sensitive key is a project setting today; the projection relies
        // on `for_key`, not on that.
        let flags = fields::CONFIG_KEYS
            .iter()
            .find(|k| k.path == "agents.flags.*")
            .unwrap();
        let global = json!({"agents": {"flags": {"codex": ["--dir", "a,b"]}}});
        let values = ConfigScopeValues::for_key(
            flags,
            "agents.flags.codex",
            &ConfigScopeDocs {
                global: Some(&global),
                project: None,
                repo: Some(&json!({})),
                effective: Some(&global),
            },
        );
        assert_eq!(values.global, Some(json!(["--dir", "a,b"])));
        assert_eq!(values.repo, None);
        assert_eq!(values.project, None);
        assert_eq!(values.effective, Some(json!(["--dir", "a,b"])));
    }

    #[test]
    fn list_entry_rows_are_scope_local_positions() {
        let header = ConfigScopeValues {
            global: Some(json!(["g0, with comma", "g1"])),
            project: None,
            repo: Some(json!(["r0"])),
            effective: Some(json!(["g0, with comma", "g1", "r0"])),
        };
        assert_eq!(header.list_rows(), 2);
        let first = header.list_entry(0);
        assert_eq!(first.global, Some(json!("g0, with comma")));
        assert_eq!(first.repo, Some(json!("r0")));
        assert_eq!(first.effective, None);
        let second = header.list_entry(1);
        assert_eq!(second.global, Some(json!("g1")));
        assert_eq!(second.repo, None);
        assert_eq!(ConfigScopeValues::default().list_rows(), 0);
    }

    #[test]
    fn rows_and_meta_from_older_producers_offer_nothing() {
        let old = json!({
            "field": "agents.default", "global": "codex", "repo": "", "effective": "codex",
            "read_only": false, "global_writable": true, "repo_writable": true,
            "value_hint": null, "shape": "scalar"
        });
        let row: ConfigShowRow = serde_json::from_value(old).unwrap();
        assert_eq!(row.typed, ConfigScopeValues::default());
        assert_eq!(row.meta, ConfigRowMeta::default());
        assert!(!row.meta.capabilities.any());
        assert_eq!(row.meta.capabilities, ConfigRowCapabilities::NONE);
        assert_eq!(row.meta.disposition, ConfigDisposition::Editable);

        let meta = ConfigRowMeta {
            collection: Some("agents.flags".into()),
            member_noun: Some("flags".into()),
            capabilities: ConfigRowCapabilities {
                set: false,
                add_member: true,
                remove_override: false,
            },
            disposition: ConfigDisposition::Collection,
            file_target: Some(ConfigFileTarget {
                path: "/home/u/.awman/projects/shop/config.json".into(),
                json_key: "agents.flags".into(),
            }),
            context_dependent: true,
            ..Default::default()
        };
        let wire = serde_json::to_string(&meta).unwrap();
        assert_eq!(serde_json::from_str::<ConfigRowMeta>(&wire).unwrap(), meta);
        assert_eq!(
            serde_json::to_value(ConfigDisposition::IgnoredForSetup).unwrap(),
            json!("ignored_for_setup")
        );
        assert_eq!(
            serde_json::to_value(ConfigRowKind::ObjectHeader).unwrap(),
            json!("object_header")
        );
    }
}
