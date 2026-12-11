use vector_core::event::VrlTarget;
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
        let target = ctx
            .target()
            .as_any()
            .and_then(|target| target.downcast_ref::<VrlTarget>());
		Ok(match target {
		    Some(VrlTarget::LogEvent(..)) => Value::from_static_str("log"),
		    Some(VrlTarget::Metric { .. }) => Value::from_static_str("metric"),
		    Some(VrlTarget::Trace(..)) => Value::from_static_str("trace"),
		    None => Value::Null,
		})
    }

    fn type_def(&self, _: &TypeState) -> TypeDef {
        TypeDef::bytes().add_null().infallible()
    }
}

#[cfg(test)]
mod tests {
    use vector_core::event::{
        Event, LogEvent, Metric, MetricKind, MetricTagMode, MetricValue, TraceEvent,
    };
    use vrl::{
        compiler::{TimeZone, compile, runtime::Runtime},
        value,
    };

    use super::*;

    fn run(source: &str, event: Event) -> Value {
        let program = compile(source, &[Box::new(EventType) as Box<dyn Function>])
            .unwrap()
            .program;
        let mut target = VrlTarget::new(event, program.info(), MetricTagMode::Single);
        Runtime::default()
            .resolve(&mut target, &program, &TimeZone::default())
            .unwrap()
    }

    fn counter() -> Event {
        Event::Metric(Metric::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        ))
    }

    #[test]
    fn returns_the_type_of_the_event() {
        assert_eq!(
            run("event_type()", Event::Log(LogEvent::default())),
            value!("log")
        );
        assert_eq!(run("event_type()", counter()), value!("metric"));
        assert_eq!(
            run("event_type()", Event::Trace(TraceEvent::default())),
            value!("trace")
        );
    }

    #[test]
    fn changing_the_event_does_not_change_the_type() {
        assert_eq!(
            run(
                r#". = {"type": "metric"}; [.type, event_type()]"#,
                Event::Log(LogEvent::default())
            ),
            value!(["metric", "log"])
        );
        assert_eq!(
            run(r#".type = "gauge"; [.type, event_type()]"#, counter()),
            value!(["gauge", "metric"])
        );
    }
}
