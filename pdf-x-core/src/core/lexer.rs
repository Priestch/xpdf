use super::base_stream::BaseStream;
use super::error::{PDFError, PDFResult};

/// PDF token types returned by the Lexer.
///
/// This matches the types returned by PDF.js's Lexer.getObj()
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// End of file marker
    EOF,

    /// Boolean value
    Boolean(bool),

    /// Null value
    Null,

    /// Numeric value (integers and reals)
    Number(f64),

    /// String value (from literal strings like (hello))
    String(Vec<u8>),

    /// Hex string value (from hex strings like <48656c6c6f>)
    HexString(Vec<u8>),

    /// Name value (from /Name)
    Name(String),

    /// Command/operator (like 'q', 'Q', 'BT', 'ET', etc.)
    Command(String),

    /// Raw inline image data captured after an `ID` operator.
    InlineImageData(Vec<u8>),

    /// Array start '['
    ArrayStart,

    /// Array end ']'
    ArrayEnd,

    /// Dictionary start '<<'
    DictStart,

    /// Dictionary end '>>'
    DictEnd,
}

fn trim_inline_image_trailing_whitespace(data: &mut Vec<u8>) {
    while data
        .last()
        .is_some_and(|byte| matches!(*byte, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20))
    {
        data.pop();
    }
}

fn is_inline_image_ascii_context(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| matches!(*byte, 0x09 | 0x0A | 0x0C | 0x0D | 0x20..=0x7E))
}

fn is_inline_image_boundary(byte: Option<u8>) -> bool {
    byte.is_none_or(|byte| {
        matches!(
            byte,
            0x00 | 0x09
                | 0x0A
                | 0x0C
                | 0x0D
                | 0x20
                | 0x28
                | 0x29
                | 0x3C
                | 0x3E
                | 0x5B
                | 0x5D
                | 0x7B
                | 0x7D
                | 0x2F
                | 0x25
        )
    })
}

/// Whether the bytes following a candidate `EI` lex as content-stream
/// operands ending in a KNOWN command — the pdf.js check that the "EI"
/// isn't image data (`Parser.findDefaultInlineStreamEnd`, fixes
/// issue11124.pdf). Binary data that happens to be ASCII-ish and contains
/// "EI" fails this: its following bytes don't form operands + a valid
/// operator.
fn inline_image_ei_leads_to_known_command(following: &[u8]) -> bool {
    let mut rest = following;
    while !rest.is_empty() {
        let first = rest[0];
        if matches!(first, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20) {
            rest = &rest[1..];
            continue;
        }
        if first == b'/' {
            let end = rest
                .iter()
                .position(|&b| matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20))
                .unwrap_or(rest.len());
            if end == 1 {
                return false;
            }
            rest = &rest[end..];
            continue;
        }
        if first.is_ascii_digit() || first == b'-' || first == b'+' || first == b'.' {
            let end = rest
                .iter()
                .position(|&b| !(b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+')))
                .unwrap_or(rest.len());
            if end == 0 || rest[..end].iter().filter(|&&b| b.is_ascii_digit()).count() == 0 {
                return false;
            }
            rest = &rest[end..];
            continue;
        }
        let end = rest
            .iter()
            .position(|&b| matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20))
            .unwrap_or(rest.len());
        // The whole word must decompose into known commands (single op or
        // glued like "Qq"). A word merely STARTING with a command ("still"
        // starts with "s") is image data, matching pdf.js's whole-token Cmd
        // lookup.
        return word_decomposes_into_known_commands(&rest[..end]);
    }
    false
}

fn word_decomposes_into_known_commands(word: &[u8]) -> bool {
    let mut offset = 0;
    while offset < word.len() {
        // Find the longest EXACT known command starting at offset. Exact
        // commands only — the prefix set exists for glued-lexing and its
        // single letters ("t" of "true") would let arbitrary ASCII like
        // "still" decompose (s+t+i+l+l).
        let mut best: usize = 0;
        for len in 1..=(word.len() - offset) {
            match std::str::from_utf8(&word[offset..offset + len]) {
                Ok(tok) if KNOWN_COMMANDS.contains(&tok) => best = len,
                Ok(_) => break,
                Err(_) => break,
            }
        }
        if best == 0 {
            return false;
        }
        offset += best;
    }
    true
}

/// PDF Lexer for tokenizing PDF syntax.
///
/// This is analogous to PDF.js's Lexer class which tokenizes the PDF byte stream
/// into higher-level tokens like numbers, strings, names, operators, etc.
///
/// The lexer handles:
/// - Whitespace and comment skipping
/// - Number parsing (integers, reals, scientific notation)
/// - String parsing (literal and hexadecimal)
/// - Name parsing
/// - Command/operator parsing
/// - Special characters ([, ], <<, >>, etc.)
pub struct Lexer {
    /// The input stream
    stream: Box<dyn BaseStream>,

    /// Current character being examined
    current_char: i32,

    /// Reusable buffer for building byte strings (for String and HexString tokens)
    str_buf: Vec<u8>,

    /// Reusable buffer for building command/name strings (for String tokens)
    cmd_buf: String,

    /// Pending inline image data to return immediately after the `ID` command.
    pending_inline_image_data: Option<Vec<u8>>,

    /// Content-stream mode: split glued command tokens (`qq`, `Qq`, `q1`)
    /// per pdf.js's `knownCommands` handling. Off for object-file lexing,
    /// where keywords like `stream`/`startxref` must stay whole — pdf.js
    /// passes the opMap only to the content-stream evaluator's Lexer.
    split_glued_commands: bool,
    /// Content-stream lexers apply pdf.js's strict `getNumber` rule: a
    /// digit-less number terminated by a non-delimiter is a FormatError
    /// (which ends the operator list — the page keeps what's drawn so
    /// far). Object lexers keep the historical 0.0 soften; their callers
    /// do not have pdf.js's fetch-time recovery.
    strict_content_numbers: bool,
}

impl Lexer {
    /// Creates a new Lexer from a stream.
    pub fn new(mut stream: Box<dyn BaseStream>) -> PDFResult<Self> {
        let current_char = Self::read_char(&mut stream)?;

        Ok(Lexer {
            stream,
            current_char,
            str_buf: Vec::new(),
            cmd_buf: String::new(),
            pending_inline_image_data: None,
            split_glued_commands: false,
            strict_content_numbers: false,
        })
    }

    /// Creates a Lexer in content-stream mode (glued-command splitting).
    ///
    /// Source: pdf.js `new Lexer(stream, EvaluatorPreprocessor.opMap)`
    /// (`pdf.js/src/core/evaluator.js`) — only the content-stream
    /// evaluator's lexer gets the operator map.
    pub fn new_for_content_stream(stream: Box<dyn BaseStream>) -> PDFResult<Self> {
        let mut lexer = Self::new(stream)?;
        lexer.split_glued_commands = true;
        lexer.strict_content_numbers = true;
        Ok(lexer)
    }

    /// Reads the next character from the stream.
    ///
    /// Returns -1 on EOF.
    /// For progressive loading, propagates DataMissing errors when chunks aren't loaded.
    fn read_char(stream: &mut Box<dyn BaseStream>) -> PDFResult<i32> {
        match stream.get_byte() {
            Ok(byte) => Ok(byte as i32),
            Err(PDFError::UnexpectedEndOfStream) => Ok(-1),
            Err(e @ PDFError::DataMissing { .. }) => {
                // DataMissing errors should propagate for progressive loading retry loops
                // The caller (typically through Parser) will be wrapped in retry_on_data_missing!
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Advances to the next character.
    fn next_char(&mut self) -> PDFResult<i32> {
        self.current_char = Self::read_char(&mut self.stream)?;
        Ok(self.current_char)
    }

    /// Peeks at the next character without consuming it.
    /// Whether the current (lookahead) character equals `expected`.
    pub fn current_char_is(&self, expected: u8) -> bool {
        self.current_char == expected as i32
    }

    pub fn peek_char(&mut self) -> PDFResult<i32> {
        match self.stream.peek_byte() {
            Ok(byte) => Ok(byte as i32),
            Err(PDFError::UnexpectedEndOfStream) => Ok(-1),
            Err(e @ PDFError::DataMissing { .. }) => {
                // DataMissing errors should propagate for progressive loading retry loops
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Checks if a character is whitespace according to PDF spec.
    ///
    /// PDF whitespace: NUL, TAB, LF, FF, CR, SPACE
    #[inline(always)] // Hot function - called in tight loops
    fn is_whitespace(ch: i32) -> bool {
        matches!(ch, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
    }

    /// Checks if a character is a delimiter according to PDF spec.
    ///
    /// PDF delimiters: ( ) < > [ ] { } / %
    #[inline(always)] // Hot function - called in tight loops
    fn is_delimiter(ch: i32) -> bool {
        matches!(
            ch,
            0x28 | 0x29 | 0x3C | 0x3E | 0x5B | 0x5D | 0x7B | 0x7D | 0x2F | 0x25
        )
    }

    /// Checks if a character is special (whitespace or delimiter).
    #[inline(always)] // Hot function - called in tight loops
    fn is_special(ch: i32) -> bool {
        Self::is_whitespace(ch) || Self::is_delimiter(ch)
    }

    /// Skips whitespace and comments.
    fn skip_whitespace_and_comments(&mut self) -> PDFResult<()> {
        let mut comment = false;

        loop {
            let ch = self.current_char;

            if ch < 0 {
                break;
            }

            if comment {
                // In a comment, skip until newline
                if ch == 0x0A || ch == 0x0D {
                    // LF or CR
                    comment = false;
                }
            } else if ch == 0x25 {
                // '%' starts a comment
                comment = true;
            } else if !Self::is_whitespace(ch) {
                break;
            }

            self.next_char()?;
        }

        Ok(())
    }

    /// Gets the next token/object from the stream.
    ///
    /// This is the main method analogous to PDF.js's Lexer.getObj()
    pub fn get_object(&mut self) -> PDFResult<Token> {
        if let Some(data) = self.pending_inline_image_data.take() {
            return Ok(Token::InlineImageData(data));
        }

        // Skip whitespace and comments
        self.skip_whitespace_and_comments()?;

        let ch = self.current_char;

        // Check for EOF
        if ch < 0 {
            return Ok(Token::EOF);
        }

        // Match based on first character
        match ch {
            // Numbers: 0-9, +, -, .
            0x30..=0x39 | 0x2B | 0x2D | 0x2E => self.get_number(),

            // Literal string: (
            0x28 => self.get_string(),

            // Name: /
            0x2F => self.get_name(),

            // Array start: [
            0x5B => {
                self.next_char()?;
                Ok(Token::ArrayStart)
            }

            // Array end: ]
            0x5D => {
                self.next_char()?;
                Ok(Token::ArrayEnd)
            }

            // Hex string or dict start: <
            0x3C => {
                let next_ch = self.next_char()?;
                if next_ch == 0x3C {
                    // << dictionary start
                    self.next_char()?;
                    Ok(Token::DictStart)
                } else {
                    // < hex string
                    self.get_hex_string()
                }
            }

            // Dict end: >
            0x3E => {
                let next_ch = self.next_char()?;
                if next_ch == 0x3E {
                    // >> dictionary end
                    self.next_char()?;
                    Ok(Token::DictEnd)
                } else {
                    // Single '>' could be part of malformed hex string or other construct
                    // Try to recover by treating it as a command
                    self.cmd_buf.clear();
                    self.cmd_buf.push('>');
                    if next_ch > 0 && !Self::is_special(next_ch) {
                        self.cmd_buf.push(next_ch as u8 as char);
                        // Read additional non-special characters
                        while let Ok(peek_ch) = self.peek_char() {
                            if peek_ch > 0 && !Self::is_special(peek_ch) {
                                self.cmd_buf.push(peek_ch as u8 as char);
                                self.next_char()?;
                            } else {
                                break;
                            }
                        }
                    }
                    Ok(Token::Command(self.cmd_buf.clone()))
                }
            }

            // Closing paren - could be part of malformed string, treat as command
            0x29 => {
                self.next_char()?;
                // Try to recover by treating ')' as part of a command
                Ok(Token::Command(")".to_string()))
            }

            // Brace punctuation: consume and emit as a command. Every
            // delimiter needs a consuming arm here — one that doesn't
            // consume makes get_command return an empty Command("") with
            // zero progress, hanging any read loop (pdf.js had the same
            // bug for ')' and fixed it in issue8061.pdf; `{`/`}` are the
            // pdf.js parser.js getObj arms we missed).
            0x7B => {
                self.next_char()?;
                Ok(Token::Command("{".to_string()))
            }
            0x7D => {
                self.next_char()?;
                Ok(Token::Command("}".to_string()))
            }

            // Everything else is a command/keyword
            _ => self.get_command(),
        }
    }

    /// Parses a number token.
    ///
    /// Handles integers, reals, and scientific notation.
    /// Based on PDF.js Lexer.getNumber()
    fn get_number(&mut self) -> PDFResult<Token> {
        let mut ch = self.current_char;
        let mut e_notation = false;
        let mut divide_by = 0.0; // Non-zero if it's a floating point value
        let mut sign = 1.0;

        // Handle optional sign
        if ch == 0x2D {
            // '-'
            sign = -1.0;
            ch = self.next_char()?;

            // Ignore double negative (consistent with Adobe Reader)
            if ch == 0x2D {
                ch = self.next_char()?;
            }
        } else if ch == 0x2B {
            // '+'
            ch = self.next_char()?;
        }

        // Ignore line-breaks after sign (consistent with Adobe Reader)
        if ch == 0x0A || ch == 0x0D {
            // LF or CR
            loop {
                ch = self.next_char()?;
                if ch != 0x0A && ch != 0x0D {
                    break;
                }
            }
        }

        // Handle optional leading decimal point
        if ch == 0x2E {
            // '.'
            divide_by = 10.0;
            ch = self.next_char()?;
        }

        // Must have at least one digit
        if ch < 0x30 || ch > 0x39 {
            // pdf.js Lexer.getNumber (parser.js): a digit-less number
            // terminated by whitespace, '(', '<', or EOF is 0 (Adobe-
            // consistent, issue9252/issue15604); any OTHER terminator is a
            // FormatError that ends the operator list — getOperatorList
            // catches it, warns "ignoring errors", and finishes the page
            // with everything drawn so far. That cutoff is load-bearing on
            // fuzzed streams: pdfbox/4778's glued garbage (e.g. a bare
            // `..`) would otherwise feed wild `cm` matrices and giant `w`
            // widths into every later operator, page-filling the render.
            // Content-stream lexers mirror the throw (mapped to
            // end-of-stream by the evaluator); object lexers keep the
            // historical 0.0 recovery for callers without pdf.js's
            // fetch-time error handling.
            if ch >= 0
                && !Self::is_whitespace(ch)
                && ch != 0x28
                && ch != 0x3C
                && self.strict_content_numbers
            {
                let name = char::from_u32(ch as u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".to_string());
                return Err(PDFError::content_stream_error(format!(
                    "Invalid number: {name} (charCode {ch})"
                )));
            }
            // Adobe/pdf.js yield 0 and keep going; hard-erroring here
            // aborts page render on otherwise recoverable books
            // (System Programming In Linux.pdf under ~/Books).
            if ch >= 0 && !Self::is_whitespace(ch) && !Self::is_special(ch) {
                // Consume the junk character so the next token starts cleanly.
                let _ = self.next_char();
            }
            return Ok(Token::Number(0.0));
        }

        let mut base_value = (ch - 0x30) as f64; // '0'
        let mut power_value = 0;
        let mut power_value_sign = 1;

        // Parse remaining digits
        loop {
            ch = self.next_char()?;
            if ch < 0 {
                break;
            }

            if ch >= 0x30 && ch <= 0x39 {
                // Digit
                let current_digit = (ch - 0x30) as f64;
                if e_notation {
                    // We are after an 'e' or 'E'
                    power_value = power_value * 10 + (ch - 0x30);
                } else {
                    if divide_by != 0.0 {
                        // We are after a decimal point
                        divide_by *= 10.0;
                    }
                    base_value = base_value * 10.0 + current_digit;
                }
            } else if ch == 0x2E {
                // '.'
                if divide_by == 0.0 {
                    divide_by = 1.0;
                } else {
                    // A number can have only one dot
                    break;
                }
            } else if ch == 0x2D {
                // '-' in the middle of number
                // Ignore minus signs in the middle to match Adobe's behavior
                // (just continue parsing)
            } else if ch == 0x45 || ch == 0x65 {
                // 'E' or 'e'
                // Could be scientific notation or beginning of new operator
                let peek_ch = self.peek_char()?;
                if peek_ch == 0x2B || peek_ch == 0x2D {
                    // '+' or '-'
                    power_value_sign = if peek_ch == 0x2D { -1 } else { 1 };
                    self.next_char()?; // Consume the sign
                } else if peek_ch < 0x30 || peek_ch > 0x39 {
                    // Not a digit, so 'E' is beginning of new operator
                    break;
                }
                e_notation = true;
            } else {
                // The last character doesn't belong to this number
                break;
            }
        }

        // Calculate final value
        let mut result = base_value;
        if divide_by != 0.0 {
            result /= divide_by;
        }
        if e_notation {
            result *= 10_f64.powi(power_value_sign * power_value);
        }

        Ok(Token::Number(sign * result))
    }

    /// Parses a literal string token.
    ///
    /// Handles nested parentheses and escape sequences.
    /// Based on PDF.js Lexer.getString()
    fn get_string(&mut self) -> PDFResult<Token> {
        let mut num_paren = 1; // Track nested parentheses
        self.str_buf.clear();

        let mut ch = self.next_char()?; // Consume opening '('

        loop {
            let mut char_buffered = false;

            match ch {
                -1 => {
                    // EOF - unterminated string
                    break;
                }

                0x28 => {
                    // '(' - nested opening paren
                    num_paren += 1;
                    self.str_buf.push(b'(');
                }

                0x29 => {
                    // ')' - closing paren
                    num_paren -= 1;
                    if num_paren == 0 {
                        self.next_char()?; // Consume closing ')'
                        break;
                    }
                    self.str_buf.push(b')');
                }

                0x5C => {
                    // '\' - escape sequence
                    ch = self.next_char()?;
                    match ch {
                        -1 => {
                            // EOF after backslash
                            break;
                        }
                        0x6E => self.str_buf.push(b'\n'), // \n
                        0x72 => self.str_buf.push(b'\r'), // \r
                        0x74 => self.str_buf.push(b'\t'), // \t
                        0x62 => self.str_buf.push(0x08),  // \b (backspace)
                        0x66 => self.str_buf.push(0x0C),  // \f (form feed)
                        0x5C | 0x28 | 0x29 => {
                            // \\, \(, \)
                            self.str_buf.push(ch as u8);
                        }
                        0x30..=0x37 => {
                            // Octal escape \ddd (1-3 digits)
                            let mut x = (ch & 0x0F) as u8;
                            ch = self.next_char()?;
                            char_buffered = true;

                            if ch >= 0x30 && ch <= 0x37 {
                                x = (x << 3) + (ch & 0x0F) as u8;
                                ch = self.next_char()?;

                                if ch >= 0x30 && ch <= 0x37 {
                                    char_buffered = false;
                                    x = (x << 3) + (ch & 0x0F) as u8;
                                }
                            }
                            self.str_buf.push(x);
                        }
                        0x0D => {
                            // CR - line break, skip it and following LF if present
                            if self.peek_char()? == 0x0A {
                                self.next_char()?;
                            }
                        }
                        0x0A => {
                            // LF - line break, skip it
                        }
                        _ => {
                            // Any other character after backslash - just include it
                            self.str_buf.push(ch as u8);
                        }
                    }
                }

                _ => {
                    // Regular character
                    self.str_buf.push(ch as u8);
                }
            }

            if !char_buffered {
                ch = self.next_char()?;
            }
        }

        Ok(Token::String(self.str_buf.clone()))
    }

    /// Converts a hex character to its numeric value.
    ///
    /// Returns -1 if not a valid hex digit.
    fn to_hex_digit(ch: i32) -> i32 {
        if ch >= 0x30 && ch <= 0x39 {
            // '0'-'9'
            ch & 0x0F
        } else if (ch >= 0x41 && ch <= 0x46) || (ch >= 0x61 && ch <= 0x66) {
            // 'A'-'F' or 'a'-'f'
            (ch & 0x0F) + 9
        } else {
            -1
        }
    }

    /// Parses a hex string token.
    ///
    /// Hex strings are enclosed in angle brackets: <48656c6c6f>
    /// Based on PDF.js Lexer.getHexString()
    fn get_hex_string(&mut self) -> PDFResult<Token> {
        self.str_buf.clear();
        let mut ch = self.current_char;
        let mut first_digit = -1;

        loop {
            if ch < 0 {
                // EOF - unterminated hex string
                break;
            } else if ch == 0x3E {
                // '>' - end of hex string
                self.next_char()?;
                break;
            } else if Self::is_whitespace(ch) {
                // Skip whitespace
                ch = self.next_char()?;
                continue;
            } else {
                let digit = Self::to_hex_digit(ch);
                if digit == -1 {
                    // Invalid hex digit - skip it
                } else if first_digit == -1 {
                    first_digit = digit;
                } else {
                    // Two hex digits make one byte
                    self.str_buf.push(((first_digit << 4) | digit) as u8);
                    first_digit = -1;
                }
                ch = self.next_char()?;
            }
        }

        // If there's an odd number of hex digits, assume final digit is 0
        if first_digit != -1 {
            self.str_buf.push((first_digit << 4) as u8);
        }

        Ok(Token::HexString(self.str_buf.clone()))
    }

    /// Parses a name token.
    ///
    /// Names start with '/' and continue until whitespace or delimiter.
    /// Handles '#' escape sequences like #20 for space.
    /// Based on PDF.js Lexer.getName()
    fn get_name(&mut self) -> PDFResult<Token> {
        self.str_buf.clear();

        // Skip the initial '/'
        let mut ch = self.next_char()?;

        while ch >= 0 && !Self::is_special(ch) {
            if ch == 0x23 {
                // '#' - hex escape sequence
                ch = self.next_char()?;

                if Self::is_special(ch) {
                    // # followed by special char - just include the #
                    self.str_buf.push(b'#');
                    break;
                }

                let x = Self::to_hex_digit(ch);
                if x != -1 {
                    // First hex digit is valid
                    let previous_ch = ch;
                    ch = self.next_char()?;
                    let x2 = Self::to_hex_digit(ch);

                    if x2 == -1 {
                        // Second hex digit is invalid
                        self.str_buf.push(b'#');
                        self.str_buf.push(previous_ch as u8);

                        if Self::is_special(ch) {
                            break;
                        }
                        self.str_buf.push(ch as u8);
                        ch = self.next_char()?;
                        continue;
                    }

                    // Both hex digits valid - decode the character
                    self.str_buf.push(((x << 4) | x2) as u8);
                } else {
                    // First digit not valid hex - just include # and the char
                    self.str_buf.push(b'#');
                    self.str_buf.push(ch as u8);
                }
            } else {
                // Regular character
                self.str_buf.push(ch as u8);
            }

            ch = self.next_char()?;
        }

        // Convert bytes to String
        let name = String::from_utf8_lossy(&self.str_buf).to_string();

        Ok(Token::Name(name))
    }

    /// Parses a command/keyword token.
    ///
    /// Reads non-special characters to form keywords or commands.
    /// Handles special keywords: true, false, null
    /// Based on PDF.js Lexer.getObj() command handling
    fn get_command(&mut self) -> PDFResult<Token> {
        // Reuse the command buffer instead of allocating a new String
        self.cmd_buf.clear();
        let mut ch = self.current_char;

        // Read characters until we hit a special character.
        //
        // Glued-command splitting, ported from pdf.js
        // `Lexer.getObj` (`pdf.js/src/core/parser.js`): when the
        // characters read so far already form a known command and the
        // next character would not extend it into another known command
        // or prefix, the token ends there — `qq` lexes as `q`,`q`,
        // `Qq` as `Q`,`q`. Stream arrays produced by PDFBox concatenate
        // their parts without separators, gluing the trailing/leading
        // q/Q operators (corpus pdfbox/1915_4); dropping the glued token
        // as "unknown" lost whole graphics-state blocks.
        let mut known_command_found = false;
        while ch >= 0 && !Self::is_special(ch) {
            if self.cmd_buf.len() >= 128 {
                return Err(PDFError::Generic(format!(
                    "Command token too long: {}",
                    self.cmd_buf.len()
                )));
            }

            if !self.split_glued_commands {
                self.cmd_buf.push(ch as u8 as char);
                ch = self.next_char()?;
                continue;
            }

            if known_command_found {
                // Would one more character still be a known command (or a
                // reserved prefix like `BD` of `BDC`)? If not, stop here;
                // `current_char` remains the lookahead for the next token.
                self.cmd_buf.push(ch as u8 as char);
                let extends = is_known_command_or_prefix(&self.cmd_buf);
                if !extends {
                    self.cmd_buf.pop();
                    break;
                }
            } else {
                self.cmd_buf.push(ch as u8 as char);
                known_command_found = is_known_command_or_prefix(&self.cmd_buf);
            }

            ch = self.next_char()?;
        }

        // Progress guarantee (pdf.js issue8061 lesson, generalized): if we
        // got here with an empty buffer, the current char is special yet has
        // no consuming arm in get_object's dispatch. Consume it so callers
        // looping on get_object cannot hang on the same byte forever.
        if self.cmd_buf.is_empty() && ch >= 0 {
            self.next_char()?;
            return Ok(Token::Command(String::new()));
        }

        if self.cmd_buf == "ID" {
            let data = self.read_inline_image_data()?;
            self.pending_inline_image_data = Some(data);
            return Ok(Token::Command(self.cmd_buf.clone()));
        }

        // Check for boolean keywords
        if self.cmd_buf == "true" {
            return Ok(Token::Boolean(true));
        }
        if self.cmd_buf == "false" {
            return Ok(Token::Boolean(false));
        }
        if self.cmd_buf == "null" {
            return Ok(Token::Null);
        }

        // Otherwise it's a command/operator - clone the buffer into token
        Ok(Token::Command(self.cmd_buf.clone()))
    }

    /// Reads raw inline image data (after `ID`) until `EI` is found.
    ///
    /// Inline image data is raw binary (not valid PDF syntax). We scan
    /// byte-by-byte for the `EI` marker that ends the data.
    /// After returning, the stream is positioned after the marker.
    pub fn read_inline_image_data(&mut self) -> PDFResult<Vec<u8>> {
        // The ID operator is followed by exactly one whitespace byte before image data.
        if self.current_char >= 0 && Self::is_whitespace(self.current_char) {
            self.next_char()?;
        }

        let mut data = Vec::new();
        loop {
            let b = self.current_char;
            if b < 0 {
                return Ok(data); // EOF reached without finding EI
            }
            if b as u8 == b'E' {
                match self.next_char() {
                    Ok(next_b) if next_b >= 0 && next_b as u8 == b'I' => {
                        let remaining = self.stream.length().saturating_sub(self.stream.pos());
                        let following = self
                            .stream
                            .peek_bytes(remaining.min(16))
                            .unwrap_or_default();
                        let has_ei_delimiter = following
                            .first()
                            .is_none_or(|byte| Self::is_whitespace(*byte as i32));
                        // pdf.js issue11124 check: the bytes after a real EI
                        // must lex into operands + a known command. There is
                        // deliberately NO preceding-boundary check — the last
                        // byte of binary image data is arbitrary (pdfbox/
                        // 2385_1's real EI follows a raw image byte).
                        let following_long = self
                            .stream
                            .peek_bytes(remaining.min(75))
                            .unwrap_or_default();
                        let leads_to_command =
                            inline_image_ei_leads_to_known_command(&following_long);

                        if has_ei_delimiter
                            && is_inline_image_ascii_context(&following)
                            && leads_to_command
                        {
                            // Consume the byte past "I" so the lexer is ready for
                            // the next content-stream token.
                            let _ = self.next_char();
                            trim_inline_image_trailing_whitespace(&mut data);
                            return Ok(data);
                        }

                        data.push(b as u8);
                    }
                    Ok(_) => {
                        data.push(b as u8);
                    }
                    Err(_) => {
                        data.push(b as u8);
                        trim_inline_image_trailing_whitespace(&mut data);
                        return Ok(data);
                    }
                }
            } else {
                data.push(b as u8);
                self.next_char()?;
            }
        }
    }

    /// Skips raw inline image data (after `ID`) until `EI`.
    pub fn skip_inline_image_data(&mut self) -> PDFResult<()> {
        self.read_inline_image_data().map(|_| ())
    }

    /// Skips the end-of-line marker after the 'stream' keyword.
    ///
    /// Per PDF spec, stream data begins after either LF or CRLF following the 'stream' keyword.
    /// This method skips exactly one end-of-line sequence.
    pub fn skip_stream_start(&mut self) -> PDFResult<()> {
        // Current char should be CR (0x0D) or LF (0x0A)
        if self.current_char == 0x0D {
            // CR - check if followed by LF
            self.next_char()?;
            if self.current_char == 0x0A {
                // CRLF - skip the LF too
                self.next_char()?;
            }
        } else if self.current_char == 0x0A {
            // LF
            self.next_char()?;
        }
        // If current_char is neither CR nor LF, we don't skip anything
        // (some malformed PDFs might not have the newline)
        Ok(())
    }

    /// Gets a single raw byte from the stream (for reading stream data).
    ///
    /// This is used by the parser when reading binary stream data between
    /// 'stream' and 'endstream' keywords.
    ///
    /// IMPORTANT: This uses current_char if available, then reads from stream.
    #[inline] // Called frequently when reading stream data
    pub fn get_stream_byte(&mut self) -> PDFResult<u8> {
        let byte = if self.current_char >= 0 {
            self.current_char as u8
        } else {
            return Err(PDFError::UnexpectedEndOfStream);
        };

        // Advance to next character
        self.current_char = Self::read_char(&mut self.stream)?;

        Ok(byte)
    }

    /// Gets the current stream position, accounting for lookahead.
    ///
    /// The position is where the NEXT byte will be read from (current_char has already been read).
    #[inline]
    pub fn get_position(&self) -> usize {
        self.stream.pos()
    }

    /// Sets the stream position.
    ///
    /// After setting position, current_char will be invalid and must be refilled.
    pub fn set_position(&mut self, pos: usize) -> PDFResult<()> {
        self.stream.set_pos(pos)?;
        self.current_char = Self::read_char(&mut self.stream)?;
        Ok(())
    }

    /// Gets a range of bytes from the stream without changing position.
    ///
    /// This is used by the parser to search for stream markers.
    pub fn get_byte_range(&self, begin: usize, end: usize) -> PDFResult<Vec<u8>> {
        self.stream.get_byte_range(begin, end)
    }

    /// Last readable position of the underlying stream, in its own
    /// coordinate system.
    ///
    /// Used by the parser to clamp endstream-scan windows (pdf.js
    /// `stream.end` in `Parser.#findStreamLength`).
    pub fn stream_end_pos(&self) -> usize {
        self.stream.end_pos()
    }
}

/// Content-stream command names (mirrors `OpCode::from_command`) plus the
/// lexer literals `true`/`false`/`null`, for glued-command splitting.
///
/// Source: pdf.js `EvaluatorPreprocessor.opMap`
/// (`pdf.js/src/core/evaluator.js`) — the map also carries reserved
/// *prefixes* of longer commands (`BD` of `BDC`, `BM` of `BMC`, `fa` of
/// `false`, `nu` of `null`) so that `get_command` keeps accumulating
/// through them instead of splitting early.
const KNOWN_COMMANDS: &[&str] = &[
    "'", "B", "B*", "BDC", "BI", "BMC", "BT", "BX", "CS", "DP", "Do", "EI", "EMC", "ET", "EX", "F",
    "G", "J", "K", "M", "MP", "Q", "RG", "S", "SC", "SCN", "T*", "TD", "TJ", "TL", "Tc", "Td",
    "Tf", "Tj", "Tm", "Tr", "Ts", "Tw", "Tz", "W", "W*", "b", "b*", "c", "cm", "cs", "d", "d0",
    "d1", "f*", "g", "gs", "h", "i", "j", "k", "l", "m", "n", "q", "re", "rg", "ri", "s", "sc",
    "scn", "sh", "v", "w", "y", "true", "false", "null",
];

/// Every string that is a known command or a proper prefix of one —
/// the lookup table for [`is_known_command_or_prefix`].
static COMMAND_PREFIXES: std::sync::LazyLock<std::collections::HashSet<&'static str>> =
    std::sync::LazyLock::new(|| {
        let mut set: std::collections::HashSet<&'static str> =
            KNOWN_COMMANDS.iter().copied().collect();
        for cmd in KNOWN_COMMANDS {
            let bytes = cmd.as_bytes();
            for len in 1..bytes.len() {
                // SAFETY-free slice: prefixes of ASCII strs are valid strs.
                if let Ok(prefix) = std::str::from_utf8(&bytes[..len]) {
                    set.insert(prefix);
                }
            }
        }
        set
    });

/// Whether `s` is a known content-stream command or a prefix of one
/// (pdf.js `knownCommands` lookup in `Lexer.getObj`).
fn is_known_command_or_prefix(s: &str) -> bool {
    // Prefixes longer than every known command cannot match.
    if s.len() > 5 {
        return false;
    }
    COMMAND_PREFIXES.contains(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Stream;

    #[test]
    fn test_lexer_creation() {
        let data = vec![0x25, 0x50, 0x44, 0x46]; // %PDF
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let lexer = Lexer::new(stream);
        assert!(lexer.is_ok());
    }

    #[test]
    fn test_is_whitespace() {
        assert!(Lexer::is_whitespace(0x00)); // NUL
        assert!(Lexer::is_whitespace(0x09)); // TAB
        assert!(Lexer::is_whitespace(0x0A)); // LF
        assert!(Lexer::is_whitespace(0x0C)); // FF
        assert!(Lexer::is_whitespace(0x0D)); // CR
        assert!(Lexer::is_whitespace(0x20)); // SPACE
        assert!(!Lexer::is_whitespace(0x41)); // 'A'
    }

    #[test]
    fn test_is_delimiter() {
        assert!(Lexer::is_delimiter(0x28)); // (
        assert!(Lexer::is_delimiter(0x29)); // )
        assert!(Lexer::is_delimiter(0x3C)); // <
        assert!(Lexer::is_delimiter(0x3E)); // >
        assert!(Lexer::is_delimiter(0x5B)); // [
        assert!(Lexer::is_delimiter(0x5D)); // ]
        assert!(Lexer::is_delimiter(0x2F)); // /
        assert!(Lexer::is_delimiter(0x25)); // %
        assert!(!Lexer::is_delimiter(0x41)); // 'A'
    }

    #[test]
    fn test_eof() {
        let data = vec![];
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();
        let token = lexer.get_object().unwrap();
        assert_eq!(token, Token::EOF);
    }

    #[test]
    fn test_array_tokens() {
        let data = vec![0x5B, 0x20, 0x5D]; // [ ]
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::ArrayStart);
        assert_eq!(lexer.get_object().unwrap(), Token::ArrayEnd);
        assert_eq!(lexer.get_object().unwrap(), Token::EOF);
    }

    #[test]
    fn test_dict_tokens() {
        let data = vec![0x3C, 0x3C, 0x20, 0x3E, 0x3E]; // << >>
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::DictStart);
        assert_eq!(lexer.get_object().unwrap(), Token::DictEnd);
        assert_eq!(lexer.get_object().unwrap(), Token::EOF);
    }

    #[test]
    fn test_skip_comments() {
        let data = vec![
            0x25, 0x20, 0x63, 0x6F, 0x6D, 0x6D, 0x65, 0x6E, 0x74, 0x0A, // % comment\n
            0x5B, // [
        ];
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::ArrayStart);
    }

    #[test]
    fn test_integer() {
        let data = b"123".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(123.0));
    }

    #[test]
    fn test_negative_integer() {
        let data = b"-456".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(-456.0));
    }

    #[test]
    fn test_positive_sign() {
        let data = b"+789".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(789.0));
    }

    #[test]
    fn test_float() {
        let data = b"3.14".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        // Expected value parsed from the same literal text the lexer reads
        // (avoids a bare 3.14 float literal, which trips clippy::approx_const
        // for resembling PI).
        let expected: f64 = "3.14".parse().unwrap();
        assert_eq!(lexer.get_object().unwrap(), Token::Number(expected));
    }

    #[test]
    fn test_float_negative() {
        let data = b"-2.718".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        // Parsed from the same literal text (see test_float note).
        let expected: f64 = "-2.718".parse().unwrap();
        assert_eq!(lexer.get_object().unwrap(), Token::Number(expected));
    }

    #[test]
    fn test_leading_decimal() {
        let data = b".5".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(0.5));
    }

    #[test]
    fn test_scientific_notation() {
        let data = b"1.5e2".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(150.0));
    }

    #[test]
    fn test_scientific_notation_negative_exp() {
        let data = b"3e-2".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(0.03));
    }

    #[test]
    fn test_scientific_notation_uppercase() {
        let data = b"2E3".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(2000.0));
    }

    #[test]
    fn test_double_negative() {
        let data = b"--5".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        // Double negative: first - is sign, second - is ignored
        // Result is still negative (consistent with Adobe Reader/PDF.js)
        assert_eq!(lexer.get_object().unwrap(), Token::Number(-5.0));
    }

    #[test]
    fn test_invalid_number_returns_zero() {
        let data = b"- ".to_vec(); // Just a minus followed by whitespace
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        // Should return 0 (consistent with Adobe Reader)
        assert_eq!(lexer.get_object().unwrap(), Token::Number(0.0));
    }

    #[test]
    fn test_multiple_numbers() {
        let data = b"1 2.5 -3".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(1.0));
        assert_eq!(lexer.get_object().unwrap(), Token::Number(2.5));
        assert_eq!(lexer.get_object().unwrap(), Token::Number(-3.0));
    }

    #[test]
    fn test_simple_string() {
        let data = b"(hello)".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::String(b"hello".to_vec())
        );
    }

    #[test]
    fn test_string_with_spaces() {
        let data = b"(hello world)".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::String(b"hello world".to_vec())
        );
    }

    #[test]
    fn test_nested_parens() {
        let data = b"(hello (nested) world)".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::String(b"hello (nested) world".to_vec())
        );
    }

    #[test]
    fn test_escape_sequences() {
        let data = b"(line1\\nline2\\ttab\\\\backslash)".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::String(b"line1\nline2\ttab\\backslash".to_vec())
        );
    }

    #[test]
    fn test_escaped_parens() {
        let data = b"(\\(\\))".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::String(b"()".to_vec()));
    }

    #[test]
    fn test_octal_escape() {
        let data = b"(\\101\\102\\103)".to_vec(); // ABC in octal
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::String(b"ABC".to_vec()));
    }

    #[test]
    fn test_hex_string() {
        let data = b"<48656c6c6f>".to_vec(); // "Hello" in hex
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::HexString(b"Hello".to_vec())
        );
    }

    #[test]
    fn test_hex_string_uppercase() {
        let data = b"<48454C4C4F>".to_vec(); // "HELLO" in uppercase hex
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::HexString(b"HELLO".to_vec())
        );
    }

    #[test]
    fn test_hex_string_odd_digits() {
        let data = b"<41>".to_vec(); // 'A' - odd number of digits
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::HexString(b"A".to_vec()));
    }

    #[test]
    fn test_hex_string_with_whitespace() {
        let data = b"<48 65 6c 6c 6f>".to_vec(); // "Hello" with spaces
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::HexString(b"Hello".to_vec())
        );
    }

    #[test]
    fn test_simple_name() {
        let data = b"/Type".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Name("Type".to_string()));
    }

    #[test]
    fn test_name_with_hash_escape() {
        let data = b"/My#20Name".to_vec(); // /My Name (space encoded as #20)
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.get_object().unwrap(),
            Token::Name("My Name".to_string())
        );
    }

    #[test]
    fn test_name_with_slash_escape() {
        let data = b"/A#2FB".to_vec(); // /A/B (slash encoded as #2F)
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Name("A/B".to_string()));
    }

    #[test]
    fn test_multiple_names() {
        let data = b"/Type /Font /Name".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Name("Type".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Font".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Name".to_string()));
    }

    #[test]
    fn test_boolean_true() {
        let data = b"true".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Boolean(true));
    }

    #[test]
    fn test_boolean_false() {
        let data = b"false".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Boolean(false));
    }

    #[test]
    fn test_null() {
        let data = b"null".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Null);
    }

    #[test]
    fn test_commands() {
        let data = b"q Q BT ET".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Command("q".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Command("Q".to_string()));
        assert_eq!(
            lexer.get_object().unwrap(),
            Token::Command("BT".to_string())
        );
        assert_eq!(
            lexer.get_object().unwrap(),
            Token::Command("ET".to_string())
        );
    }

    #[test]
    fn test_mixed_tokens() {
        let data = b"<< /Type /Font /Size 12 >>".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::DictStart);
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Type".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Font".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Size".to_string()));
        assert_eq!(lexer.get_object().unwrap(), Token::Number(12.0));
        assert_eq!(lexer.get_object().unwrap(), Token::DictEnd);
    }

    #[test]
    fn test_array_with_mixed_types() {
        let data = b"[1 2.5 /Name (string) true]".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::ArrayStart);
        assert_eq!(lexer.get_object().unwrap(), Token::Number(1.0));
        assert_eq!(lexer.get_object().unwrap(), Token::Number(2.5));
        assert_eq!(lexer.get_object().unwrap(), Token::Name("Name".to_string()));
        assert_eq!(
            lexer.get_object().unwrap(),
            Token::String(b"string".to_vec())
        );
        assert_eq!(lexer.get_object().unwrap(), Token::Boolean(true));
        assert_eq!(lexer.get_object().unwrap(), Token::ArrayEnd);
    }

    #[test]
    fn test_number_with_line_break_after_sign() {
        // Test: "-\r\n205.88" should parse as -205.88
        let data = b"-\r\n205.88".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();
        assert_eq!(lexer.get_object().unwrap(), Token::Number(-205.88));

        // Test: "+\r\n205.88" should parse as 205.88
        let data2 = b"+\r\n205.88".to_vec();
        let stream2 = Box::new(Stream::from_bytes(data2)) as Box<dyn BaseStream>;
        let mut lexer2 = Lexer::new(stream2).unwrap();
        assert_eq!(lexer2.get_object().unwrap(), Token::Number(205.88));
    }

    #[test]
    fn test_single_decimal_or_sign_as_zero() {
        // These should all parse as 0
        let test_cases = vec![
            b".".to_vec(),
            b"-".to_vec(),
            b"+".to_vec(),
            b"-.".to_vec(),
            b"+.".to_vec(),
        ];

        for data in test_cases {
            let stream = Box::new(Stream::from_bytes(data.clone())) as Box<dyn BaseStream>;
            let mut lexer = Lexer::new(stream).unwrap();
            assert_eq!(
                lexer.get_object().unwrap(),
                Token::Number(0.0),
                "Failed for input: {:?}",
                String::from_utf8_lossy(&data)
            );
        }
    }

    #[test]
    fn test_glued_number_and_operator() {
        // "123ET" should parse 123 and leave 'E' as current char
        let data = b"123ET".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::Number(123.0));
        // After reading 123, current_char should be 'E' (0x45)
        assert_eq!(lexer.current_char, 0x45);
    }

    #[test]
    fn test_hex_string_with_spaces_odd_digits() {
        // "<7 0 2 15 5 2 2 2 4 3 2 4>" should handle odd number of hex digits with spaces
        // '7 0 2 15 5 2 2 2 4 3 2 4' -> '70 21 55 22 24 32 40'
        let data = b"<7 0 2 15 5 2 2 2 4 3 2 4>".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        let result = lexer.get_object().unwrap();
        if let Token::HexString(bytes) = result {
            // Expected: 0x70, 0x21, 0x55, 0x22, 0x24, 0x32, 0x40
            assert_eq!(bytes, vec![0x70, 0x21, 0x55, 0x22, 0x24, 0x32, 0x40]);
        } else {
            panic!("Expected HexString, got {:?}", result);
        }
    }

    #[test]
    fn test_escaped_cr_lf_in_string() {
        // "(\101\<CR><LF>\102)" should parse as "AB" (escaped newlines are ignored)
        let data = b"(\\101\\\r\n\\102\\\r\\103\\\n\\104)".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(lexer.get_object().unwrap(), Token::String(b"ABCD".to_vec()));
    }

    #[test]
    fn test_inline_image_data_ignores_ei_without_prefix_boundary() {
        let data = b"abcEI still image data\nEI Q".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();

        assert_eq!(
            lexer.read_inline_image_data().unwrap(),
            b"abcEI still image data".to_vec()
        );
        assert_eq!(lexer.get_object().unwrap(), Token::Command("Q".to_string()));
    }
}

#[cfg(test)]
mod glue_tests {
    use super::*;
    use crate::core::base_stream::BaseStream;
    use crate::core::stream::Stream;

    fn lex_all(data: &[u8]) -> Vec<Token> {
        let stream = Box::new(Stream::from_bytes(data.to_vec())) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new_for_content_stream(stream).unwrap();
        let mut out = Vec::new();
        loop {
            let t = lexer.get_object().unwrap();
            if matches!(t, Token::EOF) {
                break;
            }
            out.push(t);
        }
        out
    }

    #[test]
    fn glued_q_q_splits() {
        // PDFBox stream arrays concatenate without separators (pdfbox/1915).
        let toks = lex_all(b"Qq 30 0 0 30 -20 58 cm qQq re f");
        let cmds: Vec<&str> = toks
            .iter()
            .filter_map(|t| match t {
                Token::Command(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cmds, vec!["Q", "q", "cm", "q", "Q", "q", "re", "f"]);
    }

    #[test]
    fn longer_commands_not_split_early() {
        let toks = lex_all(b"BDC BMC scn SC d0 d1 f* W* B* ET BT");
        let cmds: Vec<&str> = toks
            .iter()
            .filter_map(|t| match t {
                Token::Command(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            cmds,
            vec![
                "BDC", "BMC", "scn", "SC", "d0", "d1", "f*", "W*", "B*", "ET", "BT"
            ]
        );
    }

    #[test]
    fn glued_number_before_operator() {
        let toks = lex_all(b"20cm 1w");
        let repr: Vec<String> = toks.iter().map(|t| format!("{t:?}")).collect();
        assert_eq!(
            repr,
            vec![
                "Number(20.0)",
                "Command(\"cm\")",
                "Number(1.0)",
                "Command(\"w\")"
            ]
        );
    }
}

#[cfg(test)]
mod glue_tests2 {
    use super::*;
    use crate::core::base_stream::BaseStream;
    use crate::core::stream::Stream;

    #[test]
    fn plain_content_stream_tokens() {
        let stream =
            Box::new(Stream::from_bytes(b"10 10 50 50 re f".to_vec())) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new_for_content_stream(stream).unwrap();
        let mut out = Vec::new();
        loop {
            let t = lexer.get_object().unwrap();
            if matches!(t, Token::EOF) {
                break;
            }
            out.push(format!("{t:?}"));
        }
        assert_eq!(
            out,
            vec![
                "Number(10.0)",
                "Number(10.0)",
                "Number(50.0)",
                "Number(50.0)",
                "Command(\"re\")",
                "Command(\"f\")"
            ]
        );
    }
}

#[cfg(test)]
mod object_mode_tests {
    use super::*;
    use crate::core::base_stream::BaseStream;
    use crate::core::stream::Stream;

    /// Object-file keywords must stay whole in the default (non-content)
    /// mode: `s` is a content operator, but `stream`/`startxref` are
    /// file-level keywords — pdf.js passes the opMap only to the
    /// content-stream evaluator's lexer.
    #[test]
    fn object_keywords_not_split() {
        let data = b"stream\nstartxref\n9\n%%EOF".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();
        let mut cmds = Vec::new();
        loop {
            let t = lexer.get_object().unwrap();
            if matches!(t, Token::EOF) {
                break;
            }
            if let Token::Command(c) = t {
                cmds.push(c);
            }
        }
        assert_eq!(cmds, vec!["stream", "startxref"]);
    }
}

#[cfg(test)]
mod ei_validation_tests {
    use super::*;

    #[test]
    fn ei_validation_cases() {
        // Real content after EI: operands then a known command.
        assert!(inline_image_ei_leads_to_known_command(
            b" Q\nq 541.44 0 0 -223.2"
        ));
        assert!(inline_image_ei_leads_to_known_command(b"\nQ q"));
        // Image data: "still" does not decompose into known commands.
        assert!(!inline_image_ei_leads_to_known_command(
            b" still image data\nEI Q"
        ));
        // Glued commands are fine.
        assert!(inline_image_ei_leads_to_known_command(
            b" Qq 1 0 0 1 0 0 cm"
        ));
        // Empty/garbage.
        assert!(!inline_image_ei_leads_to_known_command(
            b"\n\x89\x50\x4e\x47"
        ));
    }
}

#[cfg(test)]
mod stream_eol_tests {
    use super::*;
    use crate::core::base_stream::BaseStream;
    use crate::core::stream::Stream;

    /// CR-only EOL after `stream`: the first DATA byte (0xFF) must survive
    /// the skip-to-next-line (pdfbox/2555's JPEGs start `stream\r\xff\xd8`).
    #[test]
    fn cr_only_eol_preserves_first_data_byte() {
        let data = b"\r\xff\xd8\xffrest".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();
        // Simulate "positioned right after the stream keyword": current_char
        // holds the CR. Consume it like parse_stream does, then check that
        // current_char is the FIRST data byte (not consumed).
        let cr = lexer.get_stream_byte().unwrap();
        assert_eq!(cr, 0x0D);
        // The CR-branch: current_char_is(LF) must be false (it's 0xFF), and
        // nothing else may have consumed it.
        assert!(!lexer.current_char_is(0x0A));
        assert!(lexer.current_char_is(0xFF));
        let first = lexer.get_stream_byte().unwrap();
        assert_eq!(first, 0xFF, "first data byte must be 0xFF, not eaten");
    }

    /// CRLF EOL: the LF must be consumed so data starts cleanly.
    #[test]
    fn crlf_eol_consumes_both() {
        let data = b"\r\n\xff\xd8rest".to_vec();
        let stream = Box::new(Stream::from_bytes(data)) as Box<dyn BaseStream>;
        let mut lexer = Lexer::new(stream).unwrap();
        let cr = lexer.get_stream_byte().unwrap();
        assert_eq!(cr, 0x0D);
        assert!(lexer.current_char_is(0x0A), "current_char should be the LF");
        let lf = lexer.get_stream_byte().unwrap();
        assert_eq!(lf, 0x0A);
        let first = lexer.get_stream_byte().unwrap();
        assert_eq!(first, 0xFF, "data starts after CRLF");
    }
}
