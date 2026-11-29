//! Wiki sources (#28): `wiki add` puts a source into `.regents/wiki/raw/`.
//! A file is copied there as an immutable original; a URL becomes a pending
//! source, a `<name>.url` file with the URL on its one line, that the Chief
//! of Staff downloads with the web tools of its CLI when it ingests it.
//! No name in `raw/` is ever written twice.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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
}
