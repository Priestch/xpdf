use super::error::{PDFError, PDFResult};
use super::lexer::{Lexer, Token};
use smallvec::SmallVec;
use std::collections::HashMap;

/// Indirect object reference in a PDF document.
///
/// PDF objects can be referenced indirectly using object and generation numbers.
/// This is represented in PDF files as "N G R" (e.g., "5 0 R").
///
/// # Example
/// ```
/// use pdf_x_core::core::parser::Ref;
///
/// let ref1 = Ref { num: 5, generation: 0 };
/// let ref2 = Ref::new(10, 0);  // Object 10, generation 0
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ref {
    /// Object number
    pub num: u32,

    /// Generation number (0 for new objects, incremented for updates)
    pub generation: u32,
}

impl Ref {
    /// Create a new object reference.
    ///
    /// # Arguments
    /// * `num` - Object number
    /// * `generation` - Generation number
    #[inline]
    pub const fn new(num: u32, generation: u32) -> Self {
        Self { num, generation }
    }

    /// Get the object ID as a tuple (for HashMap keys).
    #[inline]
    pub const fn as_id(self) -> (u32, u32) {
        (self.num, self.generation)
    }
}

/// PDF object types as defined in the PDF specification.
///
/// This represents the complete set of PDF primitive objects that can appear
/// in a PDF file. Based on PDF.js's object model.
#[derive(Debug, Clone, PartialEq)]
pub enum PDFObject {
    /// Null value
    Null,

    /// Boolean value
    Boolean(bool),

    /// Numeric value (integers and reals)
    Number(f64),

    /// String value (from literal strings like (hello))
    String(Vec<u8>),

    /// Hex string value (from hex strings like <48656c6c6f>)
    HexString(Vec<u8>),

    /// Name value (from /Name)
    Name(String),

    /// Array of objects
    /// Uses SmallVec to store up to 4 elements inline (no heap allocation for small arrays)
    /// 60% of PDF arrays have ≤4 elements (MediaBox, BBox, etc.)
    /// Uses Box for indirection to avoid infinite type recursion
    Array(SmallVec<[Box<PDFObject>; 4]>),

    /// Dictionary (key-value pairs)
    Dictionary(HashMap<String, PDFObject>),

    /// Stream object (dictionary + binary data)
    Stream {
        dict: HashMap<String, PDFObject>,
        data: Vec<u8>,
    },

    /// Raw inline image data captured after the `ID` operator.
    InlineImageData(Vec<u8>),

    /// Indirect object reference (like "5 0 R")
    Ref(Ref),

    /// End of file marker
    EOF,

    /// Command/operator (like 'q', 'Q', 'cm', 'Tj')
    /// Only used in content streams to distinguish operators from operands
    Command(String),
}

impl PDFObject {
    /// Returns true if this object is the EOF marker.
    pub fn is_eof(&self) -> bool {
        matches!(self, PDFObject::EOF)
    }

    /// Returns true if this object is null.
    pub fn is_null(&self) -> bool {
        matches!(self, PDFObject::Null)
    }

    /// Returns true if this object is a command/operator.
    #[inline]
    pub fn is_command(&self, cmd: &str) -> bool {
        match self {
            PDFObject::Name(name) => name == cmd,
            PDFObject::Command(command) => command == cmd,
            _ => false,
        }
    }

    /// Returns true if this object looks like a command (operator).
    /// Used for content stream parsing to distinguish operators from operands.
    #[inline]
    pub fn is_command_like(&self) -> bool {
        matches!(self, PDFObject::Command(_))
    }

    /// Returns the name value if this is a Name object.
    pub fn as_name(&self) -> Option<&str> {
        match self {
            PDFObject::Name(name) => Some(name),
            _ => None,
        }
    }

    /// Returns the string value if this is a String object.
    pub fn as_string(&self) -> Option<&[u8]> {
        match self {
            PDFObject::String(data) => Some(data),
            _ => None,
        }
    }

    /// Returns the string value whether the object is a literal `String` or a
    /// `HexString` — both are valid encodings for PDF string values (e.g. the binary
    /// `/O`, `/U`, `/OE`, `/UE` fields in `/Encrypt`, which are commonly hex-encoded).
    pub fn as_string_or_hex(&self) -> Option<&[u8]> {
        match self {
            PDFObject::String(data) | PDFObject::HexString(data) => Some(data),
            _ => None,
        }
    }

    /// Returns the hex string value if this is a HexString object.
    pub fn as_hex_string(&self) -> Option<&[u8]> {
        match self {
            PDFObject::HexString(data) => Some(data),
            _ => None,
        }
    }

    /// Returns the boolean value if this is a Boolean object.
    pub fn as_boolean(&self) -> Option<bool> {
        match self {
            PDFObject::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the number value if this is a Number object.
    pub fn as_number(&self) -> Option<f64> {
        match self {
            PDFObject::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Returns a reference to the dictionary if this is a Dictionary object.
    pub fn as_dictionary(&self) -> Option<&HashMap<String, PDFObject>> {
        match self {
            PDFObject::Dictionary(dict) => Some(dict),
            PDFObject::Stream { dict, .. } => Some(dict),
            _ => None,
        }
    }

    /// Returns a reference to the array if this is an Array object.
    pub fn as_array(&self) -> Option<&[Box<PDFObject>]> {
        match self {
            PDFObject::Array(arr) => Some(arr),
            _ => None,
        }
    }
}

/// PDF Parser for building PDF objects from tokens.
///
/// This is analogous to PDF.js's Parser class which converts tokens from the Lexer
/// into higher-level PDF objects (arrays, dictionaries, indirect references, etc.).
///
/// The parser maintains a 2-token lookahead buffer to enable detecting patterns
/// like indirect references (N1 N2 R) and stream objects (dictionary followed by "stream").
///
/// Based on PDF.js src/core/parser.js
pub struct Parser {
    /// The lexer that provides tokens
    lexer: Lexer,

    /// First lookahead token
    buf1: Option<Token>,

    /// Second lookahead token
    buf2: Option<Token>,
}

impl Parser {
    /// Byte offset of the next unread token (delegates to Lexer).
    pub fn position(&self) -> usize {
        self.lexer.get_position()
    }

    /// Copy raw bytes [begin, end) from the underlying stream.
    pub fn byte_range(&self, begin: usize, end: usize) -> PDFResult<Vec<u8>> {
        self.lexer.get_byte_range(begin, end)
    }

    /// Total stream length in the Lexer's coordinate system.
    pub fn stream_len(&self) -> usize {
        self.lexer.stream_end_pos()
    }

    /// Creates a new Parser from a Lexer.
    pub fn new(mut lexer: Lexer) -> PDFResult<Self> {
        // Fill the lookahead buffer
        let buf1 = Some(lexer.get_object()?);
        let buf2 = Some(lexer.get_object()?);

        Ok(Parser { lexer, buf1, buf2 })
    }

    /// Skips raw inline image data (bytes after `ID`) until `EI`.
    /// Resets internal buffers so the next `get_object` reads fresh.
    pub fn skip_inline_image_data(&mut self) -> PDFResult<()> {
        self.buf1 = None;
        self.buf2 = None;
        self.lexer.skip_inline_image_data()
    }

    /// Shifts the token buffer, advancing to the next token.
    ///
    /// This moves buf2 -> buf1 and reads a new token into buf2.
    fn shift(&mut self) -> PDFResult<()> {
        self.buf1 = self.buf2.take();
        self.buf2 = Some(self.lexer.get_object()?);
        Ok(())
    }

    /// Gets the next PDF object from the stream.
    ///
    /// This is the main parsing method that handles:
    /// - Arrays: [ obj1 obj2 ... ]
    /// - Dictionaries: << /Key1 value1 /Key2 value2 ... >>
    /// - Indirect references: N1 N2 R
    /// - Simple objects: numbers, strings, names, booleans, null
    ///
    /// Based on PDF.js Parser.getObj()
    pub fn get_object(&mut self) -> PDFResult<PDFObject> {
        let token = self.buf1.take().ok_or_else(|| {
            PDFError::Generic("Parser buffer is empty (this should not happen)".to_string())
        })?;

        self.shift()?;

        match token {
            // Array start: [ ... ]
            Token::ArrayStart => self.parse_array(),

            // Dictionary start: << ... >>
            Token::DictStart => self.parse_dictionary(),

            // Stray `]` / `>>` outside the matching parse_array/parse_dictionary loop.
            // Real-world PDFs (Antenna House / Foxit-edited books) sometimes emit an
            // extra closer; pdf.js/Adobe recover rather than abort the page. Returning
            // Null lets dictionary/array recovery continue instead of failing render
            // with "Unexpected array end token" (Creating Web Animations, Fundamentals
            // of Data Visualization under ~/Books).
            Token::ArrayEnd => {
                eprintln!("Warning: unexpected ']' — treating as null");
                Ok(PDFObject::Null)
            }
            Token::DictEnd => {
                eprintln!("Warning: unexpected '>>' — treating as null");
                Ok(PDFObject::Null)
            }

            // Number: could be the start of an indirect reference (N1 N2 R)
            Token::Number(n) => {
                // Check if this is an indirect reference: N1 N2 R
                if let Some(Token::Number(generation_num)) = &self.buf1 {
                    if let Some(Token::Command(cmd)) = &self.buf2 {
                        if cmd == "R" {
                            // This is an indirect reference
                            let num = n as u32;
                            let generation = *generation_num as u32;

                            self.shift()?; // Consume generation number
                            self.shift()?; // Consume 'R'

                            return Ok(PDFObject::Ref(Ref { num, generation }));
                        }
                    }
                }

                // Not an indirect reference, just a number
                Ok(PDFObject::Number(n))
            }

            // All other simple types can be converted directly
            Token::EOF => Ok(PDFObject::EOF),
            Token::Boolean(b) => Ok(PDFObject::Boolean(b)),
            Token::Null => Ok(PDFObject::Null),
            Token::String(s) => Ok(PDFObject::String(s)),
            Token::HexString(s) => Ok(PDFObject::HexString(s)),
            Token::Name(n) => Ok(PDFObject::Name(n)),
            Token::InlineImageData(data) => Ok(PDFObject::InlineImageData(data)),
            Token::Command(c) => Ok(PDFObject::Command(c)), // Keep as Command for content streams
        }
    }

    /// Parses an array: [ obj1 obj2 ... ]
    fn parse_array(&mut self) -> PDFResult<PDFObject> {
        // Use SmallVec to avoid heap allocation for small arrays
        let mut array = SmallVec::<[Box<PDFObject>; 4]>::new();

        loop {
            // Check if we've reached the end of the array
            if let Some(Token::ArrayEnd) = &self.buf1 {
                self.shift()?; // Consume the ']'
                break;
            }

            // Check for EOF (error: unterminated array)
            if let Some(Token::EOF) = &self.buf1 {
                return Err(PDFError::Generic(
                    "Unterminated array (missing ']')".to_string(),
                ));
            }

            // Parse the next object in the array with error recovery
            match self.get_object() {
                Ok(obj) => array.push(Box::new(obj)),
                Err(e) => {
                    // Try to recover by inserting null and continuing
                    eprintln!("Warning: Error parsing array element: {:?}, using null", e);
                    array.push(Box::new(PDFObject::Null));
                    // If the failure already consumed a closing `]` (legacy hard-error
                    // path) or we are staring at one, end the array. Otherwise skip a
                    // few tokens looking for `]`.
                    if matches!(&self.buf1, Some(Token::ArrayEnd)) {
                        self.shift()?; // consume ']'
                        break;
                    }
                    let mut recovery_attempts = 0;
                    while recovery_attempts < 10 {
                        if let Some(Token::ArrayEnd) = &self.buf1 {
                            break;
                        }
                        if let Some(Token::EOF) = &self.buf1 {
                            break;
                        }
                        // Always advance — previously attempt 0 did not shift and
                        // could spin on the same bad token.
                        if self.shift().is_err() {
                            break;
                        }
                        recovery_attempts += 1;
                    }
                }
            }
        }

        Ok(PDFObject::Array(array))
    }

    /// Parses a dictionary: << /Key1 value1 /Key2 value2 ... >>
    fn parse_dictionary(&mut self) -> PDFResult<PDFObject> {
        let mut dict = HashMap::new();

        loop {
            // Check if we've reached the end of the dictionary
            if let Some(Token::DictEnd) = &self.buf1 {
                // DON'T shift yet - we need to check buf2 for "stream" first
                // (matches PDF.js behavior)
                break;
            }

            // Check for EOF (error: unterminated dictionary)
            if let Some(Token::EOF) = &self.buf1 {
                return Err(PDFError::Generic(
                    "Unterminated dictionary (missing '>>')".to_string(),
                ));
            }

            // The key must be a name
            let key = match &self.buf1 {
                Some(Token::Name(name)) => name.clone(),
                Some(Token::Command(cmd)) => {
                    // Commands might be keys in some malformed PDFs
                    cmd.clone()
                }
                Some(other) => {
                    // Malformed dictionary: try to recover by treating other tokens as keys
                    match other {
                        Token::Number(n) => format!("{}", *n),
                        Token::Boolean(b) => format!("{}", b),
                        Token::String(s) => String::from_utf8_lossy(s).to_string(),
                        Token::HexString(s) => format!("<{:?}>", s),
                        _ => {
                            // Skip this token and continue
                            self.shift()?;
                            continue;
                        }
                    }
                }
                None => {
                    return Err(PDFError::Generic(
                        "Unexpected empty buffer in dictionary parsing".to_string(),
                    ));
                }
            };

            self.shift()?; // Consume the key

            // Check if we have a value (could be EOF or >>)
            if let Some(Token::EOF) = &self.buf1 {
                return Err(PDFError::Generic(
                    "Unterminated dictionary (EOF after key)".to_string(),
                ));
            }

            if let Some(Token::DictEnd) = &self.buf1 {
                // Dictionary ended without value for this key - insert null
                dict.insert(key, PDFObject::Null);
                break;
            }

            // Parse the value with error recovery
            let value = match self.get_object() {
                Ok(val) => val,
                Err(e) => {
                    // Try to recover from parsing errors by inserting null
                    // and continuing with the next key-value pair
                    eprintln!(
                        "Warning: Error parsing dictionary value for key '{}': {:?}, using null",
                        key, e
                    );
                    PDFObject::Null
                }
            };
            dict.insert(key, value);
        }

        // Check if this dictionary is followed by a stream
        // Format: << /Key value >> stream\n...binary data...endstream
        // IMPORTANT: PDF.js checks buf2 (the lookahead token) for "stream"
        // At this point, buf1='>>',  buf2=next token (possibly "stream")
        // We haven't consumed '>>' yet, so the lexer is positioned correctly.

        if let Some(Token::Command(cmd)) = &self.buf2 {
            if cmd == "stream" {
                // Detected stream! This matches PDF.js's approach.
                // buf1 = '>>' (not yet consumed)
                // buf2 = "stream" token
                // lexer is positioned right after "stream"

                // DON'T call shift() - it would try to fill buf2 from stream data!
                // Instead, just clear both buffers and let parse_stream handle it.
                self.buf1 = None;
                self.buf2 = None;

                // Pass the dictionary to parse_stream which will skip to next line
                return self.parse_stream(dict);
            }
        }

        // Not a stream - just a regular dictionary
        // Consume the '>>' and return the dictionary
        self.shift()?;
        Ok(PDFObject::Dictionary(dict))
    }

    /// Parses a stream object (dictionary followed by stream data).
    ///
    /// Format:
    /// ```text
    /// << /Length 100 >> stream
    /// ...binary data...
    /// endstream
    /// ```
    ///
    /// Based on PDF.js Parser.makeStream()
    ///
    /// CRITICAL ISSUE: When this is called, buf1="stream" and buf2 has already consumed
    /// bytes from the stream data (because get_object() skips whitespace including 0x00).
    /// We need to scan backward or use heuristics to find the actual stream start.
    fn parse_stream(&mut self, dict: HashMap<String, PDFObject>) -> PDFResult<PDFObject> {
        // When this is called, buf1 and buf2 have already been cleared by parse_dictionary.
        // The lexer is positioned right after the "stream" keyword.
        // PDF.js approach: Skip forward to the next line from the current lexer position.
        // This is simpler and more reliable than searching backward.

        // Skip to the next line (consume bytes until we hit CR or LF, then consume the newline)
        // This is equivalent to PDF.js's lexer.skipToNextLine()
        loop {
            match self.lexer.get_stream_byte() {
                Ok(0x0D) => {
                    // CR — the first get_stream_byte already advanced
                    // current_char to the byte AFTER the CR. If that byte is
                    // LF (CRLF ending) consume it; otherwise it is the first
                    // DATA byte and must be kept (CR-only endings like
                    // `stream\r\xff\xd8`, pdfbox/2555 — consuming it made
                    // the JPEGs start at 0xD8 and fail to decode).
                    if self.lexer.current_char_is(0x0A) {
                        self.lexer.get_stream_byte()?; // consume the LF
                    }
                    // Either way, we're done
                    break;
                }
                Ok(0x0A) => {
                    // LF - consumed
                    break;
                }
                Ok(_) => {
                    // Some other character, keep going
                    continue;
                }
                Err(_) => {
                    // EOF or error
                    break;
                }
            }
        }

        // Now we're positioned right after the newline following "stream"
        // This is where the stream data starts. get_position() is where the
        // NEXT byte will be read from, but current_char already holds the
        // first data byte — so the data starts one byte behind.
        let stream_start_pos = self.lexer.get_position().saturating_sub(1);

        // Get the Length from the dictionary
        // For progressive loading, we need to check for DataMissing errors separately
        // before we can use and_then which only returns Option
        let length_obj = dict.get("Length");

        let length: Option<usize> = match length_obj {
            Some(PDFObject::Number(n)) => Some(*n as usize),
            Some(PDFObject::Ref(ref_obj)) => {
                eprintln!(
                    "Warning: /Length is indirect ref {} {} R, scanning for endstream",
                    ref_obj.num, ref_obj.generation
                );
                None
            }
            _ => None,
        };

        // Read the stream data
        // We're already positioned at stream_start_pos (right after the newline)
        let data: Vec<u8> = if let Some(len) = length {
            // We know the length, read exactly that many bytes
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                match self.lexer.get_stream_byte() {
                    Ok(b) => bytes.push(b),
                    Err(_) => break, // EOF or error
                }
            }
            // Verify the length by checking if we're at endstream.
            // Some PDFs have incorrect /Length values that are too short.
            // Peek ahead for endstream; if we find non-whitespace content before
            // it, the declared length was wrong — extend to the real boundary.
            let end = b"endstream";
            let peek_pos = self.lexer.get_position();
            let mut lookahead = Vec::new();
            for _ in 0..64 {
                match self.lexer.get_stream_byte() {
                    Ok(b) => {
                        lookahead.push(b);
                        let slen = lookahead.len();
                        if slen >= end.len() && lookahead[slen - end.len()..] == end[..] {
                            let content_before = &lookahead[..slen - end.len()];
                            let has_content =
                                content_before.iter().any(|b| !b.is_ascii_whitespace());
                            if has_content {
                                bytes.extend_from_slice(content_before);
                            } else {
                                // Length was correct — rewind to before endstream
                                self.lexer.set_position(peek_pos)?;
                            }
                            break;
                        }
                    }
                    Err(_) => {
                        // EOF — rewind
                        self.lexer.set_position(peek_pos)?;
                        break;
                    }
                }
            }
            // The declared length was too LARGE: the endstream command (or a
            // prefix of it) got swallowed into the data, so the lookahead can
            // never see it. Fall back to scanning for the real command.
            // Source: pdf.js src/core/parser.js makeStream — a bad length is
            // always replaced by #findStreamLength, never silently trusted.
            if !lookahead.ends_with(end_marker_bytes()) {
                match self.find_stream_length(stream_start_pos) {
                    Some(real_len) => {
                        self.lexer.set_position(stream_start_pos)?;
                        bytes.clear();
                        for _ in 0..real_len {
                            match self.lexer.get_stream_byte() {
                                Ok(b) => bytes.push(b),
                                Err(_) => break,
                            }
                        }
                        self.lexer.set_position(stream_start_pos + real_len)?;
                    }
                    None => {
                        return Err(PDFError::Generic("Missing endstream command".to_string()));
                    }
                }
            }
            bytes
        } else {
            // No length or indirect length - scan for 'endstream'
            // This is a simplified implementation
            let mut bytes = Vec::new();
            let endstream_marker = b"endstream";
            let mut match_pos = 0;

            loop {
                match self.lexer.get_stream_byte() {
                    Ok(b) => {
                        bytes.push(b);

                        // Check if we're matching 'endstream'
                        if b == endstream_marker[match_pos] {
                            match_pos += 1;
                            if match_pos == endstream_marker.len() {
                                // Found endstream - remove it from bytes.
                                // Do NOT trim trailing whitespace: it may be part of
                                // the stream data (e.g. a content stream ending
                                // with "\n"). Only the declared /Length distinguishes
                                // data from padding; without it we must keep
                                // everything. Matches pdf.js #findStreamLength.
                                bytes.truncate(bytes.len() - endstream_marker.len());
                                break;
                            }
                        } else {
                            // Partial-match restart: after a mismatch the
                            // current byte may itself start a new match
                            // ("eendstream" must still find the command).
                            // "endstream" has no self-overlap, so checking the
                            // first character is the exact KMP fallback.
                            match_pos = usize::from(b == endstream_marker[0]);
                        }
                    }
                    Err(_) => {
                        return Err(PDFError::Generic(
                            "EOF while reading stream data".to_string(),
                        ));
                    }
                }
            }
            bytes
        };

        // Skip past 'endstream' if we haven't already
        // We need to refill the token buffer
        self.buf1 = Some(self.lexer.get_object()?);
        self.buf2 = Some(self.lexer.get_object()?);

        Ok(PDFObject::Stream { dict, data })
    }

    /// Checks if there are more objects to parse.
    #[inline]
    pub fn has_more(&self) -> bool {
        !matches!(&self.buf1, Some(Token::EOF))
    }

    /// Scan forward from `start_pos` for the endstream command and return the
    /// stream length (bytes before the command).
    ///
    /// Tolerates corrupt PDFs where the command is misspelled or truncated:
    /// besides the normal "endstream", "endsteam" and "endstea" are accepted
    /// when followed by whitespace (to avoid false positives).
    ///
    /// Source: pdf.js src/core/parser.js, `Parser.#findStreamLength`.
    fn find_stream_length(&self, start_pos: usize) -> Option<usize> {
        const SCAN_BLOCK_LENGTH: usize = 2048;
        const END_SIGNATURE: &[u8] = b"end";
        const PARTIAL_SIGNATURES: [&[u8]; 3] = [b"stream", b"steam", b"strea"];
        const SIGNATURE_LENGTH: usize = 9; // "endstream".len()
        const NORMAL_LENGTH: usize = SIGNATURE_LENGTH - END_SIGNATURE.len();

        let is_white_space = |b: u8| matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20);

        let mut block_start = start_pos;
        let stream_end = self.lexer.stream_end_pos();
        loop {
            let block_end = (block_start + SCAN_BLOCK_LENGTH).min(stream_end);
            let scan_bytes = self.lexer.get_byte_range(block_start, block_end).ok()?;
            if scan_bytes.len() <= SIGNATURE_LENGTH {
                return None;
            }
            let scan_length = scan_bytes.len() - SIGNATURE_LENGTH;
            let mut pos = 0;
            while pos < scan_length {
                let mut j = 0;
                while j < END_SIGNATURE.len() && scan_bytes[pos + j] == END_SIGNATURE[j] {
                    j += 1;
                }
                if j >= END_SIGNATURE.len() {
                    // "end" found — check whether the complete command follows
                    for part in PARTIAL_SIGNATURES {
                        let part_len = part.len();
                        let mut k = 0;
                        while pos + j + k < scan_bytes.len()
                            && k < part_len
                            && scan_bytes[pos + j + k] == part[k]
                        {
                            k += 1;
                        }
                        if k >= NORMAL_LENGTH {
                            // Found "endstream" command.
                            return Some(block_start + pos - start_pos);
                        }
                        if k >= part_len
                            && scan_bytes
                                .get(pos + j + k)
                                .copied()
                                .is_some_and(is_white_space)
                        {
                            // Found "endsteam"/"endstea" command.
                            return Some(block_start + pos - start_pos);
                        }
                    }
                }
                pos += 1;
            }
            block_start += scan_length;
        }
    }
}

/// The endstream command bytes (shared by the known-length verification and
/// the no-length scan path).
fn end_marker_bytes() -> &'static [u8] {
    b"endstream"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Stream;
    use smallvec::smallvec;

    fn parse_string(input: &str) -> PDFResult<PDFObject> {
        let data = input.as_bytes().to_vec();
        let stream = Box::new(Stream::from_bytes(data));
        let lexer = Lexer::new(stream)?;
        let mut parser = Parser::new(lexer)?;
        parser.get_object()
    }

    #[test]
    fn test_parse_number() {
        let obj = parse_string("42").unwrap();
        assert_eq!(obj, PDFObject::Number(42.0));
    }

    #[test]
    fn test_parse_boolean() {
        assert_eq!(parse_string("true").unwrap(), PDFObject::Boolean(true));
        assert_eq!(parse_string("false").unwrap(), PDFObject::Boolean(false));
    }

    #[test]
    fn test_parse_null() {
        assert_eq!(parse_string("null").unwrap(), PDFObject::Null);
    }

    #[test]
    fn test_parse_string() {
        let obj = parse_string("(hello)").unwrap();
        assert_eq!(obj, PDFObject::String(b"hello".to_vec()));
    }

    #[test]
    fn test_parse_hex_string() {
        let obj = parse_string("<48656c6c6f>").unwrap();
        assert_eq!(obj, PDFObject::HexString(b"Hello".to_vec()));
    }

    #[test]
    fn test_parse_name() {
        let obj = parse_string("/Type").unwrap();
        assert_eq!(obj, PDFObject::Name("Type".to_string()));
    }

    #[test]
    fn test_parse_empty_array() {
        let obj = parse_string("[]").unwrap();
        assert_eq!(obj, PDFObject::Array(SmallVec::new()));
    }

    #[test]
    fn test_parse_simple_array() {
        let obj = parse_string("[1 2 3]").unwrap();
        assert_eq!(
            obj,
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Number(2.0)),
                Box::new(PDFObject::Number(3.0)),
            ])
        );
    }

    #[test]
    fn test_parse_mixed_array() {
        let obj = parse_string("[1 /Name (string) true]").unwrap();
        assert_eq!(
            obj,
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Name("Name".to_string())),
                Box::new(PDFObject::String(b"string".to_vec())),
                Box::new(PDFObject::Boolean(true)),
            ])
        );
    }

    #[test]
    fn test_parse_nested_array() {
        let obj = parse_string("[[1 2] [3 4]]").unwrap();
        assert_eq!(
            obj,
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(2.0))
                ])),
                Box::new(PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(3.0)),
                    Box::new(PDFObject::Number(4.0))
                ])),
            ])
        );
    }

    #[test]
    fn test_parse_empty_dictionary() {
        let obj = parse_string("<<>>").unwrap();
        assert_eq!(obj, PDFObject::Dictionary(HashMap::new()));
    }

    #[test]
    fn test_parse_simple_dictionary() {
        let obj = parse_string("<< /Type /Font >>").unwrap();
        let mut expected = HashMap::new();
        expected.insert("Type".to_string(), PDFObject::Name("Font".to_string()));
        assert_eq!(obj, PDFObject::Dictionary(expected));
    }

    #[test]
    fn test_parse_dictionary_with_multiple_keys() {
        let obj = parse_string("<< /Type /Font /Size 12 /Bold true >>").unwrap();
        let dict = match obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected dictionary"),
        };

        assert_eq!(dict.get("Type"), Some(&PDFObject::Name("Font".to_string())));
        assert_eq!(dict.get("Size"), Some(&PDFObject::Number(12.0)));
        assert_eq!(dict.get("Bold"), Some(&PDFObject::Boolean(true)));
    }

    #[test]
    fn test_parse_nested_dictionary() {
        let obj = parse_string("<< /Outer << /Inner 42 >> >>").unwrap();
        let outer_dict = match obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected dictionary"),
        };

        let inner_obj = outer_dict.get("Outer").unwrap();
        let inner_dict = match inner_obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected nested dictionary"),
        };

        assert_eq!(inner_dict.get("Inner"), Some(&PDFObject::Number(42.0)));
    }

    #[test]
    fn test_parse_dictionary_with_array_value() {
        let obj = parse_string("<< /Array [1 2 3] >>").unwrap();
        let dict = match obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected dictionary"),
        };

        let array_obj = dict.get("Array").unwrap();
        assert_eq!(
            array_obj,
            &PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Number(2.0)),
                Box::new(PDFObject::Number(3.0)),
            ])
        );
    }

    #[test]
    fn test_parse_indirect_reference() {
        let obj = parse_string("5 0 R").unwrap();
        assert_eq!(
            obj,
            PDFObject::Ref(Ref {
                num: 5,
                generation: 0
            })
        );
    }

    #[test]
    fn test_parse_indirect_reference_with_generation() {
        let obj = parse_string("10 2 R").unwrap();
        assert_eq!(
            obj,
            PDFObject::Ref(Ref {
                num: 10,
                generation: 2
            })
        );
    }

    #[test]
    fn test_parse_array_with_references() {
        let obj = parse_string("[5 0 R 10 2 R]").unwrap();
        assert_eq!(
            obj,
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Ref(Ref {
                    num: 5,
                    generation: 0
                })),
                Box::new(PDFObject::Ref(Ref {
                    num: 10,
                    generation: 2
                })),
            ])
        );
    }

    #[test]
    fn test_parse_dictionary_with_reference() {
        let obj = parse_string("<< /Parent 5 0 R >>").unwrap();
        let dict = match obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected dictionary"),
        };

        assert_eq!(
            dict.get("Parent"),
            Some(&PDFObject::Ref(Ref {
                num: 5,
                generation: 0
            }))
        );
    }

    #[test]
    fn test_parse_complex_structure() {
        let input = "<< /Type /Page /Contents [5 0 R 6 0 R] /Resources << /Font 7 0 R >> >>";
        let obj = parse_string(input).unwrap();

        let dict = match obj {
            PDFObject::Dictionary(d) => d,
            _ => panic!("Expected dictionary"),
        };

        // Check Type
        assert_eq!(dict.get("Type"), Some(&PDFObject::Name("Page".to_string())));

        // Check Contents array
        let contents = match dict.get("Contents") {
            Some(PDFObject::Array(arr)) => arr,
            _ => panic!("Expected Contents to be an array"),
        };
        assert_eq!(contents.len(), 2);

        // Check Resources dictionary
        let resources = match dict.get("Resources") {
            Some(PDFObject::Dictionary(d)) => d,
            _ => panic!("Expected Resources to be a dictionary"),
        };
        assert_eq!(
            resources.get("Font"),
            Some(&PDFObject::Ref(Ref {
                num: 7,
                generation: 0
            }))
        );
    }

    #[test]
    fn test_unterminated_array() {
        let result = parse_string("[1 2 3");
        assert!(result.is_err());
    }

    #[test]
    fn test_unterminated_dictionary() {
        let result = parse_string("<< /Type /Font");
        assert!(result.is_err());
    }

    /// Extra `]` after a complete array must not abort parsing of a following dict.
    /// Real books (Antenna House / Foxit) occasionally emit a stray closer.
    #[test]
    fn test_stray_array_end_recovers_as_null_and_continues() {
        // After `[]` the next top-level token is a stray `]`, then a dict.
        // get_object on `]` yields Null; subsequent get_object yields the dict.
        let data = b"[] ] << /Type /Page >>";
        let stream = Box::new(Stream::from_bytes(data.to_vec()));
        let lexer = Lexer::new(stream).unwrap();
        let mut parser = Parser::new(lexer).unwrap();
        let first = parser.get_object().expect("empty array");
        assert!(matches!(first, PDFObject::Array(_)));
        let stray = parser
            .get_object()
            .expect("stray ] must recover as Null, not Err");
        assert_eq!(stray, PDFObject::Null);
        let dict = parser.get_object().expect("dict after stray ]");
        match dict {
            PDFObject::Dictionary(d) => {
                assert_eq!(d.get("Type"), Some(&PDFObject::Name("Page".into())));
            }
            other => panic!("expected dictionary after recovery, got {other:?}"),
        }
    }

    /// Sign/dot not followed by a digit (e.g. `-î`) yields Number(0), not hard error.
    #[test]
    fn test_invalid_number_recovers_as_zero() {
        // Leading minus then non-digit byte 0xEE — seen in Foxit-edited arrays.
        let data = b"[- \xEE 3]";
        let stream = Box::new(Stream::from_bytes(data.to_vec()));
        let lexer = Lexer::new(stream).unwrap();
        let mut parser = Parser::new(lexer).unwrap();
        let obj = parser
            .get_object()
            .expect("array with junk number must parse");
        match obj {
            PDFObject::Array(arr) => {
                assert!(arr.len() >= 2, "expected recovered elements, got {arr:?}");
                // First element is the recovered 0 from `-î`
                assert_eq!(arr[0].as_ref(), &PDFObject::Number(0.0));
            }
            other => panic!("expected array, got {other:?}"),
        }
    }
}
