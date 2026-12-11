//! Regression tests for progressive-open recovery over chunked sources.
//!
//! `recover_by_scan` used to require the whole file in one
//! `get_byte_range(0, length)` call — always satisfiable for the buffered
//! (memory) path, but a chunked source answers `DataMissing` for any range
//! wider than its LRU chunk cache, so progressive opens of bad-startxref
//! files failed where in-memory opens recovered (pdfbox/2296-class: 29 corpus
//! files). The scan now reads through `read_all_windowed`.

use pdf_x_core::core::PDFDocument;
use pdf_x_source_file::open_file;

/// A structurally complete PDF whose `startxref` points mid-object (the
/// recovery-scan trigger), padded so the file spans multiple chunks.
fn bad_startxref_pdf(padding: usize) -> Vec<u8> {
    let mut v = b"%PDF-1.7\n".to_vec();
    let offsets: Vec<usize> = {
        let mut offs = Vec::new();
        for obj in [
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".as_slice(),
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".as_slice(),
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 99 99] /Contents 4 0 R >>\nendobj\n"
                .as_slice(),
            b"4 0 obj\n<< /Length 8 >>\nstream\n0 0 m S\nendstream\nendobj\n".as_slice(),
        ] {
            offs.push(v.len());
            v.extend_from_slice(obj);
        }
        offs
    };
    // A long %-comment between the objects and the xref table: pushes the
    // table past the first chunks so the scan cannot be served from whatever
    // the tail scan already loaded.
    v.extend_from_slice(format!("% padding {} bytes\n", padding).as_bytes());
    v.extend(std::iter::repeat_n(b'%', padding));
    v.extend_from_slice(b"\n");
    let xref_pos = v.len();
    v.extend_from_slice(b"xref\n0 5\n");
    v.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        v.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    v.extend_from_slice(
        format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            // Off by 7: lands inside object 1's dictionary, not the xref.
            xref_pos + 7
        )
        .as_bytes(),
    );
    v
}

#[test]
fn bad_startxref_recovers_over_chunked_source() {
    let data = bad_startxref_pdf(4096);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut file, &data).unwrap();

    // Control: the buffered path recovers by scanning.
    let mut mem = PDFDocument::open(data.clone()).expect("memory open recovers");
    assert_eq!(mem.page_count().unwrap(), 1);

    // Progressive defaults: the scan must read the file in windows the chunk
    // cache can hold instead of demanding it in one get_byte_range.
    let mut prog = open_file(file.path(), None, None).expect("progressive open recovers");
    assert_eq!(prog.page_count().unwrap(), 1);
}

#[test]
fn bad_startxref_recovers_with_cache_smaller_than_window() {
    // 4 KiB chunks with a 2-chunk cache (8 KiB capacity) over a ~10 KiB file:
    // the initial 256 KiB scan window can never be served in one call, so the
    // reader must shrink it below the cache capacity.
    let data = bad_startxref_pdf(8192);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut file, &data).unwrap();

    let mut prog = open_file(file.path(), Some(4096), Some(2)).expect("tight-cache open recovers");
    assert_eq!(prog.page_count().unwrap(), 1);
}
