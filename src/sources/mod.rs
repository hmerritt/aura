pub mod directory;
pub mod rss;
pub mod single;

use crate::cache::CacheManager;
use crate::config::{AuraConfig, SourceConfig};
use crate::errors::Result;
use anyhow::Context;
use async_trait::async_trait;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy)]
pub enum Origin {
    File,
    Directory,
    Rss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    File,
    Directory,
    Rss,
}

#[derive(Debug, Clone)]
pub enum ImageLocation {
    Local(PathBuf),
    Rss {
        image_url: String,
        download_dir: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct ImageCandidate {
    pub id: Arc<str>,
    pub origin: Origin,
    pub location: ImageLocation,
    pub mtime: Option<SystemTime>,
}

impl ImageCandidate {
    pub fn local(
        id: impl Into<Arc<str>>,
        origin: Origin,
        path: PathBuf,
        mtime: Option<SystemTime>,
    ) -> Self {
        Self {
            id: id.into(),
            origin,
            location: ImageLocation::Local(path),
            mtime,
        }
    }

    pub fn rss(
        id: impl Into<Arc<str>>,
        image_url: String,
        download_dir: PathBuf,
        mtime: Option<SystemTime>,
    ) -> Self {
        Self {
            id: id.into(),
            origin: Origin::Rss,
            location: ImageLocation::Rss {
                image_url,
                download_dir,
            },
            mtime,
        }
    }

    pub fn display_source(&self) -> Cow<'_, str> {
        match &self.location {
            ImageLocation::Local(path) => path.to_string_lossy(),
            ImageLocation::Rss { image_url, .. } => Cow::Borrowed(image_url),
        }
    }

    pub fn is_prefetchable(&self) -> bool {
        matches!(self.location, ImageLocation::Rss { .. })
    }

    #[cfg(test)]
    pub fn cached_local_path(&self) -> Result<Option<PathBuf>> {
        match &self.location {
            ImageLocation::Local(path) => Ok(Some(path.clone())),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => rss::find_cached_image_path(download_dir, image_url),
        }
    }

    pub async fn resolve_local_path(&self) -> Result<Option<PathBuf>> {
        match &self.location {
            ImageLocation::Local(path) => Ok(Some(path.clone())),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => rss::resolve_image_path(download_dir, image_url).await,
        }
    }

    pub async fn prefetch(&self) -> Result<()> {
        if let ImageLocation::Rss {
            image_url,
            download_dir,
        } = &self.location
        {
            let _ = rss::resolve_image_path(download_dir, image_url).await?;
        }
        Ok(())
    }
}

#[async_trait]
pub trait ImageSource: Send {
    fn name(&self) -> &str;
    fn kind(&self) -> SourceKind;
    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>>;
}

pub fn build_sources(
    config: &AuraConfig,
    cache: Arc<CacheManager>,
) -> Result<Vec<Box<dyn ImageSource>>> {
    let mut sources: Vec<Box<dyn ImageSource>> = Vec::new();

    for source in &config.image.sources {
        match source {
            SourceConfig::File { path } => {
                sources.push(Box::new(single::SingleSource::new(path.clone())));
            }
            SourceConfig::Directory {
                path,
                recursive,
                extensions,
            } => {
                sources.push(Box::new(directory::DirectorySource::new(
                    path.clone(),
                    *recursive,
                    extensions.clone().unwrap_or_default(),
                )));
            }
            SourceConfig::Rss {
                url,
                max_items,
                download_dir,
            } => {
                let dir = if let Some(download_dir) = download_dir {
                    download_dir.clone()
                } else {
                    cache
                        .ensure_remote_source_dir(url)
                        .with_context(|| format!("failed to initialize RSS cache for {url}"))?
                };
                sources.push(Box::new(rss::RssSource::new(url.clone(), *max_items, dir)?));
            }
        }
    }

    Ok(sources)
}

pub fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "bmp" | "gif" | "webp"
            )
        })
        .unwrap_or(false)
}

pub fn image_id(prefix: &str, path: &Path) -> Arc<str> {
    let raw = format!("{prefix}:{}", path.to_string_lossy());
    Arc::from(blake3::hash(raw.as_bytes()).to_hex().as_str())
}
