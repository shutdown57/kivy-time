//! The docs cover the code: every CLI command and flag, RESP command, HTTP
//! route and error code is in its reference page, every page is in the
//! index, and every relative link resolves. Fails when one side changes
//! without the other.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn help(path: &[String]) -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_kivy-time"))
        .args(path)
        .arg("--help")
        .env_clear()
        .env("HOME", "/nonexistent-home")
        .output()
        .unwrap();
    assert!(o.status.success(), "{path:?} --help");
    String::from_utf8(o.stdout).unwrap()
}

/// (subcommands, long flags) from clap's help text.
fn parse_help(h: &str) -> (Vec<String>, Vec<String>) {
    let (mut cmds, mut flags, mut in_cmds) = (vec![], vec![], false);
    for l in h.lines() {
        if l.ends_with(':') && !l.starts_with(' ') {
            in_cmds = l == "Commands:";
            continue;
        }
        if in_cmds
            && let Some(name) = l.split_whitespace().next()
            && name != "help"
            && l.starts_with("  ")
            && !l.starts_with("   ")
        {
            cmds.push(name.to_owned());
        }
        let t = l.trim_start();
        if t.starts_with('-') {
            for w in t.split([' ', ',']) {
                if let Some(f) = w.strip_prefix("--") {
                    let f = f
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                        .next()
                        .unwrap();
                    if !f.is_empty() && f != "help" && f != "version" {
                        flags.push(format!("--{f}"));
                    }
                }
            }
        }
    }
    (cmds, flags)
}

#[test]
fn cli_md_covers_every_command_and_flag() {
    let doc = read("docs/cli.md");
    let mut missing = BTreeSet::new();
    let mut todo = vec![Vec::<String>::new()];
    while let Some(path) = todo.pop() {
        let (cmds, flags) = parse_help(&help(&path));
        if !path.is_empty() {
            let name = format!("kivy-time {}", path.join(" "));
            if !doc.contains(&name) {
                missing.insert(name);
            }
        }
        for f in flags {
            if !doc.contains(&f) {
                missing.insert(format!("{} {f}", path.join(" ")));
            }
        }
        for c in cmds {
            let mut p = path.clone();
            p.push(c);
            todo.push(p);
        }
    }
    assert!(missing.is_empty(), "not in docs/cli.md: {missing:#?}");
}

#[test]
fn resp_md_covers_every_command() {
    let doc = read("docs/resp.md").to_ascii_uppercase();
    let missing: Vec<_> = kivy_time_server::resp::COMMANDS
        .iter()
        .filter(|n| !doc.contains(&format!("`{n}")) && !doc.contains(&format!("{n}`")))
        .collect();
    assert!(missing.is_empty(), "not in docs/resp.md: {missing:?}");
}

#[test]
fn errors_md_covers_every_code() {
    let doc = read("docs/errors.md");
    let missing: Vec<_> = (1..=14)
        .map(|n| kivy_time_client::Code::from_u16(n).name())
        .filter(|n| !doc.contains(n))
        .collect();
    assert!(missing.is_empty(), "not in docs/errors.md: {missing:?}");
}

/// A route matches a path written in the doc, `{param}` matching any segment.
fn route_in(doc: &str, route: &str) -> bool {
    let want: Vec<&str> = route.split('/').collect();
    doc.split(|c: char| c.is_whitespace() || "`()[]|,\"'".contains(c))
        .map(|w| w.split('?').next().unwrap())
        .filter(|w| w.starts_with('/'))
        .any(|w| {
            let got: Vec<&str> = w.split('/').collect();
            got.len() == want.len()
                && got
                    .iter()
                    .zip(&want)
                    .all(|(g, w)| g == w || (w.starts_with('{') && !g.is_empty()))
        })
}

#[test]
fn http_md_covers_every_route() {
    let doc = read("docs/http.md");
    let spec: serde_json::Value = serde_json::from_str(&read("docs/openapi.json")).unwrap();
    let missing: Vec<_> = spec["paths"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|r| !route_in(&doc, r))
        .collect();
    assert!(missing.is_empty(), "not in docs/http.md: {missing:?}");
}

fn md_files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(root().join("docs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    for f in [
        "README.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "examples/README.md",
    ] {
        v.push(root().join(f));
    }
    v
}

/// Relative link targets in a markdown file (no URLs, no pure anchors).
fn links(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("](") {
        rest = &rest[i + 2..];
        let Some(end) = rest.find(')') else { break };
        let t = &rest[..end];
        if !t.contains("://") && !t.starts_with('#') && !t.starts_with("mailto:") {
            out.push(t.split('#').next().unwrap().to_owned());
        }
    }
    out
}

#[test]
fn every_relative_link_resolves() {
    let mut broken = vec![];
    for f in md_files() {
        let text = std::fs::read_to_string(&f).unwrap();
        for l in links(&text) {
            if !f.parent().unwrap().join(&l).exists() {
                broken.push(format!("{}: {l}", f.display()));
            }
        }
    }
    assert!(broken.is_empty(), "broken links: {broken:#?}");
}

#[test]
fn docs_index_links_every_page() {
    let index: BTreeSet<String> = links(&read("docs/README.md")).into_iter().collect();
    let missing: Vec<_> = std::fs::read_dir(root().join("docs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != "README.md" && (n.ends_with(".md") || n.ends_with(".json")))
        .filter(|n| !index.contains(n))
        .collect();
    assert!(
        missing.is_empty(),
        "not linked from docs/README.md: {missing:?}"
    );
}
