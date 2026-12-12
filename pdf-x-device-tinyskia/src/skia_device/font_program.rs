//! Shared, immutable font programs (the parsed face tables plus glyph-path
//! caches), deduplicated by font bytes — plus, for Type1, the custom encoding.
//!
//! The render worker pool gives every worker its own `FontCache` (per-object
//! PDF state such as `/Widths` lives there and must not be shared), but the
//! expensive part — parsing the font program (ttf_parser + rustybuzz faces,
//! hayro Type1/CFF tables) and outlining glyphs — is a pure function of the
//! program bytes. A process-wide cache keyed on those bytes lets N workers
//! each "load" the same font for the price of one parse, mirroring how the
//! serial path reuses the persistent per-document cache. Same shape as the
//! core's `icc_cache.rs`: FNV-1a key and a full re-compare on hit, so a hash
//! collision can only cost a rebuild, never a wrong glyph.
//!
//! A custom `/Encoding` dictionary is part of a *Type1* program's identity:
//! `Type1Font::set_custom_encoding` bakes the byte→glyph-name mapping into
//! the program, so two font objects with identical bytes but different
//! `/Differences` must outline the same byte differently. TrueType glyph
//! selection never consults it, so TrueType objects that differ only in
//! `/Encoding` share one program.

use super::*;
use std::sync::{OnceLock, RwLock};

/// A parsed font program plus its glyph-outline caches.
///
/// Immutable after construction (the lifetime-extended faces borrow `_data`,
/// which the struct keeps alive), so it can be shared as `Arc<FontProgram>`
/// across render threads. The outline caches are `RwLock`-guarded maps of
/// `tiny_skia::Path` (L2 shared layer under each worker's lock-free L1 map on
/// `StoredFont`). Concurrent reads never block each other, and no lock is ever
/// held while outlining (see [`cached_path`]).
pub(super) struct FontProgram {
    /// The font data (kept alive to satisfy the faces' `'static` requirement).
    _data: Arc<Vec<u8>>,
    font_type: FontType,
    /// Type1 charstring → bezier Path cache, keyed by byte code. Outlining is
    /// expensive and PDFs re-draw the same bytes constantly.
    type1_glyph_cache: RwLock<HashMap<u8, Option<tiny_skia::Path>>>,
    /// CID-keyed CFF glyph cache, keyed by CID (the CFF charset maps CIDs,
    /// so this is program-pure).
    cff_cid_glyph_cache: RwLock<HashMap<u16, Option<tiny_skia::Path>>>,
    /// Glyph cache keyed by explicit glyph id — program-pure for both
    /// TrueType (skrifa/ttf_parser outline by gid) and Type1.
    gid_glyph_cache: RwLock<HashMap<u16, Option<tiny_skia::Path>>>,
}

/// Enum to hold different font types
pub(super) enum FontType {
    /// TrueType/OpenType font (using ttf_parser and rustybuzz)
    TrueType {
        face: ttf_parser::Face<'static>,
        buzz_face: rustybuzz::Face<'static>,
    },
    /// Type1 font (using hayro-font)
    Type1 { font: Type1Font },
}

/// Single-flight cache entry for one `(bytes, encoding)` program.
///
/// The global map holds `Arc<ProgramSlot>` under a `RwLock`, so cache hits and
/// concurrent builds of *different* fonts never block on each other, while
/// concurrent requests for the *same* font deduplicate onto one
/// `OnceLock::get_or_init` parse.
struct ProgramSlot {
    data: Arc<Vec<u8>>,
    encoding: Option<HashMap<u8, String>>,
    program: OnceLock<Result<Arc<FontProgram>, String>>,
}

impl ProgramSlot {
    fn is_in_use(slot: &Arc<Self>) -> bool {
        // Strong count > 1 means a caller is actively building or waiting on
        // this slot; program strong count > 1 means a live FontCache still
        // holds the parsed program.
        Arc::strong_count(slot) > 1
            || slot
                .program
                .get()
                .and_then(|res| res.as_ref().ok())
                .is_some_and(|program| Arc::strong_count(program) > 1)
    }
}

fn program_cache() -> &'static RwLock<HashMap<u64, Arc<ProgramSlot>>> {
    static CACHE: OnceLock<RwLock<HashMap<u64, Arc<ProgramSlot>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// FNV-1a with a seed, so bytes and encoding hash into independent key parts.
fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

/// Program identity: its bytes, plus the custom encoding for Type1 programs
/// (the only format that reads it).
fn key_for(data: &[u8], encoding: Option<&HashMap<u8, String>>) -> u64 {
    let mut key = fnv1a(0xcbf29ce484222325, data);
    if let Some(map) = encoding {
        // Sorted for order-independence.
        let mut entries: Vec<(&u8, &String)> = map.iter().collect();
        entries.sort_by_key(|(code, _)| **code);
        for (code, name) in entries {
            key = fnv1a(key, &[*code]);
            key = fnv1a(key, name.as_bytes());
        }
    }
    key
}

impl FontProgram {
    /// Parse a font program, applying a custom `/Encoding` dictionary to
    /// Type1 fonts. Mirrors the former `StoredFont::new` parse path exactly.
    fn build(
        data: Arc<Vec<u8>>,
        custom_encoding: Option<&HashMap<u8, String>>,
    ) -> Result<Self, String> {
        // Detect font format
        if Type1Font::is_type1(&data) {
            // Try Type1 font - clone bytes since Type1Font takes ownership
            let font_data = data.as_ref().clone();
            let mut font = Type1Font::new(font_data)?;
            if let Some(encoding) = custom_encoding {
                font.set_custom_encoding(encoding.clone());
            }
            Ok(FontProgram {
                _data: data,
                font_type: FontType::Type1 { font },
                type1_glyph_cache: RwLock::new(HashMap::new()),
                cff_cid_glyph_cache: RwLock::new(HashMap::new()),
                gid_glyph_cache: RwLock::new(HashMap::new()),
            })
        } else {
            // Try TrueType font — reuse the caller's Arc directly (no byte copy).
            let arc_data = data;

            // Get a slice of the actual data (NOT the Vec struct!)
            let slice: &[u8] = &arc_data;
            let ptr = slice.as_ptr();
            let len = slice.len();

            // Extend lifetime to 'static - safe because we keep arc_data alive
            let static_slice: &'static [u8] = unsafe { std::slice::from_raw_parts(ptr, len) };

            // Try rustybuzz first (more lenient), fall back to ttf_parser
            let buzz_face = rustybuzz::Face::from_slice(static_slice, 0)
                .ok_or("Failed to create rustybuzz face")?;

            let face = ttf_parser::Face::parse(static_slice, 0)
                .map_err(|e| format!("Failed to parse font with ttf_parser: {:?}", e))?;

            Ok(FontProgram {
                _data: arc_data,
                font_type: FontType::TrueType { face, buzz_face },
                type1_glyph_cache: RwLock::new(HashMap::new()),
                cff_cid_glyph_cache: RwLock::new(HashMap::new()),
                gid_glyph_cache: RwLock::new(HashMap::new()),
            })
        }
    }

    pub(super) fn font_type(&self) -> &FontType {
        &self.font_type
    }

    pub(super) fn data(&self) -> &[u8] {
        &self._data
    }

    /// Get a cached Type1 glyph outline for a byte code (glyph selection via
    /// the font's own — possibly custom — encoding). Returns a cloned Path
    /// (cheap — `tiny_skia::Path` is internally Arc'd).
    pub(super) fn cached_type1_glyph_path(&self, byte: u8) -> Option<tiny_skia::Path> {
        cached_path(&self.type1_glyph_cache, byte, || {
            let FontType::Type1 { font } = &self.font_type else {
                return None;
            };
            let mut builder = PathBuilder::new();
            if font
                .outline_glyph_char(char::from(byte), &mut builder)
                .is_some()
            {
                builder.finish()
            } else {
                None
            }
        })
    }

    /// Get a cached CID-keyed CFF glyph outline. The CID→charstring mapping
    /// runs through the CFF charset, so the result is program-pure.
    pub(super) fn cached_cff_cid_glyph_path(&self, cid: u16) -> Option<tiny_skia::Path> {
        cached_path(&self.cff_cid_glyph_cache, cid, || {
            // CID-keyed CFF: map via charset only (`glyph_index_by_cid`).
            // Do NOT fall back to treating the CID as a raw GID — empty
            // glyphs (space, CID 21 on Antenna-Bold) would then paint the
            // unrelated glyph at that index (e.g. GID 21 = "S"), scrambling
            // headlines such as tile_clamp_bug.pdf "24. JULI 2025".
            // Non-CID CFF/Type1C under Identity-H uses CID==GID (PDF default).
            // Source: hayro Type0Font::map_code + PDF 32000-1 §9.7.4.2.
            let FontType::Type1 { font } = &self.font_type else {
                return None;
            };
            let mut builder = PathBuilder::new();
            let ok = if font.is_cid_cff() {
                font.outline_glyph_cid(cid, &mut builder).is_some()
            } else {
                font.outline_glyph_cid(cid, &mut builder).is_some()
                    || font.outline_glyph_id(cid, &mut builder).is_some()
            };
            if ok { builder.finish() } else { None }
        })
    }

    /// Get a cached glyph outline by explicit glyph id — the shared bottom
    /// layer under every per-object CID mapping.
    pub(super) fn cached_gid_glyph_path(&self, glyph_id: u16) -> Option<tiny_skia::Path> {
        cached_path(&self.gid_glyph_cache, glyph_id, || match &self.font_type {
            FontType::TrueType { face, .. } => {
                let n_glyphs = face.number_of_glyphs();
                if glyph_id == 0 || glyph_id >= n_glyphs {
                    None
                } else {
                    let font_bytes = self._data.as_ref();
                    let face_upem = face.units_per_em() as f32;
                    outline_truetype_glyph_skrifa(font_bytes, glyph_id).or_else(|| {
                        outline_truetype_glyph_ttf_parser_1000(face, glyph_id, face_upem)
                    })
                }
            }
            FontType::Type1 { font } => {
                let mut builder = PathBuilder::new();
                if font.outline_glyph_id(glyph_id, &mut builder).is_some() {
                    builder.finish()
                } else {
                    None
                }
            }
        })
    }
}

/// Cached outline for `key`, running `outline` with no lock held.
///
/// Hits take only a shared `RwLock::read` so concurrent workers filling their
/// own L1 `StoredFont` mirrors never block each other. Two workers touching an
/// unseen glyph at once may both outline it; whichever reaches the write lock
/// first wins and both return that entry, so thread timing never shows up in
/// the output (outlining is deterministic). It also means a panic inside
/// outlining poisons nothing.
fn cached_path<K: Copy + Eq + std::hash::Hash>(
    cache: &RwLock<HashMap<K, Option<tiny_skia::Path>>>,
    key: K,
    outline: impl FnOnce() -> Option<tiny_skia::Path>,
) -> Option<tiny_skia::Path> {
    // Present — even as a cached `None` — means that is the answer.
    let cached = cache
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned();
    if let Some(cached) = cached {
        return cached;
    }
    let path = outline();
    let mut cache = cache
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match cache.entry(key) {
        std::collections::hash_map::Entry::Occupied(first) => first.get().clone(),
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(path.clone());
            path
        }
    }
}

/// Fetch (or build once) the shared program for `(data, custom_encoding)`.
///
/// The global cache `RwLock` is only held for the HashMap lookup / slot
/// insertion — never while parsing a font program:
/// - hits take a shared read lock (non-blocking across workers);
/// - misses for *different* fonts parse in parallel;
/// - misses for the *same* font deduplicate onto one `OnceLock::get_or_init`
///   single-flight build.
///
/// The hit path re-compares bytes and encoding, so a hash collision can only
/// cost a rebuild, never a wrong glyph.
pub(super) fn shared_font_program(
    data: Vec<u8>,
    custom_encoding: Option<&HashMap<u8, String>>,
) -> Result<Arc<FontProgram>, String> {
    // The encoding only distinguishes Type1 programs; normalizing it here
    // keeps the stored entry and the key consistent.
    let encoding = custom_encoding.filter(|_| Type1Font::is_type1(&data));
    let key = key_for(&data, encoding);

    // Fast path: shared read lock.
    let existing = {
        let cache = program_cache()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .get(&key)
            .filter(|slot| {
                slot.data.as_slice() == data.as_slice() && slot.encoding.as_ref() == encoding
            })
            .cloned()
    };

    let slot = match existing {
        Some(slot) => slot,
        None => {
            let mut cache = program_cache()
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(slot) = cache.get(&key).filter(|slot| {
                slot.data.as_slice() == data.as_slice() && slot.encoding.as_ref() == encoding
            }) {
                Arc::clone(slot)
            } else {
                // Past the cap, forget programs that no live FontCache or
                // in-flight builder references any more.
                if cache.len() >= 48 {
                    cache.retain(|_, slot| ProgramSlot::is_in_use(slot));
                }
                let slot = Arc::new(ProgramSlot {
                    data: Arc::new(data),
                    encoding: encoding.cloned(),
                    program: OnceLock::new(),
                });
                cache.insert(key, Arc::clone(&slot));
                slot
            }
        }
    };

    // Single-flight parse outside the global cache lock.
    let result = slot
        .program
        .get_or_init(|| {
            FontProgram::build(Arc::clone(&slot.data), slot.encoding.as_ref()).map(Arc::new)
        })
        .clone();

    if result.is_err() {
        // Do not leave a failed parse occupying the 48-entry cache cap.
        let mut cache = program_cache()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &slot)) {
            cache.remove(&key);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn liberation_sans() -> Option<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("node_modules/pdfjs-dist/standard_fonts/LiberationSans-Regular.ttf");
        std::fs::read(path).ok()
    }

    #[test]
    fn shared_program_dedupes_by_bytes() {
        let Some(data) = liberation_sans() else {
            eprintln!("skipping: LiberationSans fixture not present");
            return;
        };
        let a = shared_font_program(data.clone(), None).expect("parse LiberationSans");
        let b = shared_font_program(data, None).expect("parse LiberationSans again");
        assert!(
            Arc::ptr_eq(&a, &b),
            "identical (bytes, encoding) must share one program"
        );
    }

    #[test]
    fn type1_program_keys_encoding_separately() {
        let data = include_bytes!("../../../pdf-x-core/assets/fonts/FoxitSerifBold.pfb").to_vec();
        assert!(
            Type1Font::is_type1(&data),
            "Foxit Base-14 programs are Type1 PFB"
        );
        // `set_custom_encoding` rewrites a Type1 program's byte→glyph-name
        // table, so a differing map must never alias another program.
        let mut encoding = HashMap::new();
        encoding.insert(65u8, "quotesingle".to_string());
        let plain = shared_font_program(data.clone(), None).expect("parse plain");
        let remapped = shared_font_program(data.clone(), Some(&encoding)).expect("parse remapped");
        let remapped_again =
            shared_font_program(data, Some(&encoding)).expect("parse remapped again");
        assert!(
            !Arc::ptr_eq(&plain, &remapped),
            "differing custom encodings must build separate Type1 programs"
        );
        assert!(
            Arc::ptr_eq(&remapped, &remapped_again),
            "equal custom encodings must share one Type1 program"
        );
    }

    #[test]
    fn truetype_program_ignores_encoding() {
        let Some(data) = liberation_sans() else {
            eprintln!("skipping: LiberationSans fixture not present");
            return;
        };
        // TrueType glyph selection never reads the custom encoding, so objects
        // differing only in /Encoding must still share one program.
        let mut encoding = HashMap::new();
        encoding.insert(65u8, "quotesingle".to_string());
        let plain = shared_font_program(data.clone(), None).expect("parse plain");
        let with_encoding = shared_font_program(data, Some(&encoding)).expect("parse again");
        assert!(
            Arc::ptr_eq(&plain, &with_encoding),
            "TrueType programs must not be split by custom encoding"
        );
    }

    #[test]
    fn concurrent_first_touch_matches_serial_outlines() {
        let Some(data) = liberation_sans() else {
            eprintln!("skipping: LiberationSans fixture not present");
            return;
        };
        let outline = |program: &FontProgram, gid: u16| {
            let path = program.cached_gid_glyph_path(gid).expect("inked glyph");
            (path.points().to_vec(), path.verbs().to_vec())
        };
        let reference = Arc::new(FontProgram::build(Arc::new(data.clone()), None).expect("parse"));
        let gids: Vec<u16> = (1..200)
            .filter(|&gid| reference.cached_gid_glyph_path(gid).is_some())
            .collect();
        let expected: Vec<_> = gids.iter().map(|&gid| outline(&reference, gid)).collect();

        // A fresh program makes every lookup a miss, so the workers race on
        // first touch.
        let raced = Arc::new(FontProgram::build(Arc::new(data), None).expect("parse"));
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (raced, gids) = (&raced, &gids);
                s.spawn(move || {
                    for &gid in gids {
                        assert!(raced.cached_gid_glyph_path(gid).is_some());
                    }
                });
            }
        });
        for (i, &gid) in gids.iter().enumerate() {
            assert_eq!(
                outline(&raced, gid),
                expected[i],
                "glyph {gid} outline must not depend on which thread won the race"
            );
        }
    }

    #[test]
    fn shared_program_sends_across_threads() {
        let Some(data) = liberation_sans() else {
            eprintln!("skipping: LiberationSans fixture not present");
            return;
        };
        let program =
            Arc::new(FontProgram::build(Arc::new(data), None).expect("parse LiberationSans"));
        // Find a glyph with a real outline (gid 1 in LiberationSans is empty,
        // and PathBuilder::finish yields None for contour-less glyphs).
        let inked = (1..32u16)
            .find(|&gid| program.cached_gid_glyph_path(gid).is_some())
            .expect("some glyph in 1..32 has an outline");
        let expect_here = program.cached_gid_glyph_path(inked);
        let moved = std::thread::spawn(move || {
            // Touch the same glyph from another thread: exercises the
            // RwLock-guarded outline cache cross-thread.
            program.cached_gid_glyph_path(inked)
        })
        .join()
        .expect("font program must be usable from another thread");
        match (&expect_here, &moved) {
            (Some(a), Some(b)) => assert!(
                (a.points(), a.verbs()) == (b.points(), b.verbs()),
                "cross-thread glyph paths must match"
            ),
            _ => panic!("inked glyph stopped outlining after thread hop"),
        }
    }

    #[test]
    fn concurrent_shared_font_program_single_flight() {
        let data = include_bytes!("../../../pdf-x-core/assets/fonts/FoxitSerifBold.pfb").to_vec();
        // Distinct custom encoding so this test starts cold in the global cache.
        let mut encoding = HashMap::new();
        encoding.insert(66u8, "singleflight_unique_probe".to_string());
        let barrier = std::sync::Barrier::new(8);
        let programs: Vec<Arc<FontProgram>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (data, encoding, barrier) = (&data, &encoding, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        shared_font_program(data.clone(), Some(encoding))
                            .expect("parse shared Type1 font")
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for other in &programs[1..] {
            assert!(
                Arc::ptr_eq(&programs[0], other),
                "concurrent callers for the same font must share one single-flight program"
            );
        }
    }

    #[test]
    fn failed_font_build_evicts_slot_and_does_not_poison_cache() {
        let err = shared_font_program(b"not a valid font program".to_vec(), None);
        assert!(err.is_err(), "corrupt font bytes must return Err");
        // Cache remains healthy for valid fonts afterwards.
        let data = include_bytes!("../../../pdf-x-core/assets/fonts/FoxitSerifBold.pfb").to_vec();
        assert!(
            shared_font_program(data, None).is_ok(),
            "valid font must load cleanly after a failed parse"
        );
    }
}
