// Project: justice-scraper
// File: src/http.rs
// Description: Session HTTP policies and Python-style logging.
// Author: Jan Alexandr Kopřiva
// License: AGPL-3.0-or-later
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex as AsyncMutex;
pub const ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
pub const USER_AGENTS: [&str;5]=[
"Mozilla/5.0 (Macintosh; Intel Mac OS X 14_5) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Safari/605.1.15",
"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36",
"Mozilla/5.0 (X11; Linux x86_64; rv:126.0) Gecko/20100101 Firefox/126.0",
"Mozilla/5.0 (Macintosh; Intel Mac OS X 14.5; rv:126.0) Gecko/20100101 Firefox/126.0",
"Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:126.0) Gecko/20100101 Firefox/126.0"];
pub const RANGE_AGENT: &str="Mozilla/5.0 (Macintosh; Intel Mac OS X 14_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.3 Safari/605.1.15";
static LOGGER: Mutex<Option<(std::fs::File, bool)>> = Mutex::new(None);
pub fn init_log(path: &str, append: bool, console: bool) -> Result<(), crate::Error> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(path)?;
    *LOGGER.lock().unwrap() = Some((f, console));
    Ok(())
}
pub fn log(level: &str, msg: &str) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
    let mut logger = LOGGER.lock().unwrap();
    if let Some((f, console)) = logger.as_mut() {
        if !*console && level == "INFO" {
            return;
        }
        let line = format!("{now} {level:>8} | {msg}\n");
        let _ = f.write_all(line.as_bytes());
        if *console {
            eprint!("{line}");
        }
    } else {
        eprintln!("{now} {level} justice_fetcher | {msg}");
    }
}
/// or.justice.cz answers a blocked IP with `302 Location: http://www.justice.cz/noaccess_a.html`
/// (BigIP, seen live 9. 12. 2026). That chain ends on an ordinary ministry page, so the
/// redirect itself has to be caught.
#[derive(Debug)]
pub struct Blocked(pub String);
impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "or.justice.cz blocked this IP (redirect to its noaccess page from {}). Run stopped; wait before the next run and slow down.", self.0)
    }
}
impl std::error::Error for Blocked {}
pub fn is_noaccess(url: &str) -> bool {
    url.to_ascii_lowercase().contains("noaccess")
}
/// Follows redirects like the default policy but stops at the block page.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|a| {
        if is_noaccess(a.url().as_str()) {
            a.stop()
        } else if a.previous().len() >= 10 {
            a.error("too many redirects")
        } else {
            a.follow()
        }
    })
}
pub fn is_blocked(r: &reqwest::Response) -> bool {
    is_noaccess(r.url().as_str())
        || r.headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_noaccess)
}
/// Spaced GET that turns the block page into a `Blocked` error.
pub async fn paced_get(
    limiter: &RateLimiter,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, crate::Error> {
    limiter.wait_turn().await;
    let r = request.send().await?;
    if is_blocked(&r) {
        return Err(Blocked(r.url().to_string()).into());
    }
    Ok(r)
}
pub fn is_block(e: &crate::Error) -> bool {
    e.is::<Blocked>()
}
pub struct RateLimiter {
    last: AsyncMutex<Option<Instant>>,
    interval: Duration,
}
impl RateLimiter {
    pub fn new(seconds: f64) -> Self {
        Self {
            last: AsyncMutex::new(None),
            interval: Duration::try_from_secs_f64(seconds).unwrap_or_default(),
        }
    }
    pub async fn wait_turn(&self) {
        let mut last = self.last.lock().await;
        if let Some(t) = *last {
            if let Some(deadline) = t.checked_add(self.interval) {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            }
        }
        *last = Some(Instant::now());
    }
}
pub struct JusticeHttpClient {
    pub session: reqwest::Client,
    pub origin: String,
    limiter: std::sync::Arc<RateLimiter>,
    blocked: AtomicBool,
}
impl JusticeHttpClient {
    pub fn new(origin: &str) -> Result<Self, crate::Error> {
        Self::with_limiter(origin, std::sync::Arc::new(RateLimiter::new(0.05)))
    }
    /// Client whose requests share `limiter` with other clients, so a batch of companies
    /// keeps one pace however many sessions it opens.
    pub fn with_limiter(
        origin: &str,
        limiter: std::sync::Arc<RateLimiter>,
    ) -> Result<Self, crate::Error> {
        Ok(Self {
            session: reqwest::Client::builder()
                .no_proxy()
                .cookie_store(true)
                .redirect(redirect_policy())
                .timeout(Duration::from_secs(8))
                .default_headers({
                    let mut h = reqwest::header::HeaderMap::new();
                    h.insert("Accept", ACCEPT.parse()?);
                    h.insert("Accept-Language", "cs,en;q=0.8".parse()?);
                    h.insert("Connection", "keep-alive".parse()?);
                    h
                })
                .build()?,
            origin: origin.trim_end_matches('/').into(),
            limiter,
            blocked: AtomicBool::new(false),
        })
    }
    /// True once any request hit the block page; later requests are not sent.
    pub fn blocked(&self) -> bool {
        self.blocked.load(Ordering::Relaxed)
    }
    pub async fn fetch(
        &self,
        url: &str,
        ico: &str,
        step: &str,
        referer: Option<&str>,
        bytes: bool,
    ) -> Option<Vec<u8>> {
        let attachment = ["step3_xml_", "step3_xhtml_", "step3_pdf_"]
            .iter()
            .any(|p| step.starts_with(p));
        let retries = usize::from(!attachment);
        let agent = USER_AGENTS[rand::random_range(0..USER_AGENTS.len())];
        let default_ref = format!("{}/ias/ui/", self.origin);
        for attempt in 0..=retries {
            if self.blocked() {
                return None;
            }
            // Attachments count too: every request is one more hit on the registry.
            self.limiter.wait_turn().await;
            let result = self
                .session
                .get(url)
                .header("User-Agent", agent)
                .header("Referer", referer.unwrap_or(&default_ref))
                .timeout(Duration::from_secs(if attachment { 12 } else { 8 }))
                .send()
                .await;
            let error = match result {
                Ok(r) if is_blocked(&r) => {
                    self.blocked.store(true, Ordering::Relaxed);
                    log(
                        "ERROR",
                        &format!("justice-scraper ico={ico} status=blocked step={step} url={url}"),
                    );
                    return None;
                }
                Ok(r) => {
                    let status = r.status();
                    if status.is_success() {
                        let content_type = r
                            .headers()
                            .get("Content-Type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        if bytes {
                            match r.bytes().await {
                                Ok(b) => {
                                    if b.starts_with(b"<!DOC")
                                        || b.starts_with(b"<html")
                                        || b.starts_with(b"<HTML")
                                        || content_type.contains("text/html")
                                    {
                                        log("INFO",&format!("justice-scraper ico={ico} status=html_instead_of_file step={step}"));
                                        return None;
                                    }
                                    return Some(b.to_vec());
                                }
                                Err(e) => Some(e),
                            }
                        } else {
                            match r.text().await {
                                Ok(s) => return Some(s.into_bytes()),
                                Err(e) => Some(e),
                            }
                        }
                    } else {
                        log(
                            "INFO",
                            &format!(
                                "justice-scraper ico={ico} status=http_{} step={step} attempt={}",
                                status.as_u16(),
                                attempt + 1
                            ),
                        );
                        if !status.is_server_error() || attempt == retries {
                            return None;
                        }
                        None
                    }
                }
                Err(e) => Some(e),
            };
            if let Some(e) = error {
                log(
                    "INFO",
                    &format!(
                        "justice-scraper ico={ico} status=error step={step} error={} attempt={}",
                        if e.is_timeout() {
                            "TimeoutError"
                        } else {
                            "ClientError"
                        },
                        attempt + 1
                    ),
                );
                if attempt == retries {
                    return None;
                }
            }
            if attempt < retries {
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
            }
        }
        None
    }
    pub async fn text(
        &self,
        url: &str,
        ico: &str,
        step: &str,
        referer: Option<&str>,
    ) -> Option<String> {
        self.fetch(url, ico, step, referer, false)
            .await
            .and_then(|b| String::from_utf8(b).ok())
    }
}

// Importing the original library installed the console handler before the batch script.
pub fn init_batch_log() -> Result<(), crate::Error> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("batch_scraper.log")?;
    *LOGGER.lock().unwrap() = None;
    Ok(())
}
