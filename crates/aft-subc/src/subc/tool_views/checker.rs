use cortexkit_occipital_lang::{
    self as occipital_lang, CatalogVersion, CheckContext, HostProjection, HostValues, Profile,
    ToolInputs, Tree,
};
use cortexkit_occipital_registry::{view as registry, Template};
use cortexkit_role_tool_display::RecordSchema;
use serde_json::{json, Value};

pub(in crate::subc) fn evaluate(
    file: &str,
    document: &Value,
    schema: &RecordSchema,
    input_schema: &Value,
    sample: &Value,
    profile: Profile,
) -> Tree {
    let template = Template::parse(&serde_json::to_vec(document).unwrap()).unwrap();
    let mut context = CheckContext::new(profile);
    context.catalog = CatalogVersion::Tool1_1;
    context.execution_dialect = template.execution_dialect;
    context.tool = Some(ToolInputs {
        input: HostProjection {
            value: sample["input"].clone(),
            schema: registry::input(input_schema),
        },
        view: HostProjection {
            value: json!({
                "call":{"phase":"answered","startedAtMs":null,"finishedAtMs":null,
                        "isError":sample["isError"],"outputBytes":null,"unanswered":null},
                "record":sample["record"],"completion":sample["completion"],
                "detail":sample["detail"],"output":sample["output"]
            }),
            schema: registry::view(schema, profile),
        },
        truncated: false,
        truncated_fields: Vec::new(),
    });
    let evaluated = occipital_lang::evaluate_template(
        template.source.as_bytes(),
        &context,
        &HostValues::default(),
    )
    .unwrap_or_else(|error| panic!("{file}: {sample}: {error:?}"));
    assert!(
        evaluated.abort.is_none(),
        "{file}: {sample}: {:?}",
        evaluated.abort
    );
    evaluated.tree.expect("evaluated template")
}
