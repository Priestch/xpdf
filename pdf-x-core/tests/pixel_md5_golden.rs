//! MD5 pixel-hash golden harness (pdfium-style L1 verification).
//!
//! pdfium's embedder tests pin rendered output by hashing the stride-normalized
//! raw pixel bytes (MD5) and asserting against a value in the test source
//! (`testing/embedder_test.cpp` `CompareBitmap`). This is the pdf-x port of that
//! idea, with one deliberate upgrade over `render_golden.rs`: instead of only
//! page 0 of a curated manifest, it hashes **every page of every fixture**, so
//! pixel coverage is total over the fixture corpus and page-count drift is
//! itself a failure.
//!
//! The expectation lives in `tests/fixtures/golden/pixel_md5.txt` (committed),
//! one line per observed outcome:
//!
//! ```text
//! ok <fixture> <page> <width> <height> <md5-hex>
//! open-fail <fixture>
//! render-fail <fixture> <page>
//! ```
//!
//! A fixture that currently cannot open (or a page that cannot render) is
//! recorded as `open-fail`/`render-fail`; if it ever flips to rendering, the
//! expectation mismatch flags it so a hash can be added — it never silently
//! passes. Encrypted fixtures authenticate with the passwords pinned in
//! `CASES` below before rendering.
//!
//! Regenerate after an *intentional* rendering change (same commit as the
//! change — see the stale-basicapi-golden incident):
//!
//! ```sh
//! UPDATE_MD5=1 cargo test --test pixel_md5_golden --features rendering
//! ```
//!
//! Determinism note: same as `render_golden.rs` — tiny-skia plus embedded
//! fonts are deterministic run-to-run on a given host; cross-platform pixel
//! drift (if it ever appears on CI) is a known limitation, not a regression.

#![cfg(feature = "rendering")]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use pdf_x_core::core::PDFDocument;
use pdf_x_core::core::crypto::calculate_md5;
use pdf_x_device_tinyskia::RenderToImage;

/// Fixed render scale for every page (matches `render_golden.rs::SCALE` so the
/// two harnesses stay comparable).
const SCALE: f32 = 1.0;

struct Case {
    fixture: &'static str,
    /// User password for encrypted fixtures; `None` opens (and relies on
    /// auto-auth of the empty password) like `render_golden.rs` does.
    password: Option<&'static [u8]>,
}

/// Every fixture in `tests/fixtures/pdfs/` is listed here explicitly, so a new
/// fixture dropped into the dir fails `manifest_covers_every_fixture` until it
/// is hashed — coverage cannot silently gap.
static CASES: &[Case] = &[
    // V=4/R=4 AES-128, user password "test" (see tests/encryption_tests.rs).
    Case {
        fixture: "aes-128-test.pdf",
        password: Some(b"test"),
    },
    Case {
        fixture: "annotation-border-styles.pdf",
        password: None,
    },
    Case {
        fixture: "annotation-text.pdf",
        password: None,
    },
    Case {
        fixture: "asciihexdecode.pdf",
        password: None,
    },
    Case {
        fixture: "bad-xref.pdf",
        password: None,
    },
    Case {
        fixture: "basicapi.pdf",
        password: None,
    },
    // V=5/R=6 AES-256, empty user password (auto-auth at open), catalog in ObjStm.
    Case {
        fixture: "catalog-in-objstm-aes.pdf",
        password: None,
    },
    Case {
        fixture: "compressed-object-stream.pdf",
        password: None,
    },
    Case {
        fixture: "empty.pdf",
        password: None,
    },
    Case {
        fixture: "flatedecode.pdf",
        password: None,
    },
    Case {
        fixture: "issue3115.pdf",
        password: None,
    },
    Case {
        fixture: "linearized.pdf",
        password: None,
    },
    // V=2/R=3 RC4-128, empty user password (auto-auth at open).
    Case {
        fixture: "rc4-128-empty.pdf",
        password: None,
    },
    // V=2/R=3 RC4-128, user password "test".
    Case {
        fixture: "rc4-128-test.pdf",
        password: Some(b"test"),
    },
    Case {
        fixture: "rotation.pdf",
        password: None,
    },
    Case {
        fixture: "simpletype3font.pdf",
        password: None,
    },
    Case {
        fixture: "tracemonkey.pdf",
        password: None,
    },
    Case {
        fixture: "TrueType_without_cmap.pdf",
        password: None,
    },
    Case {
        fixture: "xref-stream.pdf",
        password: None,
    },
];

/// Workspace `tests/fixtures` directory (one level above `pdf-x-core`).
fn fixtures_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .expect("pdf-x-core has a parent workspace dir")
        .join("tests")
        .join("fixtures")
}

fn md5_file() -> PathBuf {
    fixtures_dir().join("golden").join("pixel_md5.txt")
}

/// One recorded outcome line for a fixture.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Entry {
    /// Page rendered: (page, width, height, md5 hex).
    Ok(usize, u32, u32, String),
    /// Whole-document open (or password auth) failed.
    OpenFail,
    /// Page failed to render.
    RenderFail(usize),
}

impl Entry {
    /// Parse an entry from the tokens following the fixture name.
    fn parse_tail(tag: &str, tail: &mut dyn Iterator<Item = &str>) -> Option<Entry> {
        match tag {
            "ok" => {
                let page = tail.next()?.parse().ok()?;
                let w = tail.next()?.parse().ok()?;
                let h = tail.next()?.parse().ok()?;
                let md5 = tail.next()?.to_owned();
                Some(Entry::Ok(page, w, h, md5))
            }
            "render-fail" => Some(Entry::RenderFail(tail.next()?.parse().ok()?)),
            // `open-fail` carries no payload.
            _ => None,
        }
    }

    fn render(&self, fixture: &str) -> String {
        match self {
            Entry::Ok(page, w, h, md5) => {
                format!("ok {fixture} {page} {w} {h} {md5}")
            }
            Entry::OpenFail => format!("open-fail {fixture}"),
            Entry::RenderFail(page) => format!("render-fail {fixture} {page}"),
        }
    }
}

/// Load the committed expectation: fixture → recorded entries in file order.
fn load_expected() -> BTreeMap<String, Vec<Entry>> {
    let mut map: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    let text = match fs::read_to_string(md5_file()) {
        Ok(t) => t,
        Err(_) => return map, // Missing file = empty expectation (first run generates it).
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Uniform shape: <tag> <fixture> [payload…]
        let mut parts = line.split_whitespace();
        let tag = parts.next().unwrap_or_default();
        let fixture = parts.next().unwrap_or_default().to_owned();
        let entry = match tag {
            "open-fail" => Entry::OpenFail,
            "ok" | "render-fail" => Entry::parse_tail(tag, &mut parts)
                .unwrap_or_else(|| panic!("malformed pixel_md5.txt line: {line:?}")),
            _ => panic!("unrecognized pixel_md5.txt line: {line:?}"),
        };
        map.entry(fixture).or_default().push(entry);
    }
    map
}

/// Compute one page's outcome: MD5 over stride-normalized RGBA rows (pdfium
/// `CompareBitmap` hashes usable row bytes, not the raw padded stride).
fn page_entry(doc: &mut PDFDocument, page: usize) -> Entry {
    match doc.render_page_to_image(page, Some(SCALE)) {
        Ok((w, h, rgba)) => {
            let bytes_per_row = w as usize * 4;
            let stride = rgba.len() / h.max(1) as usize;
            let mut md5_input = Vec::with_capacity(bytes_per_row * h as usize);
            if h > 0 && stride >= bytes_per_row {
                for row in 0..h as usize {
                    md5_input.extend_from_slice(&rgba[row * stride..row * stride + bytes_per_row]);
                }
            }
            Entry::Ok(page, w, h, hex(&calculate_md5(&md5_input)))
        }
        Err(_) => Entry::RenderFail(page),
    }
}

/// Observe a case's outcomes under the current binary: one entry per page, or
/// a single `OpenFail`.
fn observe(case: &Case) -> Vec<Entry> {
    let path = fixtures_dir().join("pdfs").join(case.fixture);
    let Ok(bytes) = fs::read(&path) else {
        return vec![Entry::OpenFail];
    };
    let mut doc = match PDFDocument::open(bytes) {
        Ok(d) => d,
        Err(_) => return vec![Entry::OpenFail],
    };
    if let Some(password) = case.password {
        let authed = doc.authenticate_with_password(password).unwrap_or(false);
        if !authed {
            return vec![Entry::OpenFail];
        }
    }
    let Ok(count) = doc.page_count() else {
        return vec![Entry::OpenFail];
    };
    (0..count as usize)
        .map(|page| page_entry(&mut doc, page))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The manifest lists every fixture in `tests/fixtures/pdfs/`; a dropped-in PDF
/// fails here until it gets hashed.
#[test]
fn manifest_covers_every_fixture() {
    let dir = fixtures_dir().join("pdfs");
    let mut on_disk: Vec<String> = fs::read_dir(&dir)
        .expect("tests/fixtures/pdfs exists")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".pdf"))
        .collect();
    on_disk.sort();

    let mut listed: Vec<String> = CASES.iter().map(|c| c.fixture.to_owned()).collect();
    listed.sort();

    assert_eq!(
        on_disk, listed,
        "fixtures on disk and pixel_md5 manifest disagree — add/remove CASES entries so every fixture is hashed"
    );
}

#[test]
fn pixel_md5_golden() {
    let update = env::var_os("UPDATE_MD5").is_some();

    let expected = load_expected();
    let mut diffs: Vec<String> = Vec::new();
    // fixture → observed entries, in observation (page-ascending) order. Kept
    // per-fixture so the written file is grouped and page-ordered — a flat
    // lexicographic sort would put page 10 before page 2 and desync the
    // ordered comparison in verification mode.
    let mut observed_by_fixture: BTreeMap<&str, Vec<Entry>> = BTreeMap::new();
    let mut ok_pages = 0usize;

    for case in CASES {
        let observed = observe(case);
        ok_pages += observed
            .iter()
            .filter(|e| matches!(e, Entry::Ok(..)))
            .count();

        if update {
            observed_by_fixture.insert(case.fixture, observed);
            continue;
        }

        let recorded = expected
            .get(case.fixture)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        if recorded != observed {
            // Diff at entry granularity: first divergence tells the story.
            for (i, (rec, obs)) in recorded.iter().zip(&observed).enumerate() {
                if rec != obs {
                    match (rec, obs) {
                        (Entry::Ok(p, ..), _) => diffs.push(format!(
                            "{}: page {p} pixels differ from recorded MD5 (dims/hash: {} vs {})",
                            case.fixture,
                            rec.render(case.fixture),
                            obs.render(case.fixture)
                        )),
                        _ => diffs.push(format!(
                            "{}: outcome flip at entry {i}: recorded [{}], now [{}]",
                            case.fixture,
                            rec.render(case.fixture),
                            obs.render(case.fixture)
                        )),
                    }
                }
            }
            if observed.len() != recorded.len() {
                diffs.push(format!(
                    "{}: {} outcome line(s) recorded, {} observed — pages added/removed or renderability flipped",
                    case.fixture,
                    recorded.len(),
                    observed.len()
                ));
            }
        }
    }

    if update {
        let header = format!(
            "# MD5 pixel-hash goldens (pdfium-style L1). Regenerate with:\n\
             #   UPDATE_MD5=1 cargo test --test pixel_md5_golden --features rendering\n\
             # Only in the same commit as an intentional rendering change.\n\
             # Scale {SCALE}, tiny-skia backend, stride-normalized RGBA rows.\n"
        );
        let lines: Vec<String> = observed_by_fixture
            .iter()
            .flat_map(|(fixture, entries)| entries.iter().map(|e| e.render(fixture)))
            .collect();
        let mut text = header;
        text.push_str(&lines.join("\n"));
        text.push('\n');
        fs::write(md5_file(), text)
            .unwrap_or_else(|e| panic!("write {}: {e}", md5_file().display()));
        eprintln!(
            "UPDATE_MD5: wrote {} outcome line(s) ({} rendered page(s)) to {}",
            lines.len(),
            ok_pages,
            md5_file().display()
        );
        return;
    }

    if !diffs.is_empty() {
        panic!(
            "rendered pixels differ from MD5 goldens ({} difference(s)):\n{}\n\n\
             If this change is intentional, regenerate with: UPDATE_MD5=1 cargo test --test pixel_md5_golden --features rendering\n\
             (and commit the updated pixel_md5.txt together with the change)",
            diffs.len(),
            diffs.join("\n")
        );
    }
}
