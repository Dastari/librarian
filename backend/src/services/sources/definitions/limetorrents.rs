//! LimeTorrents source implementation

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use async_graphql::async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use scraper::{Html, Selector};

use crate::services::rate_limiter::RateLimitedClient;
use crate::services::sources::categories::CategoryMapping;
use crate::services::sources::categories::cats;
use crate::services::sources::{
    BookSearchParam, MovieSearchParam, MusicSearchParam, Source, SourceCapabilities, SourceQuery,
    SourceRelease, SourceType, TrackerType, TvSearchParam,
};

pub struct LimeTorrentsSource {
    id: String,
    name: String,
    site_link: String,
    client: Client,
    downloader: crate::services::indexer_destination::IndexerDownloader,
    rate_limiter: RateLimitedClient,
    capabilities: SourceCapabilities,
    _settings: HashMap<String, String>,
}

impl LimeTorrentsSource {
    pub fn new(
        id: String,
        name: String,
        site_url: Option<String>,
        settings: HashMap<String, String>,
    ) -> Result<Self> {
        let site_link = site_url.unwrap_or_else(|| "https://www.limetorrents.lol/".to_string());
        let destination =
            crate::services::indexer_destination::DestinationPolicy::for_site(&site_link);
        Ok(Self {
            id,
            name,
            site_link,
            client: crate::services::indexer_destination::indexer_client_builder(
                destination.clone(),
            )
            .gzip(true)
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?,
            downloader: download_client(destination)?,
            rate_limiter: RateLimitedClient::for_indexer(),
            capabilities: SourceCapabilities {
                search_available: true,
                tv_search_params: vec![TvSearchParam::Q],
                movie_search_params: vec![MovieSearchParam::Q],
                music_search_params: vec![MusicSearchParam::Q],
                book_search_params: vec![BookSearchParam::Q],
                categories: vec![
                    CategoryMapping::new("movies", cats::MOVIES, "Movies"),
                    CategoryMapping::new("tv", cats::TV, "TV"),
                    CategoryMapping::new("music", cats::AUDIO, "Music"),
                    CategoryMapping::new("games", cats::PC_GAMES, "Games"),
                    CategoryMapping::new("applications", cats::PC, "Applications"),
                    CategoryMapping::new("anime", cats::TV_ANIME, "Anime"),
                    CategoryMapping::new("other", cats::OTHER, "Other"),
                ],
            },
            _settings: settings,
        })
    }

    fn parse_size(input: &str) -> Option<i64> {
        let clean = input.replace(',', "");
        let parts: Vec<_> = clean.split_whitespace().collect();
        if parts.len() < 2 {
            return None;
        }
        let n = parts[0].parse::<f64>().ok()?;
        let mult = match parts[1].to_uppercase().as_str() {
            "KB" | "KIB" => 1024.0,
            "MB" | "MIB" => 1024.0 * 1024.0,
            "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
            "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            "B" => 1.0,
            _ => return None,
        };
        Some((n * mult) as i64)
    }

    fn map_category(text: &str) -> Vec<i32> {
        let t = text.to_lowercase();
        if t.contains("movie") {
            vec![cats::MOVIES]
        } else if t.contains("tv") {
            vec![cats::TV]
        } else if t.contains("music") {
            vec![cats::AUDIO]
        } else if t.contains("game") {
            vec![cats::PC_GAMES]
        } else if t.contains("anime") {
            vec![cats::TV_ANIME]
        } else if t.contains("app") || t.contains("software") {
            vec![cats::PC]
        } else if t.contains("book") {
            vec![cats::BOOKS]
        } else {
            vec![cats::OTHER]
        }
    }
}

#[async_trait]
impl Source for LimeTorrentsSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn source_type(&self) -> SourceType {
        SourceType::TorrentIndexer
    }

    fn definition_id(&self) -> &str {
        "limetorrents"
    }

    fn site_link(&self) -> &str {
        &self.site_link
    }

    fn tracker_type(&self) -> TrackerType {
        TrackerType::Public
    }

    fn capabilities(&self) -> &SourceCapabilities {
        &self.capabilities
    }

    fn is_configured(&self) -> bool {
        true
    }

    async fn test_connection(&self) -> Result<bool> {
        self.rate_limiter.wait_for_permit().await;
        let response = self
            .client
            .get(&self.site_link)
            .send()
            .await
            .map_err(crate::services::indexer_destination::redacted_send_error)?;
        Ok(response.status().is_success())
    }

    async fn search(&self, query: &SourceQuery) -> Result<Vec<SourceRelease>> {
        let term = query.search_term.as_deref().unwrap_or("").trim();
        if term.is_empty() {
            return Ok(vec![]);
        }

        let search_url = format!(
            "{}search/all/{}/",
            self.site_link,
            urlencoding::encode(term)
        );
        self.rate_limiter.wait_for_permit().await;
        let response = self
            .client
            .get(search_url)
            .send()
            .await
            .map_err(crate::services::indexer_destination::redacted_send_error)?;
        let html = crate::services::http_client::response_text_limited(
            response,
            crate::services::http_client::INDEXER_RESPONSE_LIMIT,
        )
        .await?;
        let doc = Html::parse_document(&html);

        let parse_selector = |value: &str| {
            Selector::parse(value).map_err(|error| {
                anyhow::anyhow!("Invalid LimeTorrents selector '{value}': {error}")
            })
        };
        let row_selector = parse_selector("table.table2 tr")?;
        let link_selector = parse_selector("td.tt-name a")?;
        let seed_selector = parse_selector("td.tdseed")?;
        let leech_selector = parse_selector("td.tdleech")?;
        let size_selector = parse_selector("td.tdnormal")?;
        let cat_selector = parse_selector("div.tt-name a:first-child")?;

        let mut releases = Vec::new();
        for row in doc.select(&row_selector) {
            let links: Vec<_> = row.select(&link_selector).collect();
            if links.len() < 2 {
                continue;
            }

            let title_link = links[1];
            let title = title_link.text().collect::<String>().trim().to_string();
            if title.is_empty() {
                continue;
            }

            let details = title_link.value().attr("href").map(|h| {
                if h.starts_with("http") {
                    h.to_string()
                } else {
                    format!("{}{}", self.site_link, h.trim_start_matches('/'))
                }
            });

            let cat_text = row
                .select(&cat_selector)
                .next()
                .map(|v| v.text().collect::<String>())
                .unwrap_or_default();

            let seeders = row
                .select(&seed_selector)
                .next()
                .and_then(|v| v.text().collect::<String>().trim().parse::<i32>().ok());
            let leechers = row
                .select(&leech_selector)
                .next()
                .and_then(|v| v.text().collect::<String>().trim().parse::<i32>().ok());

            let size_raw = row
                .select(&size_selector)
                .next()
                .map(|v| v.text().collect::<String>())
                .unwrap_or_default();

            let mut release = SourceRelease::new(
                title.clone(),
                details.clone().unwrap_or_else(|| title.clone()),
                Utc::now(),
            );
            release.details = details;
            release.categories = Self::map_category(&cat_text);
            release.size = Self::parse_size(&size_raw);
            release.seeders = seeders;
            release.peers = match (seeders, leechers) {
                (Some(s), Some(l)) => Some(s + l),
                _ => None,
            };

            releases.push(release);
        }

        releases.sort_by(|a, b| {
            b.seeders
                .unwrap_or_default()
                .cmp(&a.seeders.unwrap_or_default())
        });
        if let Some(limit) = query.limit
            && limit > 0
            && releases.len() > limit as usize
        {
            releases.truncate(limit as usize);
        }
        Ok(releases)
    }

    async fn download(&self, link: &str) -> Result<Vec<u8>> {
        if link.starts_with("magnet:") {
            anyhow::bail!("Magnet links are not directly downloadable");
        }
        self.rate_limiter.wait_for_permit().await;
        let response = self.downloader.get(link, None).await?;
        let bytes = crate::services::http_client::response_bytes_limited(
            response,
            crate::services::http_client::DOWNLOAD_RESPONSE_LIMIT,
        )
        .await?;
        Ok(bytes.to_vec())
    }
}

/// The download client: links from results are checked hop by hop against the site's policy.
fn download_client(
    destination: std::sync::Arc<crate::services::indexer_destination::DestinationPolicy>,
) -> Result<crate::services::indexer_destination::IndexerDownloader> {
    crate::services::indexer_destination::IndexerDownloader::new(destination, |builder| {
        builder
            .gzip(true)
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
    })
}
