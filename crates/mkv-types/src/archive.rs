//! How files inside archives are named. A file in an archive is addressed
//! as `<archive>!/<path in the archive>` (`packs/season.zip!/ep1.mkv`), so it
//! fits anywhere a path does: tabs, the library, the HTTP API. Pure string
//! handling; `mkv-core` lists and extracts archives.

const SEPARATOR: &str = "!/";

/// Extensions of single-file archives.
const EXTENSIONS: &[&str] = &["zip", "7z", "rar", "tar"];

/// Whether a file name is an archive's. Of a multi-volume archive only the
/// first volume counts, since that's the one to open: `a.part1.rar`,
/// `a.rar` (followed by `a.r00`, …), `a.7z.001`, `a.zip.001`.
pub fn is_archive_name(name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    let Some((stem, ext)) = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()) else {
        return false;
    };
    if ext == "001" {
        return stem.rsplit_once('.').is_some_and(|(s, e)| !s.is_empty() && EXTENSIONS.contains(&e));
    }
    if ext == "rar" {
        let volume = stem.rsplit_once(".part").and_then(|(_, n)| n.parse::<u32>().ok());
        return volume.is_none_or(|n| n == 1);
    }
    EXTENSIONS.contains(&ext)
}

/// The path of `member` inside `archive`.
pub fn archive_member_path(archive: &str, member: &str) -> String {
    format!("{archive}{SEPARATOR}{member}")
}

/// Splits `<archive>!/<member>`; `None` for the path of an ordinary file.
pub fn split_archive_path(path: &str) -> Option<(&str, &str)> {
    path.match_indices(SEPARATOR)
        .map(|(i, _)| (&path[..i], &path[i + SEPARATOR.len()..]))
        .find(|(archive, member)| is_archive_name(archive) && !member.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names() {
        for name in ["a.zip", "A.ZIP", "a.7z", "a.rar", "a.tar", "a.part1.rar", "a.part01.rar", "a.7z.001", "d/a.zip.001"] {
            assert!(is_archive_name(name), "{name}");
        }
        for name in ["a.mkv", "zip", ".zip", "a.part2.rar", "a.part10.rar", "a.r00", "a.7z.002", "a.001", "a.zip/b.mkv"] {
            assert!(!is_archive_name(name), "{name}");
        }
    }

    #[test]
    fn member_paths_round_trip() {
        let path = archive_member_path("/lib/pack.zip", "Season 1/ep1.mkv");
        assert_eq!(split_archive_path(&path), Some(("/lib/pack.zip", "Season 1/ep1.mkv")));
        // "!/" only separates after an archive's name.
        assert_eq!(split_archive_path("/lib/Mamma Mia!/movie.mkv"), None);
        assert_eq!(split_archive_path("/lib/Help!/a.7z!/x!/b.mkv"), Some(("/lib/Help!/a.7z", "x!/b.mkv")));
        assert_eq!(split_archive_path("/lib/pack.zip"), None);
        assert_eq!(split_archive_path("/lib/pack.zip!/"), None);
    }
}
