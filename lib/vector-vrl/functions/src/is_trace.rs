use vector_vrl_category::Category;
use vrl::prelude::*;

#[derive(Clone, Copy, Debug)]
pub struct IsTrace;

impl Function for IsTrace {
    fn identifier(&self) -> &'static str {
        "is_trace"
    }

    fn description(&self) -> &'static str {
        indoc! {"
            Returns `true` if the input event is a trace.
            In `vector vrl`, which has no event, it returns `false`.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Event.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::BOOLEAN
    }

    fn examples(&self) -> &'static [Example] {
        &[
            // The example runner has no Vector events.
            example! {
                title: "Set a field only on traces",
                source: indoc! {r#"
                    if is_trace() {
                        .env = "prod"
                    }
                "#},
                result: Ok("prod"),
                skip: true,
            },
            example! {
                title: "Return false outside of an event",
                source: "is_trace()",
                result: Ok("false"),
            },
        ]
    }

    fn compile(
        &self,
        _state: &TypeState,
        _ctx: &mut FunctionCompileContext,
        _arguments: ArgumentList,
    ) -> Compiled {
        Ok(IsTraceFn.as_expr())
    }
}

#[derive(Debug, Clone)]
struct IsTraceFn;

impl FunctionExpression for IsTraceFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        Ok((ctx.target().event_type() == Some("trace")).into())
    }

    fn type_def(&self, _: &TypeState) -> TypeDef {
        TypeDef::boolean().infallible()
    }
}
