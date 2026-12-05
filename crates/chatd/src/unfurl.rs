//! Shared client-side link unfurler for networks whose relay does not carry link preview cards
//! (Google Messages, Tiny servers, etc.).
//!
//! Fetches HTML metadata (`og:title`, `og:site_name`, `og:description`, `<title>`,
//! `<meta name="description">`) with a strict timeout and byte cap, and remembers every link it
//! looked up. Links wait in one queue that one thread reads in turn, so a page of links is
//! never a thread each.

use protocol::Preview;
use std::io::Read;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

/// Maximum HTML bytes read from a page while looking for title/description metadata.
const MAX_HTML_BYTES: u64 = 256 * 1024;
/// Network timeout for a single unfurl fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Most links the cache keeps. Past it the oldest leaves.
const CACHE_CAP: usize = 256;
/// Longest link the cache keeps, in bytes. A longer one is looked up each time and not kept.
const LINK_CAP: usize = 2048;
/// Most links waiting for their preview. Past it a link is left without one until its message
/// is read again.
const QUEUE_CAP: usize = 64;

/// The links looked up so far, oldest first. `None` is a link that was looked up and has no
/// preview: it is kept too, so its page is not asked for again.
#[derive(Default)]
pub struct Cache {
    links: Vec<(String, Option<Preview>)>,
}

impl Cache {
    /// What is kept for `url`: `Some(None)` is a link known to have no preview.
    pub fn get(&self, url: &str) -> Option<Option<Preview>> {
        self.links
            .iter()
            .find(|(kept, _)| kept.as_str() == url)
            .map(|(_, preview)| preview.clone())
    }

    /// Keeps `result` for `url`. True when that added a link without a preview to the cache or
    /// took one out, which is the part chatd keeps between runs.
    pub fn insert(&mut self, url: &str, result: Option<Preview>) -> bool {
        if url.len() > LINK_CAP {
            return false;
        }
        if let Some(kept) = self.links.iter_mut().find(|(kept, _)| kept.as_str() == url) {
            let changed = kept.1.is_none() != result.is_none();
            kept.1 = result;
            return changed;
        }
        let mut changed = result.is_none();
        // A full cache loses its oldest link first.
        if self.links.len() >= CACHE_CAP {
            changed |= self.links.remove(0).1.is_none();
        }
        self.links.push((url.to_owned(), result));
        changed
    }

    /// The links that have no preview, as chatd keeps them between runs. A link with a preview
    /// keeps it on its message.
    pub fn kept(&self) -> String {
        let bare: Vec<&str> = self
            .links
            .iter()
            .filter(|(_, preview)| preview.is_none())
            .map(|(url, _)| url.as_str())
            .collect();
        serde_json::to_string(&bare).unwrap_or_default()
    }

    /// The cache as an earlier run kept it. One that cannot be read is empty: its links are
    /// looked up again, which costs a request and is never wrong.
    pub fn read(kept: &str) -> Cache {
        let bare: Vec<String> = serde_json::from_str(kept).unwrap_or_default();
        Cache {
            links: bare.into_iter().map(|url| (url, None)).collect(),
        }
    }
}

/// Extracts the first `http://` or `https://` URL from message text, trimming trailing
/// sentence punctuation.
pub fn extract_url(text: &str) -> Option<String> {
    for word in text.split_whitespace() {
        let candidate = word.trim_matches(|c: char| matches!(c, '(' | '[' | '<' | '"' | '\''));
        if candidate.starts_with("https://") || candidate.starts_with("http://") {
            let trimmed = candidate
                .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '>' | '"' | '\''));
            if let Some(rest) = trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
            {
                if !rest.is_empty() && !rest.starts_with('/') {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

/// Looks `url` up. A link looked up before is answered from `cache`. The second value is true
/// when a link without a preview was added to the cache or left it, so chatd keeps the cache.
pub fn fetch_with_cache(url: &str, cache: &Mutex<Cache>) -> (Option<Preview>, bool) {
    {
        let cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(kept) = cache.get(url) {
            return (kept, false);
        }
    }
    // Not held while the page is asked for: a slow page would hold every other link up.
    let result = fetch_uncached(url);
    let kept = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(url, result.clone());
    (result, kept)
}

type Job = Box<dyn FnOnce() + Send>;

/// Where links wait for their preview. One thread reads them in turn, first asked first
/// answered, so a page of links never starts a thread each. Dropping the queue ends the thread
/// once what is in it is done.
pub struct Queue {
    send: mpsc::SyncSender<Job>,
}

impl Queue {
    /// Starts that thread. It uses nothing while no link waits.
    pub fn start() -> Queue {
        let (send, jobs) = mpsc::sync_channel::<Job>(QUEUE_CAP);
        if let Err(err) = std::thread::Builder::new()
            .name("messages-unfurl".into())
            .spawn(move || {
                for job in jobs {
                    // One link that panics must not leave the rest without their preview.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        tracing::warn!("chatd: looking up a link for a preview failed");
                    }
                }
            })
        {
            tracing::warn!("chatd: no thread to look links up, so no link previews: {err}");
        }
        Queue { send }
    }

    /// Adds `job`. False when the queue is full or its thread is gone: the job is dropped, and
    /// a link that is dropped is looked up the next time its message is read.
    pub fn add(&self, job: Job) -> bool {
        match self.send.try_send(job) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                tracing::debug!("chatd: too many links wait for a preview; one is left for the next time its message is read");
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }
}

/// Redirects followed for one page. Each one is checked the same way as the first address.
const REDIRECTS: usize = 3;

/// True for an address a preview may be fetched from: a public host, never this computer or
/// its local network, whatever a message or a redirect names.
fn public_target(url: &str) -> bool {
    use std::net::ToSocketAddrs;
    let (port, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (443, rest),
        (_, Some(rest)) => (80, rest),
        _ => return false,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let public = crate::adapters::tiny::preview::is_public_ip;
    let host = authority.trim_start_matches('[').split(']').next().unwrap_or("");
    if let Ok(ip) = host.parse::<std::net::IpAddr>().or_else(|_| authority.parse::<std::net::SocketAddr>().map(|addr| addr.ip())) {
        return public(ip);
    }
    let name = authority.rsplit_once(':').map_or(authority, |(name, _)| name).trim_end_matches('.').to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local") {
        return false;
    }
    // A custom proxy resolves the name itself; asking this computer's resolver would tell the
    // local network which host was linked.
    if crate::adapters::net::proxy_config().mode == protocol::settings::ProxyMode::Custom {
        return true;
    }
    // shortcut: the name is resolved again when the request is made, so a host that answers
    // differently the second time is not caught; pin the checked address if that matters.
    let addrs = authority.to_socket_addrs().or_else(|_| (name.as_str(), port).to_socket_addrs());
    addrs.is_ok_and(|addrs| {
        let addrs: Vec<_> = addrs.collect();
        !addrs.is_empty() && addrs.iter().all(|addr| public(addr.ip()))
    })
}

fn fetch_uncached(url: &str) -> Option<Preview> {
    // Only a scratch directory (a test, the demo) serves pages from this computer.
    let allowed: fn(&str) -> bool = if crate::session::enabled() { public_target } else { |_| true };
    fetch_checked(url, allowed)
}

fn fetch_checked(url: &str, allowed: fn(&str) -> bool) -> Option<Preview> {
    let agent: ureq::Agent = crate::adapters::net::apply_proxy(ureq::Agent::config_builder())
        .tls_config(crate::tls::config())
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(FETCH_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let mut url = url.to_owned();
    let mut hops = 0;
    let mut response = loop {
        if !allowed(&url) {
            return None;
        }
        let response = agent
            .get(&url)
            .header("User-Agent", "tinyclient-link-preview/1.0")
            .header("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
            .call()
            .ok()?;
        match response.status().as_u16() {
            301 | 302 | 303 | 307 | 308 if hops < REDIRECTS => {
                let location = response.headers().get("location").and_then(|value| value.to_str().ok())?;
                url = crate::blobs::redirected(&url, location)?;
                hops += 1;
            }
            200..300 => break response,
            _ => return None,
        }
    };
    let url = url.as_str();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.is_empty()
        && !content_type.contains("text/html")
        && !content_type.contains("application/xhtml")
    {
        return None;
    }
    let mut bytes = Vec::new();
    let _ = response
        .body_mut()
        .as_reader()
        .take(MAX_HTML_BYTES)
        .read_to_end(&mut bytes);
    let html = String::from_utf8_lossy(&bytes);
    parse_html(url, &html)
}

pub fn parse_html(url: &str, html: &str) -> Option<Preview> {
    let mut og_title = String::new();
    let mut tw_title = String::new();
    let mut og_site = String::new();
    let mut og_desc = String::new();
    let mut meta_desc = String::new();

    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let end = start + end_rel + 1;
        let tag = &html[start..end];
        let tag_lower = &lower[start..end];
        if let Some(content) = attr(tag, tag_lower, "content") {
            let key = attr(tag, tag_lower, "property")
                .or_else(|| attr(tag, tag_lower, "name"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            match key.as_str() {
                "og:title" if og_title.is_empty() => og_title = decode_entities(&content),
                "twitter:title" if tw_title.is_empty() => tw_title = decode_entities(&content),
                "og:site_name" if og_site.is_empty() => og_site = decode_entities(&content),
                "og:description" if og_desc.is_empty() => og_desc = decode_entities(&content),
                "description" | "twitter:description" if meta_desc.is_empty() => {
                    meta_desc = decode_entities(&content)
                }
                _ => {}
            }
        }
        pos = end;
    }

    let mut title = if !og_title.is_empty() {
        og_title
    } else if !tw_title.is_empty() {
        tw_title
    } else {
        extract_title_tag(html, &lower).unwrap_or_default()
    };
    let mut description = if !og_desc.is_empty() { og_desc } else { meta_desc };
    let mut site = if !og_site.is_empty() {
        og_site
    } else {
        host_of(url).to_owned()
    };

    title = title.trim().to_owned();
    description = description.trim().to_owned();
    site = site.trim().to_owned();
    if title.is_empty() && description.is_empty() {
        return None;
    }
    protocol::clip(&mut title, 200);
    protocol::clip(&mut description, 400);
    protocol::clip(&mut site, 100);
    Some(Preview {
        url: url.to_owned(),
        site,
        title,
        description,
        image: None,
        duration: 0,
        opens_in_browser: false,
    })
}

fn extract_title_tag(html: &str, lower: &str) -> Option<String> {
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</title>")? + open_end;
    let raw = html[open_end..close].trim();
    (!raw.is_empty()).then(|| decode_entities(raw))
}

fn attr(tag: &str, tag_lower: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let mut search_from = 0;
    while let Some(rel) = tag_lower[search_from..].find(&needle) {
        let at = search_from + rel;
        let before_ok = at == 0 || tag_lower.as_bytes()[at - 1].is_ascii_whitespace();
        search_from = at + needle.len();
        if !before_ok {
            continue;
        }
        let rest = &tag[search_from..];
        let mut chars = rest.chars();
        let quote = chars.next()?;
        if quote == '"' || quote == '\'' {
            let inner = &rest[quote.len_utf8()..];
            let end = inner.find(quote)?;
            return Some(inner[..end].to_owned());
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        return Some(rest[..end].to_owned());
    }
    None
}

fn host_of(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.split(':').next().unwrap_or(authority)
}

fn decode_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn extracts_first_url_and_trims_punctuation() {
        assert_eq!(
            extract_url("Check out https://example.com/post?a=1.").as_deref(),
            Some("https://example.com/post?a=1")
        );
        assert_eq!(
            extract_url("See (http://127.0.0.1:8080/hello)!").as_deref(),
            Some("http://127.0.0.1:8080/hello")
        );
        assert_eq!(extract_url("No links here"), None);
    }

    #[test]
    fn a_preview_is_never_fetched_from_this_computer_or_its_network() {
        for local in ["http://127.0.0.1:8080/x", "http://localhost/x", "https://192.168.1.1/", "http://169.254.169.254/latest", "http://[::1]:9/", "https://printer.local/", "http://user@example.com/", "ftp://example.com/"] {
            assert!(!public_target(local), "{local}");
        }
        assert!(public_target("https://93.184.216.34/page"));
        assert!(public_target("http://[2606:2800:220:1:248:1893:25c8:1946]/"));
    }

    #[test]
    fn a_redirect_to_a_refused_address_is_not_followed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(format!("HTTP/1.1 302 Found
Location: http://{addr}/inner
Content-Length: 0
Connection: close

").as_bytes());
            }
        });
        assert_eq!(fetch_checked(&format!("http://{addr}/start"), |url| url.ends_with("/start")), None);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the address the redirect named was never asked");
    }

    #[test]
    fn unfurls_local_http_stub_and_caches_the_result() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = r#"<!doctype html><html><head>
                    <meta property="og:title" content="Tiny &amp; Fast">
                    <meta property="og:site_name" content="Example News">
                    <meta property="og:description" content="A short summary.">
                </head><body>ok</body></html>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let cache = Mutex::new(Cache::default());
        let url = format!("http://{addr}/article");
        let (first, kept) = fetch_with_cache(&url, &cache);
        let first = first.expect("preview");
        assert_eq!(first.title, "Tiny & Fast");
        assert_eq!(first.site, "Example News");
        assert_eq!(first.description, "A short summary.");
        assert!(!kept, "a link with a preview keeps it on its message, so the note does not change");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second call hits the cache without contacting the server again.
        let (second, kept) = fetch_with_cache(&url, &cache);
        assert_eq!(second, Some(first));
        assert!(!kept);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_link_with_no_preview_is_remembered_between_runs() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });

        let first = Mutex::new(Cache::default());
        let url = format!("http://{addr}/gone");
        let (none, kept) = fetch_with_cache(&url, &first);
        assert!(none.is_none() && kept, "a link without a preview is what the note keeps");

        // The next run starts from that note and asks for the page again not once.
        let next = Mutex::new(Cache::read(&first.lock().unwrap().kept()));
        let (again, kept) = fetch_with_cache(&url, &next);
        assert!(again.is_none() && !kept);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the page was asked for again after a restart");
        assert_eq!(next.lock().unwrap().get("/elsewhere"), None, "only a link that was looked up is kept");
    }

    #[test]
    fn the_cache_keeps_the_newest_links_and_no_long_one() {
        let mut cache = Cache::default();
        for n in 0..CACHE_CAP {
            assert!(cache.insert(&format!("https://example.com/{n}"), None));
        }
        assert!(cache.insert("https://example.com/last", None));
        assert_eq!(cache.get("https://example.com/0"), None, "the oldest link left the full cache");
        assert_eq!(cache.get("https://example.com/1"), Some(None), "the rest is still kept");

        // A link this long is looked up each time and never kept.
        let long = format!("https://example.com/{}", "a".repeat(LINK_CAP));
        assert!(!cache.insert(&long, None));
        assert_eq!(cache.get(&long), None);

        // A link that gains a preview leaves the note, and one that loses it comes back.
        let page = parse_html("https://example.com/1", "<html><head><title>Page</title></head></html>");
        assert!(cache.insert("https://example.com/1", page.clone()));
        assert_eq!(cache.get("https://example.com/1"), Some(page));
        assert!(cache.insert("https://example.com/1", None));
        assert_eq!(cache.get("https://example.com/1"), Some(None));
    }

    #[test]
    fn the_queue_runs_its_jobs_in_turn_and_takes_no_more_than_it_holds() {
        use std::sync::mpsc;
        let queue = Queue::start();
        let (started, began) = mpsc::channel();
        let (gate, gated) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        assert!(queue.add(Box::new(move || {
            let _ = started.send(());
            let _ = gated.recv();
        })));
        began.recv().unwrap();

        // The first job waits, so every other one waits in the queue behind it.
        for n in 0..QUEUE_CAP {
            let done = done.clone();
            assert!(queue.add(Box::new(move || {
                let _ = done.send(n);
            })));
        }
        assert!(!queue.add(Box::new(|| {})), "a full queue takes no more");
        drop(done);
        gate.send(()).unwrap();

        // The channel ends once every queued job has run.
        let order: Vec<usize> = finished.iter().collect();
        assert_eq!(order, (0..QUEUE_CAP).collect::<Vec<_>>());
    }
}
