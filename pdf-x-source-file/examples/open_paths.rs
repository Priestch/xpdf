//! Compare the two document-open paths on one file: in-memory
//! `PDFDocument::open` vs progressive `open_file` (DocumentLoader).

use pdf_x_core::core::PDFDocument;
use pdf_x_source_file::open_file;

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: open_paths <file.pdf>");
    let bytes = std::fs::read(&path).unwrap();

    let mem = PDFDocument::open(bytes).and_then(|mut d| d.page_count());
    println!("in-memory PDFDocument::open : {mem:?}");

    let prog = open_file(&path, None, None).and_then(|mut d| d.page_count());
    println!("progressive open_file       : {prog:?}");
}
