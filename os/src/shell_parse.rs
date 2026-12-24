//! Pure Shell parsing, expansion and line-editing helpers.
//!
//! This module is deliberately **side-effect free**: it never issues syscalls,
//! never touches UART/console, VFS, process table or network state, and has no
//! dependency on `spawn`/`pipe`/`poll`.  It owns only the textual and in-memory
//! state a shell needs:
//!
//! * [`tokenize`] / [`parse_line`] — tokenizer and AST for a command line or
//!   script (quotes, escapes, comments, pipelines, `;`/newline sequencing,
//!   `&&`/`||`, background `&`, redirections and variable-assignment prefixes);
//! * [`expand_simple_command`] / [`expand_list`] — environment expansion into
//!   `argv` / redirect paths / assignment strings ready for a future
//!   spawn+fd-actions executor;
//! * [`normalize_path`] — pure cwd-relative path normalization (`cd`/`pwd`);
//! * [`ShellState`] — environment table, cwd and pure `cd`/`pwd` updates;
//! * [`History`] / [`HistoryCursor`] — bounded command-history ring;
//! * [`complete_line`] / [`complete_path`] / [`complete_command`] — pure
//!   completion candidate generation driven by caller-supplied directory
//!   listings.
//!
//! # Documented shell language (minimal, deterministic)
//!
//! * **Words and quoting**: whitespace (space, tab, CR) separates words;
//!   newline terminates a command like `;` (but blank lines are ignored).
//!   Adjacent quoted/unquoted fragments concatenate into one word, so
//!   `a"b"c` is the single word `abc`; `""` and `''` produce one empty word.
//!   Single quotes preserve every character verbatim (no escapes, no
//!   expansion).  Backslash outside quotes makes the next character literal;
//!   a trailing backslash or an unterminated quote is a parse error.  Inside
//!   double quotes `\"`, `\\`, `\$` and backslash-newline are escapes (the
//!   last is a line continuation); any other backslash is literal.  An
//!   unterminated quote reports the byte offset of its opening quote.
//! * **Comments**: `#` starts a comment only at the beginning of a word
//!   (after whitespace or an operator) and runs to (not including) newline;
//!   `a#b` is a literal word.  `#` inside quotes is literal.
//! * **Operators**: `|`, `||`, `&&`, `;`, `&`, `<`, `>`, `>>`, newline.  They
//!   are recognized without surrounding whitespace (`a|b>c`).  A single ASCII
//!   digit immediately followed by `<`, `>` or `>>` (for example `2>err` or
//!   `2>>err`) is a file-descriptor redirection token; a separated digit
//!   (`echo 2 > out`) remains an ordinary argument.  `<<`, `>&`, `<&`, `|&`,
//!   `(` `)` and command substitution are unsupported and are not silently
//!   reinterpreted: `<` `<` parses as two redirections and the others fail to
//!   parse.
//! * **Variables**: unquoted and double-quoted text expands `$NAME` and
//!   `${NAME}` where `NAME` matches `[A-Za-z_][A-Za-z0-9_]*`.  Single quotes
//!   never expand.  An undefined variable expands to the empty string.  A
//!   `$` not followed by a valid name or `{` is literal `$` (so `$1` and `$?`
//!   are literal text in this minimal dialect).  `${}` / invalid `${...}` and
//!   unterminated `${NAME` are parse errors.  There is **no** field splitting,
//!   globbing, tilde expansion or arithmetic: every word yields exactly one
//!   field (possibly empty), and an unquoted `$UNDEF` alone expands to an
//!   empty-string argument.  Expansion results are never re-parsed as shell
//!   syntax.
//! * **Grammar** (structured AST):
//!   `List := Entry*`, entry separators are `;`, newline, or `&` (the
//!   separator `&` marks the preceding entry `background`).  Trailing `;`/`&`
//!   and blank lines are allowed; repeated `;;` or standalone `&` are errors.
//!   `Entry := AndOr`; `AndOr := Pipeline (('&&'|'||') Pipeline)*`;
//!   `Pipeline := SimpleCommand ('|' SimpleCommand)*`;
//!   `SimpleCommand := (Assignment | Word | Redirect)*` where leading
//!   `NAME=value` words before the command word are assignments (their value
//!   is a word and expands), redirections may appear anywhere, and the first
//!   non-assignment word starts `argv` (later `NAME=value` words are plain
//!   arguments).  A statement with only assignments (or only redirections) is
//!   valid.  Comments and blank lines are discarded.  Malformed operators
//!   (missing command after `|`/`&&`/`||`, missing redirection target, leading
//!   `|`/`;`/`&`/`&&`) produce a [`ParseError`] with byte offset and reason.
//!   Assignment-only commands are ordinary entries whose expanded form has an
//!   empty `argv`; the executor decides to persist their assignments with
//!   [`ShellState::apply_assignments`] rather than spawning a process.
//! * **Expansion with prefix assignments**: all words, redirect targets and
//!   assignment values are expanded against the *current* environment (not
//!   against sibling assignments of the same command).  For `NAME=value cmd`
//!   the executor clones the environment, applies the assignments, and passes
//!   the overlay to `spawn`; standalone assignments are applied to
//!   [`ShellState`] directly.
//!
//! Integration map for later W2B-SHELL execution (no syscall here):
//! `ExpandedList` → `AndOr` short-circuit (`&&`/`||` based on child exit
//! status) → `ExpandedPipeline` (create `Pipe` ends via future `pipe`, map each
//! command's `ExpandedRedirect` to open/dup2 fd actions: `<` read, `>` create+
//! truncate, `>>` create+append) → future `spawn`/`wait` (`background` skips
//! wait and keeps the job) → `ShellState::apply_assignments` for assignment-only
//! commands (`cd`/`pwd` update `ShellState` directly).

#![allow(dead_code)]

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// Variable environment table (`NAME -> value`).  `BTreeMap` keeps listing
/// deterministic and needs no hash state on the kernel.
pub type Env = BTreeMap<String, String>;

// ---------------------------------------------------------------------------
// Words and expansion
// ---------------------------------------------------------------------------

/// One component of a tokenized word, preserving quote context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WordPart {
    /// Unquoted literal text containing no `$`.
    Literal(String),
    /// Backslash-escaped character outside quotes (always literal).
    Escaped(char),
    /// Single-quoted text (verbatim, never expanded).
    SingleQuoted(String),
    /// Double-quoted segment: `$` variables active, limited backslash escapes.
    DoubleQuoted(Vec<DqPart>),
    /// Unquoted variable reference (`$NAME` or `${NAME}`).
    Var(String),
}

/// Component inside double quotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DqPart {
    /// Literal text inside double quotes.
    Literal(String),
    /// Escaped character inside double quotes (`\"`, `\\`, `\$`).
    Escaped(char),
    /// Variable reference inside double quotes.
    Var(String),
}

/// A shell word before expansion.  An empty `parts` list expands to `""`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Word {
    pub parts: Vec<WordPart>,
}

impl Word {
    /// Build a word consisting of a single unquoted literal.
    pub fn literal(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.is_empty() {
            Word { parts: Vec::new() }
        } else {
            Word {
                parts: alloc::vec![WordPart::Literal(text)],
            }
        }
    }

    /// True if the word has no fragments at all (expands to empty string).
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Expand variables against `env`; single-quoted text and escaped
    /// characters are literal.  Infallible: syntax errors are caught while
    /// lexing.  No field splitting or globbing is performed.
    pub fn expand(&self, env: &Env) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                WordPart::Literal(s) => out.push_str(s),
                WordPart::Escaped(c) => out.push(*c),
                WordPart::SingleQuoted(s) => out.push_str(s),
                WordPart::Var(name) => {
                    if let Some(v) = env.get(name) {
                        out.push_str(v);
                    }
                }
                WordPart::DoubleQuoted(parts) => {
                    for p in parts {
                        match p {
                            DqPart::Literal(s) => out.push_str(s),
                            DqPart::Escaped(c) => out.push(*c),
                            DqPart::Var(name) => {
                                if let Some(v) = env.get(name) {
                                    out.push_str(v);
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// If this word is a leading variable assignment `NAME=value`, split it
    /// into a validated `NAME` and the unexpanded value word.
    ///
    /// The `NAME=` prefix must be unquoted literal text at the start of the
    /// word, so `A=1`, `A="x"`, `A=$B` and `A=` are assignments while
    /// `"A"=1` and `A\=1` are ordinary words.
    pub fn split_assignment(&self) -> Option<(String, Word)> {
        let first = self.parts.first()?;
        let WordPart::Literal(lit) = first else {
            return None;
        };
        let eq = lit.find('=')?;
        let name = &lit[..eq];
        if !is_valid_var_name(name) {
            return None;
        }
        let mut parts = Vec::new();
        let rest = &lit[eq + 1..];
        if !rest.is_empty() {
            parts.push(WordPart::Literal(rest.to_string()));
        }
        parts.extend_from_slice(&self.parts[1..]);
        Some((name.to_string(), Word { parts }))
    }
}

/// Validate `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_valid_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ---------------------------------------------------------------------------
// Tokens and tokenizer
// ---------------------------------------------------------------------------

/// Token with its starting byte offset in the source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub pos: usize,
}

/// Lexical token kinds.  `Newline` is distinct from `Semi` so `;;` can be
/// rejected while repeated newlines remain harmless blank lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Word(Word),
    Pipe,
    AndIf,
    OrIf,
    Semi,
    Amp,
    Newline,
    Less,
    Greater,
    DGreater,
    /// Single-digit file-descriptor prefix immediately followed by a redirect
    /// operator (e.g. the `2` in `2>`/`2>>`).
    IoNumber(u8),
}

impl TokenKind {
    fn display_name(&self) -> &'static str {
        match self {
            TokenKind::Word(_) => "word",
            TokenKind::Pipe => "|",
            TokenKind::AndIf => "&&",
            TokenKind::OrIf => "||",
            TokenKind::Semi => ";",
            TokenKind::Amp => "&",
            TokenKind::Newline => "newline",
            TokenKind::Less => "<",
            TokenKind::Greater => ">",
            TokenKind::DGreater => ">>",
            TokenKind::IoNumber(_) => "fd prefix",
        }
    }
}

/// Parse/tokenize error kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseErrorKind {
    UnterminatedSingleQuote,
    UnterminatedDoubleQuote,
    UnterminatedEscape,
    UnterminatedVariable,
    BadVariableName(String),
    UnexpectedToken {
        expected: &'static str,
        found: &'static str,
    },
    UnexpectedEof {
        expected: &'static str,
    },
}

/// Parse error with byte offset and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub pos: usize,
    pub kind: ParseErrorKind,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "parse error at byte {}: ", self.pos)?;
        match &self.kind {
            ParseErrorKind::UnterminatedSingleQuote => write!(f, "unterminated single quote"),
            ParseErrorKind::UnterminatedDoubleQuote => write!(f, "unterminated double quote"),
            ParseErrorKind::UnterminatedEscape => write!(f, "trailing backslash escape"),
            ParseErrorKind::UnterminatedVariable => write!(f, "unterminated ${{...}} expansion"),
            ParseErrorKind::BadVariableName(name) => {
                write!(f, "invalid variable name '{}'", name)
            }
            ParseErrorKind::UnexpectedToken { expected, found } => {
                write!(f, "expected {}, found {}", expected, found)
            }
            ParseErrorKind::UnexpectedEof { expected } => {
                write!(f, "unexpected end of input, expected {}", expected)
            }
        }
    }
}

/// Tokenize a line/script fragment.  Comments (to end of line) are dropped;
/// newlines are emitted as [`TokenKind::Newline`].  All syntax errors inside
/// quotes or `$` expansions are reported here with accurate byte offsets.
pub fn tokenize(input: &str) -> Result<Vec<Token>, ParseError> {
    let mut lx = Lexer { input, pos: 0 };
    let mut tokens = Vec::new();
    while let Some(c) = lx.peek() {
        let pos = lx.pos;
        match c {
            ' ' | '\t' | '\r' => {
                lx.bump();
            }
            '\n' => {
                lx.bump();
                tokens.push(Token {
                    kind: TokenKind::Newline,
                    pos,
                });
            }
            '#' => {
                while let Some(ch) = lx.peek() {
                    if ch == '\n' {
                        break;
                    }
                    lx.bump();
                }
            }
            '|' => {
                lx.bump();
                if lx.peek() == Some('|') {
                    lx.bump();
                    tokens.push(Token {
                        kind: TokenKind::OrIf,
                        pos,
                    });
                } else {
                    tokens.push(Token {
                        kind: TokenKind::Pipe,
                        pos,
                    });
                }
            }
            '&' => {
                lx.bump();
                if lx.peek() == Some('&') {
                    lx.bump();
                    tokens.push(Token {
                        kind: TokenKind::AndIf,
                        pos,
                    });
                } else {
                    tokens.push(Token {
                        kind: TokenKind::Amp,
                        pos,
                    });
                }
            }
            ';' => {
                lx.bump();
                tokens.push(Token {
                    kind: TokenKind::Semi,
                    pos,
                });
            }
            '<' => {
                lx.bump();
                tokens.push(Token {
                    kind: TokenKind::Less,
                    pos,
                });
            }
            '>' => {
                lx.bump();
                if lx.peek() == Some('>') {
                    lx.bump();
                    tokens.push(Token {
                        kind: TokenKind::DGreater,
                        pos,
                    });
                } else {
                    tokens.push(Token {
                        kind: TokenKind::Greater,
                        pos,
                    });
                }
            }
            c if c.is_ascii_digit() && lx.next_is_redirect_after_digit() => {
                lx.bump();
                tokens.push(Token {
                    kind: TokenKind::IoNumber((c as u8) - b'0'),
                    pos,
                });
            }
            _ => {
                let word = lx.lex_word()?;
                tokens.push(Token {
                    kind: TokenKind::Word(word),
                    pos,
                });
            }
        }
    }
    Ok(tokens)
}

struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

enum Dollar {
    Literal,
    Var(String),
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// True when the current byte is a single ASCII digit followed immediately
    /// by `<` or `>` (a file-descriptor redirection prefix such as `2>`).
    fn next_is_redirect_after_digit(&self) -> bool {
        let rest = &self.input[self.pos..];
        let mut chars = rest.chars();
        let Some(c) = chars.next() else {
            return false;
        };
        if !c.is_ascii_digit() {
            return false;
        }
        matches!(chars.next(), Some('<' | '>'))
    }

    /// Called after the `$` at `dollar_pos` has been consumed.
    fn lex_dollar(&mut self, dollar_pos: usize) -> Result<Dollar, ParseError> {
        if self.peek() == Some('{') {
            self.bump();
            let mut name = String::new();
            loop {
                match self.bump() {
                    None => {
                        return Err(ParseError {
                            pos: dollar_pos,
                            kind: ParseErrorKind::UnterminatedVariable,
                        });
                    }
                    Some('}') => break,
                    Some(ch) => name.push(ch),
                }
            }
            if !is_valid_var_name(&name) {
                return Err(ParseError {
                    pos: dollar_pos,
                    kind: ParseErrorKind::BadVariableName(name),
                });
            }
            return Ok(Dollar::Var(name));
        }
        let Some(first) = self.peek() else {
            return Ok(Dollar::Literal);
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Ok(Dollar::Literal);
        }
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                name.push(ch);
                self.bump();
            } else {
                break;
            }
        }
        Ok(Dollar::Var(name))
    }

    fn lex_word(&mut self) -> Result<Word, ParseError> {
        let mut parts: Vec<WordPart> = Vec::new();
        let mut lit = String::new();
        loop {
            let Some(c) = self.peek() else {
                break;
            };
            match c {
                ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '<' | '>' => break,
                '\'' => {
                    let open_pos = self.pos;
                    self.bump();
                    flush_lit(&mut lit, &mut parts);
                    let mut text = String::new();
                    loop {
                        match self.bump() {
                            None => {
                                return Err(ParseError {
                                    pos: open_pos,
                                    kind: ParseErrorKind::UnterminatedSingleQuote,
                                });
                            }
                            Some('\'') => break,
                            Some(ch) => text.push(ch),
                        }
                    }
                    parts.push(WordPart::SingleQuoted(text));
                }
                '"' => {
                    let open_pos = self.pos;
                    self.bump();
                    flush_lit(&mut lit, &mut parts);
                    let dq = self.lex_double_quoted(open_pos)?;
                    parts.push(WordPart::DoubleQuoted(dq));
                }
                '\\' => {
                    let esc_pos = self.pos;
                    self.bump();
                    match self.bump() {
                        None => {
                            return Err(ParseError {
                                pos: esc_pos,
                                kind: ParseErrorKind::UnterminatedEscape,
                            });
                        }
                        Some(ch) => {
                            flush_lit(&mut lit, &mut parts);
                            parts.push(WordPart::Escaped(ch));
                        }
                    }
                }
                '$' => {
                    let dollar_pos = self.pos;
                    self.bump();
                    match self.lex_dollar(dollar_pos)? {
                        Dollar::Literal => lit.push('$'),
                        Dollar::Var(name) => {
                            flush_lit(&mut lit, &mut parts);
                            parts.push(WordPart::Var(name));
                        }
                    }
                }
                _ => {
                    self.bump();
                    lit.push(c);
                }
            }
        }
        flush_lit(&mut lit, &mut parts);
        Ok(Word { parts })
    }

    /// Called after the opening `"` at `open_pos` has been consumed.
    fn lex_double_quoted(&mut self, open_pos: usize) -> Result<Vec<DqPart>, ParseError> {
        let mut parts: Vec<DqPart> = Vec::new();
        let mut lit = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(ParseError {
                    pos: open_pos,
                    kind: ParseErrorKind::UnterminatedDoubleQuote,
                });
            };
            match c {
                '"' => {
                    self.bump();
                    break;
                }
                '\\' => {
                    self.bump();
                    match self.peek() {
                        None => {
                            return Err(ParseError {
                                pos: open_pos,
                                kind: ParseErrorKind::UnterminatedDoubleQuote,
                            });
                        }
                        Some('$') | Some('"') | Some('\\') => {
                            let ch = self.bump().unwrap();
                            flush_dq_lit(&mut lit, &mut parts);
                            parts.push(DqPart::Escaped(ch));
                        }
                        Some('\n') => {
                            // Line continuation inside double quotes.
                            self.bump();
                        }
                        Some(_) => {
                            // Backslash before any other character is literal.
                            lit.push('\\');
                        }
                    }
                }
                '$' => {
                    let dollar_pos = self.pos;
                    self.bump();
                    match self.lex_dollar(dollar_pos)? {
                        Dollar::Literal => lit.push('$'),
                        Dollar::Var(name) => {
                            flush_dq_lit(&mut lit, &mut parts);
                            parts.push(DqPart::Var(name));
                        }
                    }
                }
                _ => {
                    self.bump();
                    lit.push(c);
                }
            }
        }
        flush_dq_lit(&mut lit, &mut parts);
        Ok(parts)
    }
}

fn flush_lit(lit: &mut String, parts: &mut Vec<WordPart>) {
    if !lit.is_empty() {
        parts.push(WordPart::Literal(core::mem::take(lit)));
    }
}

fn flush_dq_lit(lit: &mut String, parts: &mut Vec<DqPart>) {
    if !lit.is_empty() {
        parts.push(DqPart::Literal(core::mem::take(lit)));
    }
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

/// A complete parsed script/line: sequence of entries separated by `;`,
/// newline or `&` (which sets [`ListEntry::background`]).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct List {
    pub entries: Vec<ListEntry>,
}

impl List {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// One `;`/newline/`&`-separated list entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListEntry {
    pub and_or: AndOr,
    pub background: bool,
}

/// Short-circuit chain `first (&&| || pipeline)*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<AndOrTail>,
}

/// One `&&`/`||` tail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndOrTail {
    pub op: AndOrOp,
    pub pipeline: Pipeline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AndOrOp {
    And,
    Or,
}

/// `|`-joined command sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pipeline {
    pub commands: Vec<SimpleCommand>,
}

/// One simple command: leading assignments, argv words and redirections.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SimpleCommand {
    pub assignments: Vec<Assignment>,
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
}

/// Leading `NAME=value` word.  `value` is unexpanded until execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub name: String,
    pub value: Word,
}

/// Redirection attached to a simple command (`<`, `>`, `>>`, optionally with
/// an explicit single-digit descriptor such as `2>` / `2>>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// Target descriptor: defaults to `0` for `<` and `1` for `>`/`>>`.
    pub fd: u8,
    pub op: RedirectOp,
    pub target: Word,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectOp {
    In,
    Out,
    Append,
}

/// Parse a shell line/script into a structured [`List`].
///
/// Empty input, comments and blank lines produce an empty [`List`] with no
/// entries (never an error).
pub fn parse_line(input: &str) -> Result<List, ParseError> {
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        idx: 0,
        input_len: input.len(),
    };
    parser.parse_list()
}

struct Parser<'a> {
    tokens: &'a [Token],
    idx: usize,
    input_len: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.idx)
    }

    fn bump(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.idx)?;
        self.idx += 1;
        Some(tok)
    }

    fn skip_newlines(&mut self) {
        while matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Newline,
                ..
            })
        ) {
            self.idx += 1;
        }
    }

    fn parse_list(&mut self) -> Result<List, ParseError> {
        let mut entries = Vec::new();
        self.skip_newlines();
        loop {
            let Some(tok) = self.peek() else {
                break;
            };
            if !starts_command(&tok.kind) {
                return Err(ParseError {
                    pos: tok.pos,
                    kind: ParseErrorKind::UnexpectedToken {
                        expected: "command",
                        found: tok.kind.display_name(),
                    },
                });
            }
            let and_or = self.parse_and_or()?;
            let Some(sep) = self.peek() else {
                entries.push(ListEntry {
                    and_or,
                    background: false,
                });
                break;
            };
            match sep.kind {
                TokenKind::Semi => {
                    self.bump();
                    entries.push(ListEntry {
                        and_or,
                        background: false,
                    });
                    let next = self.peek();
                    if matches!(
                        next,
                        Some(Token {
                            kind: TokenKind::Semi,
                            ..
                        })
                    ) {
                        let pos = next.unwrap().pos;
                        return Err(ParseError {
                            pos,
                            kind: ParseErrorKind::UnexpectedToken {
                                expected: "command",
                                found: ";",
                            },
                        });
                    }
                    self.skip_newlines();
                    if self.peek().is_none() {
                        break;
                    }
                }
                TokenKind::Newline => {
                    self.skip_newlines();
                    entries.push(ListEntry {
                        and_or,
                        background: false,
                    });
                    if self.peek().is_none() {
                        break;
                    }
                }
                TokenKind::Amp => {
                    self.bump();
                    entries.push(ListEntry {
                        and_or,
                        background: true,
                    });
                    let next = self.peek();
                    match next {
                        None => break,
                        Some(Token {
                            kind: TokenKind::Newline,
                            ..
                        }) => {
                            self.skip_newlines();
                            if self.peek().is_none() {
                                break;
                            }
                        }
                        Some(t) if starts_command(&t.kind) => {}
                        Some(t) => {
                            return Err(ParseError {
                                pos: t.pos,
                                kind: ParseErrorKind::UnexpectedToken {
                                    expected: "command",
                                    found: t.kind.display_name(),
                                },
                            });
                        }
                    }
                }
                _ => {
                    return Err(ParseError {
                        pos: sep.pos,
                        kind: ParseErrorKind::UnexpectedToken {
                            expected: "command separator or end of input",
                            found: sep.kind.display_name(),
                        },
                    });
                }
            }
        }
        Ok(List { entries })
    }

    fn parse_and_or(&mut self) -> Result<AndOr, ParseError> {
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let op = match self.peek() {
                Some(Token {
                    kind: TokenKind::AndIf,
                    ..
                }) => AndOrOp::And,
                Some(Token {
                    kind: TokenKind::OrIf,
                    ..
                }) => AndOrOp::Or,
                _ => break,
            };
            self.bump();
            self.expect_command_start()?;
            let pipeline = self.parse_pipeline()?;
            rest.push(AndOrTail { op, pipeline });
        }
        Ok(AndOr { first, rest })
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, ParseError> {
        self.expect_command_start()?;
        let mut commands = alloc::vec![self.parse_simple()?];
        while matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Pipe,
                ..
            })
        ) {
            self.bump();
            self.expect_command_start()?;
            commands.push(self.parse_simple()?);
        }
        Ok(Pipeline { commands })
    }

    fn expect_command_start(&mut self) -> Result<(), ParseError> {
        match self.peek() {
            Some(tok) if starts_command(&tok.kind) => Ok(()),
            Some(tok) => Err(ParseError {
                pos: tok.pos,
                kind: ParseErrorKind::UnexpectedToken {
                    expected: "command",
                    found: tok.kind.display_name(),
                },
            }),
            None => Err(ParseError {
                pos: self.input_len,
                kind: ParseErrorKind::UnexpectedEof {
                    expected: "command",
                },
            }),
        }
    }

    fn parse_redirect_target(&mut self) -> Result<Word, ParseError> {
        match self.peek() {
            Some(Token {
                kind: TokenKind::Word(word),
                ..
            }) => {
                let target = word.clone();
                self.bump();
                Ok(target)
            }
            Some(other) => Err(ParseError {
                pos: other.pos,
                kind: ParseErrorKind::UnexpectedToken {
                    expected: "redirection target",
                    found: other.kind.display_name(),
                },
            }),
            None => Err(ParseError {
                pos: self.input_len,
                kind: ParseErrorKind::UnexpectedEof {
                    expected: "redirection target",
                },
            }),
        }
    }

    fn parse_simple(&mut self) -> Result<SimpleCommand, ParseError> {
        let mut cmd = SimpleCommand::default();
        let mut command_seen = false;
        loop {
            let Some(tok) = self.peek() else {
                break;
            };
            match &tok.kind {
                TokenKind::Word(word) => {
                    let word = word.clone();
                    self.bump();
                    if !command_seen {
                        if let Some((name, value)) = word.split_assignment() {
                            cmd.assignments.push(Assignment { name, value });
                            continue;
                        }
                        command_seen = true;
                    }
                    cmd.words.push(word);
                }
                TokenKind::Less | TokenKind::Greater | TokenKind::DGreater => {
                    let op = match tok.kind {
                        TokenKind::Less => RedirectOp::In,
                        TokenKind::Greater => RedirectOp::Out,
                        TokenKind::DGreater => RedirectOp::Append,
                        _ => unreachable!(),
                    };
                    self.bump();
                    let target = self.parse_redirect_target()?;
                    cmd.redirects.push(Redirect {
                        fd: default_redirect_fd(op),
                        op,
                        target,
                    });
                }
                TokenKind::IoNumber(fd) => {
                    let fd = *fd;
                    self.bump();
                    let op = match self.peek() {
                        Some(Token {
                            kind: TokenKind::Less,
                            ..
                        }) => RedirectOp::In,
                        Some(Token {
                            kind: TokenKind::Greater,
                            ..
                        }) => RedirectOp::Out,
                        Some(Token {
                            kind: TokenKind::DGreater,
                            ..
                        }) => RedirectOp::Append,
                        Some(other) => {
                            return Err(ParseError {
                                pos: other.pos,
                                kind: ParseErrorKind::UnexpectedToken {
                                    expected: "redirection operator",
                                    found: other.kind.display_name(),
                                },
                            });
                        }
                        None => {
                            return Err(ParseError {
                                pos: self.input_len,
                                kind: ParseErrorKind::UnexpectedEof {
                                    expected: "redirection operator",
                                },
                            });
                        }
                    };
                    self.bump();
                    let target = self.parse_redirect_target()?;
                    cmd.redirects.push(Redirect { fd, op, target });
                }
                _ => break,
            }
        }
        if cmd.assignments.is_empty() && cmd.words.is_empty() && cmd.redirects.is_empty() {
            return match self.peek() {
                Some(tok) => Err(ParseError {
                    pos: tok.pos,
                    kind: ParseErrorKind::UnexpectedToken {
                        expected: "command",
                        found: tok.kind.display_name(),
                    },
                }),
                None => Err(ParseError {
                    pos: self.input_len,
                    kind: ParseErrorKind::UnexpectedEof {
                        expected: "command",
                    },
                }),
            };
        }
        Ok(cmd)
    }
}

fn default_redirect_fd(op: RedirectOp) -> u8 {
    match op {
        RedirectOp::In => 0,
        RedirectOp::Out | RedirectOp::Append => 1,
    }
}

fn starts_command(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Word(_)
            | TokenKind::Less
            | TokenKind::Greater
            | TokenKind::DGreater
            | TokenKind::IoNumber(_)
    )
}

// ---------------------------------------------------------------------------
// Expansion into executor-ready structures
// ---------------------------------------------------------------------------

/// Expanded redirection path, target descriptor and operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedRedirect {
    pub fd: u8,
    pub op: RedirectOp,
    pub path: String,
}

/// Expansion result of one simple command, ready for the future
/// spawn/pipe/redirection executor.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ExpandedCommand {
    /// `NAME=value` assignments (values already expanded).  For command
    /// commands these belong in the child's environment overlay; for
    /// assignment-only commands (`argv` and `redirects` empty) the shell
    /// persists them via [`ShellState::apply_assignments`].
    pub assignments: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub redirects: Vec<ExpandedRedirect>,
}

impl ExpandedCommand {
    /// True for a standalone `NAME=value ...` statement.
    pub fn is_assignment_only(&self) -> bool {
        self.argv.is_empty() && self.redirects.is_empty() && !self.assignments.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ExpandedList {
    pub entries: Vec<ExpandedListEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedListEntry {
    pub and_or: ExpandedAndOr,
    pub background: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedAndOr {
    pub first: ExpandedPipeline,
    pub rest: Vec<(AndOrOp, ExpandedPipeline)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedPipeline {
    pub commands: Vec<ExpandedCommand>,
}

/// Expand one simple command using `env` for all words, assignment values and
/// redirect targets (all against the same pre-command environment).
pub fn expand_simple_command(cmd: &SimpleCommand, env: &Env) -> ExpandedCommand {
    let assignments = cmd
        .assignments
        .iter()
        .map(|a| (a.name.clone(), a.value.expand(env)))
        .collect();
    let argv = cmd.words.iter().map(|w| w.expand(env)).collect();
    let redirects = cmd
        .redirects
        .iter()
        .map(|r| ExpandedRedirect {
            fd: r.fd,
            op: r.op,
            path: r.target.expand(env),
        })
        .collect();
    ExpandedCommand {
        assignments,
        argv,
        redirects,
    }
}

/// Expand an entire parsed list against `env`.
pub fn expand_list(list: &List, env: &Env) -> ExpandedList {
    ExpandedList {
        entries: list
            .entries
            .iter()
            .map(|e| ExpandedListEntry {
                and_or: ExpandedAndOr {
                    first: expand_pipeline(&e.and_or.first, env),
                    rest: e
                        .and_or
                        .rest
                        .iter()
                        .map(|t| (t.op, expand_pipeline(&t.pipeline, env)))
                        .collect(),
                },
                background: e.background,
            })
            .collect(),
    }
}

fn expand_pipeline(pipeline: &Pipeline, env: &Env) -> ExpandedPipeline {
    ExpandedPipeline {
        commands: pipeline
            .commands
            .iter()
            .map(|c| expand_simple_command(c, env))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Paths, cwd and environment state
// ---------------------------------------------------------------------------

/// Normalize `path` relative to `cwd` without touching a filesystem.
///
/// Rules: an empty path resolves to normalized `cwd`; an absolute path
/// ignores `cwd`; `.` segments and repeated slashes are dropped; `..` pops
/// one segment and clamps at `/`; the result is always absolute, starts with
/// `/`, has no trailing slash except for `/` itself, and never interprets
/// symlinks or escapes.
pub fn normalize_path(cwd: &str, path: &str) -> String {
    let joined: String;
    let source = if path.is_empty() {
        if cwd.is_empty() {
            "/"
        } else {
            cwd
        }
    } else if path.starts_with('/') {
        path
    } else {
        let base = if cwd.is_empty() { "/" } else { cwd };
        joined = if base.ends_with('/') {
            format!("{}{}", base, path)
        } else {
            format!("{}/{}", base, path)
        };
        &joined
    };
    let mut segs: Vec<&str> = Vec::new();
    for seg in source.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    if segs.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for seg in segs {
        out.push('/');
        out.push_str(seg);
    }
    out
}

/// Error from pure `cd`/environment operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CdError {
    /// `cd -` requested but `OLDPWD` is unset.
    OldPwdUnset,
}

impl fmt::Display for CdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CdError::OldPwdUnset => write!(f, "cd: OLDPWD not set"),
        }
    }
}

/// Error from environment updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvError {
    InvalidName(String),
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvError::InvalidName(name) => write!(f, "invalid variable name '{}'", name),
        }
    }
}

/// Pure shell state: environment, cwd, history and completion helpers.
///
/// No filesystem existence checks are performed: the caller resolves
/// [`ShellState::cd_target`], validates the directory through the VFS, then
/// commits via [`ShellState::apply_cwd`] / [`ShellState::change_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellState {
    pub env: Env,
    pub cwd: String,
    pub history: History,
}

impl ShellState {
    /// New shell rooted at `/` with empty environment except `PWD=/`.
    pub fn new() -> Self {
        let mut env = Env::new();
        env.insert("PWD".to_string(), "/".to_string());
        Self {
            env,
            cwd: "/".to_string(),
            history: History::new(DEFAULT_HISTORY_CAPACITY),
        }
    }

    /// New shell rooted at `cwd` (normalized against `/`) with `PWD` set.
    pub fn with_cwd(cwd: impl Into<String>) -> Self {
        let cwd = normalize_path("/", &cwd.into());
        let mut env = Env::new();
        env.insert("PWD".to_string(), cwd.clone());
        Self {
            env,
            cwd,
            history: History::new(DEFAULT_HISTORY_CAPACITY),
        }
    }

    pub fn get_env(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(|s| s.as_str())
    }

    /// Set/overwrite an environment variable, validating its name.
    pub fn set_env(&mut self, name: &str, value: impl Into<String>) -> Result<(), EnvError> {
        if !is_valid_var_name(name) {
            return Err(EnvError::InvalidName(name.to_string()));
        }
        self.env.insert(name.to_string(), value.into());
        Ok(())
    }

    pub fn unset_env(&mut self, name: &str) -> Option<String> {
        self.env.remove(name)
    }

    /// Apply expanded assignments (for standalone assignment statements or
    /// `export NAME=VALUE` style builtins); rejects invalid names.
    pub fn apply_assignments(&mut self, assignments: &[(String, String)]) -> Result<(), EnvError> {
        for (name, _) in assignments {
            if !is_valid_var_name(name) {
                return Err(EnvError::InvalidName(name.clone()));
            }
        }
        for (name, value) in assignments {
            self.env.insert(name.clone(), value.clone());
        }
        Ok(())
    }

    /// Current working directory (always normalized absolute path).
    pub fn pwd(&self) -> &str {
        &self.cwd
    }

    /// Resolve a path argument against the current cwd.
    pub fn resolve_path(&self, path: &str) -> String {
        normalize_path(&self.cwd, path)
    }

    /// Compute the target directory of `cd [arg]` without mutating state.
    ///
    /// * `None` / `Some("")` → `$HOME` if set, otherwise `/`;
    /// * `Some("-")` → `$OLDPWD` (error [`CdError::OldPwdUnset`] if unset);
    /// * otherwise the argument itself, resolved relative to `cwd`.
    pub fn cd_target(&self, arg: Option<&str>) -> Result<String, CdError> {
        match arg {
            None | Some("") => {
                let home = self.get_env("HOME").unwrap_or("/");
                Ok(normalize_path(&self.cwd, home))
            }
            Some("-") => match self.get_env("OLDPWD") {
                Some(old) => Ok(normalize_path(&self.cwd, old)),
                None => Err(CdError::OldPwdUnset),
            },
            Some(path) => Ok(normalize_path(&self.cwd, path)),
        }
    }

    /// Commit a validated cwd: updates `cwd`, `PWD` and `OLDPWD`.
    pub fn apply_cwd(&mut self, new_cwd: String) {
        let normalized = normalize_path("/", &new_cwd);
        if self.cwd != normalized {
            let old = core::mem::replace(&mut self.cwd, normalized);
            self.env.insert("OLDPWD".to_string(), old);
        }
        self.env.insert("PWD".to_string(), self.cwd.clone());
    }

    /// Pure convenience `cd`: resolve, commit and return the new cwd.
    /// The caller is responsible for checking that the directory exists
    /// before committing (use `cd_target` + VFS validation + `apply_cwd`).
    pub fn change_dir(&mut self, arg: Option<&str>) -> Result<String, CdError> {
        let target = self.cd_target(arg)?;
        self.apply_cwd(target);
        Ok(self.cwd.clone())
    }

    /// Expand a single word against this shell's environment.
    pub fn expand_word(&self, word: &Word) -> String {
        word.expand(&self.env)
    }

    /// Expand a parsed simple command against this shell's environment.
    pub fn expand_command(&self, cmd: &SimpleCommand) -> ExpandedCommand {
        expand_simple_command(cmd, &self.env)
    }
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// History ring
// ---------------------------------------------------------------------------

pub const DEFAULT_HISTORY_CAPACITY: usize = 32;

/// Bounded FIFO history ring (oldest at index 0, newest at `len - 1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
    entries: VecDeque<String>,
    capacity: usize,
}

impl History {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Append `line` if it is non-blank and not identical to the newest
    /// entry.  Returns `true` when stored.  When full, drops the oldest entry.
    pub fn push(&mut self, line: &str) -> bool {
        if self.capacity == 0 || line.trim().is_empty() {
            return false;
        }
        if self.entries.back().map(|s| s.as_str()) == Some(line) {
            return false;
        }
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(line.to_string());
        true
    }

    /// Historical entry by index (`0` = oldest).
    pub fn get(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|s| s.as_str())
    }

    /// All entries from oldest to newest.
    pub fn entries(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|s| s.as_str())
    }

    /// Most recent entry starting with `prefix`, if any.
    pub fn last_with_prefix(&self, prefix: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|s| s.starts_with(prefix))
            .map(|s| s.as_str())
    }
}

/// Interactive up/down recall cursor over a [`History`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryCursor {
    index: Option<usize>,
    draft: String,
}

impl HistoryCursor {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while the cursor is browsing history (not at the live draft).
    pub fn is_browsing(&self) -> bool {
        self.index.is_some()
    }

    /// Reset to the live draft (call after executing a line or editing).
    pub fn reset(&mut self) {
        self.index = None;
        self.draft.clear();
    }

    /// Recall the previous (older) entry, saving `current_input` as the draft
    /// on the first step.  At the oldest entry it stays there.  Returns the
    /// entry to display, or `None` for empty history.
    pub fn prev(&mut self, history: &History, current_input: &str) -> Option<String> {
        if history.is_empty() {
            return None;
        }
        let next_idx = match self.index {
            None => {
                self.draft = current_input.to_string();
                history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.index = Some(next_idx);
        history.get(next_idx).map(|s| s.to_string())
    }

    /// Recall the next (newer) entry, or return the saved draft when moving
    /// past the newest entry (and leave browsing mode).
    pub fn next(&mut self, history: &History) -> Option<String> {
        let i = self.index?;
        if i + 1 < history.len() {
            self.index = Some(i + 1);
            history.get(i + 1).map(|s| s.to_string())
        } else {
            self.index = None;
            let draft = core::mem::take(&mut self.draft);
            Some(draft)
        }
    }
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

/// Builtin/shell command names known to the default shell (informational for
/// command-position completion; the executor remains authoritative).
pub const BUILTIN_COMMANDS: &[&str] = &[
    "cd", "echo", "export", "false", "free", "help", "history", "ls", "net", "ps", "pwd", "run",
    "shutdown", "stop", "true", "unset",
];

/// One directory entry used for pure path completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
}

impl DirEntryInfo {
    pub fn file(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: false,
        }
    }

    pub fn dir(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: true,
        }
    }
}

/// Completion output for a line and cursor position.  The caller replaces
/// bytes `start..end` with a chosen candidate (or `common_prefix`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Completion {
    pub start: usize,
    pub end: usize,
    pub candidates: Vec<String>,
    pub common_prefix: String,
}

impl Completion {
    pub fn is_unique(&self) -> bool {
        self.candidates.len() == 1
    }
}

/// Longest common character prefix of `candidates` (empty if none).
pub fn common_prefix(candidates: &[String]) -> String {
    let Some(first) = candidates.first() else {
        return String::new();
    };
    let mut prefix = first.clone();
    for cand in &candidates[1..] {
        let mut n = 0usize;
        for (a, b) in prefix.chars().zip(cand.chars()) {
            if a != b {
                break;
            }
            n += a.len_utf8();
        }
        prefix.truncate(n);
        if prefix.is_empty() {
            break;
        }
    }
    prefix
}

fn sorted_unique(mut items: Vec<String>) -> Vec<String> {
    items.sort();
    items.dedup();
    items
}

/// Commands matching `prefix`: builtins plus caller-supplied extra command
/// names (for example PATH scan results), sorted and deduplicated.
pub fn complete_command(prefix: &str, extra_commands: &[String]) -> Vec<String> {
    let mut out: Vec<String> = BUILTIN_COMMANDS
        .iter()
        .filter(|c| c.starts_with(prefix))
        .map(|c| c.to_string())
        .collect();
    for c in extra_commands {
        if c.starts_with(prefix) {
            out.push(c.clone());
        }
    }
    sorted_unique(out)
}

/// Filter arbitrary candidates that start with `prefix`, sorted/deduplicated.
pub fn complete_from_candidates(prefix: &str, candidates: &[String]) -> Vec<String> {
    sorted_unique(
        candidates
            .iter()
            .filter(|c| c.starts_with(prefix))
            .cloned()
            .collect(),
    )
}

/// Complete a path word using a caller-supplied directory lookup callback.
///
/// `prefix` is the partial word typed so far (for example `src/ma`, `./`, or
/// `/rw/sa`).  The directory portion (up to and including the last `/`, or the
/// whole normalized cwd when there is no `/`) is passed normalized to
/// `lookup`, which returns its entries.  Matching files yield
/// `dir_part + name`; matching directories additionally append `/`.  Hidden
/// entries (leading `.`) are offered only when the file-name prefix itself
/// starts with `.`; `.` and `..` are skipped.  Results are sorted and
/// deduplicated.
pub fn complete_path(
    cwd: &str,
    prefix: &str,
    lookup: &mut dyn FnMut(&str) -> Vec<DirEntryInfo>,
) -> Vec<String> {
    let (dir_part, file_prefix) = match prefix.rfind('/') {
        Some(i) => (&prefix[..=i], &prefix[i + 1..]),
        None => ("", prefix),
    };
    let lookup_dir = if dir_part.is_empty() {
        normalize_path(cwd, ".")
    } else {
        normalize_path(cwd, dir_part)
    };
    let show_hidden = file_prefix.starts_with('.');
    let mut out = Vec::new();
    for entry in lookup(&lookup_dir) {
        if entry.name.is_empty() || entry.name == "." || entry.name == ".." {
            continue;
        }
        if entry.name.starts_with('.') && !show_hidden {
            continue;
        }
        if entry.name.starts_with(file_prefix) {
            let mut cand = String::from(dir_part);
            cand.push_str(&entry.name);
            if entry.is_dir {
                cand.push('/');
            }
            out.push(cand);
        }
    }
    sorted_unique(out)
}

/// Inputs for [`complete_line`].
pub struct CompletionContext<'a> {
    pub cwd: &'a str,
    /// Extra command names besides [`BUILTIN_COMMANDS`] (e.g. PATH scan).
    pub extra_commands: &'a [String],
}

/// Minimal line completion: identify the word touching `cursor` (bytes up to
/// `end`), and complete it as a command when it is at command position
/// (start of line or immediately after `|`, `;`, `&&`/`&`) and has no `/`;
/// otherwise complete it as a path via `lookup`.  Quotes are not interpreted
/// here; callers can fall back to raw line completion.  `cursor` is clamped
/// to `line.len()` and a UTF-8 char boundary.
pub fn complete_line(
    line: &str,
    cursor: usize,
    ctx: &CompletionContext<'_>,
    lookup: &mut dyn FnMut(&str) -> Vec<DirEntryInfo>,
) -> Completion {
    let mut end = cursor.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let start = line[..end]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let word = &line[start..end];
    let prior = line[..start].trim_end();
    let command_pos = prior.is_empty()
        || prior
            .chars()
            .last()
            .map(|c| matches!(c, '|' | ';' | '&'))
            .unwrap_or(false);
    let candidates = if command_pos && !word.contains('/') {
        complete_command(word, ctx.extra_commands)
    } else {
        complete_path(ctx.cwd, word, lookup)
    };
    let common = common_prefix(&candidates);
    Completion {
        start,
        end,
        candidates,
        common_prefix: common,
    }
}
