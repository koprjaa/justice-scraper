// Project: justice-scraper
// File: src/jobs.rs
// Description: Concurrent CSV scraping and document downloads.
// Author: Jan Alexandr Kopřiva
// License: AGPL-3.0-or-later
use crate::{
    html::*,
    http::*,
    parsers::extract_pdf_text,
    service::{fetch_or_stop, normalize_ico},
    Error,
};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinSet};
/// How hard the batch, the range scan and the downloader hit or.justice.cz. The default is one
/// worker and one request per second; 10 workers without a pause got the IP blocked
/// within 2 seconds (9. 12. 2026).
#[derive(Clone, Debug)]
pub struct Pace {
    pub workers: usize,
    pub delay: Duration,
}
impl Default for Pace {
    fn default() -> Self {
        Self {
            workers: 1,
            delay: Duration::from_secs(1),
        }
    }
}
impl Pace {
    /// Default pace, overridable with `JUSTICE_WORKERS` and `JUSTICE_DELAY_MS`.
    pub fn from_env() -> Result<Self, Error> {
        let mut pace = Self::default();
        if let Ok(v) = std::env::var("JUSTICE_WORKERS") {
            pace.workers = v.trim().parse()?;
            if pace.workers == 0 {
                return Err("JUSTICE_WORKERS must be at least 1".into());
            }
        }
        if let Ok(v) = std::env::var("JUSTICE_DELAY_MS") {
            pace.delay = Duration::from_millis(v.trim().parse()?);
        }
        Ok(pace)
    }
    fn limiter(&self) -> Arc<RateLimiter> {
        Arc::new(RateLimiter::new(self.delay.as_secs_f64()))
    }
}
pub fn writer<W: std::io::Write>(w: W) -> csv::Writer<W> {
    csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(w)
}
async fn range_fetch(
    client: &reqwest::Client,
    limiter: &RateLimiter,
    url: &str,
) -> Result<Option<String>, Error> {
    for (attempt, delay) in [1, 2, 4].into_iter().enumerate() {
        match paced_get(
            limiter,
            client
                .get(url)
                .header("User-Agent", RANGE_AGENT)
                .header("Accept", ACCEPT)
                .header("Accept-Language", "cs,en;q=0.8")
                .header("Referer", format!("{ORIGIN}/ias/ui/")),
        )
        .await
        {
            Err(e) if is_block(&e) => return Err(e),
            Ok(r) => {
                if r.status().as_u16() == 200 {
                    if let Ok(s) = r.text().await {
                        return Ok(Some(s));
                    }
                } else {
                    log(
                        "WARNING",
                        &format!(
                            "[{url}] HTTP {} (attempt {}/3)",
                            r.status().as_u16(),
                            attempt + 1
                        ),
                    );
                }
            }
            Err(e) => log(
                "WARNING",
                &format!(
                    "[{url}] {} (attempt {}/3)",
                    if e.downcast_ref::<reqwest::Error>()
                        .is_some_and(reqwest::Error::is_timeout)
                    {
                        "TimeoutError"
                    } else {
                        "ClientError"
                    },
                    attempt + 1
                ),
            ),
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
    Ok(None)
}
pub async fn scrape_range(
    start: u64,
    end: u64,
    output: &Path,
    origin: &str,
    pace: &Pace,
) -> Result<usize, Error> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .cookie_store(true)
        .redirect(redirect_policy())
        .timeout(Duration::from_secs(20))
        .build()?;
    let sem = Arc::new(Semaphore::new(pace.workers));
    let limiter = pace.limiter();
    let mut tasks = JoinSet::new();
    for id in start..=end {
        let client = client.clone();
        let sem = sem.clone();
        let limiter = limiter.clone();
        let origin = origin.to_owned();
        tasks.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return Ok(None);
            };
            let Some(main) = range_fetch(
                &client,
                &limiter,
                &format!("{origin}/ias/ui/vypis-sl-firma?subjektId={id:06}"),
            )
            .await?
            else {
                return Ok(None);
            };
            let (ico, detail, date) = parse_main_page(&main);
            let (Some(ico), Some(detail)) = (ico, detail) else {
                return Ok(None);
            };
            let detail = detail.replacen(ORIGIN, &origin, 1);
            let Some(html) = range_fetch(&client, &limiter, &detail).await? else {
                return Ok(None);
            };
            Ok::<_, Error>(
                parse_document_link(&html)
                    .map(|(url, kind)| [ico, date.unwrap_or_default(), url, kind]),
            )
        });
    }
    // Rows go to a sibling file first, so a failed run cannot destroy the last good output.
    let mut partial = output.as_os_str().to_owned();
    partial.push(".part");
    let partial = std::path::PathBuf::from(partial);
    let mut csv = writer(fs::File::create(&partial)?);
    csv.write_record(["ico", "vznik_listiny", "link", "typ"])?;
    let mut count = 0;
    while let Some(row) = tasks.join_next().await {
        match row {
            Ok(Ok(Some(row))) => {
                csv.write_record(row)?;
                count += 1;
            }
            Ok(Err(e)) => {
                // Blocked: keep the last good output, the partial scan is worthless.
                tasks.abort_all();
                drop(csv);
                fs::remove_file(&partial)?;
                log("ERROR", &e.to_string());
                return Err(e);
            }
            Err(e) => log("ERROR", &format!("Task failed: {e}")),
            Ok(Ok(None)) => (),
        }
    }
    csv.flush()?;
    drop(csv);
    if count == 0 && output.exists() {
        fs::remove_file(&partial)?;
        return Err(format!("no rows scraped, kept the existing {}", output.display()).into());
    }
    fs::rename(&partial, output)?;
    log(
        "INFO",
        &format!("Finished: saved {count} rows to {}", output.display()),
    );
    Ok(count)
}
fn read_rows(path: &Path) -> Result<Vec<csv::StringRecord>, Error> {
    let raw = fs::read(path)?;
    // Python opens input CSVs with universal newline translation, including
    // carriage returns inside quoted fields.
    let mut bytes = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'\r' {
            bytes.push(b'\n');
            index += if raw.get(index + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
        } else {
            bytes.push(raw[index]);
            index += 1;
        }
    }
    let mut rows = vec![];
    let mut prefix = bytes.as_slice();
    // The CSV crate skips blank lines; Python consumes a blank first header.
    while prefix.starts_with(b"\r") || prefix.starts_with(b"\n") {
        let skip = if prefix.starts_with(b"\r\n") { 2 } else { 1 };
        rows.push(csv::StringRecord::new());
        prefix = &prefix[skip..];
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes.as_slice());
    rows.extend(reader.records().collect::<Result<Vec<_>, _>>()?);
    Ok(rows)
}
/// Key under which a company counts as processed: the registry number, however it was typed.
fn ico_key(raw: &str) -> String {
    normalize_ico(raw).unwrap_or_else(|| raw.to_owned())
}
pub async fn batch(input: &Path, output: &Path, pace: &Pace) -> Result<(), Error> {
    batch_from(input, output, ORIGIN, pace).await
}
pub async fn batch_from(
    input: &Path,
    output: &Path,
    origin: &str,
    pace: &Pace,
) -> Result<(), Error> {
    let processed: HashSet<String> = if output.exists() {
        read_rows(output)?
            .into_iter()
            .skip(1)
            .filter_map(|r| r.get(0).map(ico_key))
            .collect()
    } else {
        HashSet::new()
    };
    let icos: Vec<_> = read_rows(input)?
        .into_iter()
        .skip(1)
        .filter_map(|r| {
            r.get(0)
                .map(|s| s.trim_matches(crate::parsers::python_whitespace).to_owned())
        })
        .filter(|i| !processed.contains(&ico_key(i)))
        .collect();
    println!(
        "Total entries found. Already processed: {}. Remaining: {}",
        processed.len(),
        icos.len()
    );
    if icos.is_empty() {
        return Ok(());
    }
    let exists = output.exists();
    let mut csv = writer(OpenOptions::new().create(true).append(true).open(output)?);
    if !exists {
        csv.write_record([
            "ico",
            "subjektId",
            "dokumentId",
            "year",
            "documentUrl",
            "sourceType",
            "parserUsed",
            "sourceNotes",
        ])?;
        csv.flush()?;
    }
    let sem = Arc::new(Semaphore::new(pace.workers));
    let limiter = pace.limiter();
    let mut tasks = JoinSet::new();
    for ico in icos {
        let sem = sem.clone();
        let limiter = limiter.clone();
        let origin = origin.to_owned();
        tasks.spawn(async move {
            let _permit = sem.acquire_owned().await?;
            // A session per company, as before; the pace is shared.
            fetch_or_stop(&JusticeHttpClient::with_limiter(&origin, limiter)?, &ico).await
        });
    }
    let mut failed = 0;
    while let Some(res) = tasks.join_next().await {
        match res {
            // A failed request is not "no records": leave it unrecorded so the next run retries it.
            Ok(Ok(v)) if v.get("failed").is_some() => {
                failed += 1;
                log(
                    "ERROR",
                    &format!(
                        "ICO {} not recorded, will be retried: {}",
                        v["ico"], v["failed"]
                    ),
                );
            }
            Ok(Ok(v)) => {
                let value = |v: &serde_json::Value| {
                    if v.is_null() {
                        "".into()
                    } else if let Some(s) = v.as_str() {
                        s.into()
                    } else {
                        v.to_string()
                    }
                };
                let records = v["financials"].as_array().unwrap();
                if records.is_empty() {
                    csv.write_record([
                        value(&v["ico"]),
                        value(&v["subjektId"]),
                        "".into(),
                        "".into(),
                        "".into(),
                        "".into(),
                        "".into(),
                        "no_records".into(),
                    ])?;
                } else {
                    for f in records {
                        csv.write_record([
                            value(&v["ico"]),
                            value(&v["subjektId"]),
                            value(&f["dokumentId"]),
                            value(&f["year"]),
                            value(&f["documentUrl"]),
                            value(&f["sourceType"]),
                            value(&f["parserUsed"]),
                            f["sourceNotes"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|v| v.as_str().unwrap_or(""))
                                .collect::<Vec<_>>()
                                .join("|"),
                        ])?;
                    }
                }
                csv.flush()?;
            }
            Ok(Err(e)) if is_block(&e) => {
                tasks.abort_all();
                log("ERROR", &e.to_string());
                return Err(e);
            }
            Ok(Err(e)) => log("ERROR", &format!("Error processing ICO: {e}")),
            Err(e) => log("ERROR", &format!("Error processing ICO: {e}")),
        }
    }
    if failed > 0 {
        return Err(
            format!("{failed} companies failed and were not recorded; run again to retry").into(),
        );
    }
    Ok(())
}
pub async fn download(input: &Path, dir: &Path, origin: &str, pace: &Pace) -> Result<(), Error> {
    fs::create_dir_all(dir)?;
    if !input.exists() {
        println!(
            "File {} not found. Run batch_scraper first.",
            input.display()
        );
        return Ok(());
    }
    let rows = read_rows(input)?;
    if rows.first().is_none_or(|row| row.is_empty()) {
        return Ok(());
    }
    let rows = rows
        .into_iter()
        .skip(1)
        .filter(|r| r.len() >= 4 && !r[1].is_empty() && !r[2].is_empty())
        .collect::<Vec<_>>();
    println!("Found {} documents to download.", rows.len());
    let queue = Arc::new(tokio::sync::Mutex::new(std::collections::VecDeque::from(
        rows,
    )));
    let mut tasks = JoinSet::new();
    let limiter = pace.limiter();
    for _ in 0..pace.workers {
        let queue = queue.clone();
        let dir = dir.to_owned();
        let origin = origin.to_owned();
        let limiter = limiter.clone();
        tasks.spawn(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .cookie_store(true)
                .redirect(redirect_policy())
                .timeout(Duration::from_secs(30))
                .user_agent(USER_AGENTS[0])
                .build()?;
            loop {
                let Some(row) = queue.lock().await.pop_front() else {
                    break;
                };
                if let Err(e) = download_one(&client, &limiter, &row, &dir, &origin).await {
                    if is_block(&e) {
                        return Err(e);
                    }
                    log(
                        "ERROR",
                        &format!("{}: Exception during download: {e}", &row[0]),
                    );
                }
            }
            Ok::<(), Error>(())
        });
    }
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(Ok(())) => (),
            Ok(Err(e)) if is_block(&e) => {
                tasks.abort_all();
                log("ERROR", &e.to_string());
                return Err(e);
            }
            Ok(Err(e)) => log("ERROR", &format!("Exception during download: {e}")),
            Err(e) => log("ERROR", &format!("Exception during download: {e}")),
        }
    }
    Ok(())
}
async fn download_one(
    client: &reqwest::Client,
    limiter: &RateLimiter,
    row: &csv::StringRecord,
    dir: &Path,
    origin: &str,
) -> Result<(), Error> {
    let (ico, id, doc, year) = (&row[0], &row[1], &row[2], &row[3]);
    if !doc.chars().all(|c| c.is_ascii_digit()) {
        log(
            "ERROR",
            &format!("{ico}: Invalid dokument_id '{doc}', skipping"),
        );
        return Ok(());
    }
    // Every filename component must be safe, not only the document identifier.
    if [ico, year]
        .iter()
        .any(|s| s.contains(['/', '\\']) || *s == ".." || s.contains(':'))
    {
        log(
            "ERROR",
            &format!("{ico}: Invalid output filename, skipping"),
        );
        return Ok(());
    }
    let path = dir.join(format!("{ico}_{year}_{doc}.txt"));
    if path.exists() {
        return Ok(());
    }
    let list_url = format!("{origin}/ias/ui/vypis-sl-firma?subjektId={id}");
    let r = paced_get(limiter, client.get(&list_url).header("Accept", ACCEPT)).await?;
    if r.status().as_u16() != 200 {
        log(
            "ERROR",
            &format!(
                "{ico}: Failed to load listing page (HTTP {})",
                r.status().as_u16()
            ),
        );
        return Ok(());
    }
    let listing = r.text().await?;
    let listing = HtmlDoc::new(&listing);
    let href = listing
        .links
        .iter()
        .find(|h| h.contains(&format!("dokument={doc}")));
    let Some(href) = href else {
        log(
            "ERROR",
            &format!("{ico}: Dokument {doc} not found on listing page."),
        );
        return Ok(());
    };
    let detail_url = join(&list_url, href);
    let r = paced_get(
        limiter,
        client
            .get(&detail_url)
            .header("Accept", ACCEPT)
            .header("Referer", &list_url),
    )
    .await?;
    if r.status().as_u16() != 200 {
        log(
            "ERROR",
            &format!(
                "{ico}: Failed to load detail page (HTTP {})",
                r.status().as_u16()
            ),
        );
        return Ok(());
    }
    let detail = r.text().await?;
    if detail.contains("Neplatný odkaz") {
        log(
            "ERROR",
            &format!("{ico}: Detail page returned 'Invalid link' despite session flow."),
        );
        return Ok(());
    }
    let detail = HtmlDoc::new(&detail);
    let Some(href) = detail
        .links
        .iter()
        .find(|h| h.contains("download") && !h.contains("GDPR"))
    else {
        log(
            "ERROR",
            &format!("{ico}: No download link found on detail page."),
        );
        return Ok(());
    };
    let r = paced_get(
        limiter,
        client
            .get(join(&detail_url, href))
            .header("Accept", ACCEPT)
            .header("Referer", &detail_url),
    )
    .await?;
    if r.status().as_u16() != 200 {
        log(
            "ERROR",
            &format!(
                "{ico}: Failed to download file (HTTP {})",
                r.status().as_u16()
            ),
        );
        return Ok(());
    }
    if r.headers()
        .get("Content-Type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .contains("text/html")
    {
        log(
            "ERROR",
            &format!("{ico}: Download returned HTML instead of a file."),
        );
        return Ok(());
    }
    let bytes = r.bytes().await?;
    match tokio::task::spawn_blocking(move || extract_pdf_text(&bytes, None)).await? {
        Ok(text) => {
            if text.trim().is_empty() {
                // Kept so the next run does not fetch it again, but flagged: a scan without
                // a text layer, or not the statement at all.
                log(
                    "WARNING",
                    &format!(
                        "{ico}: SUSPICIOUS empty text (0 B) from PDF, check {}",
                        path.display()
                    ),
                );
            }
            #[cfg(windows)]
            let text = text.replace('\n', "\r\n");
            // A half-written file would be skipped as "already downloaded" next run.
            let partial = path.with_extension("txt.part");
            fs::write(&partial, text)?;
            fs::rename(partial, path)?;
        }
        Err(_) => log("ERROR", &format!("{ico}: Failed to extract text from PDF")),
    };
    Ok(())
}
struct HtmlDoc {
    links: Vec<String>,
}
impl HtmlDoc {
    fn new(s: &str) -> Self {
        let doc = scraper::Html::parse_document(s);
        Self {
            links: doc
                .select(&select("a[href]"))
                .filter_map(|a| a.value().attr("href").map(str::to_owned))
                .collect(),
        }
    }
}
pub fn cli_help(name: &str, description: &str) -> bool {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{description}\n\nUsage: {name}\n\nOptions:\n  -h, --help  Print help\n\nRun from the directory containing the input CSV files. No configuration or environment variables are required. PDF OCR in the library needs pdftoppm and tesseract (ces+eng) on PATH.\n\nAll three commands send one request per second by default. JUSTICE_WORKERS and JUSTICE_DELAY_MS change that. A redirect to the registry block page stops the run with exit code 1.");
        true
    } else {
        false
    }
}
