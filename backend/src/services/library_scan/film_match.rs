//! What a film file is called, how well a catalogue title fits it, and whether that film already
//! has a file (design.md Q178).
//!
//! Two film titles that merely look alike are two films: "The Martian" and "The D Train", both
//! from 2015, resemble each other more than many misspellings do. Resemblance therefore never
//! links a film. Only the same title, or one title inside the other backed by the same year, does.
use super::*;
use crate::graphql::entities::Movie;

/// The most a film whose name only resembles the file's can score. The preference for wanted films
/// adds 0.05, which must still leave it below [`AUTO_LINK_MIN_SCORE`].
const ALIKE_CAP: f64 = 0.6;
/// A provider film must fit the file at least this well to be added.
pub(super) const PROVIDER_MIN_SCORE: f64 = 0.78;
/// Without a year, one of several films of the same name is chosen only when it is this many times
/// as popular as the next.
const POPULARITY_LEAD: f64 = 3.0;

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("valid film title pattern")
}

/// The part of a film's file name that holds its title. Whatever follows the year is release
/// detail, whether or not the word list knows it.
pub(super) fn title_text(name: &str, year: Option<i32>) -> String {
    static NOISE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        pattern(
            r"(?i)[\(\[](?:hd|sd)[\)\]]|\bblu-?ray-?rip\b|\b(?:special|anniversary|collector'?s|ultimate|extended|final|theatrical|director'?s)[ ._]+(?:edition|cut)\b",
        )
    });
    static COPY: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| pattern(r"\s*\(\d{1,2}\)\s*$"));

    let clean = |text: &str| {
        let text = NOISE.replace_all(text, " ");
        article_first(&LibraryScanService::strip_release_tokens(
            &COPY.replace(&text, ""),
        ))
    };
    let Some(year) = year.map(|year| year.to_string()) else {
        return clean(name);
    };
    let whole = pattern(&format!(r"\b{year}\b"));
    let bracketed = pattern(&format!(r"[\(\[]{year}[\)\]]"));
    let cut = bracketed
        .find_iter(name)
        .last()
        .or_else(|| whole.find_iter(name).last())
        .map(|found| found.start());
    if let Some(cut) = cut {
        let before = clean(&name[..cut]);
        if !before.is_empty() {
            return before;
        }
    }
    // The year comes first, or only the folder names it.
    clean(&whole.replace_all(name, " "))
}

/// "Net, The" as "The Net".
fn article_first(title: &str) -> String {
    match title.rsplit_once(',') {
        Some((rest, article))
            if ["the", "a", "an"].contains(&article.trim().to_ascii_lowercase().as_str())
                && !rest.trim().is_empty() =>
        {
            format!("{} {}", article.trim(), rest.trim())
        }
        _ => title.to_string(),
    }
}

/// A title as comparable words: no case, accents, punctuation or leading article, "A.I." as one
/// word, and "II", "Two" and "Part 2" all as "2".
fn words(title: &str) -> Vec<String> {
    let text = crate::services::quality::title_match::fold_accents(title)
        .to_lowercase()
        .replace('&', " and ")
        .replace(['\'', '’', '`'], "");
    let mut out: Vec<String> = Vec::new();
    let mut initials = false;
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let initial = word.chars().count() == 1 && word.chars().all(char::is_alphabetic);
        match out.last_mut() {
            Some(last) if initial && initials => last.push_str(word),
            _ => out.push(word.to_string()),
        }
        initials = initial;
    }
    if out.len() > 1 && ["the", "a", "an"].contains(&out[0].as_str()) {
        out.remove(0);
    }
    for word in &mut out {
        let number = match word.as_str() {
            "ii" | "two" => "2",
            "iii" | "three" => "3",
            "iv" | "four" => "4",
            "v" | "five" => "5",
            "vi" | "six" => "6",
            "vii" | "seven" => "7",
            "viii" | "eight" => "8",
            "ix" | "nine" => "9",
            "x" | "ten" => "10",
            "one" => "1",
            "eleven" => "11",
            "twelve" => "12",
            "thirteen" => "13",
            "twenty" => "20",
            "thirty" => "30",
            "forty" => "40",
            "fifty" => "50",
            "sixty" => "60",
            _ => continue,
        };
        *word = number.to_string();
    }
    let mut index = 0;
    while index + 1 < out.len() {
        if out[index] == "part" && is_number(&out[index + 1]) {
            out.remove(index);
        }
        index += 1;
    }
    out
}

fn is_number(word: &str) -> bool {
    word.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether one title is a shorter or slightly different form of the other: "Dr. Strangelove" and
/// its full name, or a title the provider translates by one word. Never enough on its own.
fn related(file: &[String], title: &[String]) -> bool {
    let (short, long) = if file.len() <= title.len() {
        (file, title)
    } else {
        (title, file)
    };
    if short.len() >= 2
        && let Some(at) = long.windows(short.len()).position(|run| run == short)
    {
        // A number the file does not have marks another part of the series.
        return file.len() > title.len()
            || !long[..at]
                .iter()
                .chain(&long[at + short.len()..])
                .any(|word| is_number(word));
    }
    // "Pacific Rim 2 Uprising" is "Pacific Rim: Uprising".
    if title.len() >= 2 && file.iter().filter(|word| !is_number(word)).eq(title) {
        return true;
    }
    let file: HashSet<&String> = file.iter().collect();
    let title: HashSet<&String> = title.iter().collect();
    if file.len().min(title.len()) < 4
        || file
            .symmetric_difference(&title)
            .any(|word| is_number(word))
    {
        return false;
    }
    file.intersection(&title).count() as f64 / file.union(&title).count() as f64 >= 0.7
}

/// How well a catalogue film fits a file named `file_title` of `file_year`, from 0 to 1. At or
/// above [`AUTO_LINK_MIN_SCORE`] the file names this film.
pub(super) fn score(
    file_title: &str,
    file_year: Option<i32>,
    title: &str,
    year: Option<i32>,
) -> f64 {
    let (file, film) = (words(file_title), words(title));
    if file.is_empty() || film.is_empty() {
        return 0.0;
    }
    let years = file_year.zip(year).map(|(a, b)| a.abs_diff(b));
    if file == film || file.concat() == film.concat() {
        return match years {
            Some(0) => 1.0,
            None => 0.9,
            // Festival and general release years often differ by one.
            Some(1) => 0.85,
            Some(_) => 0.55,
        };
    }
    if years == Some(0) && related(&file, &film) {
        return 0.85;
    }
    (jaro_winkler(&file.join(" "), &film.join(" ")) * ALIKE_CAP).min(ALIKE_CAP)
}

/// The provider film a file names.
pub(super) enum FilmChoice {
    None,
    /// The index of the film, and how well it fits.
    Film(usize, f64),
    /// Several films of this name, and nothing in the file's name says which.
    Tie(Vec<usize>),
}

pub(super) fn choose(
    file_title: &str,
    file_year: Option<i32>,
    films: &[crate::services::metadata::providers::MovieSearchResult],
) -> FilmChoice {
    let mut ranked: Vec<(usize, f64)> = films
        .iter()
        .enumerate()
        .map(|(index, film)| {
            let best = std::iter::once(film.title.as_str())
                .chain(film.original_title.as_deref())
                .map(|title| score(file_title, file_year, title, film.year))
                .fold(0.0, f64::max);
            (index, best)
        })
        .collect();
    let popularity = |index: usize| films[index].popularity.unwrap_or(0.0);
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| popularity(b.0).total_cmp(&popularity(a.0)))
    });
    let Some(&(best, fit)) = ranked.first() else {
        return FilmChoice::None;
    };
    if fit < PROVIDER_MIN_SCORE {
        return FilmChoice::None;
    }
    let tied: Vec<usize> = ranked
        .iter()
        .take_while(|(_, other)| fit - other < TITLE_TIE_MARGIN)
        .map(|(index, _)| *index)
        .collect();
    match tied.get(1) {
        Some(&next)
            if films[best].provider_id != films[next].provider_id
                && popularity(best) < popularity(next) * POPULARITY_LEAD =>
        {
            FilmChoice::Tie(tied)
        }
        _ => FilmChoice::Film(best, fit),
    }
}

impl LibraryScanService {
    /// The file already on a film or episode, when linking `media_file_id` automatically would
    /// push it off. A title holds one file, so without this two copies take it from each other on
    /// every scan. A film's file that is gone, or that was linked automatically to a film its
    /// name does not carry, gives way.
    pub(super) async fn occupying_file(
        &self,
        target_type: &str,
        target_id: &str,
        media_file_id: &str,
    ) -> Result<Option<MediaFile>> {
        let target = Some(StringFilter {
            eq: Some(target_id.to_string()),
            ..Default::default()
        });
        let filter = match target_type {
            "Movie" => MediaFileWhereInput {
                movie_id: target,
                ..Default::default()
            },
            "Episode" => MediaFileWhereInput {
                episode_id: target,
                ..Default::default()
            },
            _ => return Ok(None),
        };
        let database = self.database().await?;
        let files = MediaFile::query(database.pool().pool())
            .filter(filter)
            .fetch_all()
            .await?;
        for file in files {
            if file.id == media_file_id {
                continue;
            }
            // An episode is only free once its file is unlinked (design.md Q170), so its copy
            // waits for the scan that removes the missing file.
            if target_type != "Movie" {
                return Ok(Some(file));
            }
            if matches!(tokio::fs::try_exists(&file.path).await, Ok(false)) {
                continue;
            }
            if file.match_type.as_deref() == Some("auto")
                && let Some(movie) =
                    Movie::get(database.pool().pool(), &target_id.to_string()).await?
            {
                let name = file.original_name.as_deref().unwrap_or(&file.path);
                let hint = Self::parse_movie_hint(name);
                if hint.title.is_some_and(|title| {
                    score(&title, hint.year, &movie.title, movie.year) < AUTO_LINK_MIN_SCORE
                }) {
                    continue;
                }
            }
            return Ok(Some(file));
        }
        Ok(None)
    }

    /// Hold a file whose film or episode already has another file, instead of replacing it.
    pub(super) async fn duplicate_copy_hold(
        &self,
        target_type: &str,
        target_id: &str,
        media_file_id: &str,
        candidates: Vec<MatchCandidate>,
    ) -> Result<Option<MatchResult>> {
        Ok(self
            .occupying_file(target_type, target_id, media_file_id)
            .await?
            .map(|file| MatchResult {
                confidence: candidates.first().map(|c| c.score).unwrap_or(0.0),
                reason: Some(format!(
                    "This {} already has a file, so this copy was not linked: {}.",
                    if target_type == "Movie" {
                        "film"
                    } else {
                        "episode"
                    },
                    file.path
                )),
                candidates,
                hold: Some(MatchHold::DuplicateCopy),
                ..Default::default()
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(path: &str) -> (String, Option<i32>) {
        let hint = LibraryScanService::parse_movie_hint(path);
        (hint.title.unwrap_or_default(), hint.year)
    }

    #[test]
    fn words_after_the_year_are_never_part_of_the_title() {
        for (path, title, year) in [
            ("The.Judge.2014.DVDRip.TiTAN.avi", "The Judge", Some(2014)),
            ("Warcraft.2016.HDRip.EVO.1.mkv", "Warcraft", Some(2016)),
            ("Superman.1978.Special.720.mkv", "Superman", Some(1978)),
            (
                "The_Day_After_Tomorrow_2004_x264.mkv",
                "The Day After Tomorrow",
                Some(2004),
            ),
            ("Net, The (1995).mkv", "The Net", Some(1995)),
            ("Zodiac Signs (HD).mkv", "Zodiac Signs", None),
            ("The Core (2003) (1).mkv", "The Core", Some(2003)),
            (
                "Downton Abbey The Grand Finale 2025 BluRayRIP.mkv",
                "Downton Abbey The Grand Finale",
                Some(2025),
            ),
            (
                "Independence.Day.Special.Edition.1996.DVDRip.avi",
                "Independence Day",
                Some(1996),
            ),
            (
                "Blade Runner Final Cut (1982).mkv",
                "Blade Runner",
                Some(1982),
            ),
            ("1917.2019.1080p.mkv", "1917", Some(2019)),
            (
                "Blade.Runner.2049.2017.1080p.mkv",
                "Blade Runner 2049",
                Some(2017),
            ),
            ("1986 - Space Camp.mkv", "Space Camp", Some(1986)),
        ] {
            assert_eq!(parsed(path), (title.to_string(), year), "{path}");
        }
    }

    #[test]
    fn films_that_only_look_alike_never_link() {
        for (file, year, film, film_year) in [
            ("The Martian", Some(2015), "The D Train", Some(2015)),
            ("The Predator", Some(2018), "The Commuter", Some(2018)),
            ("The Giver", Some(2014), "Divergent", Some(2014)),
            ("The Core", Some(2003), "The Matrix Revolutions", Some(2003)),
            (
                "Ted",
                Some(2012),
                "The Hobbit: An Unexpected Journey",
                Some(2012),
            ),
            ("Zodiac Signs", None, "Guardians of the Galaxy", Some(2014)),
            (
                "The Lord of the Rings The Fellowship of the Ring",
                Some(2001),
                "Harry Potter and the Philosopher's Stone",
                Some(2001),
            ),
            (
                "Harry Potter and the Chamber of Secrets",
                None,
                "Harry Potter and the Goblet of Fire",
                Some(2005),
            ),
            (
                "Sonic the Hedgehog",
                Some(2022),
                "Sonic the Hedgehog 2",
                Some(2022),
            ),
            ("Karate Kid", Some(2010), "The Karate Kid", Some(1984)),
        ] {
            let fit = score(file, year, film, film_year);
            // The most the wanted preference can add.
            assert!(fit + 0.05 < AUTO_LINK_MIN_SCORE, "{file} / {film}: {fit}");
        }
    }

    #[test]
    fn one_film_written_two_ways_links() {
        for (file, year, film, film_year) in [
            ("The Martian", Some(2015), "The Martian", Some(2015)),
            (
                "A I Artificial Intelligence",
                Some(2001),
                "A.I. Artificial Intelligence",
                Some(2001),
            ),
            (
                "AI Artificial Intelligence",
                None,
                "A.I. Artificial Intelligence",
                Some(2001),
            ),
            ("Rocky II", Some(1979), "Rocky 2", Some(1979)),
            ("Dune Part 2", Some(2024), "Dune: Part Two", Some(2024)),
            ("Amelie", Some(2001), "Amélie", Some(2001)),
            ("Fast and Furious", Some(2009), "Fast & Furious", Some(2009)),
            ("Spider Man", Some(2002), "Spider-Man", Some(2002)),
            ("Spiderman", Some(2002), "Spider-Man", Some(2002)),
            (
                "Star Wars Episode IV A New Hope",
                Some(1977),
                "Star Wars",
                Some(1977),
            ),
            (
                "Harry Potter and the Sorcerers Stone",
                Some(2001),
                "Harry Potter and the Philosopher's Stone",
                Some(2001),
            ),
            ("The Judge", Some(2015), "The Judge", Some(2014)),
            (
                "Gone in 60 Seconds",
                Some(2000),
                "Gone in Sixty Seconds",
                Some(2000),
            ),
            (
                "Pacific Rim 2 Uprising",
                Some(2018),
                "Pacific Rim: Uprising",
                Some(2018),
            ),
        ] {
            let fit = score(file, year, film, film_year);
            assert!(fit >= PROVIDER_MIN_SCORE, "{file} / {film}: {fit}");
        }
    }

    #[test]
    fn an_undated_name_shared_by_several_films_is_not_guessed() {
        let film = |id: u32,
                    year: i32,
                    popularity: f64|
         -> crate::services::metadata::providers::MovieSearchResult {
            serde_json::from_value(serde_json::json!({
                "provider": MetadataProvider::Tmdb, "provider_id": id, "title": "The Karate Kid",
                "original_title": null, "year": year, "overview": null, "poster_url": null,
                "backdrop_url": null, "imdb_id": null, "vote_average": null,
                "popularity": popularity,
            }))
            .expect("film fixture")
        };
        let close = [film(1, 1984, 20.0), film(2, 2010, 25.0)];
        assert!(
            matches!(choose("The Karate Kid", None, &close), FilmChoice::Tie(t) if t.len() == 2)
        );
        assert!(matches!(
            choose("The Karate Kid", Some(2010), &close),
            FilmChoice::Film(1, _)
        ));
        let clear = [film(1, 1984, 90.0), film(2, 1950, 1.0)];
        assert!(matches!(
            choose("The Karate Kid", None, &clear),
            FilmChoice::Film(0, _)
        ));
        assert!(matches!(
            choose("Ted", Some(2012), &close),
            FilmChoice::None
        ));
    }
}
