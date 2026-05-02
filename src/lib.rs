use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use pulldown_cmark::{Event, Options as MarkdownOptions, Parser, Tag};
use regex::{Captures, Regex};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use url::Url;

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckOptions {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub project_base_url: Option<String>,
    #[serde(default)]
    pub ignore_patterns: Vec<IgnorePattern>,
    #[serde(default)]
    pub replacement_patterns: Vec<ReplacementPattern>,
    #[serde(default)]
    pub http_headers: Vec<HttpHeaderRule>,
    #[serde(default)]
    pub timeout: Option<String>,
    #[serde(default)]
    pub ignore_disable: bool,
    #[serde(default)]
    pub retry_on429: bool,
    #[serde(default)]
    pub retry_count: Option<usize>,
    #[serde(default)]
    pub fallback_retry_delay: Option<String>,
    #[serde(default)]
    pub alive_status_codes: Option<Vec<u16>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IgnorePattern {
    pub pattern: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReplacementPattern {
    pub pattern: String,
    pub replacement: String,
    #[serde(default)]
    pub global: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpHeaderRule {
    pub urls: Vec<String>,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkStatus {
    Alive,
    Dead,
    Ignored,
    Error,
}

impl LinkStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Ignored => "ignored",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkCheckResult {
    pub link: String,
    pub status_code: u16,
    pub err: Option<String>,
    pub status: LinkStatus,
}

impl LinkCheckResult {
    fn new(link: impl Into<String>, status_code: u16, status: LinkStatus) -> Self {
        Self {
            link: link.into(),
            status_code,
            err: None,
            status,
        }
    }

    fn with_err(
        link: impl Into<String>,
        status_code: u16,
        status: LinkStatus,
        err: impl Into<String>,
    ) -> Self {
        Self {
            link: link.into(),
            status_code,
            err: Some(err.into()),
            status,
        }
    }
}

#[derive(Clone)]
struct PreparedOptions {
    opts: CheckOptions,
    client: Client,
    alive_codes: HashSet<u16>,
}

pub async fn check_markdown(
    markdown: &str,
    opts: CheckOptions,
) -> anyhow::Result<Vec<LinkCheckResult>> {
    check_markdown_internal(markdown, opts, None).await
}

pub async fn check_markdown_with_progress<F>(
    markdown: &str,
    opts: CheckOptions,
    mut progress: F,
) -> anyhow::Result<Vec<LinkCheckResult>>
where
    F: FnMut(usize, usize),
{
    check_markdown_internal(markdown, opts, Some(&mut progress)).await
}

async fn check_markdown_internal(
    markdown: &str,
    opts: CheckOptions,
    mut progress: Option<&mut dyn FnMut(usize, usize)>,
) -> anyhow::Result<Vec<LinkCheckResult>> {
    let markdown = if opts.ignore_disable {
        markdown.to_owned()
    } else {
        strip_disabled_regions(markdown)
    };
    let links = extract_links(&markdown);
    let sections = extract_sections(&markdown);
    let timeout = parse_duration(opts.timeout.as_deref()).unwrap_or(Duration::from_secs(10));
    let client = Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?;
    let alive_codes = opts
        .alive_status_codes
        .clone()
        .unwrap_or_else(|| vec![200])
        .into_iter()
        .collect();
    let prepared = PreparedOptions {
        opts,
        client,
        alive_codes,
    };

    let total = links.len();
    let mut checks = stream::iter(links.into_iter().enumerate())
        .map(|(idx, link)| {
            let prepared = prepared.clone();
            let sections = sections.clone();
            async move { (idx, check_link(link, &sections, prepared).await) }
        })
        .buffer_unordered(2);

    let mut completed = 0;
    let mut results = Vec::with_capacity(total);
    while let Some(result) = checks.next().await {
        completed += 1;
        if let Some(progress) = progress.as_deref_mut() {
            progress(completed, total);
        }
        results.push(result);
    }

    results.sort_by_key(|(idx, _)| *idx);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

pub fn extract_links(markdown: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut image_links = Vec::new();
    let mut seen = HashSet::new();
    let mut parser_options = MarkdownOptions::empty();
    parser_options.insert(MarkdownOptions::ENABLE_TABLES);
    parser_options.insert(MarkdownOptions::ENABLE_TASKLISTS);

    for event in Parser::new_ext(markdown, parser_options) {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                push_unique(&mut links, &mut seen, dest_url.to_string());
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                image_links.push(dest_url.to_string());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                for href in extract_html_hrefs(&html) {
                    push_unique(&mut links, &mut seen, href);
                }
            }
            _ => {}
        }
    }

    for link in image_links {
        push_unique(&mut links, &mut seen, link);
    }

    links
}

fn push_unique(links: &mut Vec<String>, seen: &mut HashSet<String>, link: String) {
    if seen.insert(link.clone()) {
        links.push(link);
    }
}

fn extract_html_hrefs(html: &str) -> Vec<String> {
    let href_re =
        Regex::new(r#"(?is)<a\b[^>]*?\bhref=["']([^"']+)["'][^>]*?>"#).expect("valid href regex");
    href_re
        .captures_iter(html)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

fn strip_disabled_regions(markdown: &str) -> String {
    let disable =
        Regex::new(r"<!--[ \t]+markdown-link-check-disable[ \t]+-->").expect("valid regex");
    let enable = Regex::new(r"<!--[ \t]+markdown-link-check-enable[ \t]+-->").expect("valid regex");
    let disable_next = Regex::new(r"<!--[ \t]+markdown-link-check-disable-next-line[ \t]+-->")
        .expect("valid regex");
    let disable_line =
        Regex::new(r"<!--[ \t]+markdown-link-check-disable-line[ \t]+-->").expect("valid regex");

    let mut output = String::new();
    let mut disabled = false;
    let mut skip_next = false;

    for line in markdown.split_inclusive('\n') {
        if skip_next {
            skip_next = false;
            continue;
        }
        if disable_line.is_match(line) {
            continue;
        }
        if disable_next.is_match(line) {
            skip_next = true;
            continue;
        }
        if disabled {
            if enable.is_match(line) {
                disabled = false;
            }
            continue;
        }
        if disable.is_match(line) {
            disabled = true;
            continue;
        }
        output.push_str(line);
    }

    output
}

pub fn extract_sections(markdown: &str) -> Vec<String> {
    let without_code = remove_fenced_code_blocks(markdown);
    let mut sections = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let heading_link_re = Regex::new(r#"\[(.+)\]\(((?:\.?/|https?://|#)[\w\d./?=#-]+)\)"#)
        .expect("valid heading link regex");
    let leading_heading_re = Regex::new(r"^#+\s*").expect("valid heading regex");
    let invalid_re = Regex::new(r"[^\p{L}\p{Nd}\p{Nl}\s_\-`]").expect("valid cleanup regex");
    let whitespace_re = Regex::new(r"\s").expect("valid whitespace regex");

    for line in without_code.lines() {
        if !line.starts_with('#') || !line.contains(' ') {
            continue;
        }

        let cleaned_link_text = heading_link_re.replace(line, "$1");
        let lower = cleaned_link_text.to_lowercase();
        let no_prefix = leading_heading_re.replace(&lower, "");
        let no_invalid = invalid_re.replace_all(&no_prefix, "");
        let no_backticks = no_invalid.replace('`', "");
        let dashed = whitespace_re.replace_all(&no_backticks, "-");
        let encoded = utf8_percent_encode(&dashed, PATH_SEGMENT_ENCODE_SET).to_string();
        let count = counts.entry(encoded.clone()).or_insert(0);
        if *count == 0 {
            sections.push(encoded);
        } else {
            sections.push(format!("{encoded}-{count}"));
        }
        *count += 1;
    }

    sections.extend(extract_html_sections(markdown));
    sections
}

fn extract_html_sections(markdown: &str) -> Vec<String> {
    let markdown = remove_inline_code(&remove_html_comments(&remove_fenced_code_blocks(markdown)));
    let id_re =
        Regex::new(r#"(?is)<[^\s>]+[^>]*?\bid=["']([^"']*?)["'][^>]*?>"#).expect("valid id regex");
    let name_re =
        Regex::new(r#"(?is)<a\b[^>]*?\bname=["']([^"']*?)["'][^>]*?>"#).expect("valid name regex");

    id_re
        .captures_iter(&markdown)
        .chain(name_re.captures_iter(&markdown))
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

fn remove_fenced_code_blocks(markdown: &str) -> String {
    Regex::new(r"(?ms)^```.*?^```$")
        .expect("valid fenced code regex")
        .replace_all(markdown, "")
        .to_string()
}

fn remove_html_comments(markdown: &str) -> String {
    Regex::new(r"(?s)<!--.*?-->")
        .expect("valid html comment regex")
        .replace_all(markdown, "")
        .to_string()
}

fn remove_inline_code(markdown: &str) -> String {
    let mut output = String::new();
    let mut chars = markdown.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '`' || is_escaped(markdown, idx) {
            output.push(ch);
            continue;
        }

        for (end_idx, end_ch) in chars.by_ref() {
            if end_ch == '`' && !is_escaped(markdown, end_idx) {
                break;
            }
        }
    }
    output
}

fn is_escaped(s: &str, byte_idx: usize) -> bool {
    let mut count = 0;
    for ch in s[..byte_idx].chars().rev() {
        if ch == '\\' {
            count += 1;
        } else {
            break;
        }
    }
    count % 2 == 1
}

async fn check_link(
    link: String,
    sections: &[String],
    prepared: PreparedOptions,
) -> LinkCheckResult {
    if should_ignore(&link, &prepared.opts.ignore_patterns) {
        return LinkCheckResult::new(link, 0, LinkStatus::Ignored);
    }

    let link = apply_replacements(&link, &prepared.opts);

    if let Some(section_link) = section_link_for(&link, prepared.opts.base_url.as_deref()) {
        let section = section_link.trim_start_matches('#');
        let encoded_section = utf8_percent_encode(section, PATH_SEGMENT_ENCODE_SET).to_string();
        let alive = sections
            .iter()
            .any(|candidate| candidate == section || candidate == &encoded_section);
        let status_code = if alive { 200 } else { 404 };
        let status = if alive {
            LinkStatus::Alive
        } else {
            LinkStatus::Dead
        };
        return LinkCheckResult::new(section_link, status_code, status);
    }

    let resolved = match resolve_link(&link, prepared.opts.base_url.as_deref()) {
        Ok(resolved) => resolved,
        Err(err) => return LinkCheckResult::with_err(link, 500, LinkStatus::Error, err),
    };

    match resolved.scheme() {
        "http" | "https" => check_http_url(&link, resolved, prepared).await,
        "file" => check_file_url(&link, &resolved),
        "mailto" => check_mailto(&link),
        scheme => LinkCheckResult::with_err(
            link,
            500,
            LinkStatus::Error,
            format!("unsupported protocol: {scheme}"),
        ),
    }
}

fn should_ignore(link: &str, patterns: &[IgnorePattern]) -> bool {
    patterns.iter().any(|pattern| {
        Regex::new(&pattern.pattern)
            .map(|regex| regex.is_match(link))
            .unwrap_or(false)
    })
}

fn apply_replacements(link: &str, opts: &CheckOptions) -> String {
    let mut link = link.to_owned();
    for replacement in &opts.replacement_patterns {
        let Ok(regex) = Regex::new(&replacement.pattern) else {
            continue;
        };
        let replacement_value = convert_js_named_groups(&perform_special_replacements(
            &replacement.replacement,
            opts,
        ));
        link = if replacement.global {
            regex
                .replace_all(&link, replacement_value.as_str())
                .to_string()
        } else {
            regex.replace(&link, replacement_value.as_str()).to_string()
        };
    }
    link
}

fn convert_js_named_groups(replacement: &str) -> String {
    Regex::new(r"\$<([A-Za-z_][A-Za-z0-9_]*)>")
        .expect("valid named group regex")
        .replace_all(replacement, |caps: &Captures<'_>| format!("${}", &caps[1]))
        .to_string()
}

fn perform_special_replacements(replacement: &str, opts: &CheckOptions) -> String {
    let mut output = replacement.replace(
        "{{BASEURL}}",
        opts.project_base_url.as_deref().unwrap_or_default(),
    );
    let env_re = Regex::new(r"\{\{env\.([a-zA-Z0-9\-_]+)\}\}").expect("valid env regex");
    while let Some(caps) = env_re.captures(&output) {
        let whole = caps.get(0).expect("whole match").as_str();
        let name = caps.get(1).expect("env name").as_str();
        let value = std::env::var(name).unwrap_or_default();
        output = output.replacen(whole, &value, 1);
    }
    output
}

fn section_link_for(link: &str, base_url: Option<&str>) -> Option<String> {
    if link.starts_with('#') {
        return Some(link.to_owned());
    }

    let base_url = base_url?;
    if !link.starts_with(base_url) {
        return None;
    }
    let rest = &link[base_url.len()..];
    let hash_idx = rest.find('#')?;
    if rest[..hash_idx].chars().all(|ch| ch == '/') {
        return Some(rest[hash_idx..].to_owned());
    }
    None
}

fn resolve_link(link: &str, base_url: Option<&str>) -> Result<Url, String> {
    if let Ok(url) = Url::parse(link) {
        return Ok(url);
    }

    if let Some(base_url) = base_url {
        let mut base = base_url.to_owned();
        if !base.ends_with('/')
            && (base.starts_with("file://")
                || base.starts_with("http://")
                || base.starts_with("https://"))
        {
            base.push('/');
        }
        let base = Url::parse(&base).map_err(|err| format!("invalid baseUrl {base}: {err}"))?;
        return base.join(link).map_err(|err| err.to_string());
    }

    let path = PathBuf::from(link);
    Url::from_file_path(path).map_err(|_| "relative link has no baseUrl".to_owned())
}

async fn check_http_url(link: &str, url: Url, prepared: PreparedOptions) -> LinkCheckResult {
    let headers = headers_for(link, &prepared.opts);
    let retry_count = prepared.opts.retry_count.unwrap_or(2);
    let fallback_delay = parse_duration(prepared.opts.fallback_retry_delay.as_deref())
        .unwrap_or(Duration::from_secs(60));
    let mut attempts = 0;

    loop {
        let response =
            request_url(&prepared.client, Method::HEAD, url.clone(), headers.clone()).await;
        let response = match response {
            Ok(response) if response.status() == StatusCode::METHOD_NOT_ALLOWED => {
                request_url(&prepared.client, Method::GET, url.clone(), headers.clone()).await
            }
            other => other,
        };

        match response {
            Ok(response) => {
                let status = response.status();
                if status == StatusCode::TOO_MANY_REQUESTS
                    && prepared.opts.retry_on429
                    && attempts < retry_count
                {
                    attempts += 1;
                    let delay = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_retry_after)
                        .unwrap_or(fallback_delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }

                let status_code = status.as_u16();
                let link_status = if prepared.alive_codes.contains(&status_code) {
                    LinkStatus::Alive
                } else {
                    LinkStatus::Dead
                };
                return LinkCheckResult::new(link, status_code, link_status);
            }
            Err(err)
                if err.is_redirect()
                    || err.is_connect()
                    || err.is_timeout()
                    || err.is_request() =>
            {
                return LinkCheckResult::with_err(link, 0, LinkStatus::Dead, err.to_string());
            }
            Err(err) => {
                return LinkCheckResult::with_err(link, 500, LinkStatus::Error, err.to_string());
            }
        }
    }
}

async fn request_url(
    client: &Client,
    method: Method,
    url: Url,
    headers: HeaderMap,
) -> reqwest::Result<reqwest::Response> {
    client.request(method, url).headers(headers).send().await
}

fn headers_for(link: &str, opts: &CheckOptions) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for rule in &opts.http_headers {
        if !rule.urls.iter().any(|url| link.starts_with(url)) {
            continue;
        }
        for (name, value) in &rule.headers {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            let value = perform_special_replacements(value, opts);
            let Ok(value) = HeaderValue::from_str(&value) else {
                continue;
            };
            headers.insert(name, value);
        }
    }
    headers
}

fn check_file_url(link: &str, url: &Url) -> LinkCheckResult {
    match url.to_file_path() {
        Ok(path) if path.exists() => LinkCheckResult::new(link, 200, LinkStatus::Alive),
        Ok(_) => LinkCheckResult::new(link, 404, LinkStatus::Dead),
        Err(_) => LinkCheckResult::new(link, 400, LinkStatus::Dead),
    }
}

fn check_mailto(link: &str) -> LinkCheckResult {
    let value = link
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or_default()
        .split_once('?')
        .map(|(addr, _)| addr)
        .unwrap_or_else(|| {
            link.split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or_default()
        });

    let recipients: Vec<&str> = value.split(',').collect();
    let alive =
        !recipients.is_empty() && recipients.iter().all(|recipient| is_valid_email(recipient));
    if alive {
        LinkCheckResult::new(link, 200, LinkStatus::Alive)
    } else {
        LinkCheckResult::new(link, 400, LinkStatus::Dead)
    }
}

fn is_valid_email(email: &str) -> bool {
    let email = email.trim();
    let mut parts = email.split('@');
    let Some(local) = parts.next() else {
        return false;
    };
    let Some(domain) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return false;
    }
    domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn parse_duration(input: Option<&str>) -> Option<Duration> {
    let input = input?.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(ms) = input.parse::<u64>() {
        return Some(Duration::from_millis(ms));
    }

    let number_part = input.trim_end_matches(|ch: char| ch.is_ascii_alphabetic());
    let unit_part = &input[number_part.len()..];
    let value = number_part.parse::<u64>().ok()?;
    match unit_part {
        "ms" => Some(Duration::from_millis(value)),
        "s" => Some(Duration::from_secs(value)),
        "m" => Some(Duration::from_secs(value * 60)),
        "" => Some(Duration::from_millis(value)),
        _ => None,
    }
}

fn parse_retry_after(input: &str) -> Option<Duration> {
    let input = input.trim();
    if let Ok(seconds) = input.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    parse_duration(Some(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn extracts_markdown_links_and_deduplicates() {
        let links =
            extract_links("[a](http://example.com)\n![a](img.png)\n[a](http://example.com)");
        assert_eq!(links, vec!["http://example.com", "img.png"]);
    }

    #[test]
    fn strips_disable_comments() {
        let markdown =
            "[a](ok)\n<!-- markdown-link-check-disable-next-line -->\n[a](skip)\n[a](keep)";
        assert_eq!(
            extract_links(&strip_disabled_regions(markdown)),
            vec!["ok", "keep"]
        );
    }

    #[test]
    fn extracts_github_style_sections() {
        let sections = extract_sections(include_str!("../test/hash-links.md"));
        assert!(sections.contains(&"foo".to_owned()));
        assert!(sections.contains(&"header-with-german-umlaut-%C3%B6".to_owned()));
        assert!(sections.contains(&"l-is-the-package-in-the-linux-distro-base-image".to_owned()));
        assert!(sections.contains(&"tomato_id".to_owned()));
        assert!(!sections.contains(&"tomato_code".to_owned()));
    }

    #[test]
    fn applies_special_and_named_group_replacements() {
        let opts = CheckOptions {
            project_base_url: Some("file:///repo".to_owned()),
            replacement_patterns: vec![
                ReplacementPattern {
                    pattern: "^/".to_owned(),
                    replacement: "{{BASEURL}}/".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "folder/(?<filename>.*)".to_owned(),
                    replacement: "$<filename>".to_owned(),
                    global: false,
                },
            ],
            ..CheckOptions::default()
        };
        assert_eq!(
            apply_replacements("/test/folder/hello.jpg", &opts),
            "file:///repo/test/hello.jpg"
        );
    }

    #[tokio::test]
    async fn checks_http_links_and_get_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let mut stream = stream.expect("incoming stream");
                let mut buf = [0_u8; 1024];
                let n = stream.read(&mut buf).expect("read request");
                let request = String::from_utf8_lossy(&buf[..n]);
                let line = request.lines().next().unwrap_or_default();
                let response = if line.starts_with("HEAD /ok ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if line.starts_with("HEAD /nohead ") {
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if line.starts_with("GET /nohead ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });

        let markdown = format!("[ok](http://{addr}/ok)\n[nohead](http://{addr}/nohead)");
        let results = check_markdown(&markdown, CheckOptions::default())
            .await
            .expect("check markdown");

        server.join().expect("server thread");
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|result| result.status == LinkStatus::Alive)
        );
        assert!(results.iter().all(|result| result.status_code == 200));
    }
}
