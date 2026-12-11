use vector_vrl_category::Category;
use vrl::prelude::*;

#[derive(Clone, Copy, Debug)]
pub struct IsMetric;

impl Function for IsMetric {
    fn identifier(&self) -> &'static str {
        "is_metric"
    }

    fn description(&self) -> &'static str {
        indoc! {"
            Returns `true` if the input event is a metric.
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
                title: "Set a tag only on metrics",
                source: indoc! {r#"
                    if is_metric() {
                        .tags.env = "prod"
                    }
                "#},
                result: Ok("prod"),
                skip: true,
            },
            example! {
                title: "Return false outside of an event",
                source: "is_metric()",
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
        Ok(IsMetricFn.as_expr())
    }
}

#[derive(Debug, Clone)]
struct IsMetricFn;

impl FunctionExpression for IsMetricFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        Ok((ctx.target().event_type() == Some("metric")).into())
    }

    fn type_def(&self, _: &TypeState) -> TypeDef {
        TypeDef::boolean().infallible()
    }
}
