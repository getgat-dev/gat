//! [`RemoteUrlTemplate`] stores a remote endpoint before `${VAR}` expansion.
//!
//! Templates may contain credentials. Raw access is explicit, and `Debug`
//! always renders an opaque marker. Presentation code uses
//! `redaction::render_remote_template` for a sanitized URL.
//!
//! The I/O layer expands templates when validating or opening a remote;
//! this type preserves the configured text without resolving it.
//!
//! [`RemoteScheme`] is the one definition of the remote schemes gat
//! supports.

use std::fmt;

/// A remote storage provider gat supports, named by its URL scheme.
///
/// This is gat's own allowlist: a URL whose scheme is not listed here is
/// rejected before it reaches the storage backend, so enabling another
/// backend feature never implicitly makes its scheme a supported remote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteScheme {
    /// `file://` local or mounted directories.
    File,
    /// `s3://` Amazon S3 and S3-compatible services.
    S3,
    /// `azblob://` Azure Blob Storage.
    Azblob,
    /// `gcs://` Google Cloud Storage.
    Gcs,
    /// `oss://` Alibaba Cloud Object Storage Service.
    Oss,
}

impl RemoteScheme {
    /// Every supported scheme, in documentation order.
    pub const ALL: [Self; 5] = [Self::File, Self::S3, Self::Azblob, Self::Gcs, Self::Oss];

    /// The scheme exactly as written before `:` in a remote URL.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::S3 => "s3",
            Self::Azblob => "azblob",
            Self::Gcs => "gcs",
            Self::Oss => "oss",
        }
    }

    /// The supported scheme an expanded remote URL names before its first
    /// `:`, matched exactly as written. `None` when the URL has no scheme
    /// separator or names any other scheme.
    #[must_use]
    pub fn of_url(url: &str) -> Option<Self> {
        let (name, _) = url.split_once(':')?;
        Self::ALL.into_iter().find(|scheme| scheme.as_str() == name)
    }
}

/// What a [`RemoteUrlTemplate`]'s configured text says about its scheme,
/// without reading the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateScheme {
    /// The literal text names this supported scheme.
    Supported(RemoteScheme),
    /// The literal text names no supported scheme: it is missing,
    /// misspelled, or not one gat supports.
    Unsupported,
    /// A `${VAR}` reference forms part of the scheme, so it is known only
    /// after expansion.
    Deferred,
}

/// A configured object-storage remote's endpoint, exactly as written in
/// `gat.yaml`/passed to `gat remote add`/`gat remote update` -- still
/// containing any unexpanded `${VAR}` references, and potentially
/// embedding credentials. See the module documentation for why this is
/// not a plain `String`.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteUrlTemplate(String);

impl RemoteUrlTemplate {
    /// Stores the configured template without copying or expanding it.
    #[must_use]
    pub const fn from_string(value: String) -> Self {
        Self(value)
    }

    /// Borrows the unexpanded template, which may contain credentials.
    /// Callers must redact it before displaying or logging it.
    #[must_use]
    pub fn as_template_str(&self) -> &str {
        &self.0
    }

    /// The scheme the configured text names, read without expansion: a
    /// `${VAR}` reference before the first `:` (or anywhere, when there is
    /// no `:`) defers it to expansion.
    #[must_use]
    pub fn scheme(&self) -> TemplateScheme {
        let head = self
            .0
            .split_once(':')
            .map_or(self.0.as_str(), |(head, _)| head);
        let deferred = head.contains('$')
            && tokenize_template(head).is_ok_and(|tokens| {
                tokens
                    .iter()
                    .any(|token| matches!(token, TemplateToken::Reference(_)))
            });
        if deferred {
            TemplateScheme::Deferred
        } else {
            RemoteScheme::of_url(&self.0)
                .map_or(TemplateScheme::Unsupported, TemplateScheme::Supported)
        }
    }
}

impl From<String> for RemoteUrlTemplate {
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

impl From<&str> for RemoteUrlTemplate {
    fn from(value: &str) -> Self {
        Self::from_string(value.to_string())
    }
}

/// Keeps credentials out of debug logs, including enclosing structs' output.
impl fmt::Debug for RemoteUrlTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RemoteUrlTemplate")
            .field(&"<redacted>")
            .finish()
    }
}

/// Persists the original template text without expansion or redaction.
impl serde::Serialize for RemoteUrlTemplate {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

/// Deserializes via [`RemoteUrlTemplate::from_string`], retaining the
/// deserialized `String`'s own allocation.
impl<'de> serde::Deserialize<'de> for RemoteUrlTemplate {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::from_string)
    }
}

/// A lexical template token. Debug remains opaque because literals may contain secrets.
#[derive(Clone, PartialEq, Eq)]
pub enum TemplateToken<'a> {
    /// Text used verbatim.
    Literal(&'a str),
    /// `$$`, expanded to one literal dollar.
    EscapedDollar,
    /// A validated environment variable name.
    ///
    /// ```compile_fail
    /// use gat_core::endpoint::TemplateToken;
    /// let reference = TemplateToken::Reference("TOKEN=SECRET");
    /// ```
    Reference(crate::name::EnvironmentName<'a>),
}

/// Template syntax errors carry offsets only, never input text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSyntaxError {
    /// Missing closing brace.
    UnterminatedReference { offset: usize },
    /// Invalid variable name.
    InvalidVariableName { offset: usize },
}

impl fmt::Debug for TemplateToken<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TemplateToken(<redacted>)")
    }
}

/// Tokenizes interpolation syntax without reading the environment or decoding URLs.
///
/// # Errors
///
/// Returns a [`TemplateSyntaxError`] carrying only the offending `$`'s byte
/// offset, never input text, for an unterminated `${` or an invalid variable
/// name.
pub fn tokenize_template(input: &str) -> Result<Vec<TemplateToken<'_>>, TemplateSyntaxError> {
    let mut tokens = Vec::new();
    let mut offset = 0;
    while let Some(dollar) = input[offset..].find('$') {
        tokens.push(TemplateToken::Literal(&input[offset..offset + dollar]));
        offset += dollar;
        let rest = &input[offset..];
        if rest.starts_with("$$") {
            tokens.push(TemplateToken::EscapedDollar);
            offset += 2;
        } else if let Some(body) = rest.strip_prefix("${") {
            let close = body
                .find('}')
                .ok_or(TemplateSyntaxError::UnterminatedReference { offset })?;
            let name = &body[..close];
            let name = crate::name::EnvironmentName::parse(name)
                .ok_or(TemplateSyntaxError::InvalidVariableName { offset })?;
            tokens.push(TemplateToken::Reference(name));
            offset += close + 3;
        } else {
            tokens.push(TemplateToken::Literal("$"));
            offset += 1;
        }
    }
    tokens.push(TemplateToken::Literal(&input[offset..]));
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_template_str_returns_the_exact_stored_text() {
        let template = RemoteUrlTemplate::from_string("s3://bucket/${PREFIX}/objects".to_string());
        assert_eq!(template.as_template_str(), "s3://bucket/${PREFIX}/objects");
    }

    #[test]
    fn debug_redacts_embedded_query_secrets() {
        let template =
            RemoteUrlTemplate::from_string("file:///tmp/source?token=SUPER-SECRET".to_string());
        let rendered = format!("{template:?}");
        assert!(!rendered.contains("SUPER-SECRET"), "rendered = {rendered}");
    }

    #[test]
    fn serde_round_trips_the_exact_template_text() {
        let template = RemoteUrlTemplate::from_string("s3://bucket/${PREFIX}".to_string());
        let json = serde_json::to_string(&template).unwrap();
        assert_eq!(json, "\"s3://bucket/${PREFIX}\"");
        let round_tripped: RemoteUrlTemplate = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped, template);
    }

    #[test]
    fn remote_scheme_round_trips_every_supported_name_exactly() {
        for scheme in RemoteScheme::ALL {
            let url = format!("{}://bucket/root", scheme.as_str());
            assert_eq!(RemoteScheme::of_url(&url), Some(scheme), "{url}");
        }
        for url in [
            "ftp://host/path",
            "S3://bucket",
            "s3s://bucket",
            "just-a-path",
            "",
        ] {
            assert_eq!(RemoteScheme::of_url(url), None, "{url}");
        }
    }

    #[test]
    fn template_scheme_is_read_without_expansion_and_deferred_only_for_references() {
        for (template, expected) in [
            (
                "s3://${BUCKET}/root?region=${REGION}",
                TemplateScheme::Supported(RemoteScheme::S3),
            ),
            (
                "azblob://container?endpoint=${ENDPOINT}",
                TemplateScheme::Supported(RemoteScheme::Azblob),
            ),
            ("${REMOTE}", TemplateScheme::Deferred),
            ("${SCHEME}://bucket", TemplateScheme::Deferred),
            ("s3${SUFFIX}://bucket", TemplateScheme::Deferred),
            ("$${SCHEME}://bucket", TemplateScheme::Unsupported),
            ("${UNTERMINATED://bucket", TemplateScheme::Unsupported),
            ("ftp://host", TemplateScheme::Unsupported),
            ("no-scheme", TemplateScheme::Unsupported),
        ] {
            assert_eq!(
                RemoteUrlTemplate::from(template).scheme(),
                expected,
                "{template}"
            );
        }
    }

    #[test]
    fn tokenize_splits_literals_escapes_and_references() {
        let name = crate::name::EnvironmentName::parse("TOKEN").unwrap();
        let tokens = tokenize_template("a$$b${TOKEN}c$d").unwrap();
        let expected = [
            TemplateToken::Literal("a"),
            TemplateToken::EscapedDollar,
            TemplateToken::Literal("b"),
            TemplateToken::Reference(name),
            TemplateToken::Literal("c"),
            TemplateToken::Literal("$"),
            TemplateToken::Literal("d"),
        ];
        let nonempty: Vec<_> = tokens
            .into_iter()
            .filter(|token| *token != TemplateToken::Literal(""))
            .collect();
        assert_eq!(nonempty, expected);
    }

    #[test]
    fn tokenize_reports_offsets_of_invalid_references() {
        assert_eq!(
            tokenize_template("ab${TOKEN"),
            Err(TemplateSyntaxError::UnterminatedReference { offset: 2 })
        );
        assert_eq!(
            tokenize_template("$$${A-B}"),
            Err(TemplateSyntaxError::InvalidVariableName { offset: 2 })
        );
    }
}
