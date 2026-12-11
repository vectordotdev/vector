use vector_vrl_category::Category;
use vrl::prelude::*;

#[derive(Clone, Copy, Debug)]
pub struct EventType;

impl Function for EventType {
    fn identifier(&self) -> &'static str {
        "event_type"
    }

    fn description(&self) -> &'static str {
        indoc! {"
            Returns `log`, `metric`, or `trace` for the input event.
            In `vector vrl`, which has no event, it returns `null`.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Event.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::BYTES | kind::NULL
    }

    fn examples(&self) -> &'static [Example] {
        &[
            // The example runner has no Vector events.
            example! {
                title: "Set a tag on metrics and a field on logs in one remap transform",
                source: indoc! {r#"
                    if event_type() == "metric" {
                        .tags.env = "prod"
                    } else if event_type() == "log" {
                        .env = "prod"
                    }
                "#},
                result: Ok("prod"),
                skip: true,
            },
            example! {
                title: "Return null outside of an event",
                source: "event_type()",
                result: Ok("null"),
            },
        ]
    }

    fn compile(
        &self,
        _state: &TypeState,
        _ctx: &mut FunctionCompileContext,
        _arguments: ArgumentList,
    ) -> Compiled {
        Ok(EventTypeFn.as_expr())
    }
}

#[derive(Debug, Clone)]
struct EventTypeFn;

impl FunctionExpression for EventTypeFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        Ok(ctx
            .target()
            .event_type()
            .map_or(Value::Null, Value::from_static_str))
    }

    fn type_def(&self, _: &TypeState) -> TypeDef {
        TypeDef::bytes().add_null().infallible()
    }
}
