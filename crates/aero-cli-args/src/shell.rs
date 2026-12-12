//! Exact upstream `AeroSpace` embedded shell lexer and recursive-descent parser
//! (`shellLexer.swift`, `shellParser.swift`, `Shell.swift`, TDD.md §5.1).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Maximum subshell nesting depth (`TDD.md §5.1`).
pub const MAX_SHELL_AST_DEPTH: usize = 64;
/// Maximum recursive `trigger-binding` / `eval` / callback hook nesting depth (`TDD.md §5.1`).
pub const MAX_RECURSIVE_EVAL_DEPTH: usize = 16;
/// Maximum total leaf commands permitted in a single parsed shell transaction (`TDD.md §5.1`).
pub const MAX_COMMANDS_PER_TRANSACTION: usize = 1024;
/// Maximum stdin lines accepted by `--stdin` commands (`TDD.md §5.1`).
pub const MAX_STDIN_LINES: usize = 1000;

/// 1-based line/column source location matching upstream `Location`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    pub line: usize,
    pub column: usize,
}

impl Location {
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Line {} Column {}", self.line, self.column)
    }
}

/// Token payload emitted by [`lex_shell`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenPayload {
    End,
    Word(String),
    And,
    Or,
    Pipe,
    LParen,
    RParen,
    Semicolon,
    Newline,
}

impl fmt::Display for TokenPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::End => f.write_str("End of input"),
            Self::Word(word) => f.write_str(word),
            Self::And => f.write_str("&&"),
            Self::Or => f.write_str("||"),
            Self::Pipe => f.write_str("|"),
            Self::LParen => f.write_str("("),
            Self::RParen => f.write_str(")"),
            Self::Semicolon => f.write_str(";"),
            Self::Newline => f.write_str("\n"),
        }
    }
}

/// Positioned lexer token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LexerToken {
    pub location: Location,
    pub payload: TokenPayload,
}

impl LexerToken {
    pub const fn new(location: Location, payload: TokenPayload) -> Self {
        Self { location, payload }
    }
}

/// Upstream `AeroSpace` embedded shell AST (`Shell.swift`, TDD.md §5.1).
///
/// Precedence from tightest to loosest: `Pipe > And > Or > Seq`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Shell<T> {
    #[default]
    Empty,
    Cmd(T),
    Pipe(Vec<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
    Seq(Vec<Self>),
}

impl<T> Shell<T> {
    pub fn new_compound(mut elems: Vec<Self>, constructor: fn(Vec<Self>) -> Self) -> Self {
        match elems.len() {
            0 => Self::Empty,
            1 => elems.pop().unwrap_or(Self::Empty),
            _ => constructor(elems),
        }
    }

    /// Flattens all leaf command payloads in execution order (left-to-right).
    pub fn flatten(&self) -> Vec<&T> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a T>) {
        match self {
            Self::Empty => {}
            Self::Cmd(cmd) => out.push(cmd),
            Self::Pipe(items) | Self::And(items) | Self::Or(items) | Self::Seq(items) => {
                for item in items {
                    item.collect_leaves(out);
                }
            }
        }
    }

    pub fn command_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Cmd(_) => 1,
            Self::Pipe(items) | Self::And(items) | Self::Or(items) | Self::Seq(items) => {
                items.iter().map(Self::command_count).sum()
            }
        }
    }

    pub fn try_map<R, E>(self, mapper: &mut impl FnMut(T) -> Result<R, E>) -> Result<Shell<R>, E> {
        match self {
            Self::Empty => Ok(Shell::Empty),
            Self::Cmd(cmd) => Ok(Shell::Cmd(mapper(cmd)?)),
            Self::Pipe(items) => Ok(Shell::Pipe(map_vec(items, mapper)?)),
            Self::And(items) => Ok(Shell::And(map_vec(items, mapper)?)),
            Self::Or(items) => Ok(Shell::Or(map_vec(items, mapper)?)),
            Self::Seq(items) => Ok(Shell::Seq(map_vec(items, mapper)?)),
        }
    }

    /// Renders canonical description with minimal precedence-preserving parentheses (`Shell.swift:43-67`).
    pub fn build_description(&self, stringifier: &impl Fn(&T) -> String) -> String {
        let parent_prec = self.precedence();
        let render = |child: &Self| {
            let desc = child.build_description(stringifier);
            if child.precedence() < parent_prec {
                format!("({desc})")
            } else {
                desc
            }
        };
        match self {
            Self::Empty => String::new(),
            Self::Cmd(cmd) => stringifier(cmd),
            Self::Pipe(items) => items.iter().map(render).collect::<Vec<_>>().join(" | "),
            Self::And(items) => items.iter().map(render).collect::<Vec<_>>().join(" && "),
            Self::Or(items) => items.iter().map(render).collect::<Vec<_>>().join(" || "),
            Self::Seq(items) => items.iter().map(render).collect::<Vec<_>>().join("; "),
        }
    }

    const fn precedence(&self) -> u8 {
        match self {
            Self::Empty | Self::Cmd(_) => u8::MAX,
            Self::Pipe(_) => 4,
            Self::And(_) => 3,
            Self::Or(_) => 2,
            Self::Seq(_) => 1,
        }
    }
}

fn map_vec<T, R, E>(
    items: Vec<Shell<T>>,
    mapper: &mut impl FnMut(T) -> Result<R, E>,
) -> Result<Vec<Shell<R>>, E> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(item.try_map(mapper)?);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexState {
    Comment,
    QuotedWord(char),
    Backslash,
    BareWord,
    SkipWhitespaces,
    RightAfterQuotedWord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordKind {
    Bare,
    Quoted,
}

const fn is_reserved_bare_char(ch: char) -> bool {
    matches!(
        ch,
        '(' | ')'
            | '$'
            | '~'
            | '&'
            | '?'
            | '*'
            | '!'
            | '\\'
            | '|'
            | '<'
            | '>'
            | '`'
            | '\''
            | '"'
            | '#'
            | '\n'
    )
}

const fn is_quote(ch: char) -> bool {
    matches!(ch, '\'' | '"')
}

struct LocatedChar {
    value: char,
    location: Location,
}

fn locate_chars(input: &str) -> Vec<LocatedChar> {
    let mut out = Vec::with_capacity(input.len() + 1);
    let mut loc = Location::new(1, 1);
    for ch in input.chars().chain(std::iter::once(' ')) {
        out.push(LocatedChar {
            value: ch,
            location: loc,
        });
        loc.column += 1;
        if ch == '\n' {
            loc.line += 1;
            loc.column = 1;
        }
    }
    out
}

fn flush_word(
    word: &mut String,
    word_loc: Location,
    kind: WordKind,
    state: &mut LexState,
    result: &mut Vec<LexerToken>,
) -> Result<(), String> {
    if kind == WordKind::Bare && word.as_str() != "~=" {
        if let Some(bad) = word.chars().find(|&c| is_reserved_bare_char(c)) {
            return Err(format!(
                "{word_loc}: Bare word '{word}' contains reserved character: {bad}. \
                 Please quote the bare word if you want to use the character."
            ));
        }
    }
    if kind == WordKind::Quoted || !word.is_empty() {
        result.push(LexerToken::new(
            word_loc,
            TokenPayload::Word(std::mem::take(word)),
        ));
    }
    *state = LexState::SkipWhitespaces;
    Ok(())
}

/// Lexes an embedded shell string identically to upstream `shellLexer.swift`.
pub fn lex_shell(input: &str) -> Result<Vec<LexerToken>, String> {
    let chars = locate_chars(input);
    let mut state = LexerState::new();
    let mut index = 0usize;

    while let Some(ch) = chars.get(index) {
        index += 1;
        let next_char = chars.get(index).map(|n| n.value);
        state.step(ch.value, ch.location, next_char, &chars, &mut index)?;
    }

    let end_loc = chars
        .last()
        .map_or(Location::new(1, 1), |last| last.location);
    state.finish(end_loc)
}

struct LexerState {
    result: Vec<LexerToken>,
    word: String,
    mode: LexState,
    word_loc: Location,
}

impl LexerState {
    fn new() -> Self {
        Self {
            result: Vec::new(),
            word: String::new(),
            mode: LexState::SkipWhitespaces,
            word_loc: Location::new(1, 1),
        }
    }

    fn flush(&mut self, kind: WordKind) -> Result<(), String> {
        flush_word(
            &mut self.word,
            self.word_loc,
            kind,
            &mut self.mode,
            &mut self.result,
        )
    }

    fn step(
        &mut self,
        c: char,
        loc: Location,
        next_char: Option<char>,
        chars: &[LocatedChar],
        index: &mut usize,
    ) -> Result<(), String> {
        match (self.mode, c) {
            (LexState::Comment, '\n') => {
                self.result
                    .push(LexerToken::new(loc, TokenPayload::Newline));
                self.mode = LexState::SkipWhitespaces;
            }
            (LexState::Comment, _) => {}
            (LexState::QuotedWord(q), cur) if cur == q => {
                self.flush(WordKind::Quoted)?;
                self.mode = LexState::RightAfterQuotedWord;
            }
            (LexState::QuotedWord(_), cur) => self.word.push(cur),
            (LexState::Backslash, '#') => {
                while chars.get(*index).is_some_and(|n| n.value != '\n') {
                    *index += 1;
                }
            }
            (LexState::Backslash, '\n') => self.mode = LexState::SkipWhitespaces,
            (LexState::Backslash, cur) if cur.is_whitespace() => {}
            (LexState::Backslash, cur) => {
                return Err(format!(
                    "{loc}: backslash can be followed only by whitespaces, newlines and comments, \
                     but it is followed by '{cur}'."
                ));
            }
            _ => self.step_unquoted(c, loc, next_char, index)?,
        }
        Ok(())
    }

    fn step_unquoted(
        &mut self,
        c: char,
        loc: Location,
        next_char: Option<char>,
        index: &mut usize,
    ) -> Result<(), String> {
        match (self.mode, c) {
            (_, '\n') => {
                self.flush(WordKind::Bare)?;
                self.result
                    .push(LexerToken::new(loc, TokenPayload::Newline));
            }
            (LexState::RightAfterQuotedWord, cur) if cur.is_whitespace() => {
                self.mode = LexState::SkipWhitespaces;
            }
            (_, '&') if next_char == Some('&') => {
                self.flush(WordKind::Bare)?;
                self.result.push(LexerToken::new(loc, TokenPayload::And));
                *index += 1;
            }
            (_, '|') if next_char == Some('|') => {
                self.flush(WordKind::Bare)?;
                self.result.push(LexerToken::new(loc, TokenPayload::Or));
                *index += 1;
            }
            (_, '|') => {
                self.flush(WordKind::Bare)?;
                self.result.push(LexerToken::new(loc, TokenPayload::Pipe));
            }
            (_, '\\') if next_char == Some('#') => {
                return Err(format!(
                    "{loc}: Please put a space between backslash and a comment start"
                ));
            }
            (_, '\\') => {
                self.flush(WordKind::Bare)?;
                self.mode = LexState::Backslash;
            }
            (_, '#') => {
                self.flush(WordKind::Bare)?;
                self.mode = LexState::Comment;
            }
            (_, ';') => {
                self.flush(WordKind::Bare)?;
                self.result
                    .push(LexerToken::new(loc, TokenPayload::Semicolon));
            }
            (_, '(') => {
                self.flush(WordKind::Bare)?;
                self.result.push(LexerToken::new(loc, TokenPayload::LParen));
            }
            (_, ')') => {
                self.flush(WordKind::Bare)?;
                self.result.push(LexerToken::new(loc, TokenPayload::RParen));
            }
            (LexState::SkipWhitespaces, cur) if is_quote(cur) => {
                self.mode = LexState::QuotedWord(cur);
                self.word_loc = loc;
            }
            (_, cur) if is_quote(cur) => {
                return Err(format!(
                    "{loc}: Please put a space in front of the quote character."
                ));
            }
            (LexState::RightAfterQuotedWord, _) => {
                return Err(format!("{loc}: Please put a space after closing quote."));
            }
            (LexState::SkipWhitespaces, cur) if !cur.is_whitespace() => {
                self.mode = LexState::BareWord;
                self.word_loc = loc;
                self.word.push(cur);
            }
            (LexState::BareWord, cur) if cur.is_whitespace() => self.flush(WordKind::Bare)?,
            (LexState::BareWord, cur) => self.word.push(cur),
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self, end_loc: Location) -> Result<Vec<LexerToken>, String> {
        if let LexState::QuotedWord(q) = self.mode {
            return Err(format!("{end_loc}: Last quote {q} isn't closed."));
        }
        self.result
            .push(LexerToken::new(end_loc, TokenPayload::End));
        for pair in self.result.windows(2) {
            if pair[0].payload == TokenPayload::Newline
                && matches!(
                    pair[1].payload,
                    TokenPayload::And | TokenPayload::Or | TokenPayload::Pipe
                )
            {
                return Err(format!(
                    "{}: Please escape newline with backslash character.",
                    pair[0].location
                ));
            }
        }
        Ok(self.result)
    }
}

/// Lexes and parses an embedded shell string into `Shell<Vec<String>>` enforcing
/// [`MAX_SHELL_AST_DEPTH`] and [`MAX_COMMANDS_PER_TRANSACTION`].
pub fn lex_and_parse_shell(input: &str) -> Result<Shell<Vec<String>>, String> {
    let tokens = lex_shell(input)?;
    parse_shell(&tokens)
}

/// Parses a token slice emitted by [`lex_shell`] matching upstream `shellParser.swift`.
pub fn parse_shell(tokens: &[LexerToken]) -> Result<Shell<Vec<String>>, String> {
    if tokens.is_empty() {
        return Ok(Shell::Empty);
    }
    if tokens.len() == 1 && tokens[0].payload == TokenPayload::End {
        return Ok(Shell::Empty);
    }
    let mut parser = ShellParser {
        tokens,
        index: 0,
        depth: 0,
        cmd_count: 0,
    };
    let ast = parser.parse_seq()?;
    let tok = parser.current();
    if tok.payload != TokenPayload::End {
        return Err(format!(
            "{}: Unexpected token '{}'",
            tok.location, tok.payload
        ));
    }
    Ok(ast)
}

struct ShellParser<'a> {
    tokens: &'a [LexerToken],
    index: usize,
    depth: usize,
    cmd_count: usize,
}

impl ShellParser<'_> {
    fn current(&self) -> &LexerToken {
        self.tokens
            .get(self.index)
            .or_else(|| self.tokens.last())
            .unwrap_or(&SYNTHETIC_END)
    }

    fn parse_seq(&mut self) -> Result<Shell<Vec<String>>, String> {
        let mut items = vec![self.parse_or()?];
        while matches!(
            self.current().payload,
            TokenPayload::Semicolon | TokenPayload::Newline
        ) {
            let mut saw_semicolon = false;
            while matches!(
                self.current().payload,
                TokenPayload::Semicolon | TokenPayload::Newline
            ) {
                saw_semicolon |= self.current().payload == TokenPayload::Semicolon;
                self.index += 1;
            }
            if can_start_or(&self.current().payload) {
                if !saw_semicolon {
                    return Err(format!(
                        "{}: Please use explicit semicolon in place of a newline",
                        self.current().location
                    ));
                }
                items.push(self.parse_or()?);
            }
        }
        Ok(Shell::new_compound(items, Shell::Seq))
    }

    fn parse_or(&mut self) -> Result<Shell<Vec<String>>, String> {
        let mut items = vec![self.parse_and()?];
        while self.current().payload == TokenPayload::Or {
            self.index += 1;
            items.push(self.parse_and()?);
        }
        Ok(Shell::new_compound(items, Shell::Or))
    }

    fn parse_and(&mut self) -> Result<Shell<Vec<String>>, String> {
        let mut items = vec![self.parse_pipe()?];
        while self.current().payload == TokenPayload::And {
            self.index += 1;
            items.push(self.parse_pipe()?);
        }
        Ok(Shell::new_compound(items, Shell::And))
    }

    fn parse_pipe(&mut self) -> Result<Shell<Vec<String>>, String> {
        if self.current().payload == TokenPayload::LParen {
            if self.depth >= MAX_SHELL_AST_DEPTH {
                return Err(format!(
                    "{}: Shell nesting depth exceeds maximum limit ({MAX_SHELL_AST_DEPTH})",
                    self.current().location
                ));
            }
            self.index += 1;
            self.depth += 1;
            let inner = self.parse_seq()?;
            self.depth -= 1;
            let tok = self.current();
            if tok.payload != TokenPayload::RParen {
                return Err(format!(
                    "{}: Expected ')'. Got: '{}'",
                    tok.location, tok.payload
                ));
            }
            self.index += 1;
            return Ok(inner);
        }

        let mut items = vec![self.parse_cmd()?];
        while self.current().payload == TokenPayload::Pipe {
            self.index += 1;
            items.push(self.parse_cmd()?);
        }
        Ok(Shell::new_compound(items, Shell::Pipe))
    }

    fn parse_cmd(&mut self) -> Result<Shell<Vec<String>>, String> {
        let mut words = Vec::new();
        while let Some(tok) = self.tokens.get(self.index) {
            match &tok.payload {
                TokenPayload::Word(w) => {
                    words.push(w.clone());
                    self.index += 1;
                }
                other if words.is_empty() => {
                    return Err(format!(
                        "{}: Expected at least one word. Got: {other}",
                        tok.location
                    ));
                }
                _ => break,
            }
        }
        if words.is_empty() {
            let tok = self.current();
            return Err(format!(
                "{}: Expected at least one word. Got: {}",
                tok.location, tok.payload
            ));
        }
        self.cmd_count += 1;
        if self.cmd_count > MAX_COMMANDS_PER_TRANSACTION {
            return Err(format!(
                "Shell command count exceeds maximum limit ({MAX_COMMANDS_PER_TRANSACTION})"
            ));
        }
        Ok(Shell::Cmd(words))
    }
}

const SYNTHETIC_END: LexerToken = LexerToken {
    location: Location { line: 1, column: 1 },
    payload: TokenPayload::End,
};

const fn can_start_or(payload: &TokenPayload) -> bool {
    matches!(payload, TokenPayload::Word(_) | TokenPayload::LParen)
}
