//! The `.lolo` source types and streaming tokenizer: `Span`, `Comment`, `LexError` and `tokenize`, upstream of the parser
//! (orbital-lolo) and of the language-mode renderer here, so no host or sibling keeps a second lexer.
//!
//! Tokens are produced into a `Vec<Token>`, all at once (`tokenize`) or as a reader asks (`LazyTokens`). Every token
//! carries a `Span` so the parser and lower passes can produce
//! `file:line:col` precise errors.


#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Source span for error reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Span {
    pub line: u32,
    pub col: u32,
    pub len: u16,
    pub scope_end: Option<(u32, u32)>,
}

impl Span {
    pub fn new(line: u32, col: u32, len: u16) -> Self {
        Self {
            line,
            col,
            len,
            scope_end: None,
        }
    }

    pub fn dummy() -> Self {
        Self::default()
    }
}

/// A source comment (`;;`, `#`, or `#= … =#`), captured by the lexer as trivia
/// so the formatter can re-emit it. `line` is the 1-based source line; `text` is
/// the verbatim comment text starting at its marker (leading indentation is
/// dropped — the formatter re-indents).
#[derive(Debug, Clone)]
pub struct Comment {
    pub line: u32,
    pub text: String,
}

/// Lexer error.
#[derive(Debug, Clone, Error)]
pub enum LexError {
    #[error("unexpected character {ch:?} at {line}:{col}")]
    UnexpectedChar { ch: char, line: u32, col: u32 },

    #[error("unterminated string starting at {line}:{col}")]
    UnterminatedString { line: u32, col: u32 },

    #[error("invalid string escape sequence \\{ch} at {line}:{col}")]
    InvalidEscape { ch: char, line: u32, col: u32 },

    #[error("invalid unicode escape at {line}:{col}: {reason}")]
    InvalidUnicodeEscape { reason: String, line: u32, col: u32 },

    #[error("invalid number {value:?} at {line}:{col}")]
    InvalidNumber { value: String, line: u32, col: u32 },

    #[error("ELOLO_INTEGER_INEXACT: the integer {value} at {line}:{col} is beyond ±9007199254740991, so no host holds it exactly and a JavaScript host cannot read it; write it as a decimal ({value}.0) if an approximate number is meant")]
    InexactInteger { value: String, line: u32, col: u32 },

    #[error("unterminated block comment starting at {line}:{col}")]
    UnterminatedBlockComment { line: u32, col: u32 },
}

impl LexError {
    pub fn span(&self) -> Span {
        match self {
            LexError::UnexpectedChar { line, col, .. }
            | LexError::UnterminatedString { line, col }
            | LexError::InvalidEscape { line, col, .. }
            | LexError::InvalidUnicodeEscape { line, col, .. }
            | LexError::InvalidNumber { line, col, .. }
            | LexError::InexactInteger { line, col, .. }
            | LexError::UnterminatedBlockComment { line, col } => Span::new(*line, *col, 1),
        }
    }
}

/// Human-readable teaching hint for the most common lexer mistakes.
/// Returns `(suggestion, fix_guidance)`.
pub fn lex_hint(error: &LexError) -> (Option<String>, Option<String>) {
    match error {
        LexError::UnexpectedChar { ch: ';', .. } => (
            Some("a single `;` is not valid — `.lolo` comments are `;;` (double semicolon)".to_string()),
            Some("write `;; comment`, or remove the stray `;`".to_string()),
        ),
        LexError::UnexpectedChar { ch: '\'', .. } => (
            Some("strings are double-quoted in `.lolo` — `'` is not a valid quote".to_string()),
            Some("replace '…' with \"…\"".to_string()),
        ),
        // ```lolo fences written INTO the file (run 36: gpt-oss wrapped
        // the whole draft in a markdown code block).
        LexError::UnexpectedChar { ch: '`', .. } => (
            Some("`` ` `` has no meaning in `.lolo` — this usually means a markdown code fence (```) was written into the file; the file must contain raw source only".to_string()),
            Some("delete the ``` fence lines (and any prose around them) so the file starts directly with `orbital`/`app`".to_string()),
        ),
        // Inline prose annotation after a declaration (run 39: granite wrote
        // `date : date! – day of the review activity` — the dash starts free
        // text the lexer cannot read).
        LexError::UnexpectedChar { ch: '–' | '—', .. } => (
            Some("a dash starting free text — inline commentary is not part of the syntax; prose after a declaration must be a `;;` comment".to_string()),
            Some("replace the dash with `;;` (comments run to end of line) or delete the trailing prose".to_string()),
        ),
        LexError::UnexpectedChar { ch: '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}', .. } => (
            Some("a curly “smart” quote — `.lolo` strings use straight double quotes only".to_string()),
            Some("replace the curly quote with a straight `\"` (and apostrophes in prose belong inside a double-quoted string or a `;;` comment)".to_string()),
        ),
        LexError::InvalidEscape { ch, .. } => (
            Some(format!("`\\{ch}` is not a valid string escape — `.lolo` supports only `\\\"`, `\\\\`, `\\/`, `\\n`, `\\t`, `\\r`, `\\.` and `\\u{{H}}`")),
            Some("write the character directly in the string (files are UTF-8), or `\\u{H}` with its hex code point".to_string()),
        ),
        LexError::InvalidUnicodeEscape { .. } => (
            Some("a unicode escape is `\\u{H}` to `\\u{HHHHHH}` — 1 to 6 hex digits naming a Unicode scalar value (not U+D800..U+DFFF, at most U+10FFFF)".to_string()),
            Some("write e.g. `\\u{1F}`, `\\u{0}` or `\\u{1F600}`".to_string()),
        ),
        _ => (None, None),
    }
}

/// The largest integer magnitude every host holds exactly (2^53 - 1, a JavaScript host's `Number.MAX_SAFE_INTEGER`).
const MAX_EXACT_INTEGER: u64 = 9_007_199_254_740_991;

pub fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

pub fn is_sigil_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

pub fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '/' || c == '-'
}

/// One token in the source. Owned strings keep the lexer simple — `.lolo`
/// files are tiny by codegen standards.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// Token kinds. Ordering is alphabetical inside each group for grep-ability.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // ----- Punctuation -----
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Colon,
    /// `::` — used above declarations to apply a named type annotation
    /// (`entity Patient :: Auditable`). Emitted as a single token for
    /// unambiguous parsing; see the `:` lexer arm which looks ahead one char.
    DoubleColon,
    Comma,
    Pipe,
    /// `->` or `→`
    Arrow,
    /// `--EVENT-->` is split by the parser; the lexer just produces `--`
    /// before identifiers and `-->` after.
    DashDash,
    DashArrow,
    /// `→` (Unicode arrow)
    UnicodeArrow,
    Bang,
    Question,
    Dot,
    Equals,
    /// `=` followed by no other char (we always emit `Equals` here, the
    /// parser handles `==` from inside an s-expression).
    Star,
    Plus,
    Slash,
    /// `&` — type-composition operator. Used in `type T = A & B` to compose
    /// two shape aliases of the same kind.
    Ampersand,
    /// `@(` — start of an inline trait reference (sugar). Pairs with a trailing
    /// `)`. The body between is `Alias.traits.Upstream [-> Entity] { … }`,
    /// identical to a `trait Name = …` reference body. Desugared by the
    /// lowerer into a synthesized `trait` declaration + an `@trait.<Name>` ref.
    AtParen,

    // ----- Atoms -----
    Identifier(String),
    /// `$MOUNT`: a kernel lifecycle event name, `$` included. Only a listens head takes one.
    Lifecycle(String),
    /// `@field`, `@entity.field`, `@now`, `@state`, `@payload.x`, `@EntityName.field`.
    Sigil(String),
    /// `?field`, `?` (bare), `?field.sub`. Lexed identically to a sigil but
    /// with a different prefix so the parser can distinguish.
    PayloadSigil(String),
    String(String),
    Integer(i64),
    Number(f64),
    Boolean(bool),
    Null,

    // ----- Layout -----
    Newline,
    Eof,
}

/// Tokenize a `.lolo` source string. Returns the full token vector or the
/// first lex error. Comments are dropped (see `tokenize_with_comments` to keep
/// them as trivia for the formatter).
pub fn tokenize(source: &str) -> Result<Vec<Token>, LexError> {
    Ok(tokenize_with_comments(source)?.0)
}

/// Like `tokenize`, but also returns the source comments (in source order) as
/// trivia so the formatter can re-emit them.
pub fn tokenize_with_comments(source: &str) -> Result<(Vec<Token>, Vec<Comment>), LexError> {
    let mut lexer = Lexer::new(std::borrow::Cow::Borrowed(source));
    lexer.run()?;
    Ok((lexer.tokens, lexer.comments))
}

/// A token of the tolerant stream, with byte offsets into the source (see [`lex_tolerant`]).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoloToken {
    pub kind: LoloTokenKind,
    /// Byte offset into the source.
    pub start: usize,
    /// Exclusive end byte offset.
    pub end: usize,
    /// The word for an identifier or literal, the name without `@`/`?` for a sigil, the raw slice otherwise.
    pub text: String,
    /// Byte offset at which `text` starts (differs from `start` for sigils).
    pub text_start: usize,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoloTokenKind {
    Comment,
    String,
    Number,
    Identifier,
    Literal,
    Sigil,
    PayloadSigil,
    Punct,
}

/// The same scanner as `tokenize`, in tolerant mode, for tools that render source they did not author (an editor buffer
/// mid-keystroke, a docs fence): it never fails, keeps comments as tokens and carries byte spans, so a caller splices
/// replacement text into the original source. Layout (`Newline`, `Eof`) is dropped.
pub fn lex_tolerant(source: &str) -> Vec<LoloToken> {
    let mut lexer = Lexer::new(std::borrow::Cow::Borrowed(source));
    lexer.tolerant = true;
    let mut out = Vec::new();
    loop {
        let start = lexer.pos;
        let (tokens_before, comments_before) = (lexer.tokens.len(), lexer.comments.len());
        let more = lexer.step().unwrap_or(false);
        let end = lexer.pos;
        if lexer.comments.len() > comments_before {
            out.push(LoloToken { kind: LoloTokenKind::Comment, start, end, text: source[start..end].to_string(), text_start: start });
        }
        for token in &lexer.tokens[tokens_before..] {
            let raw = &source[start..end];
            let (kind, text, text_start) = match &token.kind {
                TokenKind::Newline | TokenKind::Eof => continue,
                TokenKind::String(_) => (LoloTokenKind::String, raw, start),
                TokenKind::Integer(_) | TokenKind::Number(_) => (LoloTokenKind::Number, raw, start),
                TokenKind::Boolean(_) | TokenKind::Null => (LoloTokenKind::Literal, raw, start),
                TokenKind::Identifier(_) | TokenKind::Lifecycle(_) => (LoloTokenKind::Identifier, raw, start),
                TokenKind::Sigil(_) => (LoloTokenKind::Sigil, &raw[1..], start + 1),
                TokenKind::PayloadSigil(_) => (LoloTokenKind::PayloadSigil, &raw[1..], start + 1),
                _ => (LoloTokenKind::Punct, raw, start),
            };
            out.push(LoloToken { kind, start, end, text: text.to_string(), text_start });
        }
        lexer.tokens.clear();
        if !more {
            break;
        }
    }
    out
}

/// A source lexed only as far as its reader asks (G-ORBITAL-CLI-005: a header read never lexes the body).
pub struct LazyTokens {
    lexer: Lexer<'static>,
}

impl LazyTokens {
    pub fn new(source: &str) -> Self {
        Self { lexer: Lexer::new(std::borrow::Cow::Owned(source.to_owned())) }
    }

    /// Lex into `tokens` until it holds `len` tokens or the source has ended (its `Eof` pushed).
    pub fn fill(&mut self, tokens: &mut Vec<Token>, len: usize) -> Result<(), LexError> {
        while tokens.len() < len && !self.lexer.done {
            self.lexer.step()?;
            if let Some(last) = self.lexer.tokens.last() {
                self.lexer.drained_newline = matches!(last.kind, TokenKind::Newline);
            }
            tokens.append(&mut self.lexer.tokens);
        }
        Ok(())
    }

    pub fn done(&self) -> bool {
        self.lexer.done
    }

    /// Where lexing stopped, as a zero-length span.
    pub fn here(&self) -> Span {
        Span::new(self.lexer.line, self.lexer.col, 0)
    }
}

struct Lexer<'a> {
    src: std::borrow::Cow<'a, str>,
    /// Byte offset into `src`.
    pos: usize,
    /// Characters consumed so far.
    read: usize,
    line: u32,
    col: u32,
    tokens: Vec<Token>,
    comments: Vec<Comment>,
    done: bool,
    /// Whether the last token handed out of `tokens` was a `Newline` (newline runs collapse across a hand-off).
    drained_newline: bool,
    /// Tolerant mode never errors: an unterminated string or block comment runs to the end of input, a bad escape or
    /// number is kept as written, a stray character becomes a `Dot` token. The strict mode (the parser's) reports each.
    tolerant: bool,
}

impl<'a> Lexer<'a> {
    fn new(src: std::borrow::Cow<'a, str>) -> Self {
        Self {
            src,
            pos: 0,
            read: 0,
            line: 1,
            col: 1,
            tokens: Vec::new(),
            comments: Vec::new(),
            done: false,
            drained_newline: false,
            tolerant: false,
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_n(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        self.read += 1;
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn run(&mut self) -> Result<(), LexError> {
        while self.step()? {}
        Ok(())
    }

    /// One lexeme: whitespace, a comment or a token; false once the source has ended and `Eof` is pushed.
    fn step(&mut self) -> Result<bool, LexError> {
        if let Some(c) = self.peek() {
            let line = self.line;
            let col = self.col;
            match c {
                ' ' | '\t' | '\r' => {
                    self.advance();
                }
                '\n' => {
                    self.advance();
                    // Collapse runs of newlines into a single Newline token —
                    // the parser uses newlines as statement separators.
                    let after_newline = match self.tokens.last() {
                        Some(t) => matches!(t.kind, TokenKind::Newline),
                        None => self.drained_newline,
                    };
                    if !after_newline {
                        self.tokens.push(Token {
                            kind: TokenKind::Newline,
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                '#' => {
                    // `#` line comment, or `#= ... =#` block comment.
                    if self.peek_n(1) == Some('=') {
                        self.lex_block_comment()?;
                    } else {
                        self.skip_line_comment();
                    }
                }
                ';' if self.peek_n(1) == Some(';') => {
                    // `;;` line comment (legacy/Lisp style).
                    self.skip_line_comment();
                }
                '(' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::LParen,
                        span: Span::new(line, col, 1),
                    });
                }
                ')' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::RParen,
                        span: Span::new(line, col, 1),
                    });
                }
                '[' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::LBracket,
                        span: Span::new(line, col, 1),
                    });
                }
                ']' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::RBracket,
                        span: Span::new(line, col, 1),
                    });
                }
                '{' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::LBrace,
                        span: Span::new(line, col, 1),
                    });
                }
                '}' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::RBrace,
                        span: Span::new(line, col, 1),
                    });
                }
                ':' => {
                    self.advance();
                    if self.peek() == Some(':') {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::DoubleColon,
                            span: Span::new(line, col, 2),
                        });
                    } else {
                        self.tokens.push(Token {
                            kind: TokenKind::Colon,
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                ',' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Comma,
                        span: Span::new(line, col, 1),
                    });
                }
                '|' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Pipe,
                        span: Span::new(line, col, 1),
                    });
                }
                '&' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Ampersand,
                        span: Span::new(line, col, 1),
                    });
                }
                '!' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier("!=".to_string()),
                            span: Span::new(line, col, 2),
                        });
                    } else {
                        self.tokens.push(Token {
                            kind: TokenKind::Bang,
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                '?' => {
                    // `?` could be the bare payload sigil or `?field`.
                    self.advance();
                    if let Some(ch) = self.peek() {
                        if is_ident_start(ch) {
                            let name = self.read_dotted_ident();
                            self.tokens.push(Token {
                                kind: TokenKind::PayloadSigil(name.clone()),
                                span: Span::new(line, col, name.chars().count() as u16 + 1),
                            });
                            return Ok(true);
                        }
                    }
                    self.tokens.push(Token {
                        kind: TokenKind::PayloadSigil(String::new()),
                        span: Span::new(line, col, 1),
                    });
                }
                '@' => {
                    self.advance();
                    // `@(` — inline trait-reference sugar. Emit a dedicated
                    // token so the expression parser can hoist the body.
                    if self.peek() == Some('(') {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::AtParen,
                            span: Span::new(line, col, 2),
                        });
                        return Ok(true);
                    }
                    let name = self.read_dotted_ident();
                    self.tokens.push(Token {
                        kind: TokenKind::Sigil(name.clone()),
                        span: Span::new(line, col, name.chars().count() as u16 + 1),
                    });
                }
                '"' => {
                    let start = self.read;
                    let s = self.lex_string()?;
                    let len = (self.read - start) as u16;
                    self.tokens.push(Token {
                        kind: TokenKind::String(s),
                        span: Span::new(line, col, len),
                    });
                }
                '-' => {
                    // `->`, `--->`, `--`, `--EVENT-->`, or negative number.
                    if self.peek_n(1) == Some('>') {
                        self.advance();
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Arrow,
                            span: Span::new(line, col, 2),
                        });
                    } else if self.peek_n(1) == Some('-') {
                        // `--` (event arrow start) — emit DashDash; parser
                        // will look ahead for an event name.
                        self.advance();
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::DashDash,
                            span: Span::new(line, col, 2),
                        });
                    } else if let Some(d) = self.peek_n(1) {
                        if d.is_ascii_digit() {
                            self.advance();
                            self.lex_number(line, col, true)?;
                            return Ok(true);
                        }
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier("-".to_string()),
                            span: Span::new(line, col, 1),
                        });
                    } else {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier("-".to_string()),
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                '→' => {
                    // Unicode arrow.
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::UnicodeArrow,
                        span: Span::new(line, col, 1),
                    });
                }
                '=' => {
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier("==".to_string()),
                            span: Span::new(line, col, 2),
                        });
                    } else {
                        self.tokens.push(Token {
                            kind: TokenKind::Equals,
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                '+' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Identifier("+".to_string()),
                        span: Span::new(line, col, 1),
                    });
                }
                '*' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Identifier("*".to_string()),
                        span: Span::new(line, col, 1),
                    });
                }
                '/' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Identifier("/".to_string()),
                        span: Span::new(line, col, 1),
                    });
                }
                '%' => {
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Identifier("%".to_string()),
                        span: Span::new(line, col, 1),
                    });
                }
                '<' | '>' => {
                    let first = c;
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier(format!("{first}=")),
                            span: Span::new(line, col, 2),
                        });
                    } else {
                        self.tokens.push(Token {
                            kind: TokenKind::Identifier(first.to_string()),
                            span: Span::new(line, col, 1),
                        });
                    }
                }
                '0'..='9' => {
                    self.lex_number(line, col, false)?;
                }
                '.' => {
                    // Bare `.` outside sigils. Used for dotted reference paths
                    // like `Modal.traits.ModalRecordModal` and `Source.EVENT`
                    // listen sources. The parser combines adjacent
                    // `Identifier Dot Identifier` runs into one dotted name.
                    self.advance();
                    self.tokens.push(Token {
                        kind: TokenKind::Dot,
                        span: Span::new(line, col, 1),
                    });
                }
                _ if is_ident_start(c) => {
                    self.lex_identifier_or_keyword(line, col);
                }
                '$' if self.peek_n(1).is_some_and(is_ident_start) => {
                    self.advance();
                    let mut buf = String::from("$");
                    while let Some(c) = self.peek() {
                        if c.is_alphanumeric() || c == '_' {
                            buf.push(c);
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    let len = buf.chars().count() as u16;
                    self.tokens.push(Token {
                        kind: TokenKind::Lifecycle(buf),
                        span: Span::new(line, col, len),
                    });
                }
                _ if self.tolerant => {
                    self.advance();
                    self.tokens.push(Token { kind: TokenKind::Dot, span: Span::new(line, col, 1) });
                }
                _ => {
                    return Err(LexError::UnexpectedChar {
                        ch: c,
                        line: self.line,
                        col: self.col,
                    });
                }
            }
        } else {
            if !self.done {
                self.done = true;
                self.tokens.push(Token {
                    kind: TokenKind::Eof,
                    span: Span::new(self.line, self.col, 0),
                });
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn skip_line_comment(&mut self) {
        let line = self.line;
        let mut text = String::new();
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            text.push(c);
            self.advance();
        }
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            self.comments.push(Comment {
                line,
                text: trimmed.to_string(),
            });
        }
    }

    fn lex_block_comment(&mut self) -> Result<(), LexError> {
        let line = self.line;
        let col = self.col;
        let mut text = String::from("#=");
        // Consume `#=`.
        self.advance();
        self.advance();
        loop {
            match self.peek() {
                Some('=') if self.peek_n(1) == Some('#') => {
                    self.advance();
                    self.advance();
                    text.push_str("=#");
                    self.comments.push(Comment { line, text });
                    return Ok(());
                }
                Some(c) => {
                    text.push(c);
                    self.advance();
                }
                None if self.tolerant => {
                    self.comments.push(Comment { line, text });
                    return Ok(());
                }
                None => {
                    return Err(LexError::UnterminatedBlockComment { line, col });
                }
            }
        }
    }

    fn read_dotted_ident(&mut self) -> String {
        let mut buf = String::new();
        while let Some(c) = self.peek() {
            if is_sigil_continue(c) {
                buf.push(c);
                self.advance();
            } else {
                break;
            }
        }
        buf
    }

    fn lex_string(&mut self) -> Result<String, LexError> {
        let line = self.line;
        let col = self.col;
        // Consume opening quote.
        self.advance();
        let mut buf = String::new();
        loop {
            match self.peek() {
                Some('"') => {
                    self.advance();
                    return Ok(buf);
                }
                Some('\\') => {
                    self.advance();
                    let escape_line = self.line;
                    let escape_col = self.col;
                    match self.advance() {
                        Some('n') => buf.push('\n'),
                        Some('t') => buf.push('\t'),
                        Some('r') => buf.push('\r'),
                        Some('"') => buf.push('"'),
                        Some('\\') => buf.push('\\'),
                        Some('/') => buf.push('/'),
                        // `\.` stays backslash-dot: the path splitter reads it as a literal dot (`"http\.method"`).
                        Some('.') => buf.push_str("\\."),
                        Some('u') => match self.lex_unicode_escape(escape_line, escape_col) {
                            Ok(ch) => buf.push(ch),
                            Err(_) if self.tolerant => {}
                            Err(error) => return Err(error),
                        },
                        Some(c) if self.tolerant => buf.push(c),
                        Some(c) => {
                            return Err(LexError::InvalidEscape {
                                ch: c,
                                line: escape_line,
                                col: escape_col,
                            })
                        }
                        None if self.tolerant => return Ok(buf),
                        None => return Err(LexError::UnterminatedString { line, col }),
                    }
                }
                Some(c) => {
                    buf.push(c);
                    self.advance();
                }
                None if self.tolerant => return Ok(buf),
                None => return Err(LexError::UnterminatedString { line, col }),
            }
        }
    }

    /// The `{H..H}` after `\u` in a string: 1 to 6 hex digits naming a Unicode scalar value.
    fn lex_unicode_escape(&mut self, line: u32, col: u32) -> Result<char, LexError> {
        let bad = |reason: &str| LexError::InvalidUnicodeEscape {
            reason: reason.to_string(),
            line,
            col,
        };
        if self.peek() != Some('{') {
            return Err(bad("`\\u` must be followed by `{`, as in `\\u{1F}`"));
        }
        self.advance();
        let mut digits = String::new();
        loop {
            match self.peek() {
                Some('}') => {
                    self.advance();
                    break;
                }
                Some(c) if c.is_ascii_hexdigit() => {
                    digits.push(c);
                    self.advance();
                }
                Some(c) if c != '"' && c != '\n' => {
                    return Err(bad(&format!("`{c}` is not a hex digit")));
                }
                _ => return Err(bad("missing the closing `}`")),
            }
        }
        if digits.is_empty() {
            return Err(bad("no hex digits between `{` and `}`"));
        }
        if digits.len() > 6 {
            return Err(bad(&format!("`{digits}` has more than 6 hex digits")));
        }
        let code = u32::from_str_radix(&digits, 16).map_err(|_| bad("not a hex number"))?;
        char::from_u32(code).ok_or_else(|| {
            bad(&format!("U+{code:X} is not a Unicode scalar value (surrogates U+D800..U+DFFF and values above U+10FFFF are refused)"))
        })
    }

    fn lex_number(&mut self, line: u32, col: u32, negative: bool) -> Result<(), LexError> {
        let mut buf = String::new();
        if negative {
            buf.push('-');
        }
        let mut has_dot = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                buf.push(c);
                self.advance();
            } else if c == '.' && !has_dot && self.peek_n(1).is_some_and(|d| d.is_ascii_digit()) {
                has_dot = true;
                buf.push('.');
                self.advance();
            } else {
                break;
            }
        }
        if has_dot {
            let value: f64 = buf.parse().map_err(|_| LexError::InvalidNumber {
                value: buf.clone(),
                line,
                col,
            })?;
            // A zero literal has no sign (integer zero already has none).
            let value = if value == 0.0 { 0.0 } else { value };
            self.tokens.push(Token {
                kind: TokenKind::Number(value),
                span: Span::new(line, col, buf.len() as u16),
            });
        } else {
            let parsed: Result<i64, _> = buf.parse();
            if self.tolerant && !parsed.as_ref().is_ok_and(|v| v.unsigned_abs() <= MAX_EXACT_INTEGER) {
                let value: f64 = buf.parse().unwrap_or(0.0);
                self.tokens.push(Token { kind: TokenKind::Number(value), span: Span::new(line, col, buf.len() as u16) });
                return Ok(());
            }
            let value: i64 = parsed.map_err(|_| LexError::InvalidNumber {
                value: buf.clone(),
                line,
                col,
            })?;
            if value.unsigned_abs() > MAX_EXACT_INTEGER {
                return Err(LexError::InexactInteger { value: buf, line, col });
            }
            self.tokens.push(Token {
                kind: TokenKind::Integer(value),
                span: Span::new(line, col, buf.len() as u16),
            });
        }
        Ok(())
    }

    fn lex_identifier_or_keyword(&mut self, line: u32, col: u32) {
        let mut buf = String::new();
        while let Some(c) = self.peek() {
            if is_ident_continue(c) {
                buf.push(c);
                self.advance();
            } else {
                break;
            }
        }
        let len = buf.chars().count() as u16;
        let kind = match buf.as_str() {
            "true" => TokenKind::Boolean(true),
            "false" => TokenKind::Boolean(false),
            "null" => TokenKind::Null,
            _ => TokenKind::Identifier(buf),
        };
        self.tokens.push(Token {
            kind,
            span: Span::new(line, col, len),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        tokenize(src)
            .unwrap()
            .into_iter()
            .map(|t| t.kind)
            .filter(|k| !matches!(k, TokenKind::Newline | TokenKind::Eof))
            .collect()
    }

    #[test]
    fn tolerant_lex_never_fails_and_carries_byte_spans() {
        let unterminated = lex_tolerant("x \"abc");
        assert_eq!(unterminated.last().map(|t| (t.kind, t.text.as_str())), Some((LoloTokenKind::String, "\"abc")));
        let source = ";; c\n(set @entity.title 5)";
        let tokens = lex_tolerant(source);
        assert_eq!(tokens[0].kind, LoloTokenKind::Comment);
        let sigil = tokens.iter().find(|t| t.kind == LoloTokenKind::Sigil).unwrap();
        assert_eq!((sigil.text.as_str(), &source[sigil.start..sigil.end]), ("entity.title", "@entity.title"));
        assert_eq!(&source[sigil.text_start..sigil.end], "entity.title");
        assert_eq!(lex_tolerant("a ` b").iter().filter(|t| t.kind == LoloTokenKind::Punct).count(), 1);
    }

    #[test]
    fn lex_punct() {
        assert_eq!(
            kinds("(){}[]:,|"),
            vec![
                TokenKind::LParen,
                TokenKind::RParen,
                TokenKind::LBrace,
                TokenKind::RBrace,
                TokenKind::LBracket,
                TokenKind::RBracket,
                TokenKind::Colon,
                TokenKind::Comma,
                TokenKind::Pipe,
            ]
        );
    }

    #[test]
    fn lex_keywords() {
        let toks = kinds("orbital entity trait state event from to emits");
        for t in &toks {
            assert!(matches!(t, TokenKind::Identifier(_)));
        }
    }

    #[test]
    fn lex_identifier() {
        assert_eq!(
            kinds("Order foo_bar baz-qux"),
            vec![
                TokenKind::Identifier("Order".to_string()),
                TokenKind::Identifier("foo_bar".to_string()),
                TokenKind::Identifier("baz-qux".to_string()),
            ]
        );
    }

    #[test]
    fn lex_namespaced_identifier() {
        assert_eq!(
            kinds("array/map math/clamp behavior/compose"),
            vec![
                TokenKind::Identifier("array/map".to_string()),
                TokenKind::Identifier("math/clamp".to_string()),
                TokenKind::Identifier("behavior/compose".to_string()),
            ]
        );
    }

    #[test]
    fn lex_sigil_self() {
        assert_eq!(
            kinds("@field @nested.path"),
            vec![
                TokenKind::Sigil("field".to_string()),
                TokenKind::Sigil("nested.path".to_string()),
            ]
        );
    }

    #[test]
    fn lex_payload_sigil() {
        assert_eq!(
            kinds("?id ?data.email"),
            vec![
                TokenKind::PayloadSigil("id".to_string()),
                TokenKind::PayloadSigil("data.email".to_string()),
            ]
        );
    }

    #[test]
    fn lex_string() {
        assert_eq!(
            kinds(r#""hello" "with\nesc" "quote\"""#),
            vec![
                TokenKind::String("hello".to_string()),
                TokenKind::String("with\nesc".to_string()),
                TokenKind::String("quote\"".to_string()),
            ]
        );
    }

    #[test]
    fn a_string_that_spans_lines_lexes_with_its_own_length() {
        let tokens = tokenize("x \"two\nlines\" y").expect("lexes");
        let string = tokens.iter().find(|t| matches!(t.kind, TokenKind::String(_))).expect("a string");
        assert_eq!(string.kind, TokenKind::String("two\nlines".to_string()));
        assert_eq!(string.span.len, 11);
    }

    #[test]
    fn unicode_identifier_span_length_uses_the_column_unit() {
        let tokens = tokenize("čelo next").unwrap();
        assert_eq!(tokens[0].span, Span::new(1, 1, 4));
        assert_eq!(tokens[1].span, Span::new(1, 6, 4));
    }

    #[test]
    fn lex_number_int() {
        assert_eq!(
            kinds("42 -7 0"),
            vec![
                TokenKind::Integer(42),
                TokenKind::Integer(-7),
                TokenKind::Integer(0),
            ]
        );
    }

    #[test]
    fn lex_number_float() {
        assert_eq!(
            kinds("2.5 -0.5"),
            vec![TokenKind::Number(2.5), TokenKind::Number(-0.5)]
        );
    }

    #[test]
    fn a_zero_literal_has_no_sign_and_other_negatives_keep_theirs() {
        let zeros = kinds("-0 -0.0");
        assert_eq!(zeros[0], TokenKind::Integer(0));
        assert!(matches!(zeros[1], TokenKind::Number(n) if n.to_bits() == 0.0f64.to_bits()), "{:?}", zeros[1]);
        assert_eq!(kinds("-1 -0.5"), vec![TokenKind::Integer(-1), TokenKind::Number(-0.5)]);
    }

    #[test]
    fn lex_bool_null() {
        assert_eq!(
            kinds("true false null"),
            vec![
                TokenKind::Boolean(true),
                TokenKind::Boolean(false),
                TokenKind::Null
            ]
        );
    }

    #[test]
    fn lex_arrow() {
        assert_eq!(
            kinds("-> →"),
            vec![TokenKind::Arrow, TokenKind::UnicodeArrow]
        );
    }

    #[test]
    fn lex_comparison() {
        assert_eq!(
            kinds("== != < > <= >="),
            vec![
                TokenKind::Identifier("==".to_string()),
                TokenKind::Identifier("!=".to_string()),
                TokenKind::Identifier("<".to_string()),
                TokenKind::Identifier(">".to_string()),
                TokenKind::Identifier("<=".to_string()),
                TokenKind::Identifier(">=".to_string()),
            ]
        );
    }

    #[test]
    fn lex_arithmetic() {
        assert_eq!(
            kinds("+ - * / %"),
            vec![
                TokenKind::Identifier("+".to_string()),
                TokenKind::Identifier("-".to_string()),
                TokenKind::Identifier("*".to_string()),
                TokenKind::Identifier("/".to_string()),
                TokenKind::Identifier("%".to_string()),
            ]
        );
    }

    #[test]
    fn lex_line_comment_hash() {
        assert_eq!(
            kinds("# this is a comment\nfoo"),
            vec![TokenKind::Identifier("foo".to_string())]
        );
    }

    #[test]
    fn lex_line_comment_double_semi() {
        assert_eq!(
            kinds(";; lisp comment\nbar"),
            vec![TokenKind::Identifier("bar".to_string())]
        );
    }

    #[test]
    fn lex_block_comment() {
        assert_eq!(
            kinds("#= multi\nline =# foo"),
            vec![TokenKind::Identifier("foo".to_string())]
        );
    }

    #[test]
    fn lex_simple_sexpr() {
        let toks = kinds("(set @hp 100)");
        assert_eq!(
            toks,
            vec![
                TokenKind::LParen,
                TokenKind::Identifier("set".to_string()),
                TokenKind::Sigil("hp".to_string()),
                TokenKind::Integer(100),
                TokenKind::RParen,
            ]
        );
    }

    #[test]
    fn lex_nested_sexpr() {
        let toks = kinds("(>= @balance ?amount)");
        assert_eq!(
            toks,
            vec![
                TokenKind::LParen,
                TokenKind::Identifier(">=".to_string()),
                TokenKind::Sigil("balance".to_string()),
                TokenKind::PayloadSigil("amount".to_string()),
                TokenKind::RParen,
            ]
        );
    }

    #[test]
    fn lex_object_literal() {
        let toks = kinds("{ a: 1, b: \"x\" }");
        assert_eq!(
            toks,
            vec![
                TokenKind::LBrace,
                TokenKind::Identifier("a".to_string()),
                TokenKind::Colon,
                TokenKind::Integer(1),
                TokenKind::Comma,
                TokenKind::Identifier("b".to_string()),
                TokenKind::Colon,
                TokenKind::String("x".to_string()),
                TokenKind::RBrace,
            ]
        );
    }

    #[test]
    fn lex_array_literal() {
        let toks = kinds("[ 1, 2, 3 ]");
        assert_eq!(
            toks,
            vec![
                TokenKind::LBracket,
                TokenKind::Integer(1),
                TokenKind::Comma,
                TokenKind::Integer(2),
                TokenKind::Comma,
                TokenKind::Integer(3),
                TokenKind::RBracket,
            ]
        );
    }

    #[test]
    fn lex_state_block() {
        let toks = kinds("state pending\n  CONFIRM -> confirmed");
        assert_eq!(
            toks,
            vec![
                TokenKind::Identifier("state".to_string()),
                TokenKind::Identifier("pending".to_string()),
                TokenKind::Identifier("CONFIRM".to_string()),
                TokenKind::Arrow,
                TokenKind::Identifier("confirmed".to_string()),
            ]
        );
    }

    #[test]
    fn lex_required_field() {
        let toks = kinds("id : string!");
        assert_eq!(
            toks,
            vec![
                TokenKind::Identifier("id".to_string()),
                TokenKind::Colon,
                TokenKind::Identifier("string".to_string()),
                TokenKind::Bang,
            ]
        );
    }

    #[test]
    fn lex_unexpected_char() {
        assert!(matches!(
            tokenize("foo $ bar"),
            Err(LexError::UnexpectedChar { ch: '$', .. })
        ));
    }

    #[test]
    fn lex_double_colon() {
        assert_eq!(
            kinds("entity Patient :: Auditable"),
            vec![
                TokenKind::Identifier("entity".to_string()),
                TokenKind::Identifier("Patient".to_string()),
                TokenKind::DoubleColon,
                TokenKind::Identifier("Auditable".to_string()),
            ]
        );
    }

    #[test]
    fn lex_single_colon_unchanged() {
        // Single `:` must keep lexing as `Colon` so existing grammar
        // (`field : type`, object literals) is untouched.
        assert_eq!(
            kinds("id : string!"),
            vec![
                TokenKind::Identifier("id".to_string()),
                TokenKind::Colon,
                TokenKind::Identifier("string".to_string()),
                TokenKind::Bang,
            ]
        );
    }

    #[test]
    fn lex_ampersand() {
        assert_eq!(
            kinds("type Patient = Auditable & Entity"),
            vec![
                TokenKind::Identifier("type".to_string()),
                TokenKind::Identifier("Patient".to_string()),
                TokenKind::Equals,
                TokenKind::Identifier("Auditable".to_string()),
                TokenKind::Ampersand,
                TokenKind::Identifier("Entity".to_string()),
            ]
        );
    }

    #[test]
    fn lex_unterminated_string() {
        assert!(matches!(
            tokenize("\"unterminated"),
            Err(LexError::UnterminatedString { .. })
        ));
    }

    fn string_of(src: &str) -> Result<String, LexError> {
        tokenize(src).map(|ts| {
            ts.into_iter()
                .find_map(|t| match t.kind {
                    TokenKind::String(s) => Some(s),
                    _ => None,
                })
                .expect("a string token")
        })
    }

    #[test]
    fn unicode_escapes_lex_to_their_scalar_value() {
        assert_eq!(string_of(r#""a\u{1F}b""#).unwrap(), "a\u{1F}b");
        assert_eq!(string_of(r#""\u{0}""#).unwrap(), "\u{0}");
        assert_eq!(string_of(r#""\u{1F600}""#).unwrap(), "\u{1F600}");
        assert_eq!(string_of(r#""\u{10FFFF}\u{000041}\u{e9}""#).unwrap(), "\u{10FFFF}A\u{E9}");
        assert_eq!(string_of(r#""\\u{1F}""#).unwrap(), "\\u{1F}");
    }

    #[test]
    fn an_invalid_unicode_escape_is_a_clear_lex_error() {
        for (src, needle) in [
            (r#""\u1F""#, "must be followed by `{`"),
            (r#""\u""#, "must be followed by `{`"),
            (r#""\u{}""#, "no hex digits"),
            (r#""\u{1F""#, "closing `}`"),
            (r#""\u{1G}""#, "`G` is not a hex digit"),
            (r#""\u{1234567}""#, "more than 6 hex digits"),
            (r#""\u{D800}""#, "not a Unicode scalar value"),
            (r#""\u{110000}""#, "not a Unicode scalar value"),
        ] {
            let err = string_of(src).expect_err(src);
            assert!(matches!(err, LexError::InvalidUnicodeEscape { .. }), "{src}: {err:?}");
            assert!(err.to_string().contains(needle), "{src}: {err}");
        }
    }
}
