use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{
        ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
        error_type,
    },
};

#[cfg(feature = "sources-kubernetes_logs")]
pub(crate) use self::kubernetes_logs::*;

pub(crate) const DROP_EVENT: bool = true;

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct ParserMissingFieldError<'a, const DROP_EVENT: bool> {
    pub field: &'a str,
}

impl<const DROP_EVENT: bool> InternalEvent for ParserMissingFieldError<'_, DROP_EVENT> {
    fn emit(self) {
        let reason = "Field does not exist.";
        error!(
            message = reason,
            field = %self.field,
            error_code = "field_not_found",
            error_type = error_type::CONDITION_FAILED,
            stage = error_stage::PROCESSING
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "field_not_found",
            "error_type" => error_type::CONDITION_FAILED,
            "stage" => error_stage::PROCESSING,
            "field" => self.field.to_string(),
        )
        .increment(1);

        if DROP_EVENT {
            emit(ComponentEventsDropped::<UNINTENTIONAL> { count: 1, reason });
        }
    }
}

#[cfg(feature = "sources-kubernetes_logs")]
mod kubernetes_logs {
    use std::borrow::Cow;

    use vector_lib::{
        NamedInternalEvent, counter,
        internal_event::{
            ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
            error_type,
        },
    };

    fn truncate_string_at(s: &str, maxlen: usize) -> Cow<'_, str> {
        let ellipsis: &str = "[...]";
        if s.len() >= maxlen {
            let mut len = maxlen - ellipsis.len();
            while !s.is_char_boundary(len) {
                len -= 1;
            }
            #[expect(
                clippy::string_slice,
                reason = "len is adjusted to a char boundary in the loop above"
            )]
            format!("{}{ellipsis}", &s[..len]).into()
        } else {
            s.into()
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct ParserMatchError<'a> {
        pub value: &'a [u8],
    }

    impl InternalEvent for ParserMatchError<'_> {
        fn emit(self) {
            let reason = "Pattern failed to match.";
            error!(
                message = reason,
                error_code = "no_match_found",
                error_type = error_type::CONDITION_FAILED,
                stage = error_stage::PROCESSING,
                field = truncate_string_at(&String::from_utf8_lossy(self.value), 60).as_ref()
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "no_match_found",
                "error_type" => error_type::CONDITION_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);

            // The caller cannot parse a line that does not match, so it drops the event.
            emit(ComponentEventsDropped::<UNINTENTIONAL> { count: 1, reason });
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct ParserConversionError<'a> {
        pub name: &'a str,
        pub error: crate::types::Error,
    }

    impl InternalEvent for ParserConversionError<'_> {
        fn emit(self) {
            error!(
                message = "Could not convert types.",
                name = %self.name,
                error = ?self.error,
                error_code = "type_conversion",
                error_type = error_type::CONVERSION_FAILED,
                stage = error_stage::PROCESSING
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "type_conversion",
                "error_type" => error_type::CONVERSION_FAILED,
                "stage" => error_stage::PROCESSING,
                "name" => self.name.to_string(),
            )
            .increment(1);
        }
    }

    #[cfg(test)]
    mod test {
        #[test]
        fn truncate_utf8() {
            let message = "Hello 😁 this is test.";
            assert_eq!("Hello [...]", super::truncate_string_at(message, 13));
        }
    }
}
