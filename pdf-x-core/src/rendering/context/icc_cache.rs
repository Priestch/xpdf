//! Document-supplied ICC profiles, parsed into moxcms transforms once per
//! profile instead of once per color operator. Building a transform
//! constructs 65536-entry gamma tables through extended-precision `pow`;
//! paying that on every `sc`/`SC` turned pdfbox/6008 — 10MB of color
//! operators over a gray ICCBased space — into tens of minutes of pure
//! table construction (cf. `cmyk_icc.rs`, which caches its static profile
//! the same way).

use super::*;
use moxcms::{ColorProfile, Layout, TransformF32BitExecutor, TransformOptions};
use std::sync::{Mutex, OnceLock};

type CachedTransform = Arc<Box<TransformF32BitExecutor>>;

fn cache() -> &'static Mutex<HashMap<u64, (Arc<Vec<u8>>, CachedTransform)>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, (Arc<Vec<u8>>, CachedTransform)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// FNV-1a over the profile bytes mixed with the component count. The
/// stored bytes are re-compared on hit, so a hash collision can only cost
/// a rebuild, never a wrong color.
fn key_for(profile_data: &[u8], n: usize) -> u64 {
    profile_data
        .iter()
        .fold(0xcbf29ce484222325 ^ (n as u64), |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
}

pub(super) fn transform_for(profile_data: &[u8], n: usize) -> Option<CachedTransform> {
    let key = key_for(profile_data, n);
    let mut cache = cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_data, transform)) = cache.get(&key) {
        if cached_data.as_slice() == profile_data {
            return Some(transform.clone());
        }
    }

    let src = ColorProfile::new_from_slice(profile_data).ok()?;
    let src_layout = match n {
        1 => Layout::Gray,
        3 => Layout::Rgb,
        4 => Layout::Rgba,
        _ => return None,
    };
    let dst = ColorProfile::new_srgb();
    let transform: CachedTransform = Arc::new(
        src.create_transform_f32(src_layout, &dst, Layout::Rgb, TransformOptions::default())
            .ok()?,
    );

    // A document carries at most a handful of distinct profiles; drop
    // everything rather than grow without bound in a long-lived viewer.
    if cache.len() >= 32 {
        cache.clear();
    }
    cache.insert(key, (Arc::new(profile_data.to_vec()), transform.clone()));
    Some(transform)
}
