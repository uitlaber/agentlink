//! Every text of the pages has a translation, and nothing is left over.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use agentlink::lang;
use serde_json::{Map, Value};

/// Everything between `open` and the next quote of the same kind.
fn between<'a>(src: &'a str, open: &str, quote: char) -> impl Iterator<Item = &'a str> {
    let starts: Vec<usize> = src
        .match_indices(open)
        .map(|(i, _)| i + open.len())
        .collect();
    starts
        .into_iter()
        .filter_map(move |i| src[i..].split(quote).next())
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    files
}

/// The source without its own tests; calls the formatter has split are put back on one line.
fn source(file: &Path) -> String {
    let src = std::fs::read_to_string(file).unwrap();
    let code = src.split("#[cfg(test)]").next().unwrap();
    let mut lines = code.lines().map(str::trim);
    let mut out = lines.next().unwrap_or_default().to_string();
    for line in lines {
        if !out.ends_with('(') {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// English texts used by the code, with those that are chosen by number.
fn used() -> BTreeSet<String> {
    let mut texts = BTreeSet::new();
    let mut add = |found: &str| {
        texts.insert(found.to_string());
    };
    for file in std::fs::read_dir("templates").unwrap() {
        let src = std::fs::read_to_string(file.unwrap().path()).unwrap();
        for (end, _) in src.match_indices("\"|t") {
            add(src[..end].rsplit('"').next().unwrap());
        }
    }
    for file in rust_files("src".as_ref()) {
        let src = source(&file);
        for open in [" t(\"", "\nt(\"", "(t(\"", "tf(\"", "tr(\""] {
            between(&src, open, '"').for_each(&mut add);
        }
        for call in between(&src, "count(", ')') {
            if let Some(many) = call.split('"').nth(3) {
                add(many);
            }
        }
    }
    for file in ["static/app.js", "static/show.js"] {
        between(&std::fs::read_to_string(file).unwrap(), "T('", '\'').for_each(&mut add);
    }
    // Chosen from a list in templates/look.html.
    ["Dark", "Light", "Same as the device"]
        .into_iter()
        .for_each(&mut add);
    texts
}

fn holes(text: &str) -> BTreeSet<&str> {
    text.split('{')
        .skip(1)
        .filter_map(|p| p.split('}').next())
        .collect()
}

#[test]
fn dictionaries_match_the_code() {
    let used = used();
    assert!(used.len() > 300, "only {} texts found", used.len());
    for l in lang::all().iter().filter(|l| l.code != "en") {
        let src = std::fs::read_to_string(format!("locales/{}.json", l.code)).unwrap();
        let words: Map<String, Value> = serde_json::from_str(&src).unwrap();
        let known: BTreeSet<String> = words.keys().cloned().collect();
        let missing: Vec<_> = used.difference(&known).collect();
        let extra: Vec<_> = known.difference(&used).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{}: missing {missing:#?}, not used {extra:#?}",
            l.code
        );
        for (text, word) in &words {
            let forms: Vec<&str> = match word {
                Value::Array(forms) => forms.iter().map(|f| f.as_str().unwrap()).collect(),
                word => vec![word.as_str().unwrap()],
            };
            for form in forms {
                assert_eq!(holes(text), holes(form), "{}: {text}", l.code);
            }
        }
    }
}
