//! User-facing diagnostic redaction policy: renders remote URLs for
//! humans (errors, `gat remote` output, config display, ...)
//! without ever leaking userinfo or query-string secrets. This policy is
//! fail-closed: input that can't be proven safe (either by successfully
//! parsing as a URL, or by being clearly free of URL-shaped/secret-bearing
//! structure) is never echoed back verbatim.
//!
//! Deliberately a crate-root module, not nested under [`crate::output`]:
//! Git-location and remote diagnostics need a shared presentation policy
//! without moving credential-bearing display logic into lower crates.
//! `redaction` has no dependency on `output`, `error`, or any rendering
//! type. Everyone but the usage-error renderer reaches it through
//! [`UserLine::git_location`] and [`UserLine::remote_template`], which pick
//! the right policy.
//!
//! [`UserLine::git_location`]: crate::presentation::UserLine::git_location
//! [`UserLine::remote_template`]: crate::presentation::UserLine::remote_template

use crate::presentation::sanitize_line;

/// Placeholder shown for input that failed structured URL parsing and
/// can't otherwise be proven safe to echo. Deliberately generic (no part
/// of the original input) so it can never repeat a credential or
/// query-string secret that happened to be embedded in malformed input.
const UNPARSEABLE_URL_PLACEHOLDER: &str = "<unparseable-url-redacted>";

/// Whether `raw` is clearly free of URL-shaped, credential-bearing
/// structure, so it's safe to display verbatim even though it didn't
/// parse as a URL (e.g. a bare local path, or an unexpanded `${VAR}` template
/// that references an environment variable rather than containing a secret).
///
/// This is intentionally conservative: it only allows raw passthrough when
/// none of the punctuation that typically carries a secret (userinfo's
/// `@`, a query string's `?`/`=`, a fragment's `#`, percent-encoding's `%`,
/// or a `://` scheme separator) or control characters are present. Anything else
/// falls back to [`UNPARSEABLE_URL_PLACEHOLDER`] rather than risking a
/// leak merely because `url::Url::parse` happened to reject it.
fn looks_safe_to_display_raw(raw: &str) -> bool {
    !raw.contains('#')
        && !raw.contains('@')
        && !raw.contains('?')
        && !raw.contains('=')
        && !raw.contains('%')
        && !raw.contains("://")
        && !raw.chars().any(char::is_control)
}

/// A placeholder marker built entirely from RFC 3986 "unreserved"
/// characters (letters, digits, `-`, `.`, `_`, `~`), which `url::Url`
/// never percent-encodes. Shields `${VAR}` template references from
/// [`display_url`]'s URL parsing/serialization, which otherwise mangles
/// the literal `{`/`}` characters (notably percent-encoding them inside a
/// path segment, e.g. `${PREFIX}` becoming `$%7BPREFIX%7D`) so the
/// configured template would not display as configured.
const TEMPLATE_SHIELD_MARKER: &str = "gat-template-shield-";

fn with_templates_shielded(raw: &str, render: impl FnOnce(&str, &[String]) -> String) -> String {
    use gat_core::endpoint::{TemplateToken, tokenize_template};
    if !raw.contains('$') {
        return render(raw, &[]);
    }
    let Ok(tokens) = tokenize_template(raw) else {
        return UNPARSEABLE_URL_PLACEHOLDER.to_string();
    };
    // A fresh marker prevents literal or percent-encoded input from impersonating a reference.
    let mut marker = TEMPLATE_SHIELD_MARKER.to_string();
    if raw.contains('%') {
        marker.push_str(&"x".repeat(raw.len()));
    } else {
        let lower = raw.to_ascii_lowercase();
        while lower.contains(&marker) {
            marker.push('x');
        }
    }
    let mut shielded = String::new();
    let mut originals = Vec::new();
    let mut placeholders = Vec::new();
    for token in tokens {
        match token {
            TemplateToken::Literal(text) => shielded.push_str(text),
            TemplateToken::EscapedDollar => shielded.push_str("$$"),
            TemplateToken::Reference(name) => {
                let placeholder = format!("{marker}{}z", placeholders.len());
                shielded.push_str(&placeholder);
                placeholders.push(placeholder);
                originals.push(format!("${{{name}}}"));
            }
        }
    }
    let mut shown = render(&shielded, &placeholders);
    for (placeholder, original) in placeholders.iter().zip(originals).rev() {
        shown = shown.replace(placeholder, &original);
    }
    shown
}

/// Query keys whose values are never secret and are needed to debug a
/// remote (e.g. which S3 region was addressed). Every other query value is
/// redacted, whatever its key.
const VISIBLE_QUERY_KEYS: &[&str] = &["region"];

/// Whether `key=value` may be shown verbatim: the key is allowlisted and the
/// value is a short identifier-shaped token, so nothing URL- or
/// secret-shaped can ride along under an allowlisted key.
fn is_visible_query_value(key: &str, value: &str) -> bool {
    VISIBLE_QUERY_KEYS.contains(&key)
        && (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Renders an original remote template without resolving variables or opening a backend.
/// Whole query references and allowlisted non-secret values remain visible; Azure
/// endpoints are sanitized as nested URLs.
pub(crate) fn render_remote_template(template: &gat_core::endpoint::RemoteUrlTemplate) -> String {
    use gat_core::endpoint::{RemoteScheme, TemplateScheme};
    let azblob = template.scheme() == TemplateScheme::Supported(RemoteScheme::Azblob);
    with_templates_shielded(template.as_template_str(), |raw, references| {
        redact(raw, references, azblob)
    })
}

/// Redacts `raw`, keeping only query values that are one of `references` or known to be safe.
/// Text that does not parse, or that hides part of an authority in its path, fails closed.
fn redact(raw: &str, references: &[String], azblob: bool) -> String {
    if !is_windows_drive_path(raw) {
        if let Some(shown) = redacted_scp_like(raw, references) {
            return shown;
        }
        // `Url::parse` drops or encodes control characters instead of rejecting them.
        if !raw.chars().any(char::is_control)
            && let Ok(parsed) = url::Url::parse(raw)
            && let Some(shown) = redacted_parsed(parsed, references, azblob)
        {
            return shown;
        }
    }
    if looks_safe_to_display_raw(raw) {
        raw.to_string()
    } else {
        UNPARSEABLE_URL_PLACEHOLDER.to_string()
    }
}

/// Renders a parsed URL without its userinfo, unsafe query values or fragment.
///
/// Returns `None` for an `@` in the path. An extra slash before the authority
/// or an unescaped `/` in a secret moves credentials there, and they cannot be
/// told apart from a harmless path. `file` URLs carry no credentials.
fn redacted_parsed(mut parsed: url::Url, references: &[String], azblob: bool) -> Option<String> {
    if parsed.scheme() != "file" && parsed.path().contains('@') {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let query = parsed
        .query()
        .and_then(|query| redacted_query(query, azblob, references));
    parsed.set_query(query.as_deref());
    // A fragment can carry a secret as easily as a query value, for example an
    // OAuth `#access_token=...`.
    if parsed.fragment().is_some() {
        parsed.set_fragment(Some("REDACTED"));
    }
    Some(parsed.into())
}

/// Renders a raw query, keeping each key but a value only when it is a whole
/// template reference, a known non-secret option or, for `azblob`, a sanitized
/// nested endpoint. A pair without `=` may itself be a secret, such as a bare
/// token or the rest of a value containing `&`, so only a reference survives.
/// Returns `None` when the query has no non-empty pairs.
fn redacted_query(query: &str, azblob: bool, references: &[String]) -> Option<String> {
    let pairs: Vec<_> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let is_reference = |text: &str| references.iter().any(|reference| reference == text);
            let Some((key, value)) = pair.split_once('=') else {
                return if is_reference(pair) { pair } else { "REDACTED" }.to_string();
            };
            let safe = if is_reference(value) || is_visible_query_value(key, value) {
                value.to_string()
            } else if azblob && key == "endpoint" {
                let decoded = url::form_urlencoded::parse(format!("v={value}").as_bytes())
                    .next()
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                let endpoint = url::Url::parse(&decoded).ok().filter(|endpoint| {
                    endpoint.has_host()
                        && !decoded.chars().any(char::is_control)
                        && !decoded.contains('\\')
                });
                match endpoint.and_then(|endpoint| {
                    Some((redacted_parsed(endpoint.clone(), &[], false)?, endpoint))
                }) {
                    Some((mut shown, endpoint)) => {
                        // Preserve an explicit default port, which Url serialization removes.
                        if endpoint.port().is_none()
                            && let Some((_, authority)) = decoded.split_once("://")
                            && let Some((_, port)) = authority
                                .split(['/', '?', '#'])
                                .next()
                                .unwrap_or_default()
                                .rsplit_once(':')
                            && port.parse::<u16>().is_ok()
                            && let Ok(sanitized) = url::Url::parse(&shown)
                        {
                            let end = sanitized[..url::Position::AfterHost].len();
                            shown.insert_str(end, &format!(":{port}"));
                        }
                        // URL serialization adds a slash to an empty HTTP path.
                        // Keep a configured authority-only endpoint exactly as written.
                        if endpoint.path() == "/"
                            && !decoded
                                .split_once("://")
                                .is_some_and(|(_, rest)| rest.contains('/'))
                            && shown.ends_with('/')
                        {
                            shown.pop();
                        }
                        shown
                    }
                    None => "REDACTED".to_string(),
                }
            } else {
                "REDACTED".to_string()
            };
            // Keep nested URL punctuation readable, but protect outer query boundaries.
            format!("{key}={}", safe.replace('&', "%26").replace('#', "%23"))
        })
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("&"))
}

/// Render a remote URL for humans (errors, `gat remote` output,
/// config display, ...): keeps the scheme/host/path so the backend and
/// target are still recognizable, but never leaks userinfo or query-string
/// values. Callers that need the *real* URL must keep using the original
/// string -- this helper is for diagnostics only.
///
/// Userinfo is always dropped, and every query value is redacted unless its
/// key is on the small [`VISIBLE_QUERY_KEYS`] allowlist of known non-secret
/// options: a denylist of "known-sensitive" key names inevitably misses
/// provider-specific or unrecognized keys, so gat doesn't rely on one to
/// decide whether a value is safe to expose. The query *keys* are preserved,
/// so the shape of the configuration (which options were set) stays visible. Git's scp-like
/// `user@host:path` shorthand is recognized separately from parseable URLs
/// and likewise has its userinfo stripped.
///
/// Template spelling in host/path is preserved, but query values stay
/// conservative even when they resemble references. Original typed templates
/// should use [`render_remote_template`] instead.
pub(crate) fn display_url(raw: &str) -> String {
    with_templates_shielded(raw, |raw, _| redact(raw, &[], false))
}

/// Whether `raw` is a Windows drive path (`C:\repo`, `C:/repo`): a local
/// path, never a one-letter scp-like host or URL scheme, on every platform.
const fn is_windows_drive_path(raw: &str) -> bool {
    matches!(raw.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Renders a scp-like Git location (`[user@]host:path`) for diagnostics.
/// Userinfo is always dropped (it may be a credential in the "user"
/// position); the host and the relative or absolute path are kept so the
/// location stays identifiable. An IPv6 host is shown bracketed
/// (`[::1]:repo`).
///
/// Scp-like shorthand is not URI syntax: `gix` neither percent-decodes nor
/// sanitizes it, so a raw control byte typed into the host or path reaches
/// `location` untouched. Every rendered part therefore goes through
/// [`crate::presentation::sanitize_line`]; percent sequences stay literal,
/// matching the URL policy of showing paths as encoded.
///
/// `gix` keeps a `?query` and `#fragment` in `location.path`. They get a
/// URL's treatment: the query goes through [`redacted_query`] and a fragment
/// becomes `#REDACTED`. An `@` left in the path fails
/// closed: it is indistinguishable from a misparsed
/// `user:password@host:path` (which `gix` reads as host `user`).
fn redacted_scp_like(raw: &str, references: &[String]) -> Option<String> {
    let location = gix_url::parse(raw).ok()?;
    if location.scheme != gix_url::Scheme::Ssh || !location.serialize_alternative_form {
        return None;
    }

    let full_path = String::from_utf8_lossy(location.path.as_ref());
    let (path, suffix) = full_path
        .find(['?', '#'])
        .map_or((&*full_path, ""), |at| full_path.split_at(at));
    if path.contains('@') {
        return Some(UNPARSEABLE_URL_PLACEHOLDER.to_string());
    }
    let (query, fragment) = match suffix.strip_prefix('?') {
        Some(rest) => rest
            .split_once('#')
            .map_or((Some(rest), None), |(query, fragment)| {
                (Some(query), Some(fragment))
            }),
        None => (None, suffix.strip_prefix('#')),
    };

    // `gix-url` keeps the brackets of an IPv6 host, so its colons cannot read
    // as the host/path separator.
    let host = sanitize_line(location.host().unwrap_or_default());
    let mut shown = format!("{host}:{}", sanitize_line(path));
    if let Some(query) = query.and_then(|query| redacted_query(query, false, references)) {
        shown.push('?');
        shown.push_str(&sanitize_line(&query));
    }
    if fragment.is_some() {
        shown.push_str("#REDACTED");
    }
    Some(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_templates_preserve_only_safe_query_values() {
        // hygiene-ok: synthetic URLs used exclusively for pure redaction tests; never dialed.
        let cases = [
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://${CONTAINER}/gat?endpoint=https://${STORAGE_ACCOUNT}.blob.core.windows.net",
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://${CONTAINER}/gat?endpoint=https://${STORAGE_ACCOUNT}.blob.core.windows.net",
            ),
            (
                "s3://bucket/path?sas_token=${SAS_TOKEN}&other=${OTHER}",
                "s3://bucket/path?sas_token=${SAS_TOKEN}&other=${OTHER}",
            ),
            (
                "s3://user:secret@bucket/path?&&flag&x%20y=literal&x%20y=${VALUE}&&#secret",
                "s3://bucket/path?REDACTED&x%20y=REDACTED&x%20y=${VALUE}#REDACTED",
            ),
            ("s3://bucket/path?&&#secret", "s3://bucket/path#REDACTED"),
            ("s3://bucket/path?${QUERY}", "s3://bucket/path?${QUERY}"),
            (
                "s3://bucket/path?secret_access_key=ab&SENTINEL",
                "s3://bucket/path?secret_access_key=REDACTED&REDACTED",
            ),
            (
                "s3:///KEY:SENTINEL@bucket/${PREFIX}",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            ("s3://KEYID/SENTINEL@bucket", UNPARSEABLE_URL_PLACEHOLDER),
            (
                // hygiene-ok: synthetic URL for pure redaction; never dialed.
                "https://user:12/SENTINEL@host/",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://user:12/SENTINEL@host",
                "azblob://bucket/path?endpoint=REDACTED",
            ),
            (
                "s3://bucket/p?access_key_id=SENTINEL-A&region=eu-west-1&secret_access_key=SENTINEL-B",
                "s3://bucket/p?access_key_id=REDACTED&region=eu-west-1&secret_access_key=REDACTED",
            ),
            (
                "s3://bucket/p?region=${REGION}&region=eu-west-1%26x%3DSENTINEL&region=a.b&Region=x",
                "s3://bucket/p?region=${REGION}&region=REDACTED&region=REDACTED&Region=REDACTED",
            ),
            (
                "s3://bucket/p?region=eu-west-1#SENTINEL",
                "s3://bucket/p?region=eu-west-1#REDACTED",
            ),
            (
                "git@host:repo?region=eu-west-1&token=SENTINEL",
                "host:repo?region=eu-west-1&token=REDACTED",
            ),
            (
                "s3://bucket/path?token=${TOKEN}-literal-secret&x=$${TOKEN}&y=%24%7BTOKEN%7D&z=${A}${B}",
                "s3://bucket/path?token=REDACTED&x=REDACTED&y=REDACTED&z=REDACTED",
            ),
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://example.com:8443/base",
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://example.com:8443/base",
            ),
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://user:secret@example.com/base%3Ftoken=secret%23secret",
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://example.com/base?token=REDACTED%23REDACTED",
            ),
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://host:bad/secret",
                "azblob://bucket/path?endpoint=REDACTED",
            ),
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://host/%0Asecret",
                "azblob://bucket/path?endpoint=REDACTED",
            ),
            (
                "azblob://bucket/path?endpoint=literal-secret",
                "azblob://bucket/path?endpoint=REDACTED",
            ),
            (
                "s3://host:bad/path?token=secret",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            (
                "s3://bucket/path?token=${INVALID-secret}",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            (
                "s3://bucket/path?token=${UNCLOSED",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            (
                "s3://bucket/path\n?token=secret",
                UNPARSEABLE_URL_PLACEHOLDER,
            ),
            ("${REMOTE}", "${REMOTE}"),
            // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
            (
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://example.com:443/base",
                // hygiene-ok: synthetic nested URL for pure redaction; never dialed.
                "azblob://bucket/path?endpoint=https://example.com:443/base",
            ),
            (
                "azblob://bucket/path?endpoint=${SCHEME}://${HOST}/${PATH}",
                "azblob://bucket/path?endpoint=${SCHEME}://${HOST}/${PATH}",
            ),
            // Only a template whose configured scheme is exactly `azblob`
            // shows a nested endpoint; gat rejects every other spelling.
            (
                "AZBLOB://bucket/path?endpoint=https://SENTINEL.example.com",
                "azblob://bucket/path?endpoint=REDACTED",
            ),
            (
                "${SCHEME}://bucket/path?endpoint=https://SENTINEL.example.com",
                "${SCHEME}://bucket/path?endpoint=REDACTED",
            ),
            // gix-url keeps an scp-like query/fragment inside `path`.
            ("git@host:repo.git", "host:repo.git"),
            ("git@host:repo?token=SECRET", "host:repo?token=REDACTED"),
            (
                "git@host:repo.git?token=SECRET&ok=1",
                "host:repo.git?token=REDACTED&ok=REDACTED",
            ),
            ("host:repo#SECRET", "host:repo#REDACTED"),
            (
                "git@host:repo?token=SECRET&ref=${REF}#SECRET?x=SECRET",
                "host:repo?token=REDACTED&ref=${REF}#REDACTED",
            ),
            ("git@host:repo?&&#SECRET", "host:repo#REDACTED"),
            ("user:SECRET@host:repo", UNPARSEABLE_URL_PLACEHOLDER),
            (r"host:dir\sub", r"host:dir\sub"),
            ("[::1]:repo?ref=${REF}", "[::1]:repo?ref=${REF}"),
            (r"C:\repo\${NAME}", r"C:\repo\${NAME}"),
            ("C:/repo?x=${X}", UNPARSEABLE_URL_PLACEHOLDER),
        ];
        for (input, expected) in cases {
            assert_eq!(render_remote_template(&input.into()), expected);
        }
    }

    /// Scp-like locations show printable characters as written and escape
    /// only control characters; a Windows drive path is a local path, shown
    /// verbatim with its case and separators unless it carries
    /// secret-shaped punctuation, like any other local path.
    #[test]
    fn scp_like_locations_and_drive_paths_render_exactly() {
        let cases = [
            (r"host:dir\sub", r"host:dir\sub"),
            (
                r#"git@host:it's/"quoted"\repo"#,
                r#"host:it's/"quoted"\repo"#,
            ),
            ("host:a\nb\u{1b}c", r"host:a\nb\u{1b}c"),
            ("host:a\u{202e}b\u{2028}c", r"host:a\u{202e}b\u{2028}c"),
            ("[::1]:repo", "[::1]:repo"),
            // `gix` rejects userinfo before a bracketed host: fails closed.
            ("git@[::1]:repo", UNPARSEABLE_URL_PLACEHOLDER),
            ("[::1]:repo?token=SECRET", "[::1]:repo?token=REDACTED"),
            ("[fe80::1]:/abs/repo#SECRET", "[fe80::1]:/abs/repo#REDACTED"),
            (r"C:\repo", r"C:\repo"),
            ("C:/repo", "C:/repo"),
            (r"d:\Repo\Sub", r"d:\Repo\Sub"),
            (r"C:\repo?x=1", UNPARSEABLE_URL_PLACEHOLDER),
            ("C:/repo?x=1", UNPARSEABLE_URL_PLACEHOLDER),
            (r"C:\repo#frag", UNPARSEABLE_URL_PLACEHOLDER),
            ("C:/repo#frag", UNPARSEABLE_URL_PLACEHOLDER),
        ];
        for (input, expected) in cases {
            assert_eq!(display_url(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn display_url_redacts_scp_like_userinfo() {
        let shown = display_url("git@github.com:acme/models.git");
        assert_eq!(shown, "github.com:acme/models.git");
    }

    /// Table-driven regression suite for `display_url`: each case names a
    /// class of input the redaction logic must handle, a set of secret
    /// substrings that must never survive into the displayed form, and a
    /// set of substrings (scheme/host/path/keys) that must be preserved so
    /// the output stays useful for diagnostics. Kept as one table (rather
    /// than one-off tests) so any redaction regression shows up as a
    /// single failing row naming exactly which class of input broke.
    #[test]
    fn display_url_redaction_table() {
        struct Case<'a> {
            name: &'static str,
            input: &'a str,
            must_not_contain: &'static [&'static str],
            must_contain: &'static [&'static str],
        }

        let userinfo_url = format!(
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            "https://{}:{}@bucket.example.com/prefix",
            "ACCESSKEY", "secretvalue"
        );
        let percent_encoded_userinfo_url = format!(
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            "https://{}:{}@bucket.example.com/prefix",
            "someuser", "p%40ssw0rd"
        );
        // An invalid bracketed (IPv6-shaped) host with userinfo fails to
        // parse, keeping the `user:pass@` shape unresolved.
        let malformed_userinfo_url = format!(
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            "https://{}:{}@{}invalid/path?token=abc",
            "user", "supersecretpassword", "["
        );
        // A NUL control character makes the authority unparseable while a
        // credential-bearing query string sits right next to it.
        let malformed_control_char_url = format!(
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            "https://host{}{}/path?token=abc",
            '\u{0}', "supersecretpassword"
        );
        // A non-numeric port is rejected by `url::Url::parse`.
        let malformed_port_url =
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            format!("https://host:notaport/path?token={}", "supersecretpassword");
        // An invalid bracketed (IPv6-shaped) host fails to parse, with a
        // custom (non-denylisted) query key carrying the secret.
        let malformed_bracket_url = format!(
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            "https://{}invalid/path?api_key={}",
            "[", "abc123supersecret"
        );
        let malformed_percent_encoded_url =
            // hygiene-ok: synthetic malformed/test URL string used only to exercise redaction logic; never dialed.
            format!("https://{}invalid/path?token={}", "[", "hunter%2Btwo");
        // A space inside the scheme breaks parsing entirely.
        let malformed_s3_style_url =
            format!("s3 ://bucket/prefix?access_key_id={}", "AKIA123supersecret");
        let malformed_azblob_style_url = format!(
            "azblob://{}invalid/container?sas_token={}",
            "[", "supersecretsas"
        );
        let malformed_gcs_style_url =
            format!("gcs://bucket:notaport/prefix?token={}", "supersecretgcs");

        let cases = [
            Case {
                name: "an extra slash turns the authority into a path",
                input: "s3:///KEY:SENTINEL@bucket/p",
                must_not_contain: &["KEY", "SENTINEL"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "an unescaped slash in a secret ends the authority",
                input: "s3://KEYID/SENTINEL@bucket",
                must_not_contain: &["KEYID", "SENTINEL"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "a password starting like a port ends the authority",
                // hygiene-ok: synthetic URL for pure redaction; never dialed.
                input: "https://user:12/SENTINEL@host/",
                must_not_contain: &["user", "SENTINEL"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "an at sign in a local path is harmless",
                input: "file:///srv/models@v2",
                must_not_contain: &[],
                must_contain: &["file:///srv/models@v2"],
            },
            Case {
                name: "a bare query token is not a key",
                // hygiene-ok: synthetic URL for pure redaction; never dialed.
                input: "https://host/repo?ghp_SENTINEL",
                must_not_contain: &["ghp_SENTINEL"],
                must_contain: &["/repo?REDACTED"],
            },
            Case {
                name: "an unescaped ampersand splits a secret value",
                input: "s3://bucket/p?secret_access_key=ab&SENTINEL",
                must_not_contain: &["SENTINEL"],
                must_contain: &["secret_access_key=REDACTED&REDACTED"],
            },
            Case {
                name: "userinfo",
                input: userinfo_url.as_str(),
                must_not_contain: &["ACCESSKEY", "secretvalue"],
                must_contain: &["bucket.example.com", "/prefix"],
            },
            Case {
                name: "multiple query parameters keep only the allowlisted region",
                input: "s3://bucket/prefix?region=us-east-1&access_key_id=AKIA123&custom_param=maybe-a-secret",
                must_not_contain: &["AKIA123", "maybe-a-secret"],
                must_contain: &[
                    "region=us-east-1",
                    "access_key_id=REDACTED",
                    "custom_param=REDACTED",
                ],
            },
            Case {
                name: "secrets on either side of region stay redacted",
                input: "s3://bucket/p?secret_access_key=SENTINEL-A&region=eu-west-1&session_token=SENTINEL-B",
                must_not_contain: &["SENTINEL"],
                must_contain: &[
                    "secret_access_key=REDACTED&region=eu-west-1&session_token=REDACTED",
                ],
            },
            Case {
                name: "a region value that is not region-shaped is redacted",
                input: "s3://bucket/p?region=eu-west-1%26token%3DSENTINEL&region=a%2Fb&region=",
                must_not_contain: &["SENTINEL", "a/b", "a%2Fb"],
                must_contain: &["region=REDACTED&region=REDACTED&region=REDACTED"],
            },
            Case {
                name: "allowlisting is by exact key only",
                input: "s3://bucket/p?Region=SENTINEL&region_secret=SENTINEL&xregion=SENTINEL",
                must_not_contain: &["SENTINEL"],
                must_contain: &["Region=REDACTED&region_secret=REDACTED&xregion=REDACTED"],
            },
            Case {
                name: "percent-encoded secret in query value",
                input: "s3://bucket/prefix?token=hunter%2Btwo%20words",
                must_not_contain: &["hunter", "hunter%2Btwo%20words", "hunter+two words"],
                must_contain: &["token=REDACTED"],
            },
            Case {
                name: "percent-encoded secret in userinfo",
                input: percent_encoded_userinfo_url.as_str(),
                must_not_contain: &["p%40ssw0rd", "someuser"],
                must_contain: &["bucket.example.com", "/prefix"],
            },
            Case {
                name: "non-secret url with no query or userinfo",
                input: "file:///absolute/path/to/repo",
                must_not_contain: &["REDACTED"],
                must_contain: &["file:///absolute/path/to/repo"],
            },
            Case {
                name: "scp-like git url",
                input: "git@github.com:acme/models.git",
                must_not_contain: &["git@"],
                must_contain: &["github.com:acme/models.git"],
            },
            Case {
                name: "scp-like git url without a user",
                input: "github.com:acme/models.git",
                must_not_contain: &[],
                must_contain: &["github.com:acme/models.git"],
            },
            Case {
                name: "scp-like git url with an absolute path is preserved as absolute",
                input: "git@github.com:/acme/models.git",
                must_not_contain: &["git@"],
                must_contain: &["github.com:/acme/models.git"],
            },
            Case {
                name: "scp-like git url query value is redacted",
                input: "git@host:repo?token=SECRET",
                must_not_contain: &["SECRET", "git@"],
                must_contain: &["host:repo?token=REDACTED"],
            },
            Case {
                name: "scp-like git url with several query values redacts each",
                input: "git@host:repo.git?token=SECRET&ok=1",
                must_not_contain: &["SECRET", "ok=1"],
                must_contain: &["host:repo.git?token=REDACTED&ok=REDACTED"],
            },
            Case {
                name: "scp-like git url fragment is redacted",
                input: "host:repo#SECRET",
                must_not_contain: &["SECRET"],
                must_contain: &["host:repo#REDACTED"],
            },
            Case {
                name: "scp-like git url query and fragment are redacted independently",
                input: "git@host:repo.git?token=SECRET#SECRET?x=SECRET",
                must_not_contain: &["SECRET", "x="],
                must_contain: &["host:repo.git?token=REDACTED#REDACTED"],
            },
            Case {
                name: "scp-like git url with only empty query pairs drops the query",
                input: "host:repo?&&",
                must_not_contain: &["?"],
                must_contain: &["host:repo"],
            },
            Case {
                name: "userinfo misparsed as an scp-like host fails closed",
                input: "user:SECRET@host:repo",
                must_not_contain: &["SECRET", "user"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed url with secret=hunter2 fails closed",
                input: "not a url with a secret=hunter2",
                must_not_contain: &["hunter2", "secret=hunter2"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "azblob with sas token query",
                input: "azblob://container/prefix?sas_token=sv%3D2021-01-01%26sig%3Dsupersecret",
                must_not_contain: &["supersecret", "sv%3D2021-01-01"],
                must_contain: &["sas_token=REDACTED"],
            },
            Case {
                name: "fragment carrying an implicit-grant-style access token is redacted",
                // hygiene-ok: synthetic test URL exercising fragment-token redaction; never dialed.
                input: "https://example.com/callback#access_token=supersecrettoken&type=bearer",
                must_not_contain: &["supersecrettoken"],
                must_contain: &["example.com/callback", "#REDACTED"],
            },
            Case {
                name: "fragment alongside a query value is redacted independently of the query",
                // hygiene-ok: synthetic test URL exercising fragment+query redaction; never dialed.
                input: "https://example.com/path?token=us-east-1#supersecretfragment",
                must_not_contain: &["supersecretfragment", "us-east-1"],
                must_contain: &["token=REDACTED", "#REDACTED"],
            },
            Case {
                name: "malformed url with userinfo-like content and invalid host",
                input: malformed_userinfo_url.as_str(),
                must_not_contain: &["supersecretpassword", "token=abc"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed url with control char breaks parsing but keeps secret shape",
                input: malformed_control_char_url.as_str(),
                must_not_contain: &["supersecretpassword", "token=abc"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed url with invalid port and query secret",
                input: malformed_port_url.as_str(),
                must_not_contain: &["supersecretpassword"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed url with invalid bracketed host and custom query key",
                input: malformed_bracket_url.as_str(),
                must_not_contain: &["abc123supersecret"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed url with percent-encoded secret material",
                input: malformed_percent_encoded_url.as_str(),
                must_not_contain: &["hunter%2Btwo", "hunter+two"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed s3-style url with leading space breaks scheme",
                input: malformed_s3_style_url.as_str(),
                must_not_contain: &["AKIA123supersecret"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed azblob-style url with invalid host and sas token",
                input: malformed_azblob_style_url.as_str(),
                must_not_contain: &["supersecretsas"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "malformed gcs-style url with invalid port and token",
                input: malformed_gcs_style_url.as_str(),
                must_not_contain: &["supersecretgcs"],
                must_contain: &[UNPARSEABLE_URL_PLACEHOLDER],
            },
            Case {
                name: "clearly safe bare path stays raw",
                input: "not a url",
                must_not_contain: &[],
                must_contain: &["not a url"],
            },
            Case {
                name: "unexpanded ${VAR} template stays raw (no secret value present)",
                input: "${GAT_SOME_REMOTE_SECRET_VAR}",
                must_not_contain: &[],
                must_contain: &["${GAT_SOME_REMOTE_SECRET_VAR}"],
            },
            Case {
                name: "${VAR} template in host is shown as configured, not encoded",
                input: "s3://${BUCKET}/prefix",
                must_not_contain: &[],
                must_contain: &["${BUCKET}", "/prefix"],
            },
            Case {
                name: "${VAR} template in path is shown as configured, not percent-encoded",
                input: "s3://bucket/${PREFIX}/foo",
                must_not_contain: &["%7B", "%7D"],
                must_contain: &["${PREFIX}", "s3://bucket/", "/foo"],
            },
            Case {
                name: "${VAR} template in query value is still redacted like any other value",
                input: "s3://bucket/foo?token=${TOKEN}",
                must_not_contain: &["${TOKEN}"],
                must_contain: &["token=REDACTED"],
            },
        ];

        for case in cases {
            let shown = display_url(case.input);
            for secret in case.must_not_contain {
                assert!(
                    !shown.contains(secret),
                    "case `{}`: expected redacted output to not contain `{secret}`, got `{shown}`",
                    case.name
                );
            }
            for keep in case.must_contain {
                assert!(
                    shown.contains(keep),
                    "case `{}`: expected redacted output to contain `{keep}`, got `{shown}`",
                    case.name
                );
            }
        }
    }

    /// Byte/char-level regression for scp-like diagnostic rendering:
    /// scp-like shorthand isn't URI syntax, so `gix` never
    /// percent-decodes it -- a literal *raw* control byte typed directly
    /// into the input (not a `%`-encoded sequence) is what can reach
    /// `location.path`/`location.host` unsanitized. This asserts on the
    /// actual characters present in the rendered output -- not just a
    /// visual read of the string -- so a regression that reintroduces a
    /// raw control byte (e.g. by formatting `location.path` directly
    /// again) fails here even if it "looks fine" printed to a terminal.
    #[test]
    fn display_url_scp_like_never_emits_raw_control_bytes() {
        let cases: &[(String, char)] = &[
            (
                format!("git@github.com:acme/models{}injected.git", '\n'),
                '\n',
            ),
            (
                format!("git@github.com:acme/models{}injected.git", '\r'),
                '\r',
            ),
            (
                format!("git@github.com:acme/models{}injected.git", '\u{1b}'),
                '\u{1b}',
            ),
            (
                format!("git@github.com:acme/models{}[31minjected.git", '\u{1b}'),
                '\u{1b}',
            ),
        ];
        for (input, forbidden) in cases {
            let shown = display_url(input);
            assert!(
                !shown.chars().any(|c| c == *forbidden),
                "input `{input:?}`: rendered output `{shown:?}` contains a raw {forbidden:?} byte"
            );
            assert!(
                !shown.chars().any(char::is_control),
                "input `{input:?}`: rendered output `{shown:?}` contains a raw control byte"
            );
            assert!(
                shown.contains("github.com:acme/models"),
                "input `{input:?}`: rendered output `{shown:?}` lost the location"
            );
        }

        // An scp-like path that merely *looks* percent-encoded is left
        // as-is: scp shorthand is never percent-decoded by `gix`, so
        // decoding it here would misrepresent what the location actually
        // names.
        let shown = display_url("git@github.com:acme/my%20models.git");
        assert_eq!(shown, "github.com:acme/my%20models.git");
    }
}
