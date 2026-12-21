use crate::errors::Result;
use crate::sources::{image_id, ImageCandidate, ImageSource, SourceKind};
use anyhow::Context;
use async_trait::async_trait;
use feed_rs::parser;
use regex::Regex;
use reqwest::header::CONTENT_TYPE;
use reqwest::Client;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::time::sleep;
use url::Url;

#[derive(Debug, Clone)]
pub struct RssSource {
    url: String,
    max_items: usize,
    download_dir: PathBuf,
    client: Client,
    html_img_regex: Regex,
}

impl RssSource {
    pub fn new(url: String, max_items: usize, download_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&download_dir)
            .with_context(|| format!("failed to create {}", download_dir.display()))?;

        Ok(Self {
            url,
            max_items,
            download_dir,
            client: shared_client().clone(),
            html_img_regex: Regex::new(r#"https?://[^"'\s>]+\.(jpg|jpeg|png|gif|bmp|webp)"#)?,
        })
    }

    fn extract_feed_image_urls(&self, body: &[u8]) -> Result<Vec<String>> {
        let feed = parser::parse(body)?;
        let mut urls = Vec::new();
        let mut seen = HashSet::new();

        for entry in feed.entries {
            for link in entry.links {
                if looks_like_image_url(&link.href) && seen.insert(link.href.clone()) {
                    urls.push(link.href);
                }
            }

            if let Some(summary) = entry.summary {
                for image_url in self.find_urls_in_text(&summary.content) {
                    if seen.insert(image_url.clone()) {
                        urls.push(image_url);
                    }
                }
            }

            if let Some(content) = entry.content {
                if let Some(body) = content.body {
                    for image_url in self.find_urls_in_text(&body) {
                        if seen.insert(image_url.clone()) {
                            urls.push(image_url);
                        }
                    }
                }
            }
        }

        Ok(urls)
    }

    fn find_urls_in_text(&self, text: &str) -> Vec<String> {
        self.html_img_regex
            .find_iter(text)
            .map(|m| m.as_str().to_string())
            .collect()
    }
}

#[async_trait]
impl ImageSource for RssSource {
    fn name(&self) -> &str {
        "rss"
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Rss
    }

    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>> {
        let body = self
            .client
            .get(&self.url)
            .send()
            .await
            .with_context(|| format!("failed request for {}", self.url))?
            .error_for_status()
            .with_context(|| format!("feed returned non-success for {}", self.url))?
            .bytes()
            .await
            .with_context(|| format!("failed reading feed bytes from {}", self.url))?;

        let feed_urls = self.extract_feed_image_urls(&body)?;
        let mut candidates = Vec::new();

        for image_url in feed_urls.into_iter().take(self.max_items) {
            let mtime = find_cached_image_path(&self.download_dir, &image_url)?
                .and_then(|path| fs::metadata(&path).ok())
                .and_then(|meta| meta.modified().ok());
            candidates.push(ImageCandidate::rss(
                image_id("rss", &PathBuf::from(&image_url)),
                image_url,
                self.download_dir.clone(),
                mtime,
            ));
        }

        Ok(candidates)
    }
}

pub fn find_cached_image_path(download_dir: &Path, image_url: &str) -> Result<Option<PathBuf>> {
    find_cached_image_path_by_hash(download_dir, &hash_image_url(image_url))
}

pub async fn resolve_image_path(download_dir: &Path, image_url: &str) -> Result<Option<PathBuf>> {
    let url_hash = hash_image_url(image_url);
    if let Some(path) = find_cached_image_path_by_hash(download_dir, &url_hash)? {
        return Ok(Some(path));
    }

    let download_key = format!("{}:{url_hash}", download_dir.display());
    loop {
        if let Some(path) = find_cached_image_path_by_hash(download_dir, &url_hash)? {
            return Ok(Some(path));
        }

        let Some(_guard) = try_acquire_download(download_key.clone()) else {
            sleep(Duration::from_millis(50)).await;
            continue;
        };

        if let Some(path) = find_cached_image_path_by_hash(download_dir, &url_hash)? {
            return Ok(Some(path));
        }

        return download_image_to_cache(download_dir, image_url, &url_hash).await;
    }
}

fn shared_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // reqwest's provider-neutral rustls feature keeps Linux builds on the
        // portable ring backend instead of requiring the AWS-LC C toolchain.
        // A provider may already have been installed by another TLS consumer.
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::builder()
            .user_agent("aura/0.1 (+https://example.invalid)")
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("RSS HTTP client must build")
    })
}

fn active_downloads() -> &'static Mutex<HashSet<String>> {
    static ACTIVE_DOWNLOADS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE_DOWNLOADS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn try_acquire_download(key: String) -> Option<DownloadGuard> {
    let mut active = active_downloads()
        .lock()
        .expect("RSS download lock should not be poisoned");
    if active.insert(key.clone()) {
        Some(DownloadGuard { key })
    } else {
        None
    }
}

struct DownloadGuard {
    key: String,
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = active_downloads().lock() {
            active.remove(&self.key);
        }
    }
}

async fn download_image_to_cache(
    download_dir: &Path,
    image_url: &str,
    url_hash: &str,
) -> Result<Option<PathBuf>> {
    let response = shared_client()
        .get(image_url)
        .send()
        .await
        .with_context(|| format!("failed request for {image_url}"))?;
    let mut response = response
        .error_for_status()
        .with_context(|| format!("feed image url returned non-success for {image_url}"))?;

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .map(|v| v.to_ascii_lowercase());

    if let Some(content_type) = &content_type {
        if !content_type.starts_with("image/") && !looks_like_image_url(image_url) {
            return Ok(None);
        }
    }

    let ext = extension_from_content_type(content_type.as_deref())
        .or_else(|| extension_from_url(image_url))
        .unwrap_or_else(|| "jpg".to_string());
    let output = download_dir.join(format!("{url_hash}.{ext}"));
    if output.exists() && output.is_file() {
        return Ok(Some(output));
    }

    tokio::fs::create_dir_all(download_dir)
        .await
        .with_context(|| format!("failed to create {}", download_dir.display()))?;

    // A partial download must never match the cache lookup, even if prefetch is cancelled.
    let (file, tmp) = tempfile::NamedTempFile::new_in(download_dir)
        .with_context(|| {
            format!(
                "failed to create temporary file in {}",
                download_dir.display()
            )
        })?
        .into_parts();
    let mut writer = BufWriter::with_capacity(128 * 1024, tokio::fs::File::from_std(file));
    let mut received_data = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("failed reading bytes from {image_url}"))?
    {
        received_data |= !chunk.is_empty();
        writer
            .write_all(&chunk)
            .await
            .with_context(|| format!("failed to write {}", tmp.display()))?;
    }
    if !received_data {
        return Ok(None);
    }
    writer
        .flush()
        .await
        .with_context(|| format!("failed to flush {}", tmp.display()))?;
    drop(writer);

    if let Some(existing) = find_cached_image_path_by_hash(download_dir, url_hash)? {
        return Ok(Some(existing));
    }

    match tmp.persist_noclobber(&output) {
        Ok(()) => Ok(Some(output)),
        Err(error) => {
            if let Some(existing) = find_cached_image_path_by_hash(download_dir, url_hash)? {
                Ok(Some(existing))
            } else {
                Err(error).with_context(|| format!("failed to move {}", output.display()))
            }
        }
    }
}

fn find_cached_image_path_by_hash(download_dir: &Path, url_hash: &str) -> Result<Option<PathBuf>> {
    if !download_dir.exists() {
        return Ok(None);
    }

    let mut matches = Vec::new();
    for entry in fs::read_dir(download_dir)
        .with_context(|| format!("failed to read {}", download_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if stem == url_hash {
            matches.push(path);
        }
    }

    matches.sort();
    Ok(matches.into_iter().next())
}

fn hash_image_url(image_url: &str) -> String {
    blake3::hash(image_url.as_bytes()).to_hex().to_string()
}

fn looks_like_image_url(url: &str) -> bool {
    extension_from_url(url)
        .map(|ext| {
            matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp"
            )
        })
        .unwrap_or(false)
}

fn extension_from_url(url: &str) -> Option<String> {
    Url::parse(url).ok().and_then(|parsed| {
        Path::new(parsed.path())
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|x| x.to_ascii_lowercase())
    })
}

fn extension_from_content_type(content_type: Option<&str>) -> Option<String> {
    let content_type = content_type?;
    if content_type.starts_with("image/jpeg") || content_type.starts_with("image/jpg") {
        Some("jpg".to_string())
    } else if content_type.starts_with("image/png") {
        Some("png".to_string())
    } else if content_type.starts_with("image/gif") {
        Some("gif".to_string())
    } else if content_type.starts_with("image/webp") {
        Some("webp".to_string())
    } else if content_type.starts_with("image/bmp") {
        Some("bmp".to_string())
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    #[derive(Clone, Debug)]
    pub(crate) struct ResponseSpec {
        pub status: u16,
        pub content_type: String,
        pub body: Vec<u8>,
        pub declared_length: Option<usize>,
    }

    impl ResponseSpec {
        pub(crate) fn ok(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                content_type: content_type.to_string(),
                body: body.into(),
                declared_length: None,
            }
        }
    }

    pub(crate) struct TestServer {
        base_url: String,
        responses: Arc<Mutex<HashMap<String, ResponseSpec>>>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        shutdown: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        pub(crate) fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("failed to bind test server");
            listener
                .set_nonblocking(true)
                .expect("failed to set nonblocking");
            let address = listener.local_addr().expect("failed to read local address");
            let responses = Arc::new(Mutex::new(HashMap::new()));
            let hits = Arc::new(Mutex::new(HashMap::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let thread = {
                let responses = Arc::clone(&responses);
                let hits = Arc::clone(&hits);
                let shutdown = Arc::clone(&shutdown);
                thread::spawn(move || {
                    while !shutdown.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => handle_connection(stream, &responses, &hits),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };

            Self {
                base_url: format!("http://{address}"),
                responses,
                hits,
                shutdown,
                thread: Some(thread),
            }
        }

        pub(crate) fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base_url)
        }

        pub(crate) fn set_response(&self, path: &str, response: ResponseSpec) {
            self.responses
                .lock()
                .expect("test server responses lock poisoned")
                .insert(path.to_string(), response);
        }

        pub(crate) fn hits(&self, path: &str) -> usize {
            self.hits
                .lock()
                .expect("test server hits lock poisoned")
                .get(path)
                .copied()
                .unwrap_or(0)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn handle_connection(
        mut stream: TcpStream,
        responses: &Arc<Mutex<HashMap<String, ResponseSpec>>>,
        hits: &Arc<Mutex<HashMap<String, usize>>>,
    ) {
        // macOS inherits the listener's nonblocking mode, so write_all can
        // return WouldBlock partway through a large response.
        stream
            .set_nonblocking(false)
            .expect("failed to set test connection to blocking mode");
        let mut buffer = [0_u8; 4096];
        let size = match stream.read(&mut buffer) {
            Ok(0) => return, // Shutdown wake-up connection.
            Ok(size) => size,
            Err(_) => return,
        };
        let request = String::from_utf8_lossy(&buffer[..size]);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();

        {
            let mut counts = hits.lock().expect("test server hits lock poisoned");
            *counts.entry(path.clone()).or_insert(0) += 1;
        }

        let response = responses
            .lock()
            .expect("test server responses lock poisoned")
            .get(&path)
            .cloned()
            .unwrap_or_else(|| ResponseSpec {
                status: 404,
                content_type: "text/plain".to_string(),
                body: b"not found".to_vec(),
                declared_length: None,
            });

        let status_text = match response.status {
            200 => "OK",
            404 => "Not Found",
            _ => "OK",
        };
        let headers = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.status,
            status_text,
            response.content_type,
            response.declared_length.unwrap_or(response.body.len())
        );
        stream
            .write_all(headers.as_bytes())
            .and_then(|()| stream.write_all(&response.body))
            .expect("failed to write test HTTP response");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::ImageSource;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
    use std::io::Cursor;
    use tempfile::tempdir;
    use test_support::{ResponseSpec, TestServer};

    #[test]
    fn finds_cached_image_by_url_hash_stem() {
        let tmp = tempdir().unwrap();
        let image_url = "https://example.com/photo";
        let cached = tmp
            .path()
            .join(format!("{}.webp", hash_image_url(image_url)));
        fs::write(&cached, b"cached").unwrap();

        let resolved = find_cached_image_path(tmp.path(), image_url).unwrap();
        assert_eq!(resolved, Some(cached));
    }

    #[tokio::test]
    async fn refresh_returns_rss_candidates_without_downloading_images() {
        let server = TestServer::start();
        let image_path = "/image-one.png";
        let feed_path = "/feed.xml";
        server.set_response(
            feed_path,
            ResponseSpec::ok(
                "application/rss+xml",
                feed_xml(&server.url(image_path)).into_bytes(),
            ),
        );
        server.set_response(image_path, ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let mut source = RssSource::new(server.url(feed_path), 10, tmp.path().join("rss")).unwrap();

        let candidates = source.refresh().await.unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(server.hits(feed_path), 1);
        assert_eq!(server.hits(image_path), 0);
        assert!(candidates[0].cached_local_path().unwrap().is_none());
    }

    #[tokio::test]
    async fn resolve_image_path_uses_url_hash_filename_and_cache_hit() {
        let server = TestServer::start();
        let image_path = "/image";
        server.set_response(image_path, ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let image_url = server.url(image_path);

        let first = resolve_image_path(tmp.path(), &image_url)
            .await
            .unwrap()
            .unwrap();
        let second = resolve_image_path(tmp.path(), &image_url)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(first, second);
        assert_eq!(
            first.file_stem().and_then(|stem| stem.to_str()),
            Some(hash_image_url(&image_url).as_str())
        );
        assert_eq!(first.extension().and_then(|ext| ext.to_str()), Some("png"));
        assert_eq!(server.hits(image_path), 1);
    }

    #[tokio::test]
    async fn concurrent_downloads_publish_one_complete_file() {
        let server = TestServer::start();
        let url = server.url("/large.jpg");
        let bytes: Vec<_> = (0..512 * 1024 + 11).map(|i| (i % 251) as u8).collect();
        server.set_response("/large.jpg", ResponseSpec::ok("image/jpeg", bytes.clone()));
        let tmp = tempdir().unwrap();
        let (a, b) = tokio::join!(
            resolve_image_path(tmp.path(), &url),
            resolve_image_path(tmp.path(), &url),
        );
        let path = a.unwrap().unwrap();
        assert_eq!(b.unwrap().unwrap(), path);
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(server.hits("/large.jpg"), 1);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn empty_and_interrupted_downloads_do_not_poison_cache() {
        let server = TestServer::start();
        let url = server.url("/partial.jpg");
        let tmp = tempdir().unwrap();
        server.set_response("/partial.jpg", ResponseSpec::ok("image/jpeg", Vec::new()));
        assert!(resolve_image_path(tmp.path(), &url)
            .await
            .unwrap()
            .is_none());
        let mut interrupted = ResponseSpec::ok("image/jpeg", vec![1; 256 * 1024]);
        interrupted.declared_length = Some(interrupted.body.len() + 1);
        server.set_response("/partial.jpg", interrupted);
        assert!(resolve_image_path(tmp.path(), &url).await.is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);

        server.set_response("/partial.jpg", ResponseSpec::ok("image/jpeg", b"complete"));
        let path = resolve_image_path(tmp.path(), &url).await.unwrap().unwrap();
        assert_eq!(fs::read(path).unwrap(), b"complete");
    }

    #[tokio::test]
    async fn refresh_detects_existing_cached_file_after_feed_refetch() {
        let server = TestServer::start();
        let image_path = "/image-two.png";
        let feed_path = "/feed.xml";
        let image_url = server.url(image_path);
        server.set_response(
            feed_path,
            ResponseSpec::ok("application/rss+xml", feed_xml(&image_url).into_bytes()),
        );
        server.set_response(image_path, ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let mut source = RssSource::new(server.url(feed_path), 10, tmp.path().join("rss")).unwrap();

        let first = source.refresh().await.unwrap();
        first[0].prefetch().await.unwrap();
        let second = source.refresh().await.unwrap();

        assert_eq!(server.hits(image_path), 1);
        assert!(second[0].cached_local_path().unwrap().is_some());
        assert!(second[0].mtime.is_some());
    }

    fn feed_xml(image_url: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Aura Test Feed</title>
    <item>
      <title>One</title>
      <link>{image_url}</link>
    </item>
  </channel>
</rss>"#
        )
    }

    fn tiny_png_bytes() -> Vec<u8> {
        let image: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(1, 1, Rgba([10, 20, 30, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }
}
