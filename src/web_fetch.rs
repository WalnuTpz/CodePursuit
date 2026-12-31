use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery, ToolIntent, ToolPrincipalKind,
};
use codepursuit_platform::{AbortableTcpConnector, ProcessCancellation, PublicAddressResolver};
use codepursuit_protocol::{EffectOutcome, InvalidToolResult, MAX_TOOL_RESULT_BYTES};
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::http::{HeaderMap, Uri};
use ureq::unversioned::resolver::{DefaultResolver, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, Transport,
};
use ureq::{Agent, Error as UreqError};

use crate::tools::WEB_FETCH_OPERATION;

const MAX_URL_BYTES: usize = 8 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_HEADER_BYTES: usize = 32 * 1024;
const RAW_BODY_BYTES: usize = 5 * 1024 * 1024;
const HTML_TEXT_WIDTH: usize = 100;
const MAX_HTML_WORK_MARKERS: usize = 8 * 1024;
const HTML_PREFLIGHT_CHUNK_BYTES: usize = 4 * 1024;
const MAX_MIME_HEADER_BYTES: usize = 512;
const MAX_LOCATION_BYTES: usize = 2 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CanonicalUrl {
    pub(crate) full: String,
    pub(crate) origin: String,
}

#[derive(Debug)]
pub(crate) struct FetchCompletion {
    pub(crate) outcome: EffectOutcome,
    pub(crate) content: FetchContent,
}

#[derive(Debug)]
pub(crate) enum FetchContent {
    Message(String),
    Document(FetchedDocument),
}

#[derive(Debug)]
pub(crate) struct FetchedDocument {
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) mime: String,
    pub(crate) retrieved_at_unix_ms: u64,
    pub(crate) is_html: bool,
    pub(crate) text: String,
}

impl FetchedDocument {
    /// `source_header` contains complete metadata lines, ending in a newline when nonempty.
    /// `source_available` records whether the caller retained a readable source.
    pub(crate) fn render_preview(
        &self,
        select: Option<&[String]>,
        source_header: &str,
        source_available: bool,
    ) -> Result<String, InvalidToolResult> {
        let selection = select.map(|queries| select_text(&self.text, queries));
        let body = selection
            .as_ref()
            .map_or(self.text.as_str(), |selection| selection.body.as_str());
        render_message_with_selection(
            &self.url,
            self.status,
            &self.mime,
            self.retrieved_at_unix_ms,
            body,
            selection
                .as_ref()
                .map(|selection| (selection, source_available)),
            source_header,
        )
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebFetchArguments {
    pub(crate) url: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_select"
    )]
    pub(crate) select: Option<Vec<String>>,
}

fn deserialize_select<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Vec<String> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

pub(crate) fn normalize_arguments(
    mut arguments: WebFetchArguments,
) -> Result<(WebFetchArguments, CanonicalUrl), String> {
    let url = canonicalize_url(&arguments.url)?;
    validate_select(arguments.select.as_deref())?;
    arguments.url = url.full.clone();
    Ok((arguments, url))
}

fn validate_select(select: Option<&[String]>) -> Result<(), String> {
    let Some(select) = select else {
        return Ok(());
    };
    if !(1..=8).contains(&select.len()) {
        return Err("select must contain 1..8 literal strings".to_owned());
    }
    for literal in select {
        if literal.is_empty() {
            return Err("select literals must not be empty".to_owned());
        }
        if literal.contains('\r') || literal.contains('\n') {
            return Err("select literals must be single-line text".to_owned());
        }
        if literal.len() > 256 {
            return Err("each select literal must be at most 256 UTF-8 bytes".to_owned());
        }
    }
    Ok(())
}

pub(crate) fn canonicalize_url(input: &str) -> Result<CanonicalUrl, String> {
    if input.is_empty() || input.len() > MAX_URL_BYTES {
        return Err(format!("url must contain 1..{MAX_URL_BYTES} UTF-8 bytes"));
    }
    if input.contains('#') {
        return Err("URL fragments are not supported".to_owned());
    }

    let uri = input
        .parse::<Uri>()
        .map_err(|_| "URL is not a valid absolute HTTP(S) URI".to_owned())?;
    let scheme = uri
        .scheme_str()
        .map(str::to_ascii_lowercase)
        .filter(|scheme| matches!(scheme.as_str(), "http" | "https"))
        .ok_or_else(|| "only absolute http and https URLs are supported".to_owned())?;
    let authority = uri
        .authority()
        .ok_or_else(|| "URL must include a host".to_owned())?;
    if authority.as_str().contains('@') {
        return Err("URL user information is not supported".to_owned());
    }

    let raw_host = authority.host();
    if raw_host.is_empty() {
        return Err("URL must include a host".to_owned());
    }
    let (host, is_ipv6) = if raw_host.starts_with('[') && raw_host.ends_with(']') {
        let address = raw_host[1..raw_host.len() - 1]
            .parse::<Ipv6Addr>()
            .map_err(|_| "URL IPv6 host must be a literal without a zone identifier".to_owned())?;
        (
            format!("[{}]", address.to_string().to_ascii_lowercase()),
            true,
        )
    } else if let Ok(address) = raw_host.parse::<Ipv4Addr>() {
        (address.to_string(), false)
    } else {
        if !valid_dns_name(raw_host) {
            return Err("URL host must be a valid ASCII DNS name or IP literal".to_owned());
        }
        (raw_host.to_ascii_lowercase(), false)
    };

    let port = parse_explicit_port(authority.as_str(), is_ipv6)?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let authority_text = match port {
        Some(port) if port != default_port => format!("{host}:{port}"),
        _ => host,
    };
    let path_and_query = uri
        .path_and_query()
        .map(|part| part.as_str())
        .unwrap_or_default();
    let path_and_query = if path_and_query.is_empty() {
        "/".to_owned()
    } else if path_and_query.starts_with('?') {
        format!("/{path_and_query}")
    } else {
        path_and_query.to_owned()
    };
    if !path_and_query.starts_with('/') {
        return Err("URL path must be absolute".to_owned());
    }

    let full = format!("{scheme}://{authority_text}{path_and_query}");
    if full.len() > MAX_URL_BYTES {
        return Err(format!("canonical URL exceeds {MAX_URL_BYTES} bytes"));
    }
    let origin = format!("{scheme}://{authority_text}");
    Ok(CanonicalUrl { full, origin })
}

fn valid_dns_name(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.is_ascii() {
        return false;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn parse_explicit_port(authority: &str, is_ipv6: bool) -> Result<Option<u16>, String> {
    let port_text = if is_ipv6 {
        let close = authority
            .find(']')
            .ok_or_else(|| "invalid bracketed IPv6 host".to_owned())?;
        match &authority[close + 1..] {
            "" => None,
            suffix => Some(
                suffix
                    .strip_prefix(':')
                    .ok_or_else(|| "invalid URL authority".to_owned())?,
            ),
        }
    } else {
        authority.split_once(':').map(|(_, port)| port)
    };
    port_text
        .map(|text| {
            let port = text
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| "URL port must be between 1 and 65535".to_owned())?;
            Ok(port)
        })
        .transpose()
}

pub(crate) fn is_exact_intent(intent: &ToolIntent) -> bool {
    if intent.normalized_operation() != WEB_FETCH_OPERATION
        || intent.principal().kind() != ToolPrincipalKind::Builtin
        || intent.principal().id() != BUILTIN_TOOL_PRINCIPAL_ID_V1
    {
        return false;
    }
    let Ok(arguments) = serde_json::from_str::<WebFetchArguments>(intent.normalized_arguments())
    else {
        return false;
    };
    let Ok((canonical_arguments, url)) = normalize_arguments(arguments) else {
        return false;
    };
    let Ok(canonical_arguments) = serde_json::to_string(&canonical_arguments) else {
        return false;
    };
    let expected_effect_id = format!("builtin-effect:{}", intent.tool_call_id().as_str());
    intent.normalized_arguments() == canonical_arguments
        && intent.resources() == [url.full]
        && intent.egress_destinations() == [url.origin]
        && intent.effects().len() == 1
        && intent.effects()[0].effect_id().as_str() == expected_effect_id
        && intent.effects()[0].recovery() == &EffectRecovery::ManualRecovery
}

pub(crate) fn fetch(url: &str, cancellation: &ProcessCancellation) -> FetchCompletion {
    fetch_with_resolver(
        url,
        cancellation,
        PublicAddressResolver::<DefaultResolver>::default(),
    )
}

fn fetch_with_resolver<R: Resolver>(
    url: &str,
    cancellation: &ProcessCancellation,
    resolver: R,
) -> FetchCompletion {
    let parsed_url = match canonicalize_url(url) {
        Ok(parsed) if parsed.full == url => parsed,
        Ok(_) => return failure(EffectOutcome::Failed, url, "URL was not canonical"),
        Err(_) => return failure(EffectOutcome::Failed, url, "URL was invalid"),
    };
    if cancellation.is_cancelled() {
        return failure(
            EffectOutcome::Cancelled,
            url,
            "cancelled before request dispatch",
        );
    }

    let started = Instant::now();
    let request_started = Arc::new(AtomicBool::new(false));
    let socket_cancellation = cancellation.socket_cancellation();
    let config = Agent::config_builder()
        .https_only(false)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .max_response_header_size(RESPONSE_HEADER_BYTES)
        .timeout_global(Some(HTTP_TIMEOUT))
        .accept_encoding("identity")
        .build();
    let connector = ()
        .chain(AbortableTcpConnector::new(
            socket_cancellation,
            HTTP_TIMEOUT,
        ))
        .chain(RustlsConnector::default())
        .chain(SendAttemptConnector {
            request_started: Arc::clone(&request_started),
        });
    let agent = Agent::with_parts(config, connector, resolver);
    let response = match agent
        .get(&parsed_url.full)
        .header("Accept", "text/html, text/plain, text/markdown, application/json, application/*+json;q=0.9, */*;q=0.1")
        .call()
    {
        Ok(response) => response,
        Err(error) => {
            return transport_failure(url, error, request_started.load(Ordering::Acquire), cancellation)
        }
    };

    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let content_type = header_text(&parts.headers, "content-type");
    let mime = content_type
        .as_deref()
        .and_then(|header| media_type(header).ok().map(|media| media.0));
    let retrieved_at = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().try_into().unwrap_or(u64::MAX),
        Err(_) => {
            return failure(
                EffectOutcome::Failed,
                url,
                "system clock predates the Unix epoch",
            );
        }
    };

    if (300..400).contains(&status) {
        let location = header_text(&parts.headers, "location");
        return FetchCompletion {
            outcome: EffectOutcome::Applied,
            content: FetchContent::Message(render_message(
                url,
                status,
                mime.as_deref().unwrap_or("unknown"),
                retrieved_at,
                &format!(
                    "Redirect not followed. Location: {}",
                    location
                        .as_deref()
                        .map(|value| bounded_header(value, MAX_LOCATION_BYTES))
                        .unwrap_or_else(|| "(missing, ambiguous, or invalid)".to_owned())
                ),
            )),
        };
    }
    if !(200..300).contains(&status) {
        return FetchCompletion {
            outcome: EffectOutcome::Failed,
            content: FetchContent::Message(render_message(
                url,
                status,
                mime.as_deref().unwrap_or("unknown"),
                retrieved_at,
                &format!("HTTP server returned status {status}; response body was not read."),
            )),
        };
    }

    if !identity_encoding_only(&parts.headers) {
        return failed_response(
            url,
            status,
            mime.as_deref().unwrap_or("unknown"),
            retrieved_at,
            "unsupported Content-Encoding; only identity is accepted",
        );
    }

    let Some(content_type) = content_type else {
        return failed_response(
            url,
            status,
            "unknown",
            retrieved_at,
            "response Content-Type is missing, ambiguous, or invalid",
        );
    };
    if content_type.len() > MAX_MIME_HEADER_BYTES {
        return failed_response(
            url,
            status,
            mime.as_deref().unwrap_or("unknown"),
            retrieved_at,
            "Content-Type header exceeds its bound",
        );
    }
    let (media_type, is_html) = match media_type(&content_type) {
        Ok((media_type, charset)) if supported_text_type(&media_type) => {
            if charset.is_some_and(|charset| {
                !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("utf8")
            }) {
                return failed_response(
                    url,
                    status,
                    &media_type,
                    retrieved_at,
                    "only UTF-8 text responses are supported",
                );
            }
            let is_html = matches!(media_type.as_str(), "text/html" | "application/xhtml+xml");
            (media_type, is_html)
        }
        _ => {
            return failed_response(
                url,
                status,
                mime.as_deref().unwrap_or("unknown"),
                retrieved_at,
                "response MIME type is not supported as readable text",
            );
        }
    };

    if let Some(length) = header_text(&parts.headers, "content-length")
        && length
            .parse::<u64>()
            .is_ok_and(|length| length > RAW_BODY_BYTES as u64)
    {
        return failed_response(
            url,
            status,
            &media_type,
            retrieved_at,
            "raw response body exceeds the 5 MiB limit",
        );
    }

    let mut raw_body = Vec::with_capacity(RAW_BODY_BYTES.min(64 * 1024));
    let read_result = body
        .into_reader()
        .take((RAW_BODY_BYTES + 1) as u64)
        .read_to_end(&mut raw_body);
    if let Err(error) = read_result {
        return transport_failure(
            url,
            UreqError::Io(error),
            request_started.load(Ordering::Acquire),
            cancellation,
        );
    }
    if raw_body.len() > RAW_BODY_BYTES {
        return failed_response(
            url,
            status,
            &media_type,
            retrieved_at,
            "raw response body exceeds the 5 MiB limit",
        );
    }
    if std::str::from_utf8(&raw_body).is_err() {
        return failed_response(
            url,
            status,
            &media_type,
            retrieved_at,
            "response text is not valid UTF-8",
        );
    }
    if cancellation.is_cancelled() {
        return failure(
            EffectOutcome::OutcomeUnknown,
            url,
            "request was sent, but cancellation interrupted result processing",
        );
    }
    if started.elapsed() > HTTP_TIMEOUT {
        return failure(
            EffectOutcome::TimedOut,
            url,
            "HTTP exchange exceeded the 30 second deadline",
        );
    }

    let text = if is_html {
        match html_to_text(&raw_body, cancellation, started) {
            Ok(text) => text,
            Err(HtmlTextError::TooManyMarkers(markers)) => {
                return failed_response(
                    url,
                    status,
                    &media_type,
                    retrieved_at,
                    &format!(
                        "HTML conversion skipped: more than {MAX_HTML_WORK_MARKERS} potential markup markers (observed at least {markers})"
                    ),
                );
            }
            Err(HtmlTextError::Cancelled) => {
                return failure(
                    EffectOutcome::OutcomeUnknown,
                    url,
                    "request completed, but cancellation interrupted HTML preflight",
                );
            }
            Err(HtmlTextError::TimedOut) => {
                return failure(
                    EffectOutcome::TimedOut,
                    url,
                    "HTTP exchange or HTML preflight exceeded the 30 second deadline",
                );
            }
            Err(HtmlTextError::Parse) => {
                return failed_response(
                    url,
                    status,
                    &media_type,
                    retrieved_at,
                    "HTML-to-text conversion failed",
                );
            }
        }
    } else {
        match String::from_utf8(raw_body) {
            Ok(text) => text,
            Err(_) => {
                return failed_response(
                    url,
                    status,
                    &media_type,
                    retrieved_at,
                    "response text is not valid UTF-8",
                );
            }
        }
    };
    if cancellation.is_cancelled() {
        return failure(
            EffectOutcome::OutcomeUnknown,
            url,
            "request was sent, but cancellation interrupted result processing",
        );
    }
    if started.elapsed() > HTTP_TIMEOUT {
        return failure(
            EffectOutcome::TimedOut,
            url,
            "HTML conversion completed after 30 seconds; its result was withheld",
        );
    }

    FetchCompletion {
        outcome: EffectOutcome::Applied,
        content: FetchContent::Document(FetchedDocument {
            url: parsed_url.full,
            status,
            mime: media_type,
            retrieved_at_unix_ms: retrieved_at,
            is_html,
            text,
        }),
    }
}

fn transport_failure(
    url: &str,
    error: UreqError,
    request_started: bool,
    cancellation: &ProcessCancellation,
) -> FetchCompletion {
    if request_started {
        FetchCompletion {
            outcome: EffectOutcome::OutcomeUnknown,
            content: FetchContent::Message(format!(
                "web.fetch outcome is unknown for {url}: request bytes were sent but no complete response was returned ({})",
                concise_transport_error(&error),
            )),
        }
    } else if cancellation.is_cancelled() {
        failure(
            EffectOutcome::Cancelled,
            url,
            "cancelled before request bytes were sent",
        )
    } else if matches!(&error, UreqError::Timeout(_)) {
        failure(
            EffectOutcome::TimedOut,
            url,
            "HTTP exchange timed out before request bytes were sent",
        )
    } else if matches!(
        &error,
        UreqError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied
    ) {
        failure(EffectOutcome::Failed, url, concise_transport_error(&error))
    } else {
        failure(
            EffectOutcome::Failed,
            url,
            "no request bytes were sent; DNS, address policy, or connection setup failed",
        )
    }
}

fn concise_transport_error(error: &UreqError) -> &'static str {
    match error {
        UreqError::Timeout(_) => "timeout",
        UreqError::HostNotFound => "host resolution failed",
        UreqError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            "public-address-policy denied the resolved address"
        }
        UreqError::Io(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            "connection refused"
        }
        UreqError::Io(error) if error.kind() == io::ErrorKind::ConnectionReset => {
            "connection reset"
        }
        _ => "transport error",
    }
}

fn failed_response(
    url: &str,
    status: u16,
    mime: &str,
    retrieved_at: u64,
    detail: &str,
) -> FetchCompletion {
    FetchCompletion {
        outcome: EffectOutcome::Failed,
        content: FetchContent::Message(render_message(url, status, mime, retrieved_at, detail)),
    }
}

fn failure(outcome: EffectOutcome, url: &str, detail: &str) -> FetchCompletion {
    FetchCompletion {
        outcome,
        content: FetchContent::Message(format!("web.fetch {outcome:?} for {url}: {detail}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextSelection {
    queries: Vec<String>,
    total_lines: usize,
    matched_lines: usize,
    unmatched_queries: Vec<String>,
    first_matches: String,
    body: String,
}

fn select_text(text: &str, queries: &[String]) -> TextSelection {
    let total_lines = text.lines().count();
    let mut query_matched = vec![false; queries.len()];
    let mut matched_lines = 0;
    let mut first_matches = String::new();
    let mut offset = 0;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (line_index, line) in text.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += line.len();
        let mut line_matched = false;
        for (query_index, query) in queries.iter().enumerate() {
            let Some(column) = line.find(query) else {
                continue;
            };
            line_matched = true;
            if !query_matched[query_index] {
                query_matched[query_index] = true;
                // Reserve one small window per literal in case full context overflows.
                // The offset refers to the match in the original extracted text.
                let start = line.ceil_char_boundary(column.saturating_sub(128));
                let end = line.floor_char_boundary((column + query.len() + 512).min(line.len()));
                first_matches.push_str(&format!(
                    "[select {}, line {}, byte_offset={}]\n{}\n",
                    query_index + 1,
                    line_index + 1,
                    line_start + column,
                    line[start..end].trim_end_matches(['\r', '\n']),
                ));
            }
        }
        if !line_matched {
            continue;
        }
        matched_lines += 1;
        let start = line_index.saturating_sub(20);
        let end = line_index.saturating_add(20);
        if let Some((_, prior_end)) = ranges.last_mut()
            && start <= prior_end.saturating_add(1)
        {
            *prior_end = (*prior_end).max(end);
        } else {
            ranges.push((start, end));
        }
    }
    for (_, end) in &mut ranges {
        *end = (*end).min(total_lines.saturating_sub(1));
    }
    let unmatched_queries = queries
        .iter()
        .zip(query_matched)
        .filter(|(_, matched)| !matched)
        .map(|(query, _)| query.clone())
        .collect();

    let mut body = String::new();
    if ranges.is_empty() {
        body.push_str(
            "no-match: no page text matched any select query; full text was not returned.",
        );
    } else {
        let mut range_index = 0;
        for (line_index, line) in text.split_inclusive('\n').enumerate() {
            while range_index < ranges.len() && line_index > ranges[range_index].1 {
                range_index += 1;
            }
            if range_index == ranges.len() {
                break;
            }
            let (range_start, range_end) = ranges[range_index];
            if line_index < range_start {
                continue;
            }
            if line_index == range_start {
                if !body.is_empty() && !body.ends_with("\n\n") {
                    body.push('\n');
                }
                body.push_str(&format!(
                    "[selected extracted-text lines {}-{}]\n",
                    range_start + 1,
                    range_end + 1
                ));
            }
            // The scan above already counted every match. Only the preview prefix can fit.
            let room = MAX_TOOL_RESULT_BYTES.saturating_sub(body.len());
            if line.len() > room {
                body.push_str(&line[..line.floor_char_boundary(room)]);
                break;
            }
            body.push_str(line);
            if line_index == range_end && !line.ends_with('\n') {
                body.push('\n');
            }
        }
    }

    TextSelection {
        queries: queries.to_vec(),
        total_lines,
        matched_lines,
        unmatched_queries,
        first_matches,
        body,
    }
}

fn render_message(
    url: &str,
    status: u16,
    mime: &str,
    retrieved_at_unix_ms: u64,
    body: &str,
) -> String {
    render_message_with_selection(url, status, mime, retrieved_at_unix_ms, body, None, "")
        .expect("bounded URL and HTTP metadata fit the tool result limit")
}

fn render_message_with_selection(
    url: &str,
    status: u16,
    mime: &str,
    retrieved_at_unix_ms: u64,
    body: &str,
    selection: Option<(&TextSelection, bool)>,
    source_header: &str,
) -> Result<String, InvalidToolResult> {
    let mime = bounded_header(mime, MAX_MIME_HEADER_BYTES);
    let selection_header = selection
        .map(|(selection, source_available)| {
            let omitted_text_note = if source_available {
                "omitted text is available with web.read"
            } else {
                "omitted text requires another GET"
            };
            format!(
                "selection_applied: true\nselect_queries_json: {}\nselection_total_lines: {}\nselection_matched_lines: {}\nselection_unmatched_queries_json: {}\nselection_note: Only selected excerpts are included; {omitted_text_note}. text_truncated refers only to the 64 KiB tool-result limit.\n",
                serde_json::to_string(&selection.queries)
                    .expect("serializing select strings to JSON cannot fail"),
                selection.total_lines,
                selection.matched_lines,
                serde_json::to_string(&selection.unmatched_queries)
                    .expect("serializing select strings to JSON cannot fail"),
            )
        })
        .unwrap_or_default();
    let make_header = |truncated: bool| {
        format!(
            "source_url: {url}\nhttp_status: {status}\nmime: {mime}\nretrieved_at_unix_ms: {retrieved_at_unix_ms}\n{source_header}text_truncated: {truncated}\n{selection_header}\n--- untrusted page text ---\n"
        )
    };
    let mut header = make_header(false);
    if header.len().saturating_add(body.len()) <= MAX_TOOL_RESULT_BYTES {
        header.push_str(body);
        return Ok(header);
    }
    header = make_header(true);
    let marker = "\n[page text truncated to fit the tool result limit]";
    let body_budget = MAX_TOOL_RESULT_BYTES
        .checked_sub(header.len() + marker.len())
        .ok_or(InvalidToolResult::TooLarge {
            observed: header.len() + marker.len(),
            maximum: MAX_TOOL_RESULT_BYTES,
        })?;
    let hits = selection.map_or("", |(selection, _)| selection.first_matches.as_str());
    let mut remaining = body_budget;
    for part in [hits, body] {
        let end = part.floor_char_boundary(remaining.min(part.len()));
        header.push_str(&part[..end]);
        if end < part.len() {
            break;
        }
        remaining -= end;
    }
    header.push_str(marker);
    Ok(header)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HtmlTextError {
    Cancelled,
    TimedOut,
    TooManyMarkers(usize),
    Parse,
}

fn html_to_text(
    input: &[u8],
    cancellation: &ProcessCancellation,
    started: Instant,
) -> Result<String, HtmlTextError> {
    let mut markers = 0usize;
    for (chunk_index, chunk) in input.chunks(HTML_PREFLIGHT_CHUNK_BYTES).enumerate() {
        if cancellation.is_cancelled() {
            return Err(HtmlTextError::Cancelled);
        }
        if started.elapsed() > HTTP_TIMEOUT {
            return Err(HtmlTextError::TimedOut);
        }
        let chunk_start = chunk_index * HTML_PREFLIGHT_CHUNK_BYTES;
        for (offset, byte) in chunk.iter().enumerate() {
            if *byte != b'<' {
                continue;
            }
            let next = input.get(chunk_start + offset + 1).copied();
            if next.is_some_and(|byte| {
                byte.is_ascii_alphabetic() || matches!(byte, b'!' | b'/' | b'?')
            }) {
                markers += 1;
                if markers > MAX_HTML_WORK_MARKERS {
                    return Err(HtmlTextError::TooManyMarkers(markers));
                }
            }
        }
    }
    if cancellation.is_cancelled() {
        return Err(HtmlTextError::Cancelled);
    }
    if started.elapsed() > HTTP_TIMEOUT {
        return Err(HtmlTextError::TimedOut);
    }
    let reader = CancellableHtmlReader {
        input,
        offset: 0,
        cancellation,
        started,
    };
    html2text::from_read(reader, HTML_TEXT_WIDTH).map_err(|error| match error {
        html2text::Error::IoError(error)
            if cancellation.is_cancelled() && error.kind() == io::ErrorKind::ConnectionAborted =>
        {
            HtmlTextError::Cancelled
        }
        html2text::Error::IoError(error) if error.kind() == io::ErrorKind::TimedOut => {
            HtmlTextError::TimedOut
        }
        _ => HtmlTextError::Parse,
    })
}

struct CancellableHtmlReader<'a> {
    input: &'a [u8],
    offset: usize,
    cancellation: &'a ProcessCancellation,
    started: Instant,
}

impl Read for CancellableHtmlReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "HTML conversion cancelled",
            ));
        }
        if self.started.elapsed() > HTTP_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTML conversion deadline exceeded",
            ));
        }
        if buffer.is_empty() || self.offset == self.input.len() {
            return Ok(0);
        }
        let amount = buffer
            .len()
            .min(HTML_PREFLIGHT_CHUNK_BYTES)
            .min(self.input.len() - self.offset);
        buffer[..amount].copy_from_slice(&self.input[self.offset..self.offset + amount]);
        self.offset += amount;
        Ok(amount)
    }
}

fn header_text(headers: &HeaderMap, name: &'static str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok().map(str::to_owned)
}

fn identity_encoding_only(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("content-encoding").iter();
    let Some(encoding) = values.next() else {
        return true;
    };
    values.next().is_none()
        && encoding
            .to_str()
            .is_ok_and(|encoding| encoding.eq_ignore_ascii_case("identity"))
}

fn bounded_header(value: &str, maximum: usize) -> String {
    if value.len() <= maximum {
        return value.to_owned();
    }
    let mut end = maximum.saturating_sub('…'.len_utf8());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

fn media_type(value: &str) -> Result<(String, Option<String>), ()> {
    let mut parts = value.split(';');
    let media = parts.next().ok_or(())?.trim().to_ascii_lowercase();
    let Some((kind, subtype)) = media.split_once('/') else {
        return Err(());
    };
    if kind.is_empty()
        || subtype.is_empty()
        || !kind.bytes().all(is_token_byte)
        || !subtype.bytes().all(is_token_byte)
    {
        return Err(());
    }
    let mut charset = None;
    for parameter in parts {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if value.is_empty() || charset.as_deref().is_some_and(|prior| prior != value) {
                return Err(());
            }
            charset = Some(value.to_owned());
        }
    }
    Ok((media, charset))
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'..=b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn supported_text_type(media_type: &str) -> bool {
    media_type.starts_with("text/")
        || media_type == "application/xhtml+xml"
        || media_type == "application/json"
        || media_type.ends_with("+json")
        || media_type == "application/xml"
        || media_type.ends_with("+xml")
}

#[derive(Debug)]
struct SendAttemptConnector {
    request_started: Arc<AtomicBool>,
}

impl<In: Transport> Connector<In> for SendAttemptConnector {
    type Out = SendAttemptTransport<In>;

    fn connect(
        &self,
        _details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, UreqError> {
        Ok(chained.map(|inner| SendAttemptTransport {
            inner,
            request_started: Arc::clone(&self.request_started),
        }))
    }
}

#[derive(Debug)]
struct SendAttemptTransport<In> {
    inner: In,
    request_started: Arc<AtomicBool>,
}

impl<In: Transport> Transport for SendAttemptTransport<In> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), UreqError> {
        self.request_started.store(true, Ordering::Release);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, UreqError> {
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::sync::{Mutex, mpsc};
    use std::thread;
    use ureq::config::Config;
    use ureq::unversioned::resolver::ResolvedSocketAddrs;

    #[test]
    fn canonicalizes_authority_without_rewriting_path_or_query() {
        let url = canonicalize_url("HTTPS://EXAMPLE.COM:443/docs?q=rust").unwrap();
        assert_eq!(url.full, "https://example.com/docs?q=rust");
        assert_eq!(url.origin, "https://example.com");
        let url = canonicalize_url("http://[2606:4700:4700::1111]:8080?q=x").unwrap();
        assert_eq!(url.full, "http://[2606:4700:4700::1111]:8080/?q=x");
        assert_eq!(url.origin, "http://[2606:4700:4700::1111]:8080");
    }

    #[test]
    fn html_to_text_keeps_links_and_omits_script_content() {
        let text = html_to_text(
            &b"<html><head><script>secret()</script></head><body><p>Hello <a href='https://example.com'>world</a></p></body></html>"[..],
            &ProcessCancellation::default(),
            Instant::now(),
        )
        .unwrap();
        assert!(text.contains("Hello"));
        assert!(text.contains("https://example.com"));
        assert!(!text.contains("secret()"));
    }

    #[test]
    fn visible_text_is_truncated_on_utf8_boundary_and_fits_protocol_limit() {
        let body = "界".repeat(MAX_TOOL_RESULT_BYTES);
        let rendered = render_message("https://example.com/", 200, "text/plain", 1, &body);
        assert!(rendered.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(rendered.contains("text_truncated: true"));
        assert!(rendered.ends_with("[page text truncated to fit the tool result limit]"));
    }

    #[test]
    fn selection_merges_context_ranges_and_counts_unicode_matches_by_line() {
        let mut lines: Vec<String> = (0..60).map(|line| format!("line-{line:02}\n")).collect();
        lines[19] = "雪 Marker one\n".to_owned();
        lines[20] = "Marker two\n".to_owned();
        let text = lines.concat();
        let queries = vec![
            "雪 Marker".to_owned(),
            "Marker two".to_owned(),
            "absent".to_owned(),
        ];

        let selection = select_text(&text, &queries);

        assert_eq!(selection.total_lines, 60);
        assert_eq!(selection.matched_lines, 2);
        assert_eq!(selection.unmatched_queries, vec!["absent"]);
        assert_eq!(
            selection
                .body
                .matches("[selected extracted-text lines ")
                .count(),
            1,
            "overlapping context intervals are merged"
        );
        assert!(
            selection
                .body
                .starts_with("[selected extracted-text lines 1-41]\n")
        );
        assert!(selection.body.contains("雪 Marker one\nMarker two\n"));
    }

    #[test]
    fn selection_finds_text_beyond_the_unselected_result_prefix() {
        let text: String = (0..12_000)
            .map(|line| {
                if line == 11_999 {
                    "needle-at-end\n".to_owned()
                } else {
                    format!("line-{line:05}\n")
                }
            })
            .collect();
        assert!(text.find("needle-at-end").unwrap() > MAX_TOOL_RESULT_BYTES);
        let document = FetchedDocument {
            url: "https://example.com/".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 1,
            is_html: false,
            text,
        };
        let rendered = document
            .render_preview(Some(&["needle-at-end".to_owned()]), "", false)
            .unwrap();

        assert!(rendered.contains("selection_total_lines: 12000"));
        assert!(rendered.contains("selection_matched_lines: 1"));
        assert!(rendered.contains("text_truncated: false"));
        assert!(rendered.contains("selection_applied: true"));
        assert!(rendered.contains("[selected extracted-text lines 11980-12000]"));
        assert!(rendered.contains("needle-at-end"));
        assert!(!rendered.contains("line-00000"));
    }

    #[test]
    fn selection_no_match_is_explicit_and_does_not_return_the_full_text() {
        let text = "private page body\nwith two lines\n";
        let document = FetchedDocument {
            url: "https://example.com/".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 1,
            is_html: false,
            text: text.to_owned(),
        };
        let message = document
            .render_preview(Some(&["not present".to_owned()]), "", false)
            .unwrap();

        assert!(message.contains("selection_total_lines: 2"));
        assert!(message.contains("selection_matched_lines: 0"));
        assert!(message.contains("selection_unmatched_queries_json: [\"not present\"]"));
        assert!(message.contains("no-match: no page text matched any select query"));
        assert!(message.contains("omitted text requires another GET"));
        assert!(!message.contains("private page body"));
        assert!(!message.contains("text_truncated: true"));
        assert_eq!(document.text, text);
    }

    #[test]
    fn selection_with_failed_retention_header_does_not_advertise_web_read() {
        let document = FetchedDocument {
            url: "https://example.com/docs".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: false,
            text: "page-marker: HTTP response succeeded".to_owned(),
        };
        let source_header = "source_available: false\nsource_error: \"retained web sources are unavailable in this runtime\"\n";
        let message = document
            .render_preview(Some(&["page-marker".to_owned()]), source_header, false)
            .unwrap();

        assert!(message.contains(source_header));
        assert!(message.contains("selection_matched_lines: 1"));
        assert!(message.contains("page-marker: HTTP response succeeded"));
        assert!(message.contains("omitted text requires another GET"));
        assert!(!message.contains("omitted text is available with web.read"));
        assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn preview_rejects_source_metadata_that_exceeds_the_result_limit() {
        let document = FetchedDocument {
            url: "https://example.com/".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 1,
            is_html: false,
            text: "page body".to_owned(),
        };
        let source_header = format!("source_effect_id: {}\n", "e".repeat(MAX_TOOL_RESULT_BYTES));

        let error = document
            .render_preview(None, &source_header, true)
            .unwrap_err();
        assert!(matches!(
            error,
            InvalidToolResult::TooLarge { observed, maximum }
                if observed > maximum && maximum == MAX_TOOL_RESULT_BYTES
        ));
    }

    #[test]
    fn html_preflight_rejects_the_slow_release_depth_fixture_before_parsing() {
        let input = format!(
            "{}bounded parser probe{}",
            "<div>".repeat(200_000),
            "</div>".repeat(200_000)
        );
        assert_eq!(input.len(), 2_200_020);
        let result = html_to_text(
            input.as_bytes(),
            &ProcessCancellation::default(),
            Instant::now(),
        );
        assert!(matches!(
            result,
            Err(HtmlTextError::TooManyMarkers(markers)) if markers == MAX_HTML_WORK_MARKERS + 1
        ));
    }

    #[test]
    fn html_preflight_checks_cancellation_before_work() {
        let cancellation = ProcessCancellation::default();
        cancellation.cancel();
        assert_eq!(
            html_to_text(b"<p>bounded</p>", &cancellation, Instant::now()),
            Err(HtmlTextError::Cancelled)
        );
    }

    #[test]
    fn html_parser_reader_checks_cancellation_between_bounded_reads() {
        let cancellation = ProcessCancellation::default();
        let input = vec![b'x'; HTML_PREFLIGHT_CHUNK_BYTES * 2];
        let mut reader = CancellableHtmlReader {
            input: &input,
            offset: 0,
            cancellation: &cancellation,
            started: Instant::now(),
        };
        let mut buffer = vec![0; input.len()];
        assert_eq!(
            reader.read(&mut buffer).unwrap(),
            HTML_PREFLIGHT_CHUNK_BYTES
        );
        cancellation.cancel();
        assert!(matches!(
            reader.read(&mut buffer),
            Err(error) if error.kind() == io::ErrorKind::ConnectionAborted
        ));
    }

    #[test]
    fn local_http_fetch_uses_the_resolver_socket_addresses() {
        let (listener, address) = test_listener();
        let (server, requests) = serve_one(
            listener,
            http_response("200 OK", "Content-Type: text/plain\r\n", b"fixture body"),
        );
        let observed = ResolutionLog::default();
        let resolver = FixedResolver::new(vec![address], observed.clone());

        let completion = fetch_with_resolver(
            &test_url(address, "/source"),
            &ProcessCancellation::default(),
            resolver,
        );
        server.join().unwrap();
        let request = requests.recv().unwrap();

        assert_eq!(completion.outcome, EffectOutcome::Applied);
        assert!(
            expect_document(&completion)
                .render_preview(None, "", false)
                .unwrap()
                .contains("fixture body")
        );
        assert!(request.starts_with(b"GET /source HTTP/1.1\r\n"));
        assert_eq!(observed.snapshot(), vec![vec![address]]);
    }

    #[test]
    fn local_http_large_text_keeps_the_document_with_or_without_selection() {
        let mut text = String::new();
        for line in 0..12_000 {
            text.push_str(&format!("line-{line:05}"));
            if line == 6_000 {
                text.push_str("中-MID");
            }
            if line == 11_999 {
                text.push_str("末END");
            }
            text.push('\n');
        }
        assert_eq!(text.len(), 132_013);
        assert_eq!(text.lines().count(), 12_000);

        let (listener, address) = test_listener();
        let url = test_url(address, "/source");
        let headers = format!(
            "Content-Type: Text/Plain; charset=UTF-8\r\nContent-Length: {}\r\n",
            text.len()
        );
        let (server, requests) =
            serve_one(listener, http_response("200 OK", &headers, text.as_bytes()));
        let completion = fetch_with_resolver(
            &url,
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with(b"GET /source HTTP/1.1\r\n")
        );

        assert_eq!(completion.outcome, EffectOutcome::Applied);
        let document = expect_document(&completion);
        assert_eq!(document.url, url);
        assert_eq!(document.status, 200);
        assert_eq!(document.mime, "text/plain");
        assert!(!document.is_html);
        assert_eq!(document.text, text);

        let missing_queries = ["not-present".to_owned()];
        let matching_queries = ["末END".to_owned()];
        let source_header = "source_attempt_id: attempt-1\nsource_effect_id: effect-1\n";
        for (select, expected_match) in [
            (None, None),
            (Some(missing_queries.as_slice()), Some(false)),
            (Some(matching_queries.as_slice()), Some(true)),
        ] {
            let message = document
                .render_preview(select, source_header, true)
                .unwrap();
            assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
            assert!(message.contains(source_header));
            assert!(message.contains(&format!(
                "retrieved_at_unix_ms: {}",
                document.retrieved_at_unix_ms
            )));
            assert!(!message.contains("中-MID"));
            match expected_match {
                None => {
                    assert_eq!(message.len(), MAX_TOOL_RESULT_BYTES);
                    assert!(!message.contains("末END"));
                    assert!(message.contains("text_truncated: true"));
                }
                Some(false) => {
                    assert!(!message.contains("末END"));
                    assert!(message.contains("selection_matched_lines: 0"));
                    assert!(message.contains("no-match:"));
                    assert!(message.contains("omitted text is available with web.read"));
                }
                Some(true) => {
                    assert!(message.contains("selection_matched_lines: 1"));
                    assert!(message.contains("末END"));
                    assert!(message.contains("text_truncated: false"));
                    assert!(message.contains("omitted text is available with web.read"));
                }
            }
        }
    }

    pub(crate) fn single_line_page() -> (TcpListener, String) {
        let (listener, address) = test_listener();
        (listener, test_url(address, "/3.4/ref"))
    }

    pub(crate) fn fetch_single_line_page(listener: &TcpListener, url: &str) -> FetchCompletion {
        let mut text = "界".repeat(30 * 1024);
        let field = "timeout_key=独有值🦀";
        text.push_str(field);
        text.push_str(&"x".repeat(100 * 1024 - text.len()));
        assert_eq!(text.len(), 100 * 1024);
        assert_eq!(text.find(field), Some(90 * 1024));

        let address = listener.local_addr().unwrap();
        let headers = format!(
            "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n",
            text.len()
        );
        let (server, requests) = serve_one(
            listener.try_clone().unwrap(),
            http_response("200 OK", &headers, text.as_bytes()),
        );
        let completion = fetch_with_resolver(
            url,
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with(b"GET /3.4/ref HTTP/1.1\r\n")
        );
        assert_eq!(completion.outcome, EffectOutcome::Applied);
        assert_eq!(expect_document(&completion).text, text);
        completion
    }

    #[test]
    fn selected_single_line_returns_the_value_at_90_kib_after_one_get() {
        let (listener, url) = single_line_page();
        let completion = fetch_single_line_page(&listener, &url);
        let field = "timeout_key=独有值🦀";
        let document = expect_document(&completion);
        let message = document
            .render_preview(
                Some(&["timeout_key".to_owned()]),
                "source_available: true\n",
                true,
            )
            .unwrap();
        let (header, body) = message
            .split_once("\n\n--- untrusted page text ---\n")
            .unwrap();
        assert!(header.contains("selection_matched_lines: 1"));
        assert!(header.contains("text_truncated: true"));
        assert!(
            body.contains(field),
            "matched line 1 omitted the value at byte 92160"
        );
        assert!(body.contains("line 1, byte_offset=92160"));
        assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn clipped_selection_preserves_each_hit_after_long_context_and_crlf() {
        let text = format!(
            "{}\r\nfirst=甲\r\n{}last=乙",
            "x".repeat(80_000),
            "🦀".repeat(25_000)
        );
        let queries = ["last", "missing", "first"].map(str::to_owned);
        let document = FetchedDocument {
            url: "https://example.com/ref".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 1,
            is_html: false,
            text,
        };
        let message = document
            .render_preview(Some(&queries), "source_available: false\n", false)
            .unwrap();
        let (header, body) = message
            .split_once("\n\n--- untrusted page text ---\n")
            .unwrap();
        assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(header.contains("selection_matched_lines: 2"));
        assert!(header.contains("selection_unmatched_queries_json: [\"missing\"]"));
        assert!(!header.contains("web.read"));
        for (index, line, field) in [(1, 3, "last=乙"), (3, 2, "first=甲")] {
            let offset = document.text.find(field).unwrap();
            assert!(body.contains(&format!(
                "[select {index}, line {line}, byte_offset={offset}]"
            )));
            assert!(body.contains(field));
        }
    }

    #[test]
    fn local_http_long_utf8_line_is_preserved_in_full() {
        let text = format!("start-{}-end🦀", "中文🌐".repeat(10_000));
        assert!(text.len() > MAX_TOOL_RESULT_BYTES);
        assert_eq!(text.lines().count(), 1);
        let (listener, address) = test_listener();
        let headers = format!(
            "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n",
            text.len()
        );
        let (server, requests) =
            serve_one(listener, http_response("200 OK", &headers, text.as_bytes()));
        let completion = fetch_with_resolver(
            &test_url(address, "/long-line"),
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with(b"GET /long-line HTTP/1.1\r\n")
        );

        assert_eq!(completion.outcome, EffectOutcome::Applied);
        let document = expect_document(&completion);
        let message = document.render_preview(None, "", false).unwrap();
        assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(message.contains("text_truncated: true"));
        assert!(!message.contains("-end🦀"));
        assert_eq!(document.text, text);
    }

    #[test]
    fn local_http_html_document_contains_all_extracted_text() {
        let html = format!(
            "<html><body><p>PAGE choose violet.</p><p>开头 {} 结尾-标记</p><script>omit-me</script></body></html>",
            "word ".repeat(14_000)
        );
        let (listener, address) = test_listener();
        let headers = format!(
            "Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n",
            html.len()
        );
        let (server, requests) =
            serve_one(listener, http_response("200 OK", &headers, html.as_bytes()));
        let completion = fetch_with_resolver(
            &test_url(address, "/html"),
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with(b"GET /html HTTP/1.1\r\n")
        );

        assert_eq!(completion.outcome, EffectOutcome::Applied);
        let document = expect_document(&completion);
        let message = document.render_preview(None, "", false).unwrap();
        assert!(message.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(message.contains("text_truncated: true"));
        assert!(!message.contains("结尾-标记"));
        let (header, body) = message
            .split_once("\n--- untrusted page text ---\n")
            .unwrap();
        assert!(header.contains(&format!("source_url: {}", document.url)));
        assert!(!header.contains("PAGE choose violet."));
        assert!(body.contains("PAGE choose violet."));
        assert_eq!(document.mime, "text/html");
        assert!(document.is_html);
        assert!(document.text.len() > MAX_TOOL_RESULT_BYTES);
        assert!(document.text.contains("开头"));
        assert!(document.text.contains("结尾-标记"));
        assert_eq!(document.text.matches("word").count(), 14_000);
        assert!(!document.text.contains("omit-me"));
        assert!(!document.text.contains("<html>"));
    }

    #[test]
    fn local_http_redirect_is_returned_without_a_second_request() {
        let (listener, address) = test_listener();
        let (server, requests, stop) = serve_redirect(listener, address);
        let observed = ResolutionLog::default();
        let resolver = FixedResolver::new(vec![address], observed.clone());

        let completion = fetch_with_resolver(
            &test_url(address, "/start"),
            &ProcessCancellation::default(),
            resolver,
        );
        stop.send(()).unwrap();
        server.join().unwrap();
        let requests: Vec<_> = requests.try_iter().collect();

        assert_eq!(completion.outcome, EffectOutcome::Applied);
        let message = expect_message(&completion);
        assert!(message.contains("http_status: 302"));
        assert!(message.contains("Redirect not followed"));
        assert_eq!(requests.len(), 1, "the redirect target was not requested");
        assert!(requests[0].starts_with(b"GET /start HTTP/1.1\r\n"));
        assert_eq!(observed.snapshot(), vec![vec![address]]);
    }

    #[test]
    fn local_http_error_status_does_not_return_a_document() {
        let (listener, address) = test_listener();
        let (server, requests) = serve_one(
            listener,
            http_response(
                "404 Not Found",
                "Content-Type: text/plain\r\n",
                b"error body",
            ),
        );
        let completion = fetch_with_resolver(
            &test_url(address, "/missing"),
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with(b"GET /missing HTTP/1.1\r\n")
        );

        assert_eq!(completion.outcome, EffectOutcome::Failed);
        let message = expect_message(&completion);
        assert!(message.contains("http_status: 404"));
        assert!(!message.contains("error body"));
    }

    #[test]
    fn local_http_stream_cap_mime_and_utf8_rejections_are_explicit() {
        let (listener, address) = test_listener();
        let oversized_body = vec![b'x'; RAW_BODY_BYTES + 1];
        let (server, requests) = serve_one(
            listener,
            http_response("200 OK", "Content-Type: text/plain\r\n", &oversized_body),
        );
        let oversized = fetch_with_resolver(
            &test_url(address, "/large"),
            &ProcessCancellation::default(),
            FixedResolver::new(vec![address], ResolutionLog::default()),
        );
        server.join().unwrap();
        requests.recv().unwrap();
        assert_eq!(oversized.outcome, EffectOutcome::Failed);
        assert!(expect_message(&oversized).contains("raw response body exceeds the 5 MiB limit"));

        for (path, content_type, body, expected) in [
            (
                "/binary",
                "application/octet-stream",
                &b"\x00"[..],
                "MIME type",
            ),
            ("/utf8", "text/plain", &b"\xff"[..], "valid UTF-8"),
        ] {
            let (listener, address) = test_listener();
            let headers = format!("Content-Type: {content_type}\r\nContent-Length: 1\r\n");
            let (server, requests) = serve_one(listener, http_response("200 OK", &headers, body));
            let completion = fetch_with_resolver(
                &test_url(address, path),
                &ProcessCancellation::default(),
                FixedResolver::new(vec![address], ResolutionLog::default()),
            );
            server.join().unwrap();
            requests.recv().unwrap();
            assert_eq!(completion.outcome, EffectOutcome::Failed, "{path}");
            assert!(expect_message(&completion).contains(expected), "{path}");
        }
    }

    #[test]
    fn local_http_post_send_cancellation_is_unknown_and_is_not_retried() {
        let (listener, address) = test_listener();
        let observer = listener.try_clone().unwrap();
        let (request_seen_tx, request_seen_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let server = thread::spawn(move || {
            let (mut stream, _) = accept_within(&listener);
            let request = read_request(&mut stream);
            let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 64\r\nConnection: keep-alive\r\n\r\n";
            let _ = stream.write_all(response);
            let _ = stream.flush();
            request_seen_tx.send(request).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            let _ = stream.shutdown(Shutdown::Both);
        });

        let cancellation = ProcessCancellation::default();
        let observed = ResolutionLog::default();
        let resolver = FixedResolver::new(vec![address], observed.clone());
        let url = test_url(address, "/cancel");
        let cancellation_for_fetch = cancellation.clone();
        let (completion_tx, completion_rx) = mpsc::sync_channel(0);
        let fetch_thread = thread::spawn(move || {
            completion_tx
                .send(fetch_with_resolver(&url, &cancellation_for_fetch, resolver))
                .unwrap();
        });

        let request = request_seen_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("server received the GET before cancellation");
        cancellation.cancel();
        let quick_result = completion_rx.recv_timeout(Duration::from_secs(2));
        let cancellation_unblocked = quick_result.is_ok();
        release_tx.send(()).unwrap();
        let completion = quick_result
            .unwrap_or_else(|_| completion_rx.recv_timeout(Duration::from_secs(3)).unwrap());
        fetch_thread.join().unwrap();
        server.join().unwrap();

        assert!(request.starts_with(b"GET /cancel HTTP/1.1\r\n"));
        assert!(
            cancellation_unblocked,
            "socket cancellation should unblock body read"
        );
        assert_eq!(completion.outcome, EffectOutcome::OutcomeUnknown);
        expect_message(&completion);
        assert_eq!(observed.snapshot(), vec![vec![address]]);
        assert!(
            matches!(observer.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn public_resolver_rejects_a_mixed_public_and_private_answer_set() {
        let public: SocketAddr = "1.1.1.1:443".parse().unwrap();
        let private: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let observed = ResolutionLog::default();
        let resolver =
            PublicAddressResolver::new(FixedResolver::new(vec![public, private], observed.clone()));
        let uri: Uri = "http://fixture.test/".parse().unwrap();
        let config = Agent::config_builder().proxy(None).build();
        let timeout = NextTimeout {
            after: ureq::unversioned::transport::time::Duration::from_secs(1),
            reason: ureq::Timeout::Resolve,
        };

        let error = resolver.resolve(&uri, &config, timeout).unwrap_err();
        assert!(matches!(
            error,
            UreqError::Io(ref error) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(observed.snapshot(), vec![vec![public, private]]);
    }

    #[test]
    fn pre_send_public_address_denial_is_explicit_without_raw_error_text() {
        let raw_error = "private resolver detail must not be exposed";
        let error = UreqError::Io(io::Error::new(io::ErrorKind::PermissionDenied, raw_error));

        let completion = transport_failure(
            "https://fixture.test/",
            error,
            false,
            &ProcessCancellation::default(),
        );

        assert_eq!(completion.outcome, EffectOutcome::Failed);
        let message = expect_message(&completion);
        assert!(message.contains("public-address-policy denied"));
        assert!(!message.contains(raw_error));
    }

    #[test]
    fn cancellation_and_timeout_do_not_return_a_document() {
        let cancellation = ProcessCancellation::default();
        cancellation.cancel();
        let cancelled = fetch_with_resolver(
            "http://fixture.test/",
            &cancellation,
            FixedResolver::new(Vec::new(), ResolutionLog::default()),
        );
        assert_eq!(cancelled.outcome, EffectOutcome::Cancelled);
        expect_message(&cancelled);

        let timeout = transport_failure(
            "http://fixture.test/",
            UreqError::Timeout(ureq::Timeout::Global),
            false,
            &ProcessCancellation::default(),
        );
        assert_eq!(timeout.outcome, EffectOutcome::TimedOut);
        expect_message(&timeout);
    }

    fn expect_document(completion: &FetchCompletion) -> &FetchedDocument {
        match &completion.content {
            FetchContent::Document(document) => document,
            FetchContent::Message(message) => panic!("expected a document, got: {message}"),
        }
    }

    fn expect_message(completion: &FetchCompletion) -> &str {
        match &completion.content {
            FetchContent::Message(message) => message,
            FetchContent::Document(_) => panic!("expected a message, got a document"),
        }
    }

    #[derive(Debug, Clone, Default)]
    struct ResolutionLog(Arc<Mutex<Vec<Vec<SocketAddr>>>>);

    impl ResolutionLog {
        fn snapshot(&self) -> Vec<Vec<SocketAddr>> {
            self.0.lock().unwrap().clone()
        }
    }

    #[derive(Debug, Clone)]
    struct FixedResolver {
        addresses: Vec<SocketAddr>,
        observed: ResolutionLog,
    }

    impl FixedResolver {
        fn new(addresses: Vec<SocketAddr>, observed: ResolutionLog) -> Self {
            Self {
                addresses,
                observed,
            }
        }
    }

    impl Resolver for FixedResolver {
        fn resolve(
            &self,
            _uri: &Uri,
            _config: &Config,
            _timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, UreqError> {
            self.observed.0.lock().unwrap().push(self.addresses.clone());
            let mut resolved = ResolvedSocketAddrs::from_fn(|_| {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            });
            for address in &self.addresses {
                resolved.push(*address);
            }
            Ok(resolved)
        }
    }

    fn test_listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    fn test_url(address: SocketAddr, path: &str) -> String {
        format!("http://fixture.test:{}{path}", address.port())
    }

    fn accept_within(listener: &TcpListener) -> (TcpStream, SocketAddr) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok(connection) => return connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out accepting fixture request"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("fixture listener failed: {error}"),
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = Vec::new();
        loop {
            let mut line = Vec::new();
            let read = reader.read_until(b'\n', &mut line).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&line);
            assert!(request.len() <= RESPONSE_HEADER_BYTES);
            if line == b"\r\n" {
                break;
            }
        }
        request
    }

    fn http_response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut response =
            format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n").into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn serve_one(
        listener: TcpListener,
        response: Vec<u8>,
    ) -> (thread::JoinHandle<()>, mpsc::Receiver<Vec<u8>>) {
        let (request_tx, request_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut stream, _) = accept_within(&listener);
            let request = read_request(&mut stream);
            request_tx.send(request).unwrap();
            let _ = stream.write_all(&response);
            let _ = stream.shutdown(Shutdown::Write);
        });
        (server, request_rx)
    }

    fn serve_redirect(
        listener: TcpListener,
        address: SocketAddr,
    ) -> (
        thread::JoinHandle<()>,
        mpsc::Receiver<Vec<u8>>,
        mpsc::Sender<()>,
    ) {
        let (request_tx, request_rx) = mpsc::sync_channel(2);
        let (stop_tx, stop_rx) = mpsc::channel();
        let redirect = format!("Location: {}\r\n", test_url(address, "/second"));
        let server = thread::spawn(move || {
            let (mut stream, _) = accept_within(&listener);
            let request = read_request(&mut stream);
            request_tx.send(request).unwrap();
            let _ = stream.write_all(&http_response("302 Found", &redirect, b""));
            let _ = stream.shutdown(Shutdown::Write);
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut second, _)) => {
                        let request = read_request(&mut second);
                        request_tx.send(request).unwrap();
                        let response = http_response(
                            "200 OK",
                            "Content-Type: text/plain\r\n",
                            b"second request",
                        );
                        let _ = second.write_all(&response);
                        let _ = second.shutdown(Shutdown::Write);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("fixture listener failed: {error}"),
                }
            }
        });
        (server, request_rx, stop_tx)
    }
}
