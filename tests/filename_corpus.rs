#![allow(
    clippy::panic_in_result_fn,
    reason = "Test assertions intentionally fail the test, while Result propagates filename parsing errors."
)]

use downfin::media::{FilenameError, MediaKind, ReviewReason, parse_filename};

#[test]
fn supplied_episode_filenames() -> Result<(), FilenameError> {
    for (filename, title, year, season, episode) in [
        (
            "Game.of.Thrones.S05E02.MULTi.VFi.1080p.HDLight.AC3.5.1.H265-TARDiS.mkv",
            "Game of Thrones",
            None,
            5,
            2,
        ),
        (
            "Star.Wars.Andor.S02E09.MULTi.VFi.1080p.WEBRip.EAC3.5.1.H265-TARDiS.mkv",
            "Star Wars Andor",
            None,
            2,
            9,
        ),
        (
            "Carrie.S01E02.MULTi.VF2.1080p.WEB.H265-GL0P.mkv",
            "Carrie",
            None,
            1,
            2,
        ),
        (
            "Desperate.Housewives.S02E02.MULTi.VFi.1080p.WEBRip.AC3.5.1.H265-TARDiS.mkv",
            "Desperate Housewives",
            None,
            2,
            2,
        ),
        (
            "The.Last.of.Us.S02E02.MULTi.VFF.1080p.WEBrip.EAC3.5.1.x265-TyHD.mkv",
            "The Last of Us",
            None,
            2,
            2,
        ),
        (
            "The.Paper.2025.S01E03.VOSTFR.FANSUB.1080p.WEBrip.EAC3.5.1.x265-TyHD.mkv",
            "The Paper",
            Some(2025),
            1,
            3,
        ),
        (
            "The.Simpsons.S06E11.MULTi.1080p.WEB-DL.x265-STEGNER.mkv",
            "The Simpsons",
            None,
            6,
            11,
        ),
    ] {
        let parsed = parse_filename(filename)?;
        assert_eq!(parsed.kind, MediaKind::Episode, "{filename}");
        assert_eq!(parsed.title, title, "{filename}");
        assert_eq!(parsed.year, year, "{filename}");
        assert_eq!(parsed.seasons, [season], "{filename}");
        assert_eq!(parsed.episodes, [episode], "{filename}");
        assert_eq!(parsed.extension, "mkv", "{filename}");
        assert_eq!(parsed.review, None, "{filename}");
        if title == "Star Wars Andor" {
            assert_eq!(parsed.alternate_titles, ["Andor"]);
        }
    }
    Ok(())
}

#[test]
fn supplied_movie_filenames() -> Result<(), FilenameError> {
    for (filename, title, year) in [
        (
            "Home Alone (1990) Hybrid MULTi VFI 2160p 10bit 4KLight DV HDR10Plus BluRay DDP 5.1 x265-QTZ.mkv",
            "Home Alone",
            Some(1990),
        ),
        (
            "Avengers.Infinity.War.2018.MULTI.VFF.1080p.10bits.BluRay.x265.AC3-GWEN.mkv",
            "Avengers Infinity War",
            Some(2018),
        ),
        (
            "Le Seigneur des Anneaux La Communauté de l'Anneau Version Longue MULTi VFF 1080p 10bit HDLight BluRay x265 HE-AAC 5.1-MM91.mkv",
            "Le Seigneur des Anneaux La Communauté de l'Anneau",
            None,
        ),
        (
            "Le Voyage de Chihiro (Sen to Chihiro no kamikakushi) (2001) MULTI VFF 1080p 10bit Bluray EAC3 5.1 x265-ASKO.mkv",
            "Le Voyage de Chihiro",
            Some(2001),
        ),
        (
            "Spider.Man.Across.The.Spider.Verse.2023.MULTI.VFF.1080p.10bit.WEBRip.6CH.x265.HEVC-FERVEX.mkv",
            "Spider Man Across The Spider Verse",
            Some(2023),
        ),
    ] {
        let parsed = parse_filename(filename)?;
        assert_eq!(parsed.kind, MediaKind::Movie, "{filename}");
        assert_eq!(parsed.title, title, "{filename}");
        assert_eq!(parsed.year, year, "{filename}");
        assert_eq!(parsed.extension, "mkv", "{filename}");
        assert_eq!(parsed.review, None, "{filename}");
        if filename.contains("Version Longue") {
            assert!(parsed.extended_edition);
        }
        if title == "Le Voyage de Chihiro" {
            assert_eq!(
                parsed.alternate_titles,
                [
                    "Sen to Chihiro no kamikakushi",
                    "Le Voyage de Chihiro (Sen to Chihiro no kamikakushi)"
                ]
            );
        }
    }
    Ok(())
}

#[test]
fn remakes_and_numeric_movie_titles() -> Result<(), FilenameError> {
    for (filename, title, year) in [
        ("The.Matrix.1999.1080p.BluRay.x265.mkv", "The Matrix", 1999),
        ("Dune.1984.mkv", "Dune", 1984),
        ("Dune.2021.mkv", "Dune", 2021),
        (
            "2001.A.Space.Odyssey.1968.mkv",
            "2001 A Space Odyssey",
            1968,
        ),
        ("1917.2019.mkv", "1917", 2019),
        ("Blade.Runner.2049.2017.mkv", "Blade Runner 2049", 2017),
    ] {
        let parsed = parse_filename(filename)?;
        assert_eq!(parsed.kind, MediaKind::Movie, "{filename}");
        assert_eq!(parsed.title, title, "{filename}");
        assert_eq!(parsed.year, Some(year), "{filename}");
        assert_eq!(parsed.review, None, "{filename}");
    }
    Ok(())
}

#[test]
fn ordinary_episode_conventions_and_extensions() -> Result<(), FilenameError> {
    for (filename, season, episode, extension) in [
        ("The.Show.5x01.MKV", 5, 1, "MKV"),
        ("The.Show.S00E01.webm", 0, 1, "webm"),
        (
            "Game.of.Thrones.S05E01.MULTi.VFi.1080p.HDLight.AC3.5.1.H265-TARDiS.mkv",
            5,
            1,
            "mkv",
        ),
    ] {
        let parsed = parse_filename(filename)?;
        assert_eq!(parsed.seasons, [season]);
        assert_eq!(parsed.episodes, [episode]);
        assert_eq!(parsed.extension, extension);
        assert_eq!(parsed.review, None, "{filename}");
    }
    Ok(())
}

#[test]
fn unsupported_numbering_and_generic_names_require_review() -> Result<(), FilenameError> {
    for filename in [
        "The.Show.S01E01E02.mkv",
        "The.Show.S01E01-E03.mkv",
        "The.Show.S01E00.mkv",
        "The.Show.S01.mkv",
        "The.Show - 12.mkv",
        "The.Show.E02.mkv",
        "The.Show.2020.01.05.mkv",
        "The.Show.S01E01.5.mkv",
        "The.Show.S01E01.S02E02.mkv",
        "The.Show.1x01.2x02.mkv",
        "The.Show.S01E01-E99999999.mkv",
        "The.Show.S01E01-999999.mkv",
    ] {
        let parsed = parse_filename(filename)?;
        assert_eq!(parsed.original_filename, filename);
        assert_eq!(
            parsed.review,
            Some(ReviewReason::UnsupportedEpisodeNumbering),
            "{filename}"
        );
    }
    let multi = parse_filename("The.Show.S01E01-E03.mkv")?;
    assert_eq!(multi.episodes, [1, 2, 3]);
    assert_eq!(
        parse_filename("video.mkv")?.review,
        Some(ReviewReason::GenericTitle)
    );
    assert!(parse_filename("01.mkv")?.review.is_some());
    assert_eq!(
        parse_filename("The.Show.S01E01.Sample.mkv")?.review,
        Some(ReviewReason::ExtraOrCollection)
    );
    assert_eq!(
        parse_filename("folder/movie.mkv"),
        Err(FilenameError::InvalidFilename)
    );
    assert_eq!(
        parse_filename("movie.zip"),
        Err(FilenameError::UnsupportedExtension)
    );
    Ok(())
}
