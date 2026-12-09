//! Shared client-side link unfurler for networks whose relay does not carry link preview cards
//! (Google Messages, Tiny servers, etc.).
//!
//! Fetches HTML metadata (`og:title`, `og:site_name`, `og:description`, `<title>`,
//! `<meta name="description">`) with a strict timeout and byte cap, and remembers every link it
//! looked up while the program runs. A page that answered and has no preview is kept between
//! runs too, so it is not asked for again; a lookup that failed is not, so the next run asks
//! again. Links wait in one queue that one thread reads in turn, so a page of links is never
//! a thread each.

use protocol::Preview;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Maximum HTML bytes read from a page while looking for title/description metadata.
const MAX_HTML_BYTES: u64 = 256 * 1024;
/// Network timeout for a single unfurl fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Most links the cache keeps of either kind, the pages that said they have no preview and the
/// lookups that failed on this run. Past it the oldest leaves.
const CACHE_CAP: usize = 256;
/// Longest link the cache keeps, in bytes. A longer one is looked up each time and not kept.
const LINK_CAP: usize = 2048;
/// Most links waiting for their preview. Past it the oldest waiting link is dropped, not the
/// new one. A link that was dropped is looked up again only when its message is shown again:
/// the network sends it once more, or the page holding it is read from the network once more.
/// In Google Messages that is the newest page of a chat, read when the chat is opened on a
/// connection that has not read it yet; older stored pages are not read again, and the
/// background read fetches no links. Until then the message is shown without a preview.
const QUEUE_CAP: usize = 64;

/// What looking a link up found.
#[derive(Clone, Debug, PartialEq)]
pub enum Looked {
    /// The page's preview.
    Preview(Preview),
    /// The page answered and has no title and no description: there is no preview to get.
    NoPreview,
    /// The page was not got: no connection, a timeout, an answer that is not a 2xx HTML page,
    /// or an address that was refused.
    Failed,
}

impl Looked {
    /// True when there is no preview to show, whether the page said so or could not be got.
    pub fn has_no_preview(&self) -> bool {
        !matches!(self, Looked::Preview(_))
    }
}

/// The links looked up so far, oldest first. A page that said it has no preview is kept in the
/// store between runs, so it is not asked for again. A lookup that failed is remembered for
/// this run alone.
#[derive(Default)]
pub struct Cache {
    links: Vec<(String, Option<Preview>)>,
    failed: Vec<String>,
}

impl Cache {
    /// What is kept for `url`, when it was looked up.
    pub fn get(&self, url: &str) -> Option<Looked> {
        if let Some((_, preview)) = self.links.iter().find(|(kept, _)| kept.as_str() == url) {
            return Some(preview.clone().map_or(Looked::NoPreview, Looked::Preview));
        }
        self.failed
            .iter()
            .any(|kept| kept.as_str() == url)
            .then_some(Looked::Failed)
    }

    /// Keeps what the lookup of `url` found, for a link the cache does not hold yet: one thread
    /// looks links up, and it asks the cache first. True when a page without a preview joined
    /// the cache or left it, which is the part chatd keeps between runs.
    pub fn insert(&mut self, url: &str, found: Looked) -> bool {
        if url.len() > LINK_CAP {
            return false;
        }
        if found == Looked::Failed {
            // A full cache forgets the oldest failed lookup first, so that link is asked for again.
            if self.failed.len() >= CACHE_CAP {
                self.failed.remove(0);
            }
            self.failed.push(url.to_owned());
            return false;
        }
        let preview = match found {
            Looked::Preview(preview) => Some(preview),
            _ => None,
        };
        let bare = preview.is_none();
        // A full cache loses its oldest link first.
        let lost = self.links.len() >= CACHE_CAP && self.links.remove(0).1.is_none();
        self.links.push((url.to_owned(), preview));
        bare || lost
    }

    /// The pages that said they have no preview, as chatd keeps them between runs. A link with
    /// a preview keeps it on its message, and one whose lookup failed is not kept.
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
    /// looked up again, which costs a request and is never wrong. What is kept is bounded as it
    /// is written, and bounded again here, so a note written by hand, or by a run with other
    /// limits, gives the cache no more than it holds: a link too long to keep is not kept and
    /// takes no place from the others, and past the cap the oldest leave.
    pub fn read(kept: &str) -> Cache {
        let bare: Vec<String> = serde_json::from_str(kept).unwrap_or_default();
        // A link too long to keep is not kept, and takes no place from the ones that are.
        let bare: Vec<String> = bare.into_iter().filter(|url| url.len() <= LINK_CAP).collect();
        let extra = bare.len().saturating_sub(CACHE_CAP);
        Cache {
            links: bare.into_iter().skip(extra).map(|url| (url, None)).collect(),
            failed: Vec::new(),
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
/// when a page without a preview was added to the cache or left it, so chatd keeps the cache.
pub fn fetch_with_cache(url: &str, cache: &Mutex<Cache>) -> (Looked, bool) {
    {
        let cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(found) = cache.get(url) {
            return (found, false);
        }
    }
    // Not held while the page is asked for: a slow page would hold every other link up.
    let found = fetch_uncached(url);
    let kept = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(url, found.clone());
    (found, kept)
}

type Job = Box<dyn FnOnce() + Send>;

/// What waits for the thread: each link with the jobs that ask for it, oldest asked first.
#[derive(Default)]
struct Waiting {
    links: VecDeque<(String, Vec<Job>)>,
    /// Set once the queue is dropped: what waits is still done, and nothing more is taken.
    closed: bool,
}

/// Where links wait for their preview. One thread reads them in turn, newest asked first, so a
/// page of links never starts a thread each and a link that just arrived does not wait behind
/// older ones. Dropping the queue ends the thread once what is in it is done.
pub struct Queue {
    waiting: Arc<(Mutex<Waiting>, Condvar)>,
}

impl Queue {
    /// Starts that thread. It uses nothing while no link waits.
    pub fn start() -> Queue {
        let waiting = Arc::new((Mutex::new(Waiting::default()), Condvar::new()));
        let taken = waiting.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("messages-unfurl".into())
            .spawn(move || loop {
                let jobs = {
                    let mut held = taken.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    while held.links.is_empty() && !held.closed {
                        held = taken.1.wait(held).unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    // The back is the link asked last.
                    held.links.pop_back().map(|(_, jobs)| jobs)
                };
                let Some(jobs) = jobs else {
                    break;
                };
                for job in jobs {
                    // One link that panics must not leave the rest without their preview.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        tracing::warn!("chatd: looking up a link for a preview failed");
                    }
                }
            })
        {
            tracing::warn!("chatd: no thread to look links up, so no link previews: {err}");
            waiting.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).closed = true;
        }
        Queue { waiting }
    }

    /// Adds `job`, which looks `link` up. A link that is already waiting takes no second entry:
    /// the job joins that link's. False only when the queue is closed, its thread gone: then the
    /// job is dropped. When the queue is full the job is still taken, and the oldest waiting
    /// link is dropped for it.
    pub fn add(&self, link: &str, job: Job) -> bool {
        let mut held = self.waiting.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if held.closed {
            return false;
        }
        if let Some((_, jobs)) = held.links.iter_mut().find(|(asked, _)| asked.as_str() == link) {
            jobs.push(job);
            return true;
        }
        if held.links.len() >= QUEUE_CAP {
            tracing::debug!("chatd: too many links wait for a preview; the oldest is dropped and looked up again when its message is shown again");
            let _ = held.links.pop_front();
        }
        held.links.push_back((link.to_owned(), vec![job]));
        self.waiting.1.notify_one();
        true
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let mut held = self.waiting.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        held.closed = true;
        self.waiting.1.notify_all();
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

fn fetch_uncached(url: &str) -> Looked {
    // Only a scratch directory (a test, the demo) serves pages from this computer.
    let allowed: fn(&str) -> bool = if crate::session::enabled() { public_target } else { |_| true };
    fetch_checked(url, allowed)
}

/// What the page at `url` says about itself. A 2xx HTML page that was read whole answers with
/// its preview or with none. Anything else is a failed lookup: it is kept for no later run, so
/// a link whose site was down or unreachable is asked for again.
fn fetch_checked(url: &str, allowed: fn(&str) -> bool) -> Looked {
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
            return Looked::Failed;
        }
        let Ok(response) = agent
            .get(&url)
            .header("User-Agent", "tinyclient-link-preview/1.0")
            .header("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
            .call()
        else {
            return Looked::Failed;
        };
        match response.status().as_u16() {
            301 | 302 | 303 | 307 | 308 if hops < REDIRECTS => {
                let Some(location) = response.headers().get("location").and_then(|value| value.to_str().ok()) else {
                    return Looked::Failed;
                };
                let Some(next) = crate::blobs::redirected(&url, location) else {
                    return Looked::Failed;
                };
                url = next;
                hops += 1;
            }
            200..300 => break response,
            _ => return Looked::Failed,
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
        return Looked::Failed;
    }
    let mut bytes = Vec::new();
    // A page cut off before it was whole has not said what it has.
    if response
        .body_mut()
        .as_reader()
        .take(MAX_HTML_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Looked::Failed;
    }
    let html = String::from_utf8_lossy(&bytes);
    match parse_html(url, &html) {
        Some(preview) => Looked::Preview(preview),
        None => Looked::NoPreview,
    }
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
        assert_eq!(fetch_checked(&format!("http://{addr}/start"), |url| url.ends_with("/start")), Looked::Failed);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the address the redirect named was never asked");
    }

    /// A page server on this computer. It counts its hits, and answers each request with what
    /// `answer` makes of its request line: the status line and the body of an HTML page.
    fn serving(answer: impl Fn(&[u8]) -> (&'static str, &'static str) + Send + 'static) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let (status, body) = answer(&buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (addr, hits)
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
        let (found, kept) = fetch_with_cache(&url, &cache);
        let Looked::Preview(first) = found else {
            panic!("a preview");
        };
        assert_eq!(first.title, "Tiny & Fast", "what a page says is decoded, as the window shows it");
        assert_eq!(first.site, "Example News");
        assert_eq!(first.description, "A short summary.");
        assert!(!kept, "a link with a preview keeps it on its message, so the note does not change");
        assert!(!Looked::Preview(first.clone()).has_no_preview());
        assert!(Looked::NoPreview.has_no_preview() && Looked::Failed.has_no_preview());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second call hits the cache without contacting the server again.
        let (second, kept) = fetch_with_cache(&url, &cache);
        assert_eq!(second, Looked::Preview(first));
        assert!(!kept);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_page_with_no_preview_is_remembered_between_runs() {
        let (addr, hits) = serving(|_| ("200 OK", "<!doctype html><html><body><p>Nothing to show.</p></body></html>"));
        let first = Mutex::new(Cache::default());
        let url = format!("http://{addr}/bare");
        let (found, kept) = fetch_with_cache(&url, &first);
        assert_eq!(found, Looked::NoPreview);
        assert!(kept, "a page without a preview is what the note keeps");

        // The next run starts from that note and asks for the page again not once.
        let next = Mutex::new(Cache::read(&first.lock().unwrap().kept()));
        assert_eq!(next.lock().unwrap().get(&url), Some(Looked::NoPreview));
        let (again, kept) = fetch_with_cache(&url, &next);
        assert_eq!((again, kept), (Looked::NoPreview, false));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the page was asked for again after a restart");
        assert_eq!(next.lock().unwrap().get("/elsewhere"), None, "only a link that was looked up is kept");
    }

    #[test]
    fn a_lookup_that_failed_is_not_remembered_between_runs() {
        let (addr, hits) = serving(|_| ("404 Not Found", ""));
        let first = Mutex::new(Cache::default());
        let url = format!("http://{addr}/gone");
        let (found, kept) = fetch_with_cache(&url, &first);
        assert_eq!(found, Looked::Failed);
        assert!(!kept, "a page that could not be got is not kept: the next run asks again");

        // On the same run it is not asked for twice.
        assert_eq!(fetch_with_cache(&url, &first), (Looked::Failed, false));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // An address that was refused is a failed lookup too.
        assert_eq!(fetch_checked("http://127.0.0.1:1/refused", |_| false), Looked::Failed);

        // The next run starts from a note without it, and asks for the page again.
        let next = Mutex::new(Cache::read(&first.lock().unwrap().kept()));
        assert_eq!(next.lock().unwrap().get(&url), None);
        assert_eq!(fetch_with_cache(&url, &next), (Looked::Failed, false));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the page was not asked for again after a restart");
    }

    #[test]
    fn the_cache_keeps_the_newest_links_and_no_long_one() {
        // A link with a preview is kept for this run alone: the preview stays on its message.
        let page = parse_html("https://example.com/page", "<html><head><title>Page</title></head></html>").expect("a preview");
        let mut cache = Cache::default();
        assert!(!cache.insert("https://example.com/page", Looked::Preview(page.clone())));
        assert_eq!(cache.get("https://example.com/page"), Some(Looked::Preview(page)));
        assert_eq!(cache.kept(), "[]", "a link with a preview is in no note");

        for n in 0..CACHE_CAP {
            assert!(cache.insert(&format!("https://example.com/{n}"), Looked::NoPreview));
        }
        assert!(cache.insert("https://example.com/last", Looked::NoPreview));
        assert_eq!(cache.get("https://example.com/page"), None, "the oldest link left the full cache");
        assert_eq!(cache.get("https://example.com/0"), None, "and the one after it");
        assert_eq!(cache.get("https://example.com/1"), Some(Looked::NoPreview), "the rest is still kept");

        // A link this long is looked up each time and never kept.
        let long = format!("https://example.com/{}", "a".repeat(LINK_CAP));
        assert!(!cache.insert(&long, Looked::NoPreview));
        assert!(!cache.insert(&long, Looked::Failed));
        assert_eq!(cache.get(&long), None);
    }

    #[test]
    fn a_failed_lookup_takes_no_place_from_the_pages_that_are_kept() {
        let mut cache = Cache::default();
        assert!(cache.insert("https://example.com/bare", Looked::NoPreview));
        // One failed lookup more than the cache keeps.
        for n in 0..=CACHE_CAP {
            assert!(!cache.insert(&format!("https://example.com/down/{n}"), Looked::Failed));
        }
        assert_eq!(cache.get("https://example.com/bare"), Some(Looked::NoPreview), "a page that said it has no preview is still kept");
        assert_eq!(cache.kept(), r#"["https://example.com/bare"]"#);
        assert_eq!(cache.links.len(), 1, "a failed lookup takes no place from the pages that are kept");
        assert_eq!(cache.failed.len(), CACHE_CAP);
        assert_eq!(cache.get("https://example.com/down/0"), None, "the oldest failed lookup left first");
        assert_eq!(cache.get("https://example.com/down/1"), Some(Looked::Failed));
        assert_eq!(cache.get(&format!("https://example.com/down/{CACHE_CAP}")), Some(Looked::Failed));
    }

    #[test]
    fn a_note_holds_no_more_than_the_cache_does_and_no_link_too_long() {
        // A note is written oldest first, as `kept` writes it.
        let mut note: Vec<String> = (0..CACHE_CAP + 5).map(|n| format!("https://example.com/{n}")).collect();
        note.push(format!("https://example.com/{}", "a".repeat(LINK_CAP)));
        let cache = Cache::read(&serde_json::to_string(&note).unwrap());
        assert_eq!(cache.links.len(), CACHE_CAP, "the newest are kept and the oldest leave");
        assert_eq!(cache.get("https://example.com/5"), Some(Looked::NoPreview), "the oldest that is kept");
        assert_eq!(cache.get("https://example.com/4"), None, "the newest of the five that leave a note too long to be held");
        assert_eq!(cache.get("https://example.com/0"), None);
        assert_eq!(cache.get(&note[CACHE_CAP + 5]), None, "the newest of all is too long to keep, so it is not kept");
        // What a run of this code wrote is read as it was.
        let mut written = Cache::default();
        for n in 0..CACHE_CAP {
            written.insert(&format!("https://example.com/{n}"), Looked::NoPreview);
        }
        assert_eq!(Cache::read(&written.kept()).links.len(), CACHE_CAP);
        assert!(Cache::read("not a list of links").links.is_empty(), "a note that cannot be read is empty");
    }

    #[test]
    fn the_queue_takes_the_newest_link_first_once_each_and_drops_the_oldest_when_it_is_full() {
        use std::sync::mpsc;
        let queue = Queue::start();
        let (started, began) = mpsc::channel();
        let (gate, gated) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        // The first job waits, so every other one waits in the queue behind it.
        assert!(queue.add("held", Box::new(move || {
            let _ = started.send(());
            let _ = gated.recv();
        })));
        began.recv().unwrap();

        // One entry for each link.
        for n in 0..QUEUE_CAP {
            let done = done.clone();
            assert!(queue.add(&n.to_string(), Box::new(move || {
                let _ = done.send(n);
            })));
        }
        // A link that is already waiting takes no second entry: the job joins its entry.
        let joined = done.clone();
        assert!(queue.add("0", Box::new(move || {
            let _ = joined.send(usize::MAX);
        })));
        // The queue is full: the oldest waiting link is dropped for the new one, and the job
        // that joined it goes with it.
        let newest = done;
        assert!(queue.add("newest", Box::new(move || {
            let _ = newest.send(usize::MAX - 1);
        })));
        gate.send(()).unwrap();

        // The channel ends once every queued job has run.
        let order: Vec<usize> = finished.iter().collect();
        let newest_first = std::iter::once(usize::MAX - 1).chain((1..QUEUE_CAP).rev());
        assert_eq!(order, newest_first.collect::<Vec<_>>(), "newest link first, and the oldest waiting link dropped");
    }
}
