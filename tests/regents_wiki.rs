//! Wiki sources (ticket #28): `regents wiki add` copies a file into
//! `.regents/wiki/raw/` or records a URL there as a pending source.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::path::PathBuf;

use regents_support::Sandbox;

fn add_workspace(sandbox: &Sandbox, name: &str) -> PathBuf {
    let folder = sandbox.folder(name);
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    folder
}

// critério 28.1
#[test]
fn wiki_add_copies_a_file_into_raw_and_a_second_file_with_the_same_name_keeps_the_first() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    let first = sandbox.folder("downloads");
    let second = sandbox.folder("outra");
    fs::write(first.join("notas.pdf"), b"primeiro").unwrap();
    fs::write(second.join("notas.pdf"), b"segundo").unwrap();

    // A relative path names a file in the working directory of the command.
    let added = sandbox.cli_in(&first, &["wiki", "add", "notas.pdf"]);
    let again = sandbox.cli_in(
        &folder,
        &["wiki", "add", second.join("notas.pdf").to_str().unwrap()],
    );

    assert_eq!(added["type"], "wiki_source_added", "{added}");
    assert_eq!(added["path"], "raw/notas.pdf", "{added}");
    assert_eq!(again["path"], "raw/notas-2.pdf", "{again}");
    let raw = folder.join(".regents/wiki/raw");
    assert_eq!(fs::read(raw.join("notas.pdf")).unwrap(), b"primeiro");
    assert_eq!(fs::read(raw.join("notas-2.pdf")).unwrap(), b"segundo");
    assert_eq!(fs::read(first.join("notas.pdf")).unwrap(), b"primeiro");
}

// critério 28.2
#[test]
fn wiki_add_of_a_url_records_a_pending_source() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let added = sandbox.cli_in(
        &folder,
        &["wiki", "add", "https://example.com/guia/deploy?v=2"],
    );

    assert_eq!(added["type"], "wiki_source_added", "{added}");
    assert_eq!(added["url"], "https://example.com/guia/deploy?v=2");
    assert_eq!(added["path"], "raw/example.com-guia-deploy-v-2.url");
    assert_eq!(
        fs::read_to_string(folder.join(".regents/wiki/raw/example.com-guia-deploy-v-2.url"))
            .unwrap(),
        "https://example.com/guia/deploy?v=2\n"
    );
    // The schema tells the Chief of Staff what that record is.
    let schema = fs::read_to_string(folder.join(".regents/wiki/SCHEMA.md")).unwrap();
    assert!(schema.contains("`raw/<nome>.url`"), "{schema}");
}

#[test]
fn wiki_add_of_a_missing_file_writes_nothing() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let refused = sandbox.cli_error(&["wiki", "add", "/nao/existe.pdf"]);

    assert_eq!(refused["code"], "invalid_wiki_source", "{refused}");
    assert_eq!(
        fs::read_dir(folder.join(".regents/wiki/raw"))
            .unwrap()
            .count(),
        0
    );
}
