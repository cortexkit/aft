use std::{collections::BTreeMap, sync::LazyLock};

use cortexkit_role_tool_display::RecordSchema;
use cortexkit_role_tool_provider::{
    catalog::ToolVersion,
    views::{Summary, ViewHalfOf, ViewManifest, ViewRead, ViewTool},
};
use serde::Deserialize;
use serde_json::Value;

pub(super) const SOURCE: &str = include_str!("served.json");
pub(super) static VIEWS: LazyLock<Views> = LazyLock::new(|| Table::parse().into_views());

#[derive(Clone, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub(super) struct Table {
    pub schemas: BTreeMap<String, Value>,
    pub templates: BTreeMap<String, Template>,
    pub record_schemas: BTreeMap<String, RecordSchema>,
    pub pins: BTreeMap<String, Pin>,
}

#[derive(Clone, Deserialize)]
#[cfg_attr(test, derive(PartialEq, serde::Serialize))]
pub(super) struct Template {
    pub template: Value,
    pub reads: Vec<ViewRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub half_of: Option<Box<ViewHalfOf>>,
}

#[cfg(test)]
impl Template {
    pub fn new(template: Value) -> Self {
        Self {
            template,
            reads: Vec::new(),
            summary: None,
            half_of: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub(super) struct Pin {
    pub tool: String,
    #[serde(flatten)]
    pub version: Version,
    pub schema: String,
    pub family: String,
    pub record_schema: String,
    pub template_revision: u64,
}

#[derive(Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(untagged)]
pub(super) enum Version {
    Legacy { semantics: u64 },
    Versioned { major: u64 },
}

#[derive(Default)]
pub(super) struct Views {
    pub legacy: BTreeMap<String, ViewManifest>,
    pub versioned: BTreeMap<String, ViewManifest>,
    pub read_side: BTreeMap<String, ViewManifest>,
}

impl Table {
    pub fn parse() -> Self {
        serde_json::from_str(SOURCE).expect("committed tool views")
    }

    pub fn manifest(&self, pin: &Pin) -> ViewManifest {
        let body = &self.templates[&pin.family];
        let schema = self.schemas[&pin.schema].clone();
        let tool = match pin.version {
            Version::Legacy { semantics } => ViewTool::new(&pin.tool, schema, semantics),
            Version::Versioned { major } => {
                ViewTool::new_versioned(&pin.tool, schema, ToolVersion::new(major, 0, 0))
            }
        };
        let mut view = ViewManifest::new(
            self.record_schemas[&pin.record_schema].clone(),
            body.reads.clone(),
            body.template.clone(),
        )
        .with_template_revision(pin.template_revision)
        .with_tool(tool);
        view.summary = body.summary.clone();
        view.half_of = body.half_of.clone();
        view
    }

    fn into_views(self) -> Views {
        let mut views = Views::default();
        for (encoded, pin) in &self.pins {
            let view = self.manifest(pin);
            let group = match pin.version {
                Version::Legacy { .. } => &mut views.legacy,
                Version::Versioned { .. } if pin.family.starts_with("read-side/") => {
                    &mut views.read_side
                }
                Version::Versioned { .. } => &mut views.versioned,
            };
            group.insert(encoded.clone(), view);
        }
        views
    }
}

impl Views {
    pub fn view(&self, pin: &str) -> Option<&ViewManifest> {
        self.read_side
            .get(pin)
            .or_else(|| self.legacy.get(pin))
            .or_else(|| self.versioned.get(pin))
    }

    pub fn pins(&'static self) -> impl Iterator<Item = &'static String> {
        self.legacy
            .keys()
            .chain(super::notice_view_pins())
            .chain(self.versioned.keys())
            .chain(self.read_side.keys())
    }
}
