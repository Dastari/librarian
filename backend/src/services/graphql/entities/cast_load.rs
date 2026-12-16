//! What LOAD tells a receiver besides the stream (#85): the title and its
//! artwork, and the subtitles it can switch on. Reads go through the generated
//! entity layer; nothing here writes.

use std::sync::Arc;

use graphql_orm::graphql::filters::StringFilter;

use crate::graphql::entities::{
    Album, Audiobook, Chapter, Episode, MediaFile, Movie, Show, Subtitle, SubtitleWhereInput, Track,
};
use crate::services::ServicesManager;
use crate::services::cast::CastMetadata;

/// More than a receiver's menu shows usefully.
pub(crate) const MAX_CAST_TEXT_TRACKS: usize = 16;

/// Where a cast title's picture comes from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CastArtworkSource {
    /// Librarian's own artwork cache, served to the receiver under its grant
    /// by `/api/media/{id}/cast/artwork`.
    Cached {
        entity_type: String,
        entity_id: String,
        artwork_type: String,
    },
    /// A public HTTPS picture the receiver can load itself.
    Remote(String),
}

impl CastArtworkSource {
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let url = url.trim();
        if let Some(path) = url.strip_prefix("/api/artwork/") {
            let path = path.split(['?', '#']).next().unwrap_or(path);
            let mut parts = path.split('/');
            let (Some(entity_type), Some(entity_id), Some(artwork_type), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            if [entity_type, entity_id, artwork_type]
                .iter()
                .any(|part| part.is_empty() || *part == "..")
            {
                return None;
            }
            return Some(Self::Cached {
                entity_type: entity_type.to_string(),
                entity_id: entity_id.to_string(),
                artwork_type: artwork_type.to_string(),
            });
        }
        url::Url::parse(url)
            .ok()
            .filter(|parsed| parsed.scheme() == "https" && parsed.host_str().is_some())
            .map(|_| Self::Remote(url.to_string()))
    }
}

/// The receiver's title card for a file, without image URLs (they carry the
/// grant, which does not exist yet when this is read).
#[derive(Clone, Debug)]
pub(crate) struct CastTitle {
    pub metadata: CastMetadata,
    pub artwork: Option<CastArtworkSource>,
}

/// A subtitle the receiver can show as a WebVTT text track.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CastSubtitle {
    pub subtitle_id: String,
    pub name: Option<String>,
    pub language: Option<String>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn file_title(file: &MediaFile) -> String {
    let name = file.original_name.as_deref().unwrap_or(&file.path);
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(name);
    stem.to_string()
}

pub(crate) fn with_images(metadata: CastMetadata, images: Vec<String>) -> CastMetadata {
    match metadata {
        CastMetadata::Movie {
            title,
            subtitle,
            release_date,
            ..
        } => CastMetadata::Movie {
            title,
            subtitle,
            release_date,
            images,
        },
        CastMetadata::Episode {
            series_title,
            episode_title,
            season,
            episode,
            ..
        } => CastMetadata::Episode {
            series_title,
            episode_title,
            season,
            episode,
            images,
        },
        CastMetadata::Track {
            title,
            artist,
            album,
            ..
        } => CastMetadata::Track {
            title,
            artist,
            album,
            images,
        },
        CastMetadata::Generic {
            title, subtitle, ..
        } => CastMetadata::Generic {
            title,
            subtitle,
            images,
        },
    }
}

/// The title, kind and picture for a file, from the movie, episode, track or
/// audiobook it belongs to; the file name when it belongs to none.
pub(crate) async fn cast_title(
    manager: &Arc<ServicesManager>,
    media_file_id: &str,
) -> anyhow::Result<Option<CastTitle>> {
    let database = manager
        .get_database()
        .await
        .ok_or_else(|| anyhow::anyhow!("Database service not available"))?;
    let pool = database.pool().pool();
    let Some(file) = MediaFile::get(pool, &media_file_id.to_string()).await? else {
        return Ok(None);
    };
    let artwork = |url: Option<String>| url.as_deref().and_then(CastArtworkSource::parse);

    if let Some(movie_id) = file.movie_id.as_ref()
        && let Some(movie) = Movie::get(pool, movie_id).await?
    {
        return Ok(Some(CastTitle {
            metadata: CastMetadata::Movie {
                title: movie.title,
                subtitle: None,
                release_date: movie.year.map(|year| year.to_string()),
                images: Vec::new(),
            },
            artwork: artwork(movie.poster_url),
        }));
    }
    if let Some(episode_id) = file.episode_id.as_ref()
        && let Some(episode) = Episode::get(pool, episode_id).await?
    {
        let show = Show::get(pool, &episode.show_id).await?;
        return Ok(Some(CastTitle {
            metadata: CastMetadata::Episode {
                series_title: show.as_ref().map(|show| show.name.clone()),
                episode_title: non_empty(episode.title),
                season: u32::try_from(episode.season).ok(),
                episode: u32::try_from(episode.episode).ok(),
                images: Vec::new(),
            },
            artwork: artwork(show.and_then(|show| show.poster_url)),
        }));
    }
    if let Some(track_id) = file.track_id.as_ref()
        && let Some(track) = Track::get(pool, track_id).await?
    {
        let album = Album::get(pool, &track.album_id).await?;
        return Ok(Some(CastTitle {
            metadata: CastMetadata::Track {
                title: track.title,
                artist: non_empty(track.artist_name),
                album: album.as_ref().map(|album| album.name.clone()),
                images: Vec::new(),
            },
            artwork: artwork(album.and_then(|album| album.cover_url)),
        }));
    }
    if let Some(chapter_id) = file.chapter_id.as_ref()
        && let Some(chapter) = Chapter::get(pool, chapter_id).await?
        && let Some(book) = Audiobook::get(pool, &chapter.audiobook_id).await?
    {
        return Ok(Some(CastTitle {
            metadata: CastMetadata::Generic {
                title: book.title,
                subtitle: non_empty(chapter.title).or(non_empty(book.author_name)),
                images: Vec::new(),
            },
            artwork: artwork(book.cover_url),
        }));
    }
    Ok(Some(CastTitle {
        metadata: CastMetadata::Generic {
            title: file_title(&file),
            subtitle: None,
            images: Vec::new(),
        },
        artwork: None,
    }))
}

/// The picture `/api/media/{id}/cast/artwork` serves for a file.
pub(crate) async fn cast_artwork_source(
    manager: &Arc<ServicesManager>,
    media_file_id: &str,
) -> anyhow::Result<Option<CastArtworkSource>> {
    Ok(cast_title(manager, media_file_id)
        .await?
        .and_then(|title| title.artwork))
}

/// The subtitles of a file a receiver can show: text formats only (picture
/// subtitles cannot be sent as WebVTT), in a stable order, at most
/// [`MAX_CAST_TEXT_TRACKS`].
pub(crate) async fn cast_subtitles(
    manager: &Arc<ServicesManager>,
    media_file_id: &str,
) -> anyhow::Result<Vec<CastSubtitle>> {
    let database = manager
        .get_database()
        .await
        .ok_or_else(|| anyhow::anyhow!("Database service not available"))?;
    let mut rows = Subtitle::query(database.pool().pool())
        .filter(SubtitleWhereInput {
            media_file_id: Some(StringFilter {
                eq: Some(media_file_id.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await?;
    rows.sort_by(|a, b| {
        (a.stream_index.unwrap_or(i32::MAX), &a.id)
            .cmp(&(b.stream_index.unwrap_or(i32::MAX), &b.id))
    });
    Ok(rows
        .into_iter()
        .filter(|row| cast_text_subtitle(&row.source_type, row.codec.as_deref()))
        .take(MAX_CAST_TEXT_TRACKS)
        .map(|row| CastSubtitle {
            name: non_empty(row.title.clone()).or(non_empty(row.language.clone())),
            language: non_empty(row.language),
            subtitle_id: row.id,
        })
        .collect())
}

/// Whether `/api/media/{id}/subtitles/{sid}.vtt` can serve this subtitle as text.
pub(crate) fn cast_text_subtitle(source_type: &str, codec: Option<&str>) -> bool {
    if codec.is_some_and(crate::services::subtitles::is_bitmap_codec) {
        return false;
    }
    if source_type.eq_ignore_ascii_case("embedded") {
        return crate::api::media::text_subtitle_codec(codec);
    }
    matches!(
        source_type.to_ascii_lowercase().as_str(),
        "external" | "sidecar" | "downloaded"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_sources_are_the_cache_or_public_https_only() {
        assert_eq!(
            CastArtworkSource::parse("/api/artwork/movie/m-1/poster"),
            Some(CastArtworkSource::Cached {
                entity_type: "movie".into(),
                entity_id: "m-1".into(),
                artwork_type: "poster".into(),
            })
        );
        assert_eq!(
            CastArtworkSource::parse("https://image.example.test/p.jpg"),
            Some(CastArtworkSource::Remote(
                "https://image.example.test/p.jpg".into()
            ))
        );
        for refused in [
            "http://image.example.test/p.jpg",
            "/api/artwork/movie/../poster",
            "/api/artwork/movie/m-1",
            "/api/artwork/movie/m-1/poster/extra",
            "file:///etc/passwd",
            "",
        ] {
            assert_eq!(CastArtworkSource::parse(refused), None, "{refused}");
        }
    }

    #[test]
    fn only_text_subtitles_become_receiver_tracks() {
        assert!(cast_text_subtitle("embedded", Some("subrip")));
        assert!(cast_text_subtitle("EMBEDDED", Some("ass")));
        assert!(!cast_text_subtitle("embedded", Some("hdmv_pgs_subtitle")));
        assert!(!cast_text_subtitle("embedded", None));
        assert!(cast_text_subtitle("external", Some("srt")));
        assert!(cast_text_subtitle("downloaded", None));
        assert!(!cast_text_subtitle("external", Some("dvd_subtitle")));
        assert!(!cast_text_subtitle("unknown", Some("srt")));
    }
}
