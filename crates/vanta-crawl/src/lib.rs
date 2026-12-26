#![forbid(unsafe_code)]

use dom_smoothie::Readability;
use lol_html::{HtmlRewriter, Settings, element, text};
use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use url::Url;
use vanta_policy::{EgressPolicy, EgressTarget};
use vanta_proto::{ErrorCode, VantaError};

const DEFAULT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ScrapeOptions {
    pub timeout_ms: u64,
    pub include_html: bool,
    pub include_links: bool,
    pub user_agent: Option<String>,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            include_html: false,
            include_links: true,
            user_agent: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PageMetadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub canonical: Option<String>,
    pub og_title: Option<String>,
    pub og_image: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrapeResult {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub markdown: String,
    pub readability_html: Option<String>,
    pub html: Option<String>,
    pub metadata: PageMetadata,
    pub links: Vec<String>,
    pub word_count: usize,

    pub needs_browser: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MapOptions {
    pub max_urls: usize,
    pub timeout_ms: u64,
    pub include_sitemaps: bool,
    pub include_page_links: bool,
}

impl Default for MapOptions {
    fn default() -> Self {
        Self {
            max_urls: 500,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            include_sitemaps: true,
            include_page_links: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapResult {
    pub origin: String,
    pub urls: Vec<String>,
    pub sitemap_urls_found: usize,
    pub page_links_found: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CrawlOptions {
    pub max_pages: usize,
    pub max_depth: usize,
    pub concurrency: usize,
    pub same_origin: bool,
    pub timeout_ms: u64,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            max_pages: 25,
            max_depth: 2,
            concurrency: 6,
            same_origin: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawledPage {
    pub url: String,
    pub depth: usize,
    pub status: u16,
    pub title: Option<String>,
    pub markdown: String,
    pub word_count: usize,
    pub needs_browser: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawlResult {
    pub start_url: String,
    pub pages: Vec<CrawledPage>,
    pub visited_count: usize,
}

fn build_client(timeout_ms: u64, ua: Option<&str>) -> Result<Client, VantaError> {
    Client::builder()
        .timeout(Duration::from_millis(timeout_ms.clamp(500, 60_000)))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(ua.unwrap_or(DEFAULT_UA))
        .build()
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "HTTP client init failed",
                err.to_string(),
            )
        })
}

async fn check_egress(policy: &EgressPolicy, url: &str) -> Result<(), VantaError> {
    let target = policy.check_url(url)?;
    if let EgressTarget::Name { host, port } = target {
        let addrs = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::NotFound,
                    format!("DNS lookup failed for {host}"),
                    err.to_string(),
                )
            })?;
        let mut any = false;
        for addr in addrs {
            any = true;
            policy.check_resolved_ip(&host, addr.ip())?;
        }
        if !any {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("no DNS records for {host}"),
            ));
        }
    }
    Ok(())
}

async fn fetch_checked(
    client: &Client,
    policy: &EgressPolicy,
    start_url: &str,
) -> Result<(String, u16, String, Vec<u8>), VantaError> {
    let mut current = start_url.to_owned();
    for _ in 0..=5 {
        check_egress(policy, &current).await?;
        let resp = client.get(&current).send().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Timeout,
                format!("GET {current} failed"),
                err.to_string(),
            )
        })?;
        let status = resp.status();
        if status.is_redirection()
            && let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            && let Ok(base) = Url::parse(&current)
            && let Ok(next) = base.join(loc)
        {
            current = next.to_string();
            continue;
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = resp.bytes().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed reading response body",
                err.to_string(),
            )
        })?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "response body exceeds 8 MiB",
            ));
        }
        return Ok((current, status.as_u16(), ct, bytes.to_vec()));
    }
    Err(VantaError::new(
        ErrorCode::LimitExceeded,
        "too many redirects",
    ))
}

pub fn extract_from_html(
    url: &str,
    html: &str,
    include_html: bool,
    include_links: bool,
) -> ScrapeResult {
    let (mut metadata, links) = extract_meta_and_links(url, html, include_links);

    let mut readability_html = None;
    let content_html = if let Ok(mut reader) = Readability::new(html, Some(url), None)
        && let Ok(article) = reader.parse()
    {
        if metadata.title.is_none() && !article.title.is_empty() {
            metadata.title = Some(article.title);
        }
        let clean = article.content.to_string();
        readability_html = Some(clean.clone());
        clean
    } else {
        html.to_owned()
    };

    let markdown = htmd::convert(&content_html).unwrap_or_default();
    let word_count = markdown.split_whitespace().count();
    let needs_browser = detect_js_shell(html, word_count);

    ScrapeResult {
        url: url.to_owned(),
        status: 200,
        content_type: "text/html".to_owned(),
        markdown,
        readability_html,
        html: include_html.then(|| html.to_owned()),
        metadata,
        links,
        word_count,
        needs_browser,
    }
}

pub async fn scrape_url(
    policy: &EgressPolicy,
    url: &str,
    opts: ScrapeOptions,
) -> Result<ScrapeResult, VantaError> {
    let client = build_client(opts.timeout_ms, opts.user_agent.as_deref())?;
    let (final_url, status, ct, bytes) = fetch_checked(&client, policy, url).await?;

    let is_pdf = ct.to_ascii_lowercase().contains("application/pdf") || bytes.starts_with(b"%PDF-");
    if is_pdf {
        let text = pdf_extract::extract_text_from_mem(&bytes).unwrap_or_default();
        let word_count = text.split_whitespace().count();
        return Ok(ScrapeResult {
            url: final_url,
            status,
            content_type: if ct.is_empty() {
                "application/pdf".to_owned()
            } else {
                ct
            },
            markdown: text,
            readability_html: None,
            html: None,
            metadata: PageMetadata::default(),
            links: Vec::new(),
            word_count,
            needs_browser: false,
        });
    }

    let html = String::from_utf8_lossy(&bytes).into_owned();
    let mut res = extract_from_html(&final_url, &html, opts.include_html, opts.include_links);
    res.status = status;
    res.content_type = ct;
    if matches!(status, 403 | 429 | 503) {
        res.needs_browser = true;
    }
    Ok(res)
}

pub async fn map_site(
    policy: &EgressPolicy,
    url: &str,
    opts: MapOptions,
) -> Result<MapResult, VantaError> {
    let parsed = Url::parse(url).map_err(|err| {
        VantaError::with_detail(ErrorCode::InvalidArgument, "invalid URL", err.to_string())
    })?;
    let origin = parsed.origin().ascii_serialization();
    let client = build_client(opts.timeout_ms, None)?;
    let max_urls = opts.max_urls.clamp(1, 5_000);

    let mut urls = BTreeSet::new();
    let mut sitemap_urls_found = 0usize;
    let mut page_links_found = 0usize;

    if opts.include_sitemaps {
        let mut sitemaps = VecDeque::new();

        let robots_url = format!("{origin}/robots.txt");
        if let Ok((_, 200, _, body)) = fetch_checked(&client, policy, &robots_url).await {
            for line in String::from_utf8_lossy(&body).lines() {
                if let Some(rest) = line
                    .strip_prefix("Sitemap:")
                    .or_else(|| line.strip_prefix("sitemap:"))
                {
                    let s = rest.trim();
                    if !s.is_empty() {
                        sitemaps.push_back(s.to_owned());
                    }
                }
            }
        }
        if sitemaps.is_empty() {
            sitemaps.push_back(format!("{origin}/sitemap.xml"));
        }

        let mut seen_sitemaps = HashSet::new();
        while let Some(sm_url) = sitemaps.pop_front() {
            if urls.len() >= max_urls
                || seen_sitemaps.len() >= 10
                || !seen_sitemaps.insert(sm_url.clone())
            {
                continue;
            }
            if let Ok((_, 200, _, body)) = fetch_checked(&client, policy, &sm_url).await {
                let xml = String::from_utf8_lossy(&body);
                let (locs, nested) = parse_sitemap_xml(&xml);
                for n in nested {
                    sitemaps.push_back(n);
                }
                for loc in locs {
                    if urls.len() >= max_urls {
                        break;
                    }
                    if urls.insert(loc) {
                        sitemap_urls_found += 1;
                    }
                }
            }
        }
    }

    if opts.include_page_links
        && urls.len() < max_urls
        && let Ok((final_url, 200, _, body)) = fetch_checked(&client, policy, url).await
    {
        let html = String::from_utf8_lossy(&body);
        let (_, links) = extract_meta_and_links(&final_url, &html, true);
        for link in links {
            if urls.len() >= max_urls {
                break;
            }
            if link.starts_with(&origin) && urls.insert(link) {
                page_links_found += 1;
            }
        }
    }

    Ok(MapResult {
        origin,
        urls: urls.into_iter().collect(),
        sitemap_urls_found,
        page_links_found,
    })
}

pub async fn crawl_site(
    policy: Arc<EgressPolicy>,
    start_url: &str,
    opts: CrawlOptions,
) -> Result<CrawlResult, VantaError> {
    let parsed = Url::parse(start_url).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "invalid start URL",
            err.to_string(),
        )
    })?;
    let origin = parsed.origin().ascii_serialization();
    let max_pages = opts.max_pages.clamp(1, 200);
    let max_depth = opts.max_depth.min(5);
    let sem = Arc::new(Semaphore::new(opts.concurrency.clamp(1, 16)));

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start_url.to_owned());
    queue.push_back((start_url.to_owned(), 0usize));

    let mut pages = Vec::new();
    while !queue.is_empty() && pages.len() < max_pages {
        let mut batch = Vec::new();
        while batch.len() < opts.concurrency.clamp(1, 16)
            && pages.len() + batch.len() < max_pages
            && let Some(item) = queue.pop_front()
        {
            batch.push(item);
        }

        let mut handles = Vec::with_capacity(batch.len());
        for (target_url, depth) in batch {
            let policy = Arc::clone(&policy);
            let sem = Arc::clone(&sem);
            let timeout_ms = opts.timeout_ms;
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.ok()?;
                let scrape = scrape_url(
                    &policy,
                    &target_url,
                    ScrapeOptions {
                        timeout_ms,
                        include_html: false,
                        include_links: true,
                        user_agent: None,
                    },
                )
                .await
                .ok()?;
                Some((depth, scrape))
            }));
        }

        for h in handles {
            if let Ok(Some((depth, scraped))) = h.await {
                if depth < max_depth {
                    for link in &scraped.links {
                        if visited.len() >= max_pages * 4 {
                            break;
                        }
                        if opts.same_origin && !link.starts_with(&origin) {
                            continue;
                        }
                        if visited.insert(link.clone()) {
                            queue.push_back((link.clone(), depth + 1));
                        }
                    }
                }
                pages.push(CrawledPage {
                    url: scraped.url,
                    depth,
                    status: scraped.status,
                    title: scraped.metadata.title,
                    markdown: scraped.markdown,
                    word_count: scraped.word_count,
                    needs_browser: scraped.needs_browser,
                });
            }
        }
    }

    Ok(CrawlResult {
        start_url: start_url.to_owned(),
        visited_count: pages.len(),
        pages,
    })
}

fn detect_js_shell(html: &str, word_count: usize) -> bool {
    let lower = html.to_ascii_lowercase();
    if lower.contains("cf-browser-verification")
        || lower.contains("just a moment...")
        || lower.contains("enable javascript and cookies to continue")
    {
        return true;
    }
    word_count < 25
        && (lower.contains("id=\"root\"")
            || lower.contains("id=\"__next\"")
            || lower.contains("id=\"app\""))
}

fn extract_meta_and_links(
    base_url: &str,
    html: &str,
    collect_links: bool,
) -> (PageMetadata, Vec<String>) {
    let base = Url::parse(base_url).ok();
    let meta = Arc::new(std::sync::Mutex::new(PageMetadata::default()));
    let title_buf = Arc::new(std::sync::Mutex::new(String::new()));
    let links = Arc::new(std::sync::Mutex::new(BTreeSet::new()));

    let m1 = Arc::clone(&meta);
    let m2 = Arc::clone(&meta);
    let m3 = Arc::clone(&meta);
    let tb = Arc::clone(&title_buf);
    let l1 = Arc::clone(&links);

    let settings = Settings::new()
        .append_element_content_handler(element!("html", move |el| {
            if let Some(lang) = el.get_attribute("lang")
                && let Ok(mut m) = m1.lock()
            {
                m.language = Some(lang);
            }
            Ok(())
        }))
        .append_element_content_handler(text!("title", move |t| {
            if let Ok(mut buf) = tb.lock() {
                buf.push_str(t.as_str());
            }
            Ok(())
        }))
        .append_element_content_handler(element!("meta", move |el| {
            let name = el
                .get_attribute("name")
                .or_else(|| el.get_attribute("property"));
            let content = el.get_attribute("content");
            if let (Some(name), Some(content)) = (name, content)
                && let Ok(mut m) = m2.lock()
            {
                match name.to_ascii_lowercase().as_str() {
                    "description" => m.description = Some(content),
                    "og:title" => m.og_title = Some(content),
                    "og:image" => m.og_image = Some(content),
                    _ => {}
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("link[rel='canonical']", move |el| {
            if let Some(href) = el.get_attribute("href")
                && let Ok(mut m) = m3.lock()
            {
                m.canonical = Some(href);
            }
            Ok(())
        }))
        .append_element_content_handler(element!("a[href]", move |el| {
            if !collect_links {
                return Ok(());
            }
            if let Some(href) = el.get_attribute("href") {
                let resolved = match &base {
                    Some(b) => b.join(href.trim()).ok(),
                    None => Url::parse(href.trim()).ok(),
                };
                if let Some(mut u) = resolved
                    && matches!(u.scheme(), "http" | "https")
                {
                    u.set_fragment(None);
                    if let Ok(mut set) = l1.lock()
                        && set.len() < 2_000
                    {
                        set.insert(u.to_string());
                    }
                }
            }
            Ok(())
        }));
    let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
    let _ = rewriter.write(html.as_bytes());
    let _ = rewriter.end();

    let mut out_meta = meta.lock().map(|g| g.clone()).unwrap_or_default();
    if let Ok(t) = title_buf.lock() {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            out_meta.title = Some(trimmed.to_owned());
        }
    }
    let out_links = links
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    (out_meta, out_links)
}

fn parse_sitemap_xml(xml: &str) -> (Vec<String>, Vec<String>) {
    let mut reader = Reader::from_str(xml);
    let mut in_sitemap = false;
    let mut in_loc = false;
    let mut urls = Vec::new();
    let mut nested = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = name.as_ref();
                if local.ends_with("sitemap") {
                    in_sitemap = true;
                } else if local.ends_with("loc") {
                    in_loc = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = name.as_ref();
                if local.ends_with("sitemap") {
                    in_sitemap = false;
                } else if local.ends_with("loc") {
                    in_loc = false;
                }
            }
            Ok(Event::Text(t)) if in_loc => {
                let text: &str = t.as_ref();
                let s = text.trim().to_owned();
                if !s.is_empty() {
                    if in_sitemap {
                        nested.push(s);
                    } else {
                        urls.push(s);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (urls, nested)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta_policy::EgressConfig;

    #[test]
    fn extracts_readability_markdown_metadata_and_links() {
        let html = r#"<!doctype html><html lang="en"><head>
            <title>Vanta Test</title>
            <meta name="description" content="Fast Rust browser engine">
            <meta property="og:title" content="OG Hyper">
            <link rel="canonical" href="https://example.com/post">
        </head><body>
            <nav><a href="/home">Home</a></nav>
            <article><h1>Hello Rust</h1><p>This is a real article with enough words to pass readability extraction cleanly and convert to crisp markdown for LLMs.</p><a href="/docs">Docs</a></article>
        </body></html>"#;

        let res = extract_from_html("https://example.com/post", html, false, true);
        assert_eq!(res.metadata.title.as_deref(), Some("Vanta Test"));
        assert_eq!(
            res.metadata.description.as_deref(),
            Some("Fast Rust browser engine")
        );
        assert_eq!(res.metadata.language.as_deref(), Some("en"));
        assert!(res.markdown.contains("Hello Rust"));
        assert!(res.links.contains(&"https://example.com/docs".to_owned()));
        assert!(!res.needs_browser);
    }

    #[test]
    fn detects_js_shell_for_browser_escalation() {
        let spa = r#"<!doctype html><html><head><title>App</title></head><body><div id="root"></div><script src="/bundle.js"></script></body></html>"#;
        let res = extract_from_html("https://app.example.com/", spa, false, false);
        assert!(res.needs_browser);
    }

    #[test]
    fn parses_sitemap_and_sitemap_index_xml() {
        let xml = r#"<urlset><url><loc>https://example.com/a</loc></url><url><loc>https://example.com/b</loc></url></urlset>"#;
        let (urls, nested) = parse_sitemap_xml(xml);
        assert_eq!(urls, vec!["https://example.com/a", "https://example.com/b"]);
        assert!(nested.is_empty());

        let idx = r#"<sitemapindex><sitemap><loc>https://example.com/sub.xml</loc></sitemap></sitemapindex>"#;
        let (u2, n2) = parse_sitemap_xml(idx);
        assert!(u2.is_empty());
        assert_eq!(n2, vec!["https://example.com/sub.xml"]);
    }

    #[tokio::test]
    async fn blocks_ssrf_private_targets_in_scrape() {
        let policy = EgressPolicy::new(&EgressConfig::default()).unwrap();
        let err = scrape_url(
            &policy,
            "http://127.0.0.1:8080/secret",
            ScrapeOptions::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::SsrfBlocked);
    }
}
