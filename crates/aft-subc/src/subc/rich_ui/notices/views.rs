use std::{collections::BTreeMap, sync::LazyLock};

use cortexkit_role_tool_display::notice_view_key;
use cortexkit_role_tool_provider::views::{NoticeView, NoticeViewDefinition, NoticeViewTemplates};
use serde::Deserialize;
use serde_json::Value;

use super::{Kind, MessageKind};
use crate::subc::tool_views::current::{
    redeclare, with_bash_title, CATALOG_DIGEST, PREVIOUS_CATALOG_DIGEST,
};

#[derive(Deserialize)]
struct Published {
    data_schema: Value,
    template_revision: u64,
    template: NoticeViewTemplates,
}

static VIEWS: LazyLock<BTreeMap<String, NoticeView>> = LazyLock::new(|| {
    // All notice kinds started with the same schema and templates.
    let mut published: Published =
        serde_json::from_str(include_str!("shipped.json")).expect("committed notice view");
    redeclare(&mut published.template.row, PREVIOUS_CATALOG_DIGEST);
    redeclare(&mut published.template.page, PREVIOUS_CATALOG_DIGEST);
    Kind::ALL
        .into_iter()
        .map(|kind| {
            let pin =
                notice_view_key("aft", kind.name(), Kind::VERSION).expect("shipped notice pin");
            let mut template = published.template.clone();
            let mut revision = published.template_revision + 1;
            if matches!(kind, Kind::Finished | Kind::Watch) {
                update_terminal_templates(&mut template, matches!(kind, Kind::Finished));
                revision += 1;
            }
            // Each catalog migration gets its own revision, even when the
            // notice source stays the same.
            redeclare(&mut template.row, CATALOG_DIGEST);
            redeclare(&mut template.page, CATALOG_DIGEST);
            revision += 3;
            let view = NoticeView::new(
                NoticeViewDefinition::new(
                    kind.name(),
                    Kind::VERSION,
                    published.data_schema.clone(),
                ),
                template,
                revision,
            );
            view.check_pin("aft", &pin).expect("shipped notice view");
            (pin, view)
        })
        .chain(MessageKind::ALL.into_iter().map(|kind| {
            let pin = notice_view_key("aft", kind.name(), 1).expect("message notice pin");
            let mut template = published.template.clone();
            redeclare(&mut template.row, CATALOG_DIGEST);
            redeclare(&mut template.page, CATALOG_DIGEST);
            template.row["source"] =
                serde_json::json!(include_str!("message.row.ui").replace("$TITLE", kind.title()));
            template.page["source"] =
                serde_json::json!(include_str!("message.page.ui").replace("$TITLE", kind.title()));
            let schema = serde_json::from_str(include_str!("message.schema.json"))
                .expect("message notice schema");
            let view = NoticeView::new(
                NoticeViewDefinition::new(kind.name(), 1, schema),
                template,
                1,
            );
            view.check_pin("aft", &pin).expect("message notice view");
            (pin, view)
        }))
        .collect()
});

fn update_terminal_templates(template: &mut NoticeViewTemplates, use_bash_title: bool) {
    let row = concat!(include_str!("status.ui"), "\n", include_str!("row.ui"));
    let page = concat!(include_str!("status.ui"), "\n", include_str!("page.ui"));
    template.row["source"] = serde_json::json!(row);
    template.page["source"] = serde_json::json!(if use_bash_title {
        with_bash_title(page)
    } else {
        page.replace("$BASH_TITLE", "\"Shell \" + input.task_id")
    });
}

pub(in crate::subc) fn view_pins() -> impl Iterator<Item = &'static String> {
    VIEWS.keys()
}

pub(in crate::subc) fn view(pin: &str) -> Option<NoticeView> {
    VIEWS.get(pin).cloned()
}
