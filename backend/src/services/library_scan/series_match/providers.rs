// Only public provider data enters this bounded cache. Never cache a local library result.
use crate::services::http_client::{OutboundHttpProfile, outbound_client_builder};
use async_graphql::SimpleObject;
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Default, Clone, SimpleObject)]
pub struct SeriesHit {
    pub show_id: Option<String>,
    pub name: String,
    pub year: Option<i32>,
    pub network: Option<String>,
    pub country: Option<String>,
    pub artwork: Option<String>,
    pub tvmaze_id: Option<i32>,
    pub tvdb_id: Option<i32>,
    pub imdb_id: Option<String>,
}
fn same<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
    a.is_some() && a == b
}
impl SeriesHit {
    pub fn overlaps(&self, b: &Self) -> bool {
        same(&self.tvmaze_id, &b.tvmaze_id)
            || same(&self.tvdb_id, &b.tvdb_id)
            || same(&self.imdb_id, &b.imdb_id)
    }
    pub fn merge(&mut self, b: Self) {
        self.country = self.country.take().or(b.country);
        self.network = self.network.take().or(b.network);
        self.artwork = self.artwork.take().or(b.artwork);
        self.tvdb_id = self.tvdb_id.or(b.tvdb_id);
        self.tvmaze_id = self.tvmaze_id.or(b.tvmaze_id);
        self.imdb_id = self.imdb_id.take().or(b.imdb_id);
        self.year = self.year.or(b.year);
    }
}
fn tvdb_url(q: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(q).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && matches!(
            url.host_str(),
            Some("thetvdb.com" | "www.thetvdb.com" | "api4.thetvdb.com")
        ))
    .then_some(url)
}
pub fn tvdb_id(q: &str) -> Option<i32> {
    let lower = q.trim().to_ascii_lowercase();
    let value = if let Some(url) = tvdb_url(&lower) {
        if let Some((_, id)) = url.query_pairs().find(|(k, _)| k == "id") {
            id.into_owned()
        } else {
            url.path()
                .trim_end_matches('/')
                .strip_prefix("/v4")
                .unwrap_or(url.path().trim_end_matches('/'))
                .strip_prefix("/series/")?
                .split('/')
                .next()?
                .to_owned()
        }
    } else {
        lower
            .strip_prefix("tvdb")
            .unwrap_or(&lower)
            .trim_start_matches([' ', ':', '-', '#'])
            .to_string()
    };
    value.parse().ok().filter(|n| *n > 0)
}
pub fn slug(q: &str) -> Option<String> {
    let url = tvdb_url(q)?;
    let slug = url.path().strip_prefix("/series/")?.split('/').next()?;
    (!slug.is_empty()
        && tvdb_id(q).is_none()
        && slug.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    .then(|| slug.to_owned())
}
fn string(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}
fn number(v: &Value) -> Option<i32> {
    v.as_i64()
        .and_then(|n| n.try_into().ok())
        .or_else(|| v.as_str()?.parse().ok())
}
fn decode(v: &Value, maze: bool) -> Option<SeriesHit> {
    let network = if v["network"].is_null() {
        &v["webChannel"]
    } else {
        &v["network"]
    };
    Some(SeriesHit {
        name: string(&v["name"])?,
        year: number(&v["year"])
            .or_else(|| v["premiered"].as_str()?.get(..4)?.parse().ok())
            .or_else(|| v["firstAired"].as_str()?.get(..4)?.parse().ok()),
        network: string(&network["name"])
            .or_else(|| string(network))
            .or_else(|| string(&v["originalNetwork"]["name"])),
        country: string(&network["country"]["code"])
            .or_else(|| string(&v["country"]))
            .or_else(|| string(&v["originalCountry"])),
        artwork: string(&v["image"]["medium"])
            .or_else(|| string(&v["image_url"]))
            .or_else(|| string(&v["image"])),
        tvmaze_id: if maze { number(&v["id"]) } else { None },
        tvdb_id: if maze {
            number(&v["externals"]["thetvdb"])
        } else {
            number(&v["tvdb_id"]).or_else(|| number(&v["id"]))
        },
        imdb_id: string(&v["externals"]["imdb"]),
        show_id: None,
    })
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, (Instant, Vec<SeriesHit>)>,
    retry: Option<Instant>,
    token: Option<(Instant, String)>,
}
static MAZE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
static TVDB: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
impl Cache {
    async fn read(&mut self, request: RequestBuilder) -> Result<Value, &'static str> {
        let response = request.send().await.map_err(|_| "unavailable")?;
        match response.status().as_u16() {
            429 => {
                let secs = response
                    .headers()
                    .get("retry-after")
                    .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
                    .unwrap_or(60);
                self.retry = Some(Instant::now() + Duration::from_secs(secs.clamp(1, 3600)));
                Err("rate limited")
            }
            404 => Ok(Value::Null),
            401 | 403 => {
                self.token = None;
                Err("access denied")
            }
            200 => response.json().await.map_err(|_| "invalid response"),
            _ => Err("unavailable"),
        }
    }
    async fn search(
        &mut self,
        client: &Client,
        base: &str,
        q: &str,
        key: Option<&str>,
    ) -> Result<Vec<SeriesHit>, &'static str> {
        if let Some((when, hits)) = self.entries.get(q)
            && when.elapsed().as_secs() < 300
        {
            return Ok(hits.clone());
        }
        if self.retry.is_some_and(|t| t > Instant::now()) {
            return Err("rate limited");
        }
        let id = tvdb_id(q);
        let slug = slug(q);
        let data = if let Some(key) = key {
            if !self
                .token
                .as_ref()
                .is_some_and(|(t, _)| t.elapsed().as_secs() < 86400)
            {
                let mut body = json!({"apikey":key});
                if let Ok(pin) = std::env::var("TVDB_PIN")
                    && !pin.is_empty()
                {
                    body["pin"] = pin.into()
                }
                let login = self
                    .read(client.post(format!("{base}/login")).json(&body))
                    .await?;
                self.token = Some((
                    Instant::now(),
                    string(&login["data"]["token"]).ok_or("login failed")?,
                ));
            }
            let request = if let Some(id) = id {
                client.get(format!("{base}/series/{id}/extended"))
            } else if let Some(slug) = &slug {
                client.get(format!("{base}/series/slug/{slug}"))
            } else {
                client
                    .get(format!("{base}/search"))
                    .query(&[("type", "series"), ("query", q)])
            };
            let result = self
                .read(request.bearer_auth(&self.token.as_ref().unwrap().1))
                .await?;
            result["data"].clone()
        } else if let Some(id) = id {
            self.read(
                client
                    .get(format!("{base}/lookup/shows"))
                    .query(&[("thetvdb", id)]),
            )
            .await?
        } else {
            self.read(
                client
                    .get(format!("{base}/search/shows"))
                    .query(&[("q", q)]),
            )
            .await?
        };
        let hits: Vec<_> = if id.is_some() || slug.is_some() {
            decode(&data, key.is_none()).into_iter().collect()
        } else {
            data.as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    decode(
                        if key.is_none() { &item["show"] } else { item },
                        key.is_none(),
                    )
                })
                .take(25)
                .collect()
        };
        if self.entries.len() >= 128 {
            self.entries.clear()
        }
        self.entries
            .insert(q.into(), (Instant::now(), hits.clone()));
        Ok(hits)
    }
}
pub async fn online(q: &str) -> (Vec<SeriesHit>, Vec<String>) {
    let Ok(client) = outbound_client_builder(OutboundHttpProfile::Metadata)
        .timeout(Duration::from_secs(6))
        .build()
    else {
        return (vec![], vec!["Online search unavailable".into()]);
    };
    let key = std::env::var("TVDB_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
    let mut notes = vec![];
    let direct = async {
        let k = key.ok_or("licensed API key not configured")?;
        // A login body must never follow a redirect to another host.
        let direct = outbound_client_builder(OutboundHttpProfile::Metadata)
            .timeout(Duration::from_secs(6))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "unavailable")?;
        TVDB.lock()
            .await
            .search(&direct, "https://api4.thetvdb.com/v4", q, Some(&k))
            .await
    };
    let maze_search = async |term: &str| {
        MAZE.lock()
            .await
            .search(&client, "https://api.tvmaze.com", term, None)
            .await
    };
    let (maze, tvdb) = if let Some(slug) = slug(q) {
        let tvdb = direct.await;
        let term = tvdb
            .as_ref()
            .ok()
            .and_then(|hits| hits.first()?.tvdb_id)
            .map(|n| n.to_string())
            .unwrap_or_else(|| {
                notes.push("TVDB URL unresolved · showing title matches".into());
                slug.replace('-', " ")
            });
        (maze_search(&term).await, tvdb)
    } else {
        tokio::join!(maze_search(q), direct)
    };
    let mut hits = vec![];
    for (source, result) in [("TVmaze", maze), ("TheTVDB", tvdb)] {
        match result {
            Ok(rows) => hits.extend(rows),
            Err(reason) => notes.push(format!("{source} · {reason}")),
        }
    }
    (hits, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn mocked_licensed_slug_and_direct_lookup() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        let app = Router::new()
            .route(
                "/login",
                post(|| async { Json(json!({"data":{"token":"fixture"}})) }),
            )
            .route(
                "/series/slug/sample",
                get(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer fixture");
                    Json(json!({"data":{"id":42,"name":"Sample"}}))
                }),
            )
            .route(
                "/series/42/extended",
                get(|| async {
                    Json(json!({"data":{"id":42,"name":"Sample","originalCountry":"AUS"}}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = outbound_client_builder(OutboundHttpProfile::Metadata)
            .build()
            .unwrap();
        let mut cache = Cache::default();
        let by_slug = cache
            .search(
                &client,
                &base,
                "https://thetvdb.com/series/sample",
                Some("fixture"),
            )
            .await
            .unwrap();
        assert_eq!(by_slug[0].tvdb_id, Some(42));
        let by_id = cache
            .search(&client, &base, "42", Some("fixture"))
            .await
            .unwrap();
        assert_eq!(by_id[0].country.as_deref(), Some("AUS"));
        task.abort();
    }
    #[tokio::test]
    async fn mocked_crosswalk_cache_and_backoff() {
        use axum::{Json, Router, routing::get};
        let app = Router::new()
            .route(
                "/lookup/shows",
                get(|| async { Json(json!({"id":7,"name":"Sample","externals":{"thetvdb":42}})) }),
            )
            .route(
                "/search/shows",
                get(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut cache = Cache::default();
        let client = outbound_client_builder(OutboundHttpProfile::Metadata)
            .build()
            .unwrap();
        let q = "https://thetvdb.com/series/42";
        assert_eq!(tvdb_id("tvdb:42"), Some(42));
        assert_eq!(tvdb_id("https://example.org/42"), None);
        let hits = cache.search(&client, &base, q, None).await.unwrap();
        assert!(
            hits[0].overlaps(&decode(&json!({"name":"Sample","tvdb_id":"42"}), false).unwrap())
        );
        assert_eq!(
            cache.search(&client, &base, "other", None).await.err(),
            Some("rate limited")
        );
        task.abort();
        assert_eq!(
            cache.search(&client, &base, q, None).await.unwrap().len(),
            1
        );
        assert_eq!(
            cache.search(&client, &base, "third", None).await.err(),
            Some("rate limited")
        );
    }
}
