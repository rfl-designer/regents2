//! Wiki sources (#28): `wiki add` puts a source into `.regents/wiki/raw/`.
//! A file is copied there as an immutable original; a URL becomes a pending
//! source, a `<name>.url` file with the URL on its one line, that the Chief
//! of Staff downloads with the web tools of its CLI when it ingests it.
//! No name in `raw/` is ever written twice. The wiki lint (#29) checks the
//! links, the index and the sources without an LLM.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::api::schema::{WikiLintProblem, WikiLintProblemKind};

/// The folder of the sources, relative to `.regents/wiki/`.
pub(crate) const RAW_DIR: &str = "raw";
/// The extension of a pending URL source.
pub(crate) const URL_EXTENSION: &str = "url";
/// The longest name made from a URL, without its extension.
const MAX_URL_NAME: usize = 80;

/// True when `source` is an `http` or `https` URL, not a file path.
pub(crate) fn is_url(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Copies the file `source` into `raw/` of `wiki`, under its own name or,
/// when `raw/` has that name, under `<stem>-<n>.<ext>`. Returns the new
/// path relative to `wiki`.
pub(crate) fn add_file(wiki: &Path, source: &Path) -> io::Result<PathBuf> {
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {reason}", source.display()),
        )
    };
    if !source.is_absolute() {
        return Err(invalid("is no absolute path"));
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("has no file name"))?;
    // Check the type before the open: opening a FIFO blocks the server loop.
    if !std::fs::metadata(source)?.is_file() {
        return Err(invalid("is no file"));
    }
    let mut input = File::open(source)?;
    let (path, mut output) = create_unique(&wiki.join(RAW_DIR), name)?;
    if let Err(err) = io::copy(&mut input, &mut output).and_then(|_| output.sync_all()) {
        // A partial copy is no original: remove it.
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(Path::new(RAW_DIR).join(path.file_name().unwrap_or_default()))
}

/// Records `url` as a pending source in `raw/` of `wiki`: a `.url` file,
/// named from the URL, with the URL on its one line. Returns the new path
/// relative to `wiki`.
pub(crate) fn add_url(wiki: &Path, url: &str) -> io::Result<PathBuf> {
    let url = url.trim();
    // The record is one line: a space or a control character would break it.
    let no_host = url
        .split_once("://")
        .is_none_or(|(_, rest)| rest.is_empty());
    if !is_url(url) || no_host || url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{url:?} is no http or https URL"),
        ));
    }
    let name = format!("{}.{URL_EXTENSION}", url_name(url));
    let (path, mut output) = create_unique(&wiki.join(RAW_DIR), &name)?;
    if let Err(err) = output
        .write_all(format!("{url}\n").as_bytes())
        .and_then(|()| output.sync_all())
    {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(Path::new(RAW_DIR).join(path.file_name().unwrap_or_default()))
}

/// A file name from `url`: its host and path, with `-` for each run of
/// other characters than letters, digits, `.` and `_`.
fn url_name(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let mut name = String::new();
    for ch in rest.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            name.push(ch);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name: String = name
        .trim_matches(['-', '.'])
        .chars()
        .take(MAX_URL_NAME)
        .collect();
    let name = name.trim_end_matches(['-', '.']);
    if name.is_empty() {
        "fonte".to_owned()
    } else {
        name.to_owned()
    }
}

/// Creates a new file `name` in `dir`, or `<stem>-<n><.ext>` from 2 up when
/// the name is taken. `create_new` makes the check and the creation one step.
fn create_unique(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    for n in 1..=u16::MAX {
        let candidate = if n == 1 {
            dir.join(name)
        } else {
            dir.join(format!("{stem}-{n}{extension}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} has too many sources named {name}", dir.display()),
    ))
}

/// The Markdown files of the wiki that are no page.
const INDEX: &str = "index.md";
const LOG: &str = "log.md";
const SCHEMA: &str = "SCHEMA.md";

/// The problems of the wiki in `wiki`: broken links of the pages and of the
/// index, orphan pages, pages that the index does not list, and sources in
/// `raw/` that `log.md` does not name. Pages are the `.md` files of `wiki`.
pub(crate) fn lint(wiki: &Path) -> io::Result<Vec<WikiLintProblem>> {
    let mut pages = Vec::new();
    for entry in std::fs::read_dir(wiki)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_file()
            && name.ends_with(".md")
            && ![INDEX, LOG, SCHEMA].contains(&name.as_str())
        {
            pages.push(name);
        }
    }
    pages.sort();
    let problem = |kind, path: &str, target: Option<&str>| WikiLintProblem {
        kind,
        path: path.to_owned(),
        target: target.map(str::to_owned),
    };
    let mut broken = Vec::new();
    let mut linked = HashSet::new();
    let mut indexed = HashSet::new();
    for source in std::iter::once(INDEX).chain(pages.iter().map(String::as_str)) {
        let text = read_or_empty(&wiki.join(source))?;
        for target in links(&text) {
            let path = target.strip_prefix("./").unwrap_or(target);
            if !wiki.join(path).exists() {
                broken.push(problem(
                    WikiLintProblemKind::BrokenLink,
                    source,
                    Some(target),
                ));
            } else if source == INDEX {
                indexed.insert(path.to_owned());
            } else if path != source {
                linked.insert(path.to_owned());
            }
        }
    }
    let mut problems = broken;
    // One page has no other page that could link to it.
    if pages.len() > 1 {
        problems.extend(
            pages
                .iter()
                .filter(|page| !linked.contains(*page))
                .map(|page| problem(WikiLintProblemKind::OrphanPage, page, None)),
        );
    }
    problems.extend(
        pages
            .iter()
            .filter(|page| !indexed.contains(*page))
            .map(|page| problem(WikiLintProblemKind::PageNotInIndex, page, None)),
    );
    let log = read_or_empty(&wiki.join(LOG))?;
    let mut sources = Vec::new();
    match std::fs::read_dir(wiki.join(RAW_DIR)) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if entry.file_type()?.is_file() && !name.starts_with('.') && !names(&log, &name) {
                    sources.push(name);
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    sources.sort();
    problems.extend(sources.iter().map(|name| {
        problem(
            WikiLintProblemKind::PendingSource,
            &format!("{RAW_DIR}/{name}"),
            None,
        )
    }));
    Ok(problems)
}

/// The report of the lint in a channel: it mentions `chief`.
pub(crate) fn lint_report(chief: &str, problems: &[WikiLintProblem]) -> String {
    let mut body = format!(
        "@{chief} o lint da wiki encontrou {} problema(s). Corrija-os seguindo o SCHEMA.md:",
        problems.len()
    );
    for problem in problems {
        let path = &problem.path;
        let line = match problem.kind {
            WikiLintProblemKind::BrokenLink => format!(
                "link quebrado em {path}: {}",
                problem.target.as_deref().unwrap_or_default()
            ),
            WikiLintProblemKind::OrphanPage => {
                format!("página órfã (nenhuma outra página liga a ela): {path}")
            }
            WikiLintProblemKind::PageNotInIndex => format!("página fora do index.md: {path}"),
            WikiLintProblemKind::PendingSource => {
                format!("fonte não ingerida (o log.md não cita o nome dela): {path}")
            }
            WikiLintProblemKind::Unknown => path.clone(),
        };
        body.push_str("\n- ");
        body.push_str(&line);
    }
    body
}

/// A value that changes when a file under `wiki` is created, removed or
/// written: the path, the size and the modification time of each file.
pub(crate) fn fingerprint(wiki: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut files = Vec::new();
    let mut dirs = vec![wiki.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                dirs.push(entry.path());
            } else {
                files.push((entry.path(), metadata.len(), metadata.modified().ok()));
            }
        }
    }
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut hasher);
    hasher.finish()
}

fn read_or_empty(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        read => read,
    }
}

/// The local targets of the Markdown links `[text](target)` in `text`,
/// without an anchor or a title. A target with a scheme (`https:`,
/// `mailto:`) is no file of the wiki. Fenced blocks and inline code are no
/// links: `handlers[name](event)` is code.
fn links(text: &str) -> Vec<&str> {
    let mut fenced = false;
    let mut targets = Vec::new();
    for line in text.lines() {
        let start = line.trim_start();
        if start.starts_with("```") || start.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // The odd segments of a split on '`' are inline code.
        for prose in line.split('`').step_by(2) {
            targets.extend(prose.match_indices("](").filter_map(|(at, _)| {
                let rest = &prose[at + 2..];
                let target = rest[..rest.find(')')?].split_whitespace().next()?;
                let target = target.trim_matches(['<', '>']).split('#').next()?;
                (!target.is_empty() && !target.contains(':')).then_some(target)
            }));
        }
    }
    targets
}

/// True when `text` has `name` as a whole file name: no letter, digit,
/// `-` or `_` touches it, so `a.pdf` is not in `data.pdf`.
fn names(text: &str, name: &str) -> bool {
    let part = |ch: char| ch.is_alphanumeric() || ch == '-' || ch == '_';
    text.match_indices(name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(part)
            && !text[at + name.len()..].chars().next().is_some_and(part)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_wiki(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "regents-wiki-{name}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(path.join(RAW_DIR)).unwrap();
        path
    }

    #[test]
    fn names_from_urls_keep_the_host_and_the_path() {
        assert_eq!(
            url_name("https://example.com/a/b?x=1"),
            "example.com-a-b-x-1"
        );
        assert_eq!(url_name("http://example.com/"), "example.com");
        assert_eq!(url_name("https://???"), "fonte");
        assert_eq!(
            url_name(&format!("https://{}", "a".repeat(200))).len(),
            MAX_URL_NAME
        );
    }

    #[test]
    fn a_taken_name_gets_the_next_number_before_the_extension() {
        let wiki = temp_wiki("unique");
        let raw = wiki.join(RAW_DIR);
        for _ in 0..3 {
            create_unique(&raw, "notas.pdf").unwrap();
        }
        create_unique(&raw, ".env").unwrap();
        create_unique(&raw, ".env").unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&raw)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [".env", ".env-2", "notas-2.pdf", "notas-3.pdf", "notas.pdf"]
        );
        std::fs::remove_dir_all(wiki).unwrap();
    }

    #[test]
    fn a_url_with_a_space_or_a_relative_path_is_refused_and_writes_nothing() {
        let wiki = temp_wiki("refused");
        for url in ["https://a.com/x y", "https://", "ftp://a.com"] {
            assert_eq!(
                add_url(&wiki, url).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{url}"
            );
        }
        assert_eq!(
            add_file(&wiki, Path::new("notas.pdf")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read_dir(wiki.join(RAW_DIR)).unwrap().count(), 0);
        std::fs::remove_dir_all(wiki).unwrap();
    }

    // Without the type check before the open, this test blocks in `File::open`.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_an_open() {
        let wiki = temp_wiki("fifo");
        let fifo = wiki.join("fonte");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(
            add_file(&wiki, &fifo).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read_dir(wiki.join(RAW_DIR)).unwrap().count(), 0);
        std::fs::remove_dir_all(wiki).unwrap();
    }

    fn write(wiki: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            std::fs::write(wiki.join(name), text).unwrap();
        }
    }

    fn kinds(problems: &[WikiLintProblem]) -> Vec<(WikiLintProblemKind, &str, Option<&str>)> {
        problems
            .iter()
            .map(|p| (p.kind, p.path.as_str(), p.target.as_deref()))
            .collect()
    }

    // critério 29.1: a broken link, an orphan page, a page outside the index
    // and a pending source, each once.
    #[test]
    fn the_lint_finds_the_four_problems_of_a_synthetic_tree() {
        let wiki = temp_wiki("lint");
        write(
            &wiki,
            &[
                ("index.md", "# Índice\n\n- [A](a.md): a\n- [B](b.md): b\n"),
                (
                    "a.md",
                    "# A\n\n[C](c.md) [falta](falta.md#x) [web](https://x.com/y.md)\n",
                ),
                ("b.md", "# B\n"),
                (
                    "c.md",
                    "# C\n\n[A](./a.md \"título\") [fonte](raw/notas.pdf)\n",
                ),
                ("log.md", "# Log\n\n## 2026-11-29 ingestão raw/notas.pdf\n"),
                ("SCHEMA.md", "[Deploy](deploy.md)\n"),
            ],
        );
        std::fs::write(wiki.join("raw/notas.pdf"), "pdf").unwrap();
        std::fs::write(wiki.join("raw/guia.url"), "https://x.com\n").unwrap();

        let problems = lint(&wiki).unwrap();

        assert_eq!(
            kinds(&problems),
            [
                (WikiLintProblemKind::BrokenLink, "a.md", Some("falta.md")),
                (WikiLintProblemKind::OrphanPage, "b.md", None),
                (WikiLintProblemKind::PageNotInIndex, "c.md", None),
                (WikiLintProblemKind::PendingSource, "raw/guia.url", None),
            ]
        );
        let report = lint_report("chief", &problems);
        assert!(report.starts_with("@chief "), "{report}");
        assert_eq!(report.lines().count(), 5, "{report}");
        std::fs::remove_dir_all(wiki).unwrap();
    }

    // critério 29.1: code is no link, so it gives no broken link.
    #[test]
    fn links_in_code_are_no_links() {
        let text = "[A](a.md) `[x](y.md)` b\n```js\nhandlers[name](event)\n```\n~~~\nf[0](z)\n~~~\n[B](b.md)\n";
        assert_eq!(links(text), ["a.md", "b.md"]);
    }

    // critério 29.2: the new wiki and a wiki of one indexed page are sound.
    #[test]
    fn a_sound_wiki_has_no_problems() {
        let wiki = temp_wiki("sound");
        write(&wiki, &[("index.md", "# Índice\n"), ("log.md", "# Log\n")]);
        assert_eq!(lint(&wiki).unwrap(), []);
        write(
            &wiki,
            &[
                ("index.md", "# Índice\n\n- [Deploy](deploy.md): passos\n"),
                ("deploy.md", "# Deploy\n\nFonte: [guia](raw/guia.url)\n"),
                (
                    "log.md",
                    "# Log\n\n## 2026-11-29 ingestão raw/guia.url\n- deploy.md\n",
                ),
            ],
        );
        std::fs::write(wiki.join("raw/guia.url"), "https://x.com\n").unwrap();
        assert_eq!(lint(&wiki).unwrap(), []);
        std::fs::remove_dir_all(wiki).unwrap();
    }

    #[test]
    fn a_source_name_inside_another_name_is_no_ingestion() {
        assert!(names("ingestão raw/notas.pdf.", "notas.pdf"));
        assert!(!names("ingestão raw/minhas-notas.pdf", "notas.pdf"));
        assert!(!names("ingestão raw/notas.pdf2", "notas.pdf"));
    }

    #[test]
    fn the_fingerprint_changes_with_a_new_or_removed_file() {
        let wiki = temp_wiki("fingerprint");
        let before = fingerprint(&wiki);
        assert_eq!(fingerprint(&wiki), before);
        std::fs::write(wiki.join("raw/x.url"), "https://x.com\n").unwrap();
        let added = fingerprint(&wiki);
        assert_ne!(added, before);
        std::fs::remove_file(wiki.join("raw/x.url")).unwrap();
        assert_eq!(fingerprint(&wiki), before);
        std::fs::remove_dir_all(wiki).unwrap();
    }
}
