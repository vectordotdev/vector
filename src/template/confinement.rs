#[derive(Debug, Snafu)]
#[snafu(module(build_error))]
pub(crate) enum BuildError {
    /// Template has dynamic content but no literal prefix to confine it to.
    #[snafu(display(
        "template has dynamic content (event fields: {fields:?}) but has no \
         literal string prefix to derive a confinement base from. Add a static \
         prefix to your template, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    NoDerivableBase {
        /// The event fields referenced by the template, if any.
        fields: Vec<String>,
    },

    /// The only derivable prefix is a bare root (`/`), which would allow writes
    /// to any path under the server's namespace root.
    #[snafu(display(
        "template has only `\"/\"` as its literal prefix (from {prefix:?}), \
         which would permit writes anywhere in the namespace root. Add a \
         non-root static prefix to your template, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    DerivedBaseIsRoot {
        /// The literal prefix that resolved to root.
        prefix: String,
    },

    /// The template is an HTTP/HTTPS URI but the static prefix ends before the
    /// authority (host + optional port), so the rendered URL's destination host
    /// is entirely event-controlled. Supply a static scheme + host, or set
    /// `dangerously_allow_unconfined_template_resolution: true` to opt out.
    #[snafu(display(
        "HTTP/HTTPS template {prefix:?} has no static authority (host): the \
         destination host would be fully event-controlled. Add a static host to \
         your URI template, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    NoStaticUriAuthority {
        /// The literal prefix that contained no host.
        prefix: String,
    },

    /// The template has a URI scheme other than HTTP or HTTPS, which are not
    /// supported for URI confinement.
    #[snafu(display(
        "URI template {prefix:?} uses unsupported scheme {scheme:?}. \
         Only HTTP and HTTPS are supported for URI confinement, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    UnsupportedUriScheme {
        /// The literal prefix with the unsupported scheme.
        prefix: String,
        /// The unsupported scheme.
        scheme: String,
    },

    /// The operator-authored URI prefix contains a percent-encoded path separator
    /// (`%2f` or `%5c`) or a raw backslash. These would cause every rendered
    /// event to be dropped at runtime; reject at build time instead.
    #[snafu(display(
        "HTTP/HTTPS URI prefix {prefix:?} contains %2F, %5C, or a raw backslash \
         in the static portion. Use a literal `/` in the path instead."
    ))]
    EncodedSeparatorInUriPrefix {
        /// The literal prefix that contained the encoded separator.
        prefix: String,
    },

    #[snafu(display(
        "HTTP/HTTPS template {prefix:?} has a `{{{{ field }}}}` reference inside \
         the authority (host) component: the static prefix has no `/` after \
         the host, so the rendered host is partly event-controlled. \
         Add a `/` after the static host in your URI template, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    PartialUriAuthority {
        /// The literal prefix whose authority was left unterminated.
        prefix: String,
    },

    /// The template is an HTTP/HTTPS URI containing `?` or `#` in combination
    /// with `{{ field }}` references.
    ///
    /// A field-rendered value can inject a `?query` or a `#fragment` that
    /// steers routing or (for `#`) silently drops any operator-authored
    /// suffix through `http::Uri`'s fragment truncation.
    #[snafu(display(
        "HTTP/HTTPS template {template:?} mixes `{{{{ field }}}}` references \
         with `?` or `#`, which cannot be confined. Move event-driven routing \
         into the URL path, or set \
         `dangerously_allow_unconfined_template_resolution: true` to opt out."
    ))]
    DynamicUriQueryOrFragment {
        /// The full template source that mixed dynamic fields with `?` or `#`.
        template: String,
    },
}

#[derive(Debug, Snafu)]
#[snafu(module(confine_error))]
pub(crate) enum ConfineError {
    /// Rendered value contains a NUL byte.
    #[snafu(display("rendered value contains a NUL byte"))]
    NulByte,

    /// Rendered value exceeds the maximum allowed byte length.
    #[snafu(display("rendered value is {len} bytes; maximum allowed is {max}"))]
    TooLong {
        /// Actual length of the rendered value in bytes.
        len: usize,
        /// Maximum allowed length in bytes.
        max: usize,
    },

    /// Rendered value does not start with the required base prefix.
    #[snafu(display(
        "rendered value {:?} does not start with the base prefix {base:?}",
        confined_preview(rendered)
    ))]
    OutsideBase {
        /// The rendered value that failed confinement.
        rendered: String,
        /// The required base prefix.
        base: String,
    },

    /// Rejected because a `..` segment could escape the namespace root on
    /// filesystem-like protocols (e.g. WebHDFS) even when the string prefix
    /// check passes (e.g. `safe/../../escape` starts with `safe/`).
    #[snafu(display(
        "rendered value {:?} contains a `..` path segment",
        confined_preview(rendered)
    ))]
    DotDotSegment {
        /// The rendered value that contained the `..` segment.
        rendered: String,
    },

    /// Rendered URI could not be parsed.
    #[snafu(display("rendered value {:?} is not a valid URI", confined_preview(rendered)))]
    UriParseFailed {
        /// The rendered value that could not be parsed.
        rendered: String,
    },

    /// Rendered URI has a different scheme or authority (host + port) than the
    /// operator-configured base. This covers both `@`-userinfo injection
    /// (`trusted.host@evil.com`) and host-extension attacks
    /// (`trusted.host.evil.com`).
    #[snafu(display(
        "rendered URI {:?} has authority {actual:?} but the confined base requires {expected:?}",
        confined_preview(rendered)
    ))]
    UriAuthorityMismatch {
        /// The rendered value that failed confinement.
        rendered: String,
        /// The authority that was required.
        expected: String,
        /// The authority that was actually present.
        actual: String,
    },
}

/// Confinement checker stored on a [`Template`] at build time.
///
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConfinementChecker {
    Prefix(PrefixChecker),
    // Boxed so the checker stays small: `UriChecker` carries several strings,
    // and `ConfinedTemplate` embeds this enum, which in turn is embedded in
    // sink configs.
    Uri(Box<UriChecker>),
}

impl ConfinementChecker {
    /// Validate common constraints for both prefix and URI confinement.
    ///
    /// Returns the literal prefix if the template is dynamic and requires
    /// confinement. Returns `Ok(None)` if the template is static and needs no
    /// confinement.
    fn validate_common(tpl: &UnconfinedTemplate) -> Result<Option<String>, BuildError> {
        let Some(fields) = tpl.get_fields() else {
            return Ok(None);
        };
        let prefix = tpl.literal_prefix();
        if prefix.is_empty() {
            return Err(BuildError::NoDerivableBase { fields });
        }
        Ok(Some(prefix.to_string()))
    }

    /// Build a prefix-based confinement checker for **non-URI fields**.
    ///
    /// Used for object-store keys, Kafka topics, Redis keys, tenant IDs, etc.
    /// The template's literal prefix becomes the confinement base. A template
    /// starting with `http://` or `https://` is treated as a non-URI string
    /// prefix (e.g., object-store key `"http://logs-{{ region }}/"`).
    ///
    /// Returns `Ok(None)` for static templates that need no confinement.
    ///
    /// Errors:
    /// - `NoDerivableBase`: template has field references but no literal prefix
    /// - `DerivedBaseIsRoot`: prefix is exactly `"/"` (trivial confinement)
    pub(crate) fn for_prefix_template(tpl: &Template) -> Result<Option<Self>, BuildError> {
        match Self::validate_common(&tpl.inner)? {
            Some(prefix) => {
                // Reject root-only prefix to avoid trivial confinement.
                if prefix == "/" {
                    return Err(BuildError::DerivedBaseIsRoot { prefix });
                }
                Ok(Some(Self::Prefix(PrefixChecker::from_prefix(&prefix))))
            }
            None => Ok(None),
        }
    }

    /// Build a URI-specific confinement checker for **HTTP/HTTPS URI fields**.
    ///
    /// The template must start with `http://` or `https://` and include a static
    /// authority (host), regardless of whether it has dynamic field references.
    /// URI templates with `?` or `#` combined with field references are rejected
    /// (query/fragment injection).
    ///
    /// **All URI templates** (static and dynamic) are validated for:
    /// - HTTP/HTTPS scheme (rejects ftp://, relative paths, schemeless URIs)
    /// - Valid URI structure and non-empty authority
    ///
    /// **Static URI templates** (no `{{ }}` field references) return `Ok(None)`
    /// because they have no event-controlled content to confine at runtime.
    ///
    /// **Dynamic URI templates** return `Ok(Some(checker))` for runtime confinement.
    ///
    /// Errors:
    /// - `NoDerivableBase`: template has field references but no literal prefix
    /// - `NoStaticUriAuthority`: URI is malformed, relative, schemeless, or lacks a static host
    /// - `PartialUriAuthority`: field reference inside the authority component
    /// - `DynamicUriQueryOrFragment`: `?` or `#` with field references
    /// - `EncodedSeparatorInUriPrefix`: `%2F`, `%5C`, or backslash in prefix
    /// - `UnsupportedUriScheme`: non-HTTP(S) scheme like ftp://
    pub(crate) fn for_uri_template(tpl: &Template) -> Result<Option<Self>, BuildError> {
        match Self::validate_common(&tpl.inner)? {
            Some(prefix) => {
                // Reject URI templates that have field references AND `?` or `#`.
                // A static query/fragment is safe (fixed value, not
                // event-controlled). But once a `{{ field }}` is present, the
                // rendered path segment can smuggle either:
                //   - a `?extra=...` query string, or
                //   - a `#frag` that `http::Uri` truncates before our checker
                //     sees the path, silently dropping any operator-authored
                //     suffix like `/ingest`.
                let src = tpl.get_ref();
                if src.contains('?') || src.contains('#') {
                    return Err(BuildError::DynamicUriQueryOrFragment {
                        template: src.to_string(),
                    });
                }
                UriChecker::from_prefix(&prefix).map(|c| Some(Self::Uri(Box::new(c))))
            }
            None => {
                // No event-field references. Static templates are validated
                // in full; strftime-only ones can't be (raw `%` directives
                // are invalid percent escapes), so their literal prefix —
                // scheme and authority before the first `%` — is validated
                // instead.
                if tpl.inner.is_dynamic() {
                    Self::validate_static_uri_prefix(tpl.inner.literal_prefix()).map(|()| None)
                } else {
                    Self::validate_static_uri(tpl).map(|()| None)
                }
            }
        }
    }

    /// Validate a fully static URI template: HTTP/HTTPS scheme and a
    /// non-empty authority, so `ftp://` or relative URIs fail at build time.
    fn validate_static_uri(tpl: &Template) -> Result<(), BuildError> {
        UriChecker::parse_http_uri(tpl.get_ref()).map(|_| ())
    }

    /// Validate the literal prefix of a strftime-only URI template. The raw
    /// `%` directives can't be parsed as a URI, so check the operator-authored
    /// scheme and authority before the first `%` the same way.
    fn validate_static_uri_prefix(prefix: &str) -> Result<(), BuildError> {
        UriChecker::parse_http_uri(prefix).map(|_| ())
    }

    pub(crate) fn confine(&self, rendered: &str) -> Result<(), ConfineError> {
        if rendered.as_bytes().contains(&0) {
            return Err(ConfineError::NulByte);
        }
        if rendered.len() > MAX_RENDERED_PATH_LEN {
            return Err(ConfineError::TooLong {
                len: rendered.len(),
                max: MAX_RENDERED_PATH_LEN,
            });
        }
        match self {
            Self::Prefix(c) => c.confine(rendered),
            Self::Uri(c) => c.confine(rendered),
        }
    }

    /// Fast-path confinement for values produced directly by rendering the
    /// template this checker was built from.
    ///
    /// Because the template emitted its static literal prefix verbatim at byte 0,
    /// scheme/authority/prefix invariants are already satisfied by construction;
    /// this validates length, NUL bytes, path characters, encoded separators, and
    /// traversal segments in a single zero-allocation pass.
    pub(crate) fn confine_rendered(&self, rendered: &str) -> Result<(), ConfineError> {
        if rendered.len() > MAX_RENDERED_PATH_LEN {
            return Err(ConfineError::TooLong {
                len: rendered.len(),
                max: MAX_RENDERED_PATH_LEN,
            });
        }
        let result = match self {
            Self::Prefix(c) => c.confine_rendered(rendered),
            Self::Uri(c) => c.confine_rendered(rendered),
        };
        debug_assert_eq!(
            result.is_ok(),
            self.confine(rendered).is_ok(),
            "confine_rendered diverged from confine for {rendered:?}"
        );
        result
    }
}

/// Returns `true` if `bytes` contains any `/`-delimited segment equal to `..`.
#[inline]
const fn has_dotdot_segment(bytes: &[u8]) -> bool {
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' {
            if i - seg_start == 2 && bytes[seg_start] == b'.' && bytes[seg_start + 1] == b'.' {
                return true;
            }
            seg_start = i + 1;
        }
        i += 1;
    }
    bytes.len() - seg_start == 2 && bytes[seg_start] == b'.' && bytes[seg_start + 1] == b'.'
}

/// Returns `true` if a single `/`-delimited URI path segment is `..` or one of
/// its percent-encoded forms (`.%2e`, `%2e.`, `%2e%2e`, ASCII case-insensitive).
#[inline]
fn is_dotdot_uri_segment(seg: &[u8]) -> bool {
    match seg.len() {
        2 => seg == b"..",
        4 => {
            (seg[0] == b'.'
                && seg[1] == b'%'
                && seg[2] == b'2'
                && (seg[3] == b'e' || seg[3] == b'E'))
                || (seg[0] == b'%'
                    && seg[1] == b'2'
                    && (seg[2] == b'e' || seg[2] == b'E')
                    && seg[3] == b'.')
        }
        6 => {
            seg[0] == b'%'
                && seg[1] == b'2'
                && (seg[2] == b'e' || seg[2] == b'E')
                && seg[3] == b'%'
                && seg[4] == b'2'
                && (seg[5] == b'e' || seg[5] == b'E')
        }
        _ => false,
    }
}

/// Returns `true` if `bytes[pos..]` starts with `%2f`, `%5c`, or `%25`
/// (ASCII case-insensitive), assuming `bytes[pos] == b'%'`.
#[inline]
const fn is_forbidden_percent_escape(bytes: &[u8], pos: usize) -> bool {
    if pos + 2 >= bytes.len() {
        return false;
    }
    let h1 = bytes[pos + 1];
    let h2 = bytes[pos + 2];
    (h1 == b'2' && (h2 == b'f' || h2 == b'F' || h2 == b'5'))
        || (h1 == b'5' && (h2 == b'c' || h2 == b'C'))
}

/// Returns `true` if `path` contains a URI dot-dot segment, raw `\`, or a
/// forbidden percent escape (`%2f`, `%5c`, `%25`). Zero allocations.
#[inline]
fn has_forbidden_uri_path_content(path: &[u8]) -> bool {
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < path.len() {
        match path[i] {
            b'\\' => return true,
            b'%' if is_forbidden_percent_escape(path, i) => return true,
            b'/' => {
                if is_dotdot_uri_segment(&path[seg_start..i]) {
                    return true;
                }
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    is_dotdot_uri_segment(&path[seg_start..])
}

/// Lookup table matching `http::Uri`'s `PATH_MAP` for valid ASCII path bytes,
/// with `?`, `#`, `\`, `\0`, and non-ASCII (`>= 0x80`) excluded.
const fn build_confined_uri_path_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        #[expect(clippy::cast_possible_truncation, reason = "loop index is 0..256")]
        let b = i as u8;
        let valid = matches!(
            b,
            0x21 | b'"' | 0x24..=0x3B | 0x3D | 0x40..=0x5B | 0x5D..=0x5F | 0x61..=0x7E
        );
        table[i] = valid as u8;
        i += 1;
    }
    table
}

static CONFINED_URI_PATH_VALID: [u8; 256] = build_confined_uri_path_table();

/// Confinement for non-URI templates (Kafka topics, Redis keys, tenant IDs, …).
///
/// Enforces that the rendered value starts with the operator-controlled literal
/// prefix and contains no `..` path segments.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PrefixChecker {
    base: Box<str>,
    /// Byte offset of the start of the last `/`-delimited segment inside `base`,
    /// so rendered-path checks can skip verified leading prefix segments while
    /// still checking any segment that spans the prefix/dynamic boundary.
    check_start: usize,
    /// True if `base` itself contains a NUL byte or a `..` segment.
    prefix_dirty: bool,
}

impl PrefixChecker {
    fn from_prefix(prefix: &str) -> Self {
        let prefix_dirty = prefix.as_bytes().contains(&0) || has_dotdot_segment(prefix.as_bytes());
        let check_start = prefix.rfind('/').map_or(0, |pos| pos + 1);
        Self {
            base: prefix.into(),
            check_start,
            prefix_dirty,
        }
    }

    pub(crate) fn confine(&self, rendered: &str) -> Result<(), ConfineError> {
        // Reject `..` segments: on filesystem-like protocols (e.g. WebHDFS) a
        // value like `safe/../../escape` passes `starts_with("safe/")` but
        // resolves outside the namespace root on the server.
        if has_dotdot_segment(rendered.as_bytes()) {
            return Err(ConfineError::DotDotSegment {
                rendered: rendered.to_string(),
            });
        }
        if !rendered.starts_with(self.base.as_ref()) {
            return Err(ConfineError::OutsideBase {
                rendered: rendered.to_string(),
                base: self.base.as_ref().to_owned(),
            });
        }
        Ok(())
    }

    fn confine_rendered(&self, rendered: &str) -> Result<(), ConfineError> {
        let bytes = rendered.as_bytes();
        let scan_from = if self.prefix_dirty {
            0
        } else {
            self.check_start
        };
        let tail = bytes.get(scan_from..).unwrap_or(bytes);
        let mut seg_start = 0usize;
        let mut i = 0usize;
        while i < tail.len() {
            match tail[i] {
                0 => return Err(ConfineError::NulByte),
                b'/' => {
                    if i - seg_start == 2 && tail[seg_start] == b'.' && tail[seg_start + 1] == b'.'
                    {
                        return Err(ConfineError::DotDotSegment {
                            rendered: rendered.to_string(),
                        });
                    }
                    seg_start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        if tail.len() - seg_start == 2 && tail[seg_start] == b'.' && tail[seg_start + 1] == b'.' {
            return Err(ConfineError::DotDotSegment {
                rendered: rendered.to_string(),
            });
        }
        Ok(())
    }
}

/// Confinement for HTTP/HTTPS URI templates.
///
/// At build time the operator-authored static prefix is parsed with
/// `http::Uri` and its scheme, authority, and path are stored. Scheme and
/// authority are normalized to lowercase; the path prefix remains case-sensitive.
/// At render time the rendered value is also parsed with `http::Uri` and the
/// structured fields are compared, which avoids all the pitfalls of raw-string
/// heuristics (case sensitivity in scheme/authority, percent-encoding,
/// `@`-injection inside the authority component, etc.).
///
/// Build-time validation:
/// - Rejects relative URIs, schemeless URIs, and non-HTTP/HTTPS schemes
/// - Rejects templates with `?` or `#` combined with field references
/// - Rejects encoded path separators (`%2F`, `%5C`) in static prefix
/// - Requires static authority (host)
///
/// Render-time checks:
///
/// 1. **Fragment rejection** — rejects raw `#` before parsing to prevent
///    `http::Uri` truncation from hiding operator-authored suffixes.
///
/// 2. **Authority check** — scheme and authority must match the operator-authored
///    values (case-insensitive). Catches `@`-userinfo injection and host-extension.
///
/// 3. **Path-prefix check** — the rendered URI's path must start with the
///    static path portion (case-sensitive).
///
/// 4. **Dot-dot segment check** — no path segment may be `..`, `.%2e`,
///    `%2e.`, or `%2e%2e` (case-insensitive). Catches path traversal.
///
/// 5. **Encoded separator check** — rejects `%2f`, `%5c`, `%25`, and raw `\`
///    in the path (double-decoding and Windows path separator vectors).
///
/// 6. **Query rejection** — rejects any rendered query string (field-smuggled `?`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct UriChecker {
    /// Lowercased scheme, e.g. `"https"`.
    scheme: Box<str>,
    /// Lowercased authority (host + optional port), e.g. `"api.internal"`.
    authority: Box<str>,
    /// Static path portion from the template prefix, e.g. `"/ingest/"`.
    path_prefix: Box<str>,
    /// Byte offset of the `/` closing the authority in the static prefix.
    path_start: usize,
    /// Byte offset of the last `/` segment start in the static path prefix.
    check_start: usize,
    /// True if the static prefix path itself already contains a dot-dot segment.
    prefix_has_dotdot: bool,
}

impl UriChecker {
    /// Parse `s` with `http::Uri`, rejecting raw non-ASCII bytes outside the
    /// fragment.
    ///
    /// `http::Uri` accepts raw UTF-8 in the path and query (the `http` 0.2
    /// parser did not). Some servers map Unicode look-alikes such as U+FF0E
    /// FULLWIDTH FULL STOP or U+FF0F FULLWIDTH SOLIDUS onto `.` and `/`, which
    /// would bypass the dot-dot and separator checks, so non-ASCII stays
    /// rejected like any other unparseable URI.
    /// The fragment is discarded by the parser and was never validated, so it is not checked either.
    fn parse_ascii_uri(s: &str) -> Option<Uri> {
        let before_fragment = s.split_once('#').map_or(s, |(before, _)| before);
        before_fragment
            .is_ascii()
            .then(|| s.parse::<Uri>().ok())
            .flatten()
    }

    /// Parse `prefix` as an HTTP(S) URI, validating the scheme and that a
    /// non-empty authority (host) is present. Returns the parsed `Uri` plus the
    /// lowercased scheme and authority.
    fn parse_http_uri(prefix: &str) -> Result<(Uri, String, String), BuildError> {
        let uri =
            Self::parse_ascii_uri(prefix).ok_or_else(|| BuildError::NoStaticUriAuthority {
                prefix: prefix.to_string(),
            })?;

        // Explicitly validate HTTP/HTTPS scheme - reject relative, schemeless,
        // and non-HTTP schemes like ftp://
        let scheme = match uri.scheme_str() {
            Some(s) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => {
                s.to_ascii_lowercase()
            }
            Some(s) => {
                return Err(BuildError::UnsupportedUriScheme {
                    prefix: prefix.to_string(),
                    scheme: s.to_string(),
                });
            }
            None => {
                return Err(BuildError::NoStaticUriAuthority {
                    prefix: prefix.to_string(),
                });
            }
        };

        let authority = match uri.authority() {
            Some(auth) if !auth.as_str().is_empty() => auth.as_str().to_ascii_lowercase(),
            _ => {
                return Err(BuildError::NoStaticUriAuthority {
                    prefix: prefix.to_string(),
                });
            }
        };

        Ok((uri, scheme, authority))
    }

    pub(crate) fn from_prefix(prefix: &str) -> Result<Self, BuildError> {
        let (uri, scheme, authority) = Self::parse_http_uri(prefix)?;
        let path_bytes = uri.path().as_bytes();
        // Reject encoded path separators, encoded percents, and raw
        // backslashes in the operator-authored prefix. Any of these would
        // cause every rendered URI to fail the render-time check, silently
        // dropping all events; detect at build time instead.
        if path_bytes
            .iter()
            .enumerate()
            .any(|(i, &b)| b == b'\\' || (b == b'%' && is_forbidden_percent_escape(path_bytes, i)))
        {
            return Err(BuildError::EncodedSeparatorInUriPrefix {
                prefix: prefix.to_string(),
            });
        }
        // `http::Uri` normalises a missing path to `"/"`, so `uri.path()` can't
        // tell us whether the prefix actually had a `/` closing off the host. Check
        // the raw prefix instead: no `/` after `://` means the `{{ field }}`
        // reference sits inside (or extends) the authority we just parsed.
        let after_scheme = prefix
            .split_once("://")
            .map(|(_, rest)| rest)
            .ok_or_else(|| BuildError::NoStaticUriAuthority {
                prefix: prefix.to_string(),
            })?;
        let Some(rel_slash) = after_scheme.find('/') else {
            return Err(BuildError::PartialUriAuthority {
                prefix: prefix.to_string(),
            });
        };
        let path_start = (prefix.len() - after_scheme.len()) + rel_slash;
        #[expect(
            clippy::string_slice,
            reason = "path_start is the byte index of an ASCII `/` inside prefix"
        )]
        let check_start = prefix[path_start..]
            .rfind('/')
            .map_or(path_start, |pos| path_start + pos + 1);
        let prefix_has_dotdot = uri
            .path()
            .split('/')
            .any(|seg| is_dotdot_uri_segment(seg.as_bytes()));
        Ok(Self {
            scheme: scheme.into_boxed_str(),
            authority: authority.into_boxed_str(),
            path_prefix: uri.path().into(),
            path_start,
            check_start,
            prefix_has_dotdot,
        })
    }

    pub(crate) fn confine(&self, rendered: &str) -> Result<(), ConfineError> {
        // 1. Reject raw fragment injection BEFORE parsing.
        //    `http::Uri` strips fragments server-side, which would hide the
        //    operator-authored suffix in templates like:
        //      `https://api.internal/base/{{ tenant }}/ingest`
        //    where tenant = "ok#evil" renders as:
        //      `https://api.internal/base/ok#evil`
        //    and the parser discards `/ingest` (never checked).
        //    Checking the raw string catches this before truncation.
        if rendered.as_bytes().contains(&b'#') {
            return Err(ConfineError::OutsideBase {
                rendered: rendered.to_string(),
                base: format!("{}://{}{}", self.scheme, self.authority, self.path_prefix),
            });
        }

        // Parse with http::Uri so all structural checks use the same tokeniser
        // that built the baseline — no raw-string heuristics.
        let uri = Self::parse_ascii_uri(rendered).ok_or_else(|| ConfineError::UriParseFailed {
            rendered: rendered.to_string(),
        })?;

        // 2. Authority check: scheme + host must exactly match the base.
        //    Catches @-userinfo injection and host-extension attacks.
        //    Scheme/authority are compared case-insensitively without allocating;
        //    path-prefix is case-sensitive.
        let actual_scheme = uri.scheme_str().unwrap_or("");
        let actual_authority = uri.authority().map_or("", http::uri::Authority::as_str);
        if !actual_scheme.eq_ignore_ascii_case(&self.scheme)
            || !actual_authority.eq_ignore_ascii_case(&self.authority)
        {
            return Err(ConfineError::UriAuthorityMismatch {
                rendered: rendered.to_string(),
                expected: format!("{}://{}", self.scheme, self.authority),
                actual: format!(
                    "{}://{}",
                    actual_scheme.to_ascii_lowercase(),
                    actual_authority.to_ascii_lowercase()
                ),
            });
        }

        // 3. Path-prefix check: catches path escape when the template includes
        //    a static path (e.g. `https://api.internal/ingest/{{ tenant }}`).
        let path = uri.path();
        if !path.starts_with(self.path_prefix.as_ref()) {
            return Err(ConfineError::OutsideBase {
                rendered: rendered.to_string(),
                base: format!("{}://{}{}", self.scheme, self.authority, self.path_prefix),
            });
        }

        // 4 & 5. Single zero-alloc pass checking dot-dot segments (`..`, `.%2e`,
        //    `%2e.`, `%2e%2e`), encoded path separators (`%2f`, `%5c`), double
        //    encoding (`%25`), and raw backslashes (`\`).
        if has_forbidden_uri_path_content(path.as_bytes()) {
            return Err(ConfineError::DotDotSegment {
                rendered: rendered.to_string(),
            });
        }

        // 6. Reject any rendered query. URI templates containing `?` are
        //    rejected at build time, so a query at render time means a field
        //    value smuggled `?...` into the path — e.g. tenant value
        //    `ok?tenant=evil` renders `.../ingest/ok?tenant=evil`: same
        //    authority and path prefix but an attacker-controlled query.
        if uri.query().is_some() {
            return Err(ConfineError::OutsideBase {
                rendered: rendered.to_string(),
                base: format!("{}://{}{}", self.scheme, self.authority, self.path_prefix),
            });
        }

        Ok(())
    }

    /// Zero-allocation confinement for URIs rendered directly by the template
    /// this checker was built from.
    ///
    /// At build time, `from_prefix` verified that the static prefix is an ASCII
    /// `http(s)://authority/path_prefix` with authority closed by `/` at
    /// `path_start` and no `?`, `#`, `\`, `%2f`, `%5c`, or `%25`. Validating
    /// every byte from `check_start` (or `path_start` if the static prefix
    /// itself contains a dot-dot segment) against `CONFINED_URI_PATH_VALID`,
    /// forbidden percent escapes, and dot-dot segments is equivalent to
    /// `confine` without re-parsing `http::Uri`.
    fn confine_rendered(&self, rendered: &str) -> Result<(), ConfineError> {
        let bytes = rendered.as_bytes();
        let scan_from = if self.prefix_has_dotdot {
            self.path_start
        } else {
            self.check_start
        };
        let tail = bytes.get(scan_from..).unwrap_or(bytes);
        let mut seg_start = 0usize;
        let mut i = 0usize;
        while i < tail.len() {
            let b = tail[i];
            if CONFINED_URI_PATH_VALID[b as usize] == 0 {
                return Err(match b {
                    0 => ConfineError::NulByte,
                    b'#' | b'?' => ConfineError::OutsideBase {
                        rendered: rendered.to_string(),
                        base: format!("{}://{}{}", self.scheme, self.authority, self.path_prefix),
                    },
                    b'\\' => ConfineError::DotDotSegment {
                        rendered: rendered.to_string(),
                    },
                    _ => ConfineError::UriParseFailed {
                        rendered: rendered.to_string(),
                    },
                });
            }
            if b == b'%' && is_forbidden_percent_escape(tail, i) {
                return Err(ConfineError::DotDotSegment {
                    rendered: rendered.to_string(),
                });
            }
            if b == b'/' {
                if is_dotdot_uri_segment(&tail[seg_start..i]) {
                    return Err(ConfineError::DotDotSegment {
                        rendered: rendered.to_string(),
                    });
                }
                seg_start = i + 1;
            }
            i += 1;
        }
        if is_dotdot_uri_segment(&tail[seg_start..]) {
            return Err(ConfineError::DotDotSegment {
                rendered: rendered.to_string(),
            });
        }
        Ok(())
    }
}

impl ConfinementConfig {
    /// Returns a `ConfinementConfig` that opts out of confinement.
    ///
    /// Use only in tests where templates intentionally have no literal prefix.
    #[must_use]
    pub const fn unconfined() -> Self {
        Self {
            dangerously_allow_unconfined_template_resolution: true,
        }
    }

    /// Logs a per-template SECURITY warning on the opt-out path.
    ///
    /// The `vector_security_confinement_disabled` gauge is owned by the topology
    /// (see `RunningTopology::refresh_confinement_gauges`), which holds a handle
    /// for the sink's lifetime so the metric matches the active topology and
    /// never expires while the sink runs.
    pub fn warn_unconfined_template(
        component_kind: &'static str,
        component_type: &'static str,
        field: &'static str,
    ) {
        warn!(
            message = "SECURITY: component has `dangerously_allow_unconfined_template_resolution` \
                       enabled — template is NOT confined. A log producer that controls any \
                       field used in the template can write to arbitrary keys.",
            component_kind, component_type, field,
        );
    }
}
use super::{
    ConfinementConfig, Hash, MAX_RENDERED_PATH_LEN, Snafu, Template, UnconfinedTemplate, Uri,
    confined_preview, warn,
};
