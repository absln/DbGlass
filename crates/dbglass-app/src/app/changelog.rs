//! The changelog shown at the foot of 选项 → 关于 — what installing the newer release would bring.
//!
//! It only ever describes **another** version, so it appears only while a check has found one (see
//! `update.rs`): with this build already the newest release there is nothing to describe, and the
//! section stays off the page rather than repeating the version shown above it.
//!
//! The notes are read from the repository's single curated Chinese changelog (`CHANGELOG_zh.md`)
//! and the version's section inside it, regardless of the UI's language. The release body is no
//! longer a changelog: the release workflow publishes a link to that file instead (see
//! `.github/workflows/release.yml`).

use super::*;

/// The single Chinese changelog, which the app reads in every UI language.
pub(super) const CHANGELOG: &str = "CHANGELOG_zh.md";

/// The marker the release workflow puts in the link-only release body it publishes. Such a body is
/// navigation, not notes, so 关于 never renders it.
pub(super) const CHANGELOG_LINKS_MARKER: &str = "<!-- dbglass:changelog -->";

/// The changelog file to read. The project keeps one Chinese changelog for every UI language;
/// `language` is accepted so callers need not change, but no longer selects a different file.
pub(super) fn changelog_file(_language: LanguageSetting) -> String {
    CHANGELOG.to_string()
}

/// Whether a release body is the link-only one the release job writes (see
/// `.github/workflows/release.yml`), which 关于 must not render as notes.
pub(super) fn is_changelog_links(body: &str) -> bool {
    body.contains(CHANGELOG_LINKS_MARKER)
}

/// `version`'s section of the single Chinese changelog.
///
/// `fetch` reads a repository file by name (see `update::fetch_repo_file`); taking it as a parameter
/// keeps this testable without the network.
pub(super) fn version_notes(
    version: &str,
    language: LanguageSetting,
    fetch: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let file = changelog_file(language);
    fetch(&file).and_then(|text| version_section(&text, version))
}

/// One line of a version's notes, classified so 关于 can style it.
pub(super) enum NoteLine {
    /// A version heading: `0.0.11`, with the release date when the changelog names one.
    Version {
        version: String,
        date: Option<String>,
    },
    /// A group heading (`### Added` / `### 新增`).
    Group(String),
    /// A bullet item, its wrapped continuation lines joined.
    Bullet(String),
    /// A plain paragraph (e.g. the changelog's `First release.`).
    Text(String),
}

/// The notes parsed into renderable lines. Empty when there is no notes text, which is what keeps
/// the section off the page (see the module docs).
pub(super) fn notes(text: Option<&str>) -> Vec<NoteLine> {
    text.map(parse).unwrap_or_default()
}

/// The changelog block for one version, as written in the file (heading included).
pub(super) fn version_section(text: &str, version: &str) -> Option<String> {
    version_blocks(text)
        .into_iter()
        .find(|block| block_is_version(block, version))
        .map(|block| block.trim_end().to_string())
}

/// The changelog's blocks, each starting at its `## [version]` heading, in file order (newest
/// first). Everything before the first heading — the file's title and preamble — is dropped.
fn version_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let heading = line.trim_end_matches(['\r', '\n']).starts_with("## [");
        if heading {
            if let Some(from) = start {
                blocks.push(&text[from..offset]);
            }
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(from) = start {
        blocks.push(&text[from..]);
    }
    blocks
}

/// Whether a block is the entry for `version`. The heading is parsed rather than prefix-matched, so
/// `0.0.1` never claims `0.0.11`'s entry.
fn block_is_version(block: &str, version: &str) -> bool {
    version_heading(block).is_some_and(|(found, _date)| found == version)
}

/// A `## [0.0.11] - 2026-10-15` heading, as its version and (optional) date.
fn version_heading(block: &str) -> Option<(String, Option<String>)> {
    let heading = block.lines().next()?.trim_end().strip_prefix("## ")?;
    let rest = heading.strip_prefix('[')?;
    let (version, rest) = rest.split_once(']')?;
    let date = rest
        .trim()
        .strip_prefix('-')
        .map(str::trim)
        .filter(|date| !date.is_empty())
        .map(str::to_string);
    Some((version.trim().to_string(), date))
}

/// Split a version's notes into renderable lines: headings, group headings, bullets (with their
/// wrapped continuation lines joined) and paragraphs.
pub(super) fn parse(text: &str) -> Vec<NoteLine> {
    let mut lines = Vec::new();
    let mut bullet: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("<!--") {
            push_bullet(&mut lines, &mut bullet);
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            push_bullet(&mut lines, &mut bullet);
            match version_heading(line) {
                Some((version, date)) => lines.push(NoteLine::Version { version, date }),
                None => lines.push(NoteLine::Group(strip_inline(heading))),
            }
        } else if let Some(heading) = line.strip_prefix("### ") {
            push_bullet(&mut lines, &mut bullet);
            lines.push(NoteLine::Group(strip_inline(heading)));
        } else if let Some(item) = line.strip_prefix("- ") {
            push_bullet(&mut lines, &mut bullet);
            bullet = Some(item.trim().to_string());
        } else if let Some(item) = bullet.as_mut() {
            // A wrapped bullet: the changelog keeps its entries inside 100 columns.
            item.push(' ');
            item.push_str(line);
        } else {
            lines.push(NoteLine::Text(strip_inline(line)));
        }
    }
    push_bullet(&mut lines, &mut bullet);
    lines
}

/// Close the bullet being collected, unescaping its inline markdown.
fn push_bullet(lines: &mut Vec<NoteLine>, bullet: &mut Option<String>) {
    if let Some(item) = bullet.take() {
        lines.push(NoteLine::Bullet(strip_inline(&item)));
    }
}

/// Drop the inline markdown a plain-text panel cannot render: `**emphasis**`, `` `code` `` and
/// `[label](target)` keep their text, not their syntax.
fn strip_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['*', '`', '[']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(inner) = tail.strip_prefix('[') {
            match inner.split_once(']') {
                // `[label](url)`: keep the label, skip the target.
                Some((label, after)) if after.starts_with('(') => {
                    out.push_str(label);
                    rest = after.split_once(')').map_or(after, |(_url, rest)| rest);
                }
                _ => {
                    out.push('[');
                    rest = inner;
                }
            }
        } else {
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::super::update;
    use super::super::update::APP_VERSION;
    use super::*;

    /// The repository's single Chinese changelog, as the release job reads it. 关于 itself no longer
    /// embeds it — it describes only a newer release — but the rule that every version is written
    /// into it is still what gives the release job (and the panel) something to publish.
    const CHANGELOG_ZH: &str = include_str!("../../../../CHANGELOG_zh.md");

    const SAMPLE: &str = "\
# Changelog

Intro.

## [0.0.2] - 2026-02-02

### Added

- A **bold** point that wraps onto
  the next line, with `code`.
- Another point.

## [0.0.1] - 2026-01-01

First release.
";

    #[test]
    fn a_version_block_stops_at_the_next_heading() {
        let section = version_section(SAMPLE, "0.0.2").expect("0.0.2 has an entry");
        assert!(section.contains("A **bold** point"));
        assert!(!section.contains("First release"));
    }

    #[test]
    fn a_version_never_claims_its_own_prefix() {
        // `0.0.1` must not match `0.0.11`'s heading, which starts with the same characters.
        let changelog = "## [0.0.11] - 2026-03-03\n\n### Added\n\n- eleven\n";
        assert_eq!(version_section(changelog, "0.0.1"), None);
        assert_eq!(
            version_section(changelog, "0.0.11").as_deref(),
            Some(changelog.trim_end())
        );
    }

    #[test]
    fn notes_are_classified_and_unmarked() {
        let notes = parse(version_section(SAMPLE, "0.0.2").unwrap().as_str());
        assert!(matches!(
            notes.first(),
            Some(NoteLine::Version { version, date })
                if version == "0.0.2" && date.as_deref() == Some("2026-02-02")
        ));
        assert!(matches!(&notes[1], NoteLine::Group(group) if group == "Added"));
        match &notes[2] {
            NoteLine::Bullet(item) => assert_eq!(
                item,
                "A bold point that wraps onto the next line, with code."
            ),
            _ => panic!("expected the wrapped bullet to be joined"),
        }
        assert!(matches!(&notes[3], NoteLine::Bullet(item) if item == "Another point."));
    }

    #[test]
    fn every_language_reads_the_single_chinese_changelog() {
        // One Chinese changelog serves every UI language; both settings read the same file.
        let chinese = "## [0.1.1]\n\n- 中文\n";
        let files = |file: &str| match file {
            "CHANGELOG_zh.md" => Some(chinese.to_string()),
            _ => None,
        };

        for language in [LanguageSetting::En, LanguageSetting::ZhCn] {
            assert_eq!(changelog_file(language), "CHANGELOG_zh.md");
            assert_eq!(
                version_notes("0.1.1", language, files).as_deref(),
                Some(chinese.trim_end())
            );
        }
        // The file does not document this version: no notes.
        assert_eq!(version_notes("9.9.9", LanguageSetting::En, |_| None), None);
    }

    #[test]
    fn a_link_only_release_body_is_not_notes() {
        assert!(is_changelog_links(&format!(
            "{CHANGELOG_LINKS_MARKER}\n### Changelog\n\n- [简体中文](https://example.com)\n"
        )));
        assert!(!is_changelog_links(""));
        assert!(!is_changelog_links(
            "**Full Changelog**: https://github.com/absln/dbglass/compare/v0.0.10...v0.0.11"
        ));
    }

    #[test]
    fn notes_parse_the_version_section_of_a_changelog() {
        let section = version_section(SAMPLE, "0.0.2").expect("0.0.2 has an entry");
        let notes = notes(Some(section.as_str()));
        assert!(matches!(
            notes.first(),
            Some(NoteLine::Version { version, .. }) if version == "0.0.2"
        ));
        assert!(
            notes
                .iter()
                .any(|note| matches!(note, NoteLine::Bullet(item) if item == "Another point."))
        );
    }

    #[test]
    fn a_release_that_documents_nothing_carries_no_notes() {
        // What keeps the 更新日志 section off the page when no changelog documents the newer
        // version: 关于 then has nothing truthful to show — the running build cannot embed an entry
        // for a version it is older than.
        assert!(notes(None).is_empty());
        assert!(notes(Some("")).is_empty());
        assert!(notes(Some("   \n")).is_empty());
        assert!(notes(Some("<!-- dbglass:changelog -->\n\n")).is_empty());
    }

    #[test]
    #[ignore = "network: fetches the repository's changelog from the GitHub API"]
    fn the_repository_changelog_documents_another_version() {
        // The live half: the contents API really answers with the file text (the media type and the
        // User-Agent GitHub demands are not something a stub can check), and the version's section
        // reads the single Chinese changelog in every UI language. The version is taken from the
        // fetched file rather than from this build, which may carry a bump the repository has not
        // seen yet.
        let chinese = update::fetch_repo_file(CHANGELOG, UpdateSource::Github)
            .expect("CHANGELOG_zh.md is fetchable");
        let newest = version_blocks(&chinese)
            .into_iter()
            .filter_map(version_heading)
            .map(|(version, _)| version)
            .find(|version| version != "Unreleased")
            .expect("the changelog documents a version");

        for language in [LanguageSetting::En, LanguageSetting::ZhCn] {
            let section = version_notes(&newest, language, |file| {
                update::fetch_repo_file(file, UpdateSource::Github)
            })
            .unwrap_or_else(|| panic!("{language:?}: no changelog documents {newest}"));
            assert!(
                section.starts_with(&format!("## [{newest}]")),
                "{language:?}: 关于 must show {newest}'s entry, got {section}"
            );
        }
    }

    #[test]
    fn the_changelog_documents_the_running_version() {
        // Guards the release rule: bumping the workspace version without writing the entry in the
        // changelog leaves the release job with nothing to publish — and 关于 with nothing to show
        // for that version while it is the newer release.
        let section = version_section(CHANGELOG_ZH, APP_VERSION)
            .unwrap_or_else(|| panic!("CHANGELOG_zh.md has no entry for version {APP_VERSION}"));
        assert!(
            section.starts_with(&format!("## [{APP_VERSION}]")),
            "CHANGELOG_zh.md's {APP_VERSION} entry must start at its own heading"
        );
    }
}
