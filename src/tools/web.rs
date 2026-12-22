//! `web_fetch`: reads a web page as Markdown.

use std::{net::IpAddr, path::Path, sync::LazyLock, time::Duration};

use async_trait::async_trait;
use futures_util::StreamExt;
use regex::Regex;
use reqwest::{Client, Url, header, redirect::Policy};
use serde_json::{Value, json};

use super::{
    Tool, ToolContext, ToolOutput,
    files::{image, image_type, size},
    output::{MAX_BYTES, MAX_LINES, head},
    text_arg,
};
use crate::{
    permissions::Access,
    types::{ResultContent, ToolSpec},
    util::random_id,
};

const MAX_DOWNLOAD: usize = 20 * 1024 * 1024;

pub struct WebFetch;

fn parse_url(input: &Value) -> Result<Url, String> {
    let text = text_arg(input, "url").trim();
    let url = Url::parse(text)
        .or_else(|_| Url::parse(&format!("https://{text}")))
        .map_err(|error| format!("\"{text}\" is not a valid address: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("only http and https addresses can be fetched".into());
    }
    Ok(url)
}

#[async_trait]
impl Tool for WebFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetches a web address and returns the page as Markdown, or text and JSON as they are. Images are shown. Long pages are cut, and the result names a file with the full text. It cannot log in and does not run scripts. Fetch only addresses that the user gave you or that you found, not ones you made up.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"],
                "additionalProperties": false,
            }),
        }
    }

    fn prepare(&self, mut input: Value) -> Value {
        if let Some(object) = input.as_object_mut() {
            object.shift_remove("prompt");
        }
        input
    }

    fn access(&self, input: &Value, _: &Path) -> Result<Access, String> {
        let url = parse_url(input)?;
        Ok(Access::Fetch { host: url.host_str().unwrap_or("").to_owned() })
    }

    fn title(&self, input: &Value, _: &Path) -> String {
        text_arg(input, "url").to_owned()
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let url = match parse_url(&input) {
            Ok(url) => url,
            Err(error) => return ToolOutput::error(error),
        };
        let fetch = fetch(url, cx);
        tokio::select! {
            result = fetch => result.unwrap_or_else(ToolOutput::error),
            () = cx.cancel.cancelled() => ToolOutput::error("The user stopped the request."),
        }
    }
}

static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .user_agent(concat!("vh/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        // The user approved one host, so only redirects within it are followed.
        .redirect(Policy::custom(|attempt| {
            let first = attempt.previous().first().and_then(Url::host_str).map(str::to_owned);
            if attempt.url().host_str() != first.as_deref() {
                attempt.stop()
            } else if attempt.previous().len() > 10 {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
});

/// Cloud machines give out credentials at addresses like these.
fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => {
            ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_link_local())
                || ip.segments()[..2] == [0xfd00, 0x0ec2]
        }
    }
}

async fn fetch(url: Url, cx: &ToolContext) -> Result<ToolOutput, String> {
    let client = CLIENT.as_ref().map_err(|error| format!("Cannot fetch anything: {error}"))?;
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']).to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|error| format!("Cannot find {host}: {error}"))?;
    if addresses.into_iter().any(|address| is_link_local(address.ip())) {
        return Err(format!("{host} is a link-local address, which is not fetched."));
    }
    let explain = |error: reqwest::Error| {
        let mut text = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            text = cause.to_string();
            source = cause.source();
        }
        format!("Cannot fetch {url}: {text}")
    };
    let response = client
        .get(url.clone())
        .header(header::ACCEPT, "text/html, text/markdown, text/plain, application/json, */*;q=0.5")
        .send()
        .await
        .map_err(explain)?;
    let status = response.status();
    if status.is_redirection() {
        let target = response.headers().get(header::LOCATION).and_then(|value| value.to_str().ok());
        let target = target.and_then(|target| response.url().join(target).ok());
        return Err(match target {
            Some(target) => format!(
                "{url} redirects to another host: {target}. Fetch that address if you want it."
            ),
            None => format!("{url} answered {status} without saying where to go."),
        });
    }
    let kind = response.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok());
    let kind = kind.unwrap_or("").to_ascii_lowercase();
    let address = response.url().clone();
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        body.extend_from_slice(&chunk.map_err(explain)?);
        if body.len() > MAX_DOWNLOAD {
            return Err(format!("{url} is larger than {}.", size(MAX_DOWNLOAD)));
        }
    }
    let mut output = show(&address, &kind, &body, cx)?;
    if !status.is_success() {
        output.is_error = true;
        output.content.insert(0, ResultContent::text(format!("The server answered {status}.")));
    }
    Ok(output)
}

fn show(url: &Url, kind: &str, body: &[u8], cx: &ToolContext) -> Result<ToolOutput, String> {
    if image_type(body).is_some() && cx.images {
        let source = image(body).map_err(|reason| format!("Cannot show {url}: {reason}."))?;
        let content = vec![ResultContent::text(url.as_str()), ResultContent::Image { source }];
        return Ok(ToolOutput { content, ..ToolOutput::default() });
    }
    let save = |name: String, bytes: &[u8]| -> Result<String, String> {
        let path = cx.logs.join(name);
        std::fs::create_dir_all(&cx.logs)
            .and_then(|()| std::fs::write(&path, bytes))
            .map_err(|error| format!("Cannot write {}: {error}", path.display()))?;
        Ok(path.display().to_string())
    };
    if body[..body.len().min(8192)].contains(&0) {
        let extension = url.path().rsplit_once('.').map_or("bin", |(_, extension)| extension);
        let extension =
            if extension.chars().all(char::is_alphanumeric) { extension } else { "bin" };
        let path = save(format!("web-{}.{extension}", random_id(8)), body)?;
        return Ok(ToolOutput::text(format!(
            "{url} is not text ({kind}, {}). It was saved as {path}.",
            size(body.len())
        )));
    }
    let text = String::from_utf8_lossy(body);
    let is_html = kind.contains("html") || (kind.is_empty() && text.trim_start().starts_with('<'));
    let text = if is_html { to_markdown(&text) } else { text.into_owned() };
    let text = text.trim();
    if text.is_empty() {
        return Ok(ToolOutput::text(format!("{url} has no readable text.")));
    }
    let part = head(text, MAX_LINES, MAX_BYTES);
    if part.is_whole() {
        return Ok(ToolOutput::text(format!("{url}\n\n{text}")));
    }
    let path = save(format!("web-{}.md", random_id(8)), text.as_bytes())?;
    Ok(ToolOutput::text(format!(
        "{url}\n\n{}\n\n[Showing lines 1-{} of {}. The full text is in {path}.]",
        part.text, part.lines, part.total_lines
    )))
}

fn to_markdown(html: &str) -> String {
    static TITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid"));
    static BLANK_LINES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\n[ \t]*(\n[ \t]*){2,}").expect("valid"));
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["head", "script", "style", "noscript", "iframe", "svg", "template"])
        .build();
    let text = converter.convert(html).unwrap_or_else(|_| html.to_owned());
    let text = BLANK_LINES.replace_all(&text, "\n\n");
    let title = TITLE.captures(html).map(|found| found[1].trim().to_owned());
    match title {
        Some(title) if !title.is_empty() => format!("Title: {}\n\n{text}", unescape(&title)),
        _ => text.into_owned(),
    }
}

/// Reads the character references that are common in titles.
fn unescape(text: &str) -> String {
    let named = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&nbsp;", " ")];
    let text = named.iter().fold(text.to_owned(), |text, (name, plain)| text.replace(name, plain));
    text.replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::tools::testing::fixture;

    async fn serve(answers: Vec<(&'static str, &'static str, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (status, headers, body) in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
            }
        });
        address
    }

    #[tokio::test]
    async fn pages_become_markdown() {
        let html = "<html><head><title>A &amp; B</title><style>x{}</style></head><body><h1>Hi</h1><p>See <a href='/x'>this</a>.</p><script>bad()</script></body></html>";
        let url = serve(vec![("200 OK", "content-type: text/html\r\n", html.into())]).await;
        let output = fixture().run(&WebFetch, json!({"url": url})).await;
        let text = output.plain();
        assert!(text.contains("Title: A & B\n\n# Hi\n\nSee [this](/x)."), "{text}");
        assert!(!text.contains("bad()") && !output.is_error);
    }

    #[tokio::test]
    async fn stays_on_the_approved_host() {
        let url = serve(vec![
            ("302 Found", "location: /next\r\n", vec![]),
            ("302 Found", "location: http://example.invalid/x\r\n", vec![]),
        ])
        .await;
        let output = fixture().run(&WebFetch, json!({"url": url})).await;
        assert!(output.is_error && output.plain().contains("http://example.invalid/x"));
        let metadata = json!({"url": "http://169.254.169.254/latest"});
        let output = fixture().run(&WebFetch, metadata).await;
        assert!(output.is_error && output.plain().contains("link-local"), "{}", output.plain());
    }

    #[tokio::test]
    async fn errors_and_long_pages_are_explained() {
        let f = fixture();
        let long = "line\n".repeat(3000);
        let url = serve(vec![
            ("404 Not Found", "content-type: text/plain\r\n", b"gone".to_vec()),
            ("200 OK", "content-type: text/plain\r\n", long.clone().into()),
            ("200 OK", "content-type: application/zip\r\n", b"PK\0\0".to_vec()),
        ])
        .await;
        let output = f.run(&WebFetch, json!({"url": url})).await;
        assert!(
            output.is_error && output.plain().starts_with("The server answered 404 Not Found.")
        );
        let output = f.run(&WebFetch, json!({"url": url})).await.plain();
        let path = output.split("The full text is in ").nth(1).unwrap().trim_end_matches(".]");
        assert_eq!(std::fs::read_to_string(path).unwrap(), long.trim());
        let output = f.run(&WebFetch, json!({"url": url})).await.plain();
        assert!(output.contains("is not text"), "{output}");
    }

    #[test]
    fn addresses_without_a_scheme_use_https() {
        let host = |url: &str| WebFetch.access(&json!({"url": url}), Path::new("/"));
        assert_eq!(host("docs.rs/tokio"), Ok(Access::Fetch { host: "docs.rs".into() }));
        assert!(host("file:///etc/passwd").is_err());
    }
}
