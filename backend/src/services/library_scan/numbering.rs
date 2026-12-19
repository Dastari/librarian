//! A preview maps source coordinates to stable catalogue IDs without changing links.
use chrono::NaiveDate;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Number {
    Season(i32, i32),
    Absolute(i32),
    Date(NaiveDate),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    Aired,
    Dvd,
    Absolute,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Preference {
    pub order: Order,
    pub season_offset: i32,
    pub episode_offset: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    UnavailableOrder,
    InvalidNumber,
    Missing,
    Split,
    Collision,
}

impl Conflict {
    pub fn description(self) -> &'static str {
        match self {
            Self::UnavailableOrder => "the requested episode order is unavailable",
            Self::InvalidNumber => {
                "conflicting episode numbers, invalid offset or range over 32 episodes"
            }
            Self::Missing => "a requested episode is missing",
            Self::Split => "one number maps to several episodes",
            Self::Collision => "multiple files or numbers claim the same episode",
        }
    }
}

#[derive(Default)]
pub struct Catalogue {
    aired: HashMap<Number, Vec<u32>>,
    dvd: HashMap<Number, Vec<u32>>,
    absolute: HashMap<Number, Vec<u32>>,
}

impl Catalogue {
    pub fn insert(
        &mut self,
        id: u32,
        aired: (i32, i32),
        dvd: Option<(i32, i32)>,
        absolute: Option<i32>,
        date: Option<NaiveDate>,
    ) {
        self.aired
            .entry(Number::Season(aired.0, aired.1))
            .or_default()
            .push(id);
        if let Some(date) = date {
            self.aired.entry(Number::Date(date)).or_default().push(id);
        }
        if let Some((s, e)) = dvd {
            self.dvd.entry(Number::Season(s, e)).or_default().push(id);
        }
        if let Some(n) = absolute {
            self.absolute
                .entry(Number::Absolute(n))
                .or_default()
                .push(id);
        }
    }

    pub fn resolve(&self, numbers: &[Number], pref: Preference) -> Result<Vec<u32>, Conflict> {
        if numbers.is_empty() {
            return Err(Conflict::Missing);
        }
        let positive = |n: i32| {
            n.checked_add(pref.episode_offset)
                .filter(|n| *n > 0)
                .ok_or(Conflict::InvalidNumber)
        };
        let mut ids = Vec::new();
        for number in numbers {
            let (index, key) = match (number, pref.order) {
                (Number::Date(_), Order::Aired)
                    if pref.episode_offset == 0 && pref.season_offset == 0 =>
                {
                    (&self.aired, number.clone())
                }
                (Number::Absolute(n), Order::Absolute) if pref.season_offset == 0 => {
                    (&self.absolute, Number::Absolute(positive(*n)?))
                }
                (Number::Season(s, e), order @ (Order::Aired | Order::Dvd)) => {
                    let season = s
                        .checked_add(pref.season_offset)
                        .filter(|n| *n >= 0)
                        .ok_or(Conflict::InvalidNumber)?;
                    (
                        if order == Order::Dvd {
                            &self.dvd
                        } else {
                            &self.aired
                        },
                        Number::Season(season, positive(*e)?),
                    )
                }
                _ => return Err(Conflict::UnavailableOrder),
            };
            if index.is_empty() {
                return Err(Conflict::UnavailableOrder);
            }
            let matches = index.get(&key).ok_or(Conflict::Missing)?;
            let [id] = matches.as_slice() else {
                return Err(Conflict::Split);
            };
            if ids.contains(id) {
                return Err(Conflict::Collision);
            }
            ids.push(*id);
        }
        Ok(ids)
    }

    /// All files claiming a shared target are flagged, including the first.
    pub fn preview(
        &self,
        files: &[Vec<Number>],
        series: Option<Preference>,
        folder: Option<Preference>,
    ) -> Vec<Result<Vec<u32>, Conflict>> {
        let pref = folder.or(series).unwrap_or_default();
        let mut seen = HashSet::new();
        let mut collisions = HashSet::new();
        let mut results: Vec<_> = files.iter().map(|f| self.resolve(f, pref)).collect();
        for id in results.iter().flatten().flatten() {
            if !seen.insert(*id) {
                collisions.insert(*id);
            }
        }
        for result in &mut results {
            if result
                .as_ref()
                .is_ok_and(|ids| ids.iter().any(|id| collisions.contains(id)))
            {
                *result = Err(Conflict::Collision);
            }
        }
        results
    }
}

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, async_graphql::Enum,
)]
pub enum SeriesOrder {
    Aired,
    Absolute,
    Dvd,
}

#[derive(
    Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize, async_graphql::InputObject,
)]
pub struct NumberingOptions {
    pub order: SeriesOrder,
    pub season_offset: i32,
    pub episode_offset: i32,
}

impl From<NumberingOptions> for Preference {
    fn from(value: NumberingOptions) -> Self {
        Self {
            order: match value.order {
                SeriesOrder::Aired => Order::Aired,
                SeriesOrder::Absolute => Order::Absolute,
                SeriesOrder::Dvd => Order::Dvd,
            },
            season_offset: value.season_offset,
            episode_offset: value.episode_offset,
        }
    }
}

pub fn preview_files(
    files: &[super::MediaFile],
    episodes: &[super::Episode],
    options: Option<NumberingOptions>,
) -> Vec<Result<Vec<String>, Conflict>> {
    let mut catalogue = Catalogue::default();
    for (index, episode) in episodes.iter().enumerate() {
        catalogue.insert(
            index as u32,
            (episode.season, episode.episode),
            // The local catalogue has no DVD field. Never substitute aired order.
            None,
            episode.absolute_number,
            episode
                .air_date
                .as_deref()
                .and_then(|date| date.parse().ok()),
        );
    }
    let numbers = files
        .iter()
        .map(|file| source_numbers(&file.path))
        .collect::<Vec<_>>();
    let coords = numbers
        .iter()
        .map(|row| row.clone().unwrap_or_default())
        .collect::<Vec<_>>();
    catalogue
        .preview(&coords, options.map(Preference::from), None)
        .into_iter()
        .zip(numbers)
        .map(|(result, source)| {
            source?;
            result.map(|indices| {
                indices
                    .into_iter()
                    .map(|index| episodes[index as usize].id.clone())
                    .collect()
            })
        })
        .collect()
}

fn source_numbers(path: &str) -> Result<Vec<Number>, Conflict> {
    let evidence = super::tv_evidence::parse(&path.replace('\\', "/"));
    if evidence.conflict || evidence.numbers.len() > 32 {
        return Err(Conflict::InvalidNumber);
    }
    Ok(evidence.numbers)
}
#[cfg(test)]
mod tests {
    use super::*;
    use Number::*;
    #[test]
    fn previews_orders_dates_offsets_and_collisions() {
        let mut c = Catalogue::default();
        let date = "2014-03-04".parse().unwrap();
        c.insert(1, (1, 13), Some((2, 1)), Some(13), Some(date));
        c.insert(2, (2, 1), Some((2, 2)), Some(14), None);
        c.insert(3, (0, 1), None, None, None);
        let aired = Preference::default();
        let dvd = Preference {
            order: Order::Dvd,
            ..aired
        };
        assert_eq!(
            c.preview(&[vec![Season(2, 1), Season(2, 2)]], Some(aired), Some(dvd)),
            [Ok(vec![1, 2])]
        );
        assert_eq!(c.resolve(&[Season(0, 1)], aired), Ok(vec![3]));
        assert_eq!(c.resolve(&[Date(date)], aired), Ok(vec![1]));
        assert_eq!(
            c.resolve(
                &[Absolute(14)],
                Preference {
                    order: Order::Absolute,
                    ..aired
                }
            ),
            Ok(vec![2])
        );
        assert_eq!(
            c.resolve(
                &[Season(1, 13)],
                Preference {
                    episode_offset: 1,
                    ..aired
                }
            ),
            Err(Conflict::Missing)
        );
        assert_eq!(
            c.resolve(
                &[Season(1, 2)],
                Preference {
                    season_offset: 1,
                    episode_offset: -1,
                    ..aired
                }
            ),
            Ok(vec![2])
        );
        assert_eq!(
            c.preview(&[vec![Season(1, 13)], vec![Date(date)]], None, None),
            [Err(Conflict::Collision), Err(Conflict::Collision)]
        );
        c.insert(4, (2, 2), Some((2, 2)), None, None);
        assert_eq!(c.resolve(&[Season(2, 2)], dvd), Err(Conflict::Split));
        assert_eq!(
            Catalogue::default().resolve(&[Season(1, 1)], dvd),
            Err(Conflict::UnavailableOrder)
        );
    }

    #[test]
    fn manual_preview_handles_ranges_and_rejects_conflicting_hints() {
        assert_eq!(
            source_numbers(r"Crisis\Season 01\Crisis.S01E02-04.mkv"),
            Ok(vec![Season(1, 2), Season(1, 3), Season(1, 4)])
        );
        assert_eq!(
            source_numbers("Crisis/Season 01/Crisis.S02E01.mkv"),
            Err(Conflict::InvalidNumber)
        );
        assert_eq!(
            source_numbers("Crisis.S01E01-33.mkv"),
            Err(Conflict::InvalidNumber)
        );
        assert_eq!(source_numbers("Crisis - 014.mkv"), Ok(vec![Absolute(14)]));
    }
}
