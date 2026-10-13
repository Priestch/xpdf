//! Shared corpus manifest selection for the pdf-x-corpus tools.
//!
//! Both `triage` and `diff_hayro` walk the manifests the same way sync.py
//! does: first N non-ignored entries per category, honoring `ignore`
//! flags and `ignore_pdfx.txt`.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use serde_json::Value;

pub fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn hayro_tests_dir() -> PathBuf {
    crate_root()
        .parent()
        .unwrap()
        .join("hayro")
        .join("hayro-tests")
}

pub struct Entry {
    pub id: String,
    pub file: PathBuf,
    pub password: Option<String>,
    pub range: Option<(Option<usize>, Option<usize>)>,
}

/// Parse the `first_page`/`last_page` manifest fields into a half-open pair.
pub fn parse_range(entry: &Value) -> Option<(Option<usize>, Option<usize>)> {
    let first = entry
        .get("first_page")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let last = entry
        .get("last_page")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    if first.is_none() && last.is_none() {
        None
    } else {
        Some((first, last))
    }
}

pub fn load_ignored() -> HashSet<String> {
    fs::read_to_string(crate_root().join("ignore_pdfx.txt"))
        .map(|text| {
            text.lines()
                .map(|l| l.split('#').next().unwrap_or("").trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Select the first `limit` non-ignored entries of one manifest category
/// (0 = all), resolving each entry's local file path the same way sync.py
/// does (downloads for linked kinds, hayro-tests copies for local ones).
pub fn collect(kind: &str, limit: usize, ignored: &HashSet<String>) -> Vec<Entry> {
    let manifest = crate_root().join(format!("manifest_{kind}.json"));
    let raw: Vec<Value> = serde_json::from_str(&fs::read_to_string(&manifest).unwrap())
        .unwrap_or_else(|e| panic!("parse {}: {e}", manifest.display()));

    let mut entries = Vec::new();
    for item in raw {
        let id = match item.as_str() {
            Some(s) => s.to_string(),
            None => item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        };
        if id.is_empty() || ignored.contains(&format!("{kind}/{id}")) {
            continue;
        }
        // hayro marks known-problematic entries with `ignore`.
        if item
            .get("ignore")
            .is_some_and(|v| v.as_bool().unwrap_or(false))
        {
            continue;
        }

        let path = if item
            .get("link")
            .and_then(|v| v.as_bool())
            .unwrap_or(kind != "custom")
        {
            crate_root()
                .join("downloads")
                .join(kind)
                .join(format!("{id}.pdf"))
        } else {
            let file = item
                .get("file")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            hayro_tests_dir().join(file)
        };
        let password = item
            .get("password")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let range = parse_range(&item);

        entries.push(Entry {
            id,
            file: path,
            password,
            range,
        });
        if limit > 0 && entries.len() >= limit {
            break;
        }
    }
    entries
}
