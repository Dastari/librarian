//! Pure rules of the organisation preview (Q169). Catalogue and storage fixtures are in
//! `organize_tests.rs`, next to the placement they are checked against.
use super::*;

#[test]
fn reserve_every_destination_including_subtitles_and_ancestors() {
    let mut rows = [
        "A.mp4",
        "a.mp4",
        "folder",
        "folder/sub.mp4",
        "other.mp4",
        "occupied.mp4",
        "free.mp4",
    ]
    .map(|s| {
        let mut row = Row::new("original".into(), "Move");
        row.target = Some(s.into());
        row
    });
    rows[4]
        .subtitles
        .push(("old.srt".into(), "other.srt".into()));
    conflicts(
        &mut rows,
        &HashMap::from([
            ("other.srt".into(), EntryKind::File),
            ("occupied.mp4".into(), EntryKind::Directory),
        ]),
    );
    let statuses = rows.iter().map(|r| r.status).collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            "Conflict", "Conflict", "Conflict", "Conflict", "Conflict", "Conflict", "Move"
        ]
    );
}

#[test]
fn estimates_are_separate_and_do_not_repeat_a_show_year() {
    let file = "Craig of the Creek (2018) S03E01.mkv";
    let fact = hint("tv", file).unwrap();
    let target = render(&fact, TV_DEFAULT_NAMING_PATTERN, file).unwrap();
    assert_eq!(
        target,
        "Craig of the Creek (2018)/Season 03/Craig of the Creek - S03E01 - [episode title].mkv"
    );
    let mut rows = ["one.mkv", "two.mkv"].map(|name| {
        let mut row = Row::new(name.into(), "Unindexed");
        row.estimate = Some(target.clone());
        row
    });
    review_names(&mut rows, &HashMap::new());
    assert!(
        rows.iter()
            .all(|r| r.target.is_none() && r.status == "Unindexed" && !r.notes.is_empty())
    );
}

#[test]
fn estimates_never_reserve_destinations() {
    // Two unmatched videos guessing the same name stay unmatched: an estimate is not a move.
    let mut rows = ["one.mkv", "two.mkv"].map(|name| {
        let mut row = Row::new(name.into(), "Unmatched");
        row.estimate = Some("Same (2000)/Same (2000).mkv".into());
        row
    });
    conflicts(&mut rows, &HashMap::new());
    assert!(
        rows.iter()
            .all(|r| r.status == "Unmatched" && r.notes.is_empty())
    );
}

#[test]
fn reject_traversal_and_preserve_year_guard() {
    let movie = TargetFacts::Movie {
        title: "Arrival".into(),
        year: Some(2016),
    };
    assert!(render(&movie, "../{title}.{ext}", "old.mkv").is_err());
    assert!(
        LibraryScanService::movie_year_conflict("Arrival (2017).mkv", "Arrival", Some(2016), 0.0)
            .is_some()
    );
    assert!(
        LibraryScanService::movie_year_conflict("Arrival (2017).mkv", "Arrival", Some(2016), 1.0)
            .is_none()
    );
}

#[test]
fn flag_multi_episode_files_and_extras_for_review() {
    let mut rows = [
        "Show/Season 01/Show - S01E01E02.mkv",
        "Show/Season 01/Show - S01E03-04.mkv",
        "Movie (2000)/Sample/sample.mkv",
    ]
    .map(|s| Row::new(s.into(), "Unchanged"));
    review_names(&mut rows, &HashMap::new());
    assert!(
        rows[0]
            .notes
            .iter()
            .any(|n| n.contains("multiple episodes"))
    );
    assert!(
        rows[1]
            .notes
            .iter()
            .any(|n| n.contains("multiple episodes"))
    );
    assert!(rows[2].notes.iter().any(|n| n.contains("sample")));
}
