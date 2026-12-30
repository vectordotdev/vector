use super::parsing::{parse_template, render_parts};
use super::{
    Arc, Bytes, ConfigurableString, Cow, EventRef, FixedOffset, Part, PathBuf, TemplateInner,
    TemplateParseError, TemplateRenderingError, TryFrom, UnconfinedTemplate, fmt,
};

impl fmt::Debug for UnconfinedTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnconfinedTemplate")
            .field("src", &self.inner.src)
            .field("is_static", &self.inner.is_static)
            .field("tz_offset", &self.tz_offset)
            .finish()
    }
}

impl TryFrom<&str> for UnconfinedTemplate {
    type Error = TemplateParseError;

    fn try_from(src: &str) -> Result<Self, Self::Error> {
        UnconfinedTemplate::try_from(Cow::Borrowed(src))
    }
}

impl TryFrom<String> for UnconfinedTemplate {
    type Error = TemplateParseError;

    fn try_from(src: String) -> Result<Self, Self::Error> {
        UnconfinedTemplate::try_from(Cow::Owned(src))
    }
}

impl TryFrom<PathBuf> for UnconfinedTemplate {
    type Error = TemplateParseError;

    fn try_from(p: PathBuf) -> Result<Self, Self::Error> {
        UnconfinedTemplate::try_from(p.to_string_lossy().into_owned())
    }
}

impl TryFrom<Cow<'_, str>> for UnconfinedTemplate {
    type Error = TemplateParseError;

    fn try_from(src: Cow<'_, str>) -> Result<Self, Self::Error> {
        parse_template(&src).map(|parts| {
            let is_static =
                parts.is_empty() || (parts.len() == 1 && matches!(parts[0], Part::Literal(..)));

            let reserve_size = parts
                .iter()
                .map(|part| match part {
                    Part::Literal(lit) => lit.len(),
                    Part::Reference(_) => 16,
                    Part::Strftime(parsed) => parsed.reserve_size(),
                })
                .sum();

            UnconfinedTemplate {
                inner: Arc::new(TemplateInner {
                    src: src.into_owned().into_boxed_str(),
                    parts: parts.into_boxed_slice(),
                    is_static,
                    reserve_size,
                }),
                tz_offset: None,
            }
        })
    }
}

impl From<UnconfinedTemplate> for String {
    fn from(template: UnconfinedTemplate) -> String {
        template.inner.src.as_ref().to_owned()
    }
}

// This is safe because we literally defer to `String` for the schema of `UnconfinedTemplate`.
impl ConfigurableString for UnconfinedTemplate {}

impl UnconfinedTemplate {
    /// Set tz offset.
    #[must_use]
    pub const fn with_tz_offset(mut self, tz_offset: Option<FixedOffset>) -> Self {
        self.tz_offset = tz_offset;
        self
    }

    /// Renders the given template with data from the event, returning raw bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if a referenced field is missing from the event.
    pub fn render<'a>(
        &self,
        event: impl Into<EventRef<'a>>,
    ) -> Result<Bytes, TemplateRenderingError> {
        self.render_string(event.into()).map(Into::into)
    }

    /// Renders the given template with data from the event.
    ///
    /// # Errors
    ///
    /// Returns an error if a referenced field is missing from the event.
    pub fn render_string<'a>(
        &self,
        event: impl Into<EventRef<'a>>,
    ) -> Result<String, TemplateRenderingError> {
        if self.inner.is_static {
            Ok(self.inner.src.as_ref().to_owned())
        } else {
            render_parts(
                &self.inner.parts,
                self.inner.reserve_size,
                self.tz_offset,
                event.into(),
            )
        }
    }

    /// Returns the names of the fields that are rendered in this template.
    #[must_use]
    pub fn get_fields(&self) -> Option<Vec<String>> {
        let parts: Vec<_> = self
            .inner
            .parts
            .iter()
            .filter_map(|part| {
                if let Part::Reference(r) = part {
                    Some(r.key.as_ref().to_owned())
                } else {
                    None
                }
            })
            .collect();
        (!parts.is_empty()).then_some(parts)
    }

    /// Longest leading substring of the template source that is rendered
    /// verbatim — no `{{ field }}` reference and no strftime specifier.
    ///
    /// Sinks use this to derive a confinement boundary from the
    /// operator-authored portion of the template.
    #[must_use]
    pub fn literal_prefix(&self) -> &str {
        let src = self.inner.src.as_ref();
        let bytes = src.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // `{{` starts a field reference.
            if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'{') {
                break;
            }
            // Any `%` may start a strftime sequence. `%%` is an escaped `%`,
            // but in a mixed literal like `/tmp/100%%/%Y/` the whole segment
            // is processed by chrono, which decodes `%%` to `%` and expands
            // `%Y` to the year. We cannot know what chrono will emit without
            // an actual timestamp, so stop at the first `%` unconditionally.
            if bytes[i] == b'%' {
                break;
            }
            i += 1;
        }
        src.split_at(i).0
    }

    /// Returns a reference to the template string.
    #[must_use]
    pub fn get_ref(&self) -> &str {
        self.inner.src.as_ref()
    }

    /// Returns `true` if this template string has a length of zero, and `false` otherwise.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.src.is_empty()
    }

    /// A dynamic template string contains sections that depend on the input event or time.
    #[must_use]
    pub fn is_dynamic(&self) -> bool {
        !self.inner.is_static
    }
}
