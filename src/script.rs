//! A small, dependency-free parser for the subset of Groovy and Kotlin used in
//! Gradle build scripts (`build.gradle`, `build.gradle.kts`, settings files).
//!
//! It is intentionally not a general Groovy/Kotlin parser. It understands
//! nested blocks, command-style calls (`implementation 'g:a:v'`), Kotlin-style
//! calls (`implementation("g:a:v")`), assignments, method chains, lists, maps,
//! string interpolation markers, trailing lambdas and plugin `version`/`apply`
//! suffixes.

use anyhow::{anyhow, bail, Result};

#[derive(Clone, Debug)]
pub struct Script {
    pub stmts: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Assign {
        target: Expr,
        op: AssignOp,
        value: Expr,
    },
    Expr(Expr),
    If {
        cond: Expr,
        then_block: Block,
        else_block: Option<Block>,
    },
    /// `throw new GradleException(...)` / `throw expr`.
    Throw(Expr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub stmts: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Str {
        value: String,
        interpolate: bool,
    },
    Regex(String),
    Num(String),
    Bool(bool),
    Null,
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Ident(String),
    Member {
        object: Box<Expr>,
        name: String,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        block: Option<Block>,
    },
    /// `id("x") version "1.0" apply false`
    Keyword {
        receiver: Box<Expr>,
        keyword: String,
        args: Vec<Expr>,
    },
    /// `sourceSets["main"]`
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
    },
    /// Kotlin-style generic type arguments, e.g. `withType<JavaCompile>`.
    Typed {
        object: Box<Expr>,
        type_name: String,
    },
    Unary {
        op: String,
        expr: Box<Expr>,
    },
    Binary {
        op: String,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Elvis {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// A Groovy/Kotlin closure literal. glasew does not execute arbitrary
    /// closures, but parsing them lets unsupported task blocks coexist with
    /// the parts of a build script that are supported.
    #[allow(dead_code)]
    Closure(Block),
    /// `expr as Type` (Groovy cast / Kotlin-ish coercion).
    Cast {
        expr: Box<Expr>,
        type_name: String,
    },
}

impl Expr {
    pub fn str(value: impl Into<String>) -> Expr {
        Expr::Str {
            value: value.into(),
            interpolate: false,
        }
    }

    /// If the expression is a static dot-path (no calls), return its segments.
    pub fn static_path(&self) -> Option<Vec<String>> {
        match self {
            Expr::Ident(name) => Some(vec![name.clone()]),
            Expr::Member { object, name } => {
                let mut path = object.static_path()?;
                path.push(name.clone());
                Some(path)
            }
            Expr::Index { object, index } => {
                let mut path = object.static_path()?;
                if let Expr::Str { value, .. } = index.as_ref() {
                    path.push(value.clone());
                    Some(path)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Str { value: String, interpolate: bool },
    Regex(String),
    Num(String),
    Sym(String),
    Newline,
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: usize,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

struct Lexer<'a> {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    _src: &'a str,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            line: 1,
            _src: src,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn starts_with(&self, s: &str) -> bool {
        s.chars()
            .enumerate()
            .all(|(i, c)| self.peek_at(i) == Some(c))
    }

    fn tokenize(mut self) -> Result<Vec<Token>> {
        let mut tokens: Vec<Token> = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '\r' {
                self.pos += 1;
                continue;
            }
            if ch == '\n' {
                let line = self.line;
                self.bump();
                // Collapse consecutive newlines; the parser only cares that a
                // separator exists.
                if !matches!(tokens.last().map(|t| &t.tok), Some(Tok::Newline)) {
                    tokens.push(Token {
                        tok: Tok::Newline,
                        line,
                    });
                }
                continue;
            }
            if ch == ' ' || ch == '\t' || ch == '\u{feff}' {
                self.pos += 1;
                continue;
            }
            if ch == '#' && self.pos == 0 && self.peek_at(1) == Some('!') {
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.pos += 1;
                }
                continue;
            }
            if self.starts_with("//") {
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.pos += 1;
                }
                continue;
            }
            if self.starts_with("/*") {
                let start_line = self.line;
                self.pos += 2;
                let mut closed = false;
                while self.pos < self.chars.len() {
                    if self.starts_with("*/") {
                        self.pos += 2;
                        closed = true;
                        break;
                    }
                    self.bump();
                }
                if !closed {
                    bail!("unterminated block comment starting at line {}", start_line);
                }
                continue;
            }
            let line = self.line;
            if ch == '/'
                && matches!(
                    tokens.last().map(|t| &t.tok),
                    Some(Tok::Sym(op)) if op == "=~" || op == "!~" || op == "==~"
                )
            {
                let pattern = self.lex_regex(line)?;
                tokens.push(Token {
                    tok: Tok::Regex(pattern),
                    line,
                });
                continue;
            }
            if ch == '\'' || ch == '"' {
                let tok = self.lex_string(ch, line)?;
                tokens.push(Token { tok, line });
                continue;
            }
            if ch.is_ascii_digit() {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() || c == '_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.peek() == Some('.')
                    && self.peek_at(1).map(|c| c.is_ascii_digit()).unwrap_or(false)
                {
                    self.pos += 1;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_digit() || c == '_' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                // optional suffix like L / f / d
                if let Some(c) = self.peek() {
                    if matches!(c, 'L' | 'l' | 'f' | 'F' | 'd' | 'D') {
                        self.pos += 1;
                    }
                }
                let raw: String = self.chars[start..self.pos].iter().collect();
                tokens.push(Token {
                    tok: Tok::Num(raw),
                    line,
                });
                continue;
            }
            if is_ident_start(ch) {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if is_ident_continue(c) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                let ident: String = self.chars[start..self.pos].iter().collect();
                tokens.push(Token {
                    tok: Tok::Ident(ident),
                    line,
                });
                continue;
            }
            let multi = [
                "?:", "==~", "=~", "!~", "==", "!=", "<=", ">=", "&&", "||", "+=", "-=", "*=",
                "/=", "->", "<<", "++", "--", "::", "..", "*.",
            ];
            let mut matched = None;
            for op in multi {
                if self.starts_with(op) {
                    matched = Some(op);
                    break;
                }
            }
            if let Some(op) = matched {
                self.pos += op.chars().count();
                tokens.push(Token {
                    tok: Tok::Sym(op.to_string()),
                    line,
                });
                continue;
            }
            if "{}()[],:;=.+-*/%!<>?&|@".contains(ch) {
                self.bump();
                tokens.push(Token {
                    tok: Tok::Sym(ch.to_string()),
                    line,
                });
                continue;
            }
            bail!("unexpected character {:?} at line {}", ch, line);
        }
        tokens.push(Token {
            tok: Tok::Eof,
            line: self.line,
        });
        Ok(tokens)
    }

    fn lex_regex(&mut self, start_line: usize) -> Result<String> {
        self.bump(); // opening '/'
        let mut out = String::new();
        loop {
            let Some(ch) = self.peek() else {
                bail!("unterminated regex starting at line {}", start_line);
            };
            if ch == '\\' {
                self.bump();
                let Some(next) = self.peek() else {
                    bail!("unterminated regex starting at line {}", start_line);
                };
                out.push('\\');
                out.push(next);
                self.bump();
            } else if ch == '/' {
                self.bump();
                return Ok(out);
            } else if ch == '\n' {
                bail!("unterminated regex starting at line {}", start_line);
            } else {
                out.push(ch);
                self.bump();
            }
        }
    }

    fn lex_string(&mut self, quote: char, start_line: usize) -> Result<Tok> {
        let triple = self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote);
        if triple {
            self.pos += 3;
        } else {
            self.pos += 1;
        }
        let interpolate = quote == '"';
        let mut value = String::new();
        loop {
            let Some(ch) = self.peek() else {
                bail!("unterminated string starting at line {}", start_line);
            };
            if triple {
                if ch == quote && self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote) {
                    self.pos += 3;
                    return Ok(Tok::Str { value, interpolate });
                }
            } else if ch == quote {
                self.bump();
                return Ok(Tok::Str { value, interpolate });
            } else if ch == '\n' {
                bail!("unterminated string starting at line {}", start_line);
            }
            if ch == '\\' {
                self.bump();
                let Some(esc) = self.peek() else {
                    bail!("unterminated escape sequence at line {}", self.line);
                };
                match esc {
                    'n' => {
                        self.bump();
                        value.push('\n');
                    }
                    't' => {
                        self.bump();
                        value.push('\t');
                    }
                    'r' => {
                        self.bump();
                        value.push('\r');
                    }
                    'b' => {
                        self.bump();
                        value.push('\u{0008}');
                    }
                    'f' => {
                        self.bump();
                        value.push('\u{000c}');
                    }
                    '\\' => {
                        self.bump();
                        value.push('\\');
                    }
                    '\'' => {
                        self.bump();
                        value.push('\'');
                    }
                    '"' => {
                        self.bump();
                        value.push('"');
                    }
                    '$' => {
                        self.bump();
                        // Keep the dollar sign, but mark it as escaped by
                        // using a private marker. Evaluated in eval.rs.
                        value.push('\u{1}');
                    }
                    'u' => {
                        self.bump();
                        let mut hex = String::new();
                        for _ in 0..4 {
                            let Some(h) = self.peek() else {
                                bail!("invalid unicode escape at line {}", self.line);
                            };
                            if !h.is_ascii_hexdigit() {
                                bail!("invalid unicode escape at line {}", self.line);
                            }
                            hex.push(h);
                            self.bump();
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if let Some(c) = char::from_u32(code) {
                                value.push(c);
                            }
                        }
                    }
                    '\n' => {
                        // line continuation
                        self.bump();
                    }
                    '\r' => {
                        self.bump();
                        if self.peek() == Some('\n') {
                            self.bump();
                        }
                    }
                    other => {
                        self.bump();
                        value.push('\\');
                        value.push(other);
                    }
                }
                continue;
            }
            self.bump();
            value.push(ch);
        }
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> &Tok {
        &self.tokens[self.pos.min(self.tokens.len() - 1)].tok
    }

    fn peek_n(&self, n: usize) -> &Tok {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)].tok
    }

    fn line(&self) -> usize {
        self.tokens[self.pos.min(self.tokens.len() - 1)].line
    }

    fn next(&mut self) -> Tok {
        let tok = self.peek().clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        tok
    }

    fn is_sym(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Sym(x) if x == s)
    }

    fn is_sym_at(&self, n: usize, s: &str) -> bool {
        matches!(self.peek_n(n), Tok::Sym(x) if x == s)
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if self.is_sym(s) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_sym(&mut self, s: &str) -> Result<()> {
        if self.eat_sym(s) {
            Ok(())
        } else {
            bail!(
                "expected '{}' at line {}, found {:?}",
                s,
                self.line(),
                self.peek()
            )
        }
    }

    fn is_ident(&self, name: &str) -> bool {
        matches!(self.peek(), Tok::Ident(x) if x == name)
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Tok::Newline) {
            self.next();
        }
    }

    fn skip_separators(&mut self) {
        loop {
            match self.peek() {
                Tok::Newline => {
                    self.next();
                }
                Tok::Sym(s) if s == ";" => {
                    self.next();
                }
                _ => break,
            }
        }
    }

    fn parse_script(&mut self) -> Result<Script> {
        let mut stmts = Vec::new();
        loop {
            self.skip_separators();
            if matches!(self.peek(), Tok::Eof) {
                break;
            }
            if self.is_sym("}") {
                bail!("unexpected '}}' at line {}", self.line());
            }
            let stmt = self.parse_stmt()?;
            stmts.push(stmt);
            self.expect_stmt_end()?;
        }
        Ok(Script { stmts })
    }

    fn expect_stmt_end(&self) -> Result<()> {
        match self.peek() {
            Tok::Newline | Tok::Eof => Ok(()),
            Tok::Sym(s) if s == ";" || s == "}" => Ok(()),
            other => bail!(
                "unexpected token {:?} at line {} (expected newline, ';' or '}}')",
                other,
                self.line()
            ),
        }
    }

    fn closure_arrow_ahead(&self) -> bool {
        let mut n = 0usize;
        if self.is_sym_at(n, "->") {
            return true;
        }
        loop {
            if !matches!(self.peek_n(n), Tok::Ident(_)) {
                return false;
            }
            n += 1;
            if self.is_sym_at(n, "->") {
                return true;
            }
            if self.is_sym_at(n, ",") {
                n += 1;
                continue;
            }
            return false;
        }
    }

    fn consume_closure_params(&mut self) {
        while !self.is_sym("->") && !matches!(self.peek(), Tok::Eof) {
            self.next();
        }
        if self.is_sym("->") {
            self.next();
        }
    }

    fn parse_block(&mut self) -> Result<Block> {
        self.expect_sym("{")?;
        // Optional closure lambda parameters: `{ a, b -> ... }` / `{ -> ... }`
        if self.closure_arrow_ahead() {
            self.consume_closure_params();
        }
        let mut stmts = Vec::new();
        loop {
            self.skip_separators();
            if self.eat_sym("}") {
                break;
            }
            if matches!(self.peek(), Tok::Eof) {
                bail!("unterminated block starting near line {}", self.line());
            }
            let stmt = self.parse_stmt()?;
            stmts.push(stmt);
            self.expect_stmt_end()?;
        }
        Ok(Block { stmts })
    }

    fn parse_if_stmt(&mut self) -> Result<Stmt> {
        self.next(); // if
        self.expect_sym("(")?;
        self.skip_newlines();
        let cond = self.parse_expr()?;
        self.skip_newlines();
        self.expect_sym(")")?;
        self.skip_newlines();
        let then_block = self.parse_block()?;
        let save = self.pos;
        self.skip_separators();
        let else_block = if self.is_ident("else") {
            self.next();
            self.skip_newlines();
            if self.is_ident("if") && self.is_sym_at(1, "(") {
                let nested = self.parse_if_stmt()?;
                Some(Block {
                    stmts: vec![nested],
                })
            } else {
                Some(self.parse_block()?)
            }
        } else {
            self.pos = save;
            None
        };
        Ok(Stmt::If {
            cond,
            then_block,
            else_block,
        })
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        if self.is_ident("if") && self.is_sym_at(1, "(") {
            return self.parse_if_stmt();
        }
        // Groovy class declarations (for custom task types in applied
        // scripts) are not executed by glasew; skip the whole declaration so
        // the rest of the script remains parseable.
        if self.is_ident("class")
            || self.is_ident("interface")
            || self.is_ident("enum")
            || (self.is_ident("abstract")
                && matches!(self.peek_n(1), Tok::Ident(name) if name == "class"))
        {
            while !self.is_sym("{") && !matches!(self.peek(), Tok::Eof) {
                self.next();
            }
            if self.is_sym("{") {
                let mut depth = 0usize;
                while !matches!(self.peek(), Tok::Eof) {
                    if self.is_sym("{") {
                        depth += 1;
                        self.next();
                    } else if self.is_sym("}") {
                        depth -= 1;
                        self.next();
                        if depth == 0 {
                            break;
                        }
                    } else {
                        self.next();
                    }
                }
                if depth != 0 {
                    bail!("unterminated class declaration near line {}", self.line());
                }
            }
            return Ok(Stmt::Expr(Expr::Null));
        }
        if self.is_ident("throw") {
            self.next();
            self.skip_newlines();
            let expr = self.parse_expr()?;
            return Ok(Stmt::Throw(expr));
        }
        // Groovy `def x = ...` and Kotlin `val x = ...` / `var x = ...` are
        // treated as plain assignments to extra properties.
        if self.is_ident("def") || self.is_ident("val") || self.is_ident("var") {
            self.next();
        } else if matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_n(1), Tok::Ident(_))
            && self.is_sym_at(2, "=")
        {
            // Java-style local declaration: `File out = file('x')`.
            self.next();
        }
        let lhs = self.parse_expr()?;
        let op = if self.is_sym("=") {
            Some(AssignOp::Assign)
        } else if self.is_sym("+=") {
            Some(AssignOp::Add)
        } else if self.is_sym("-=") {
            Some(AssignOp::Sub)
        } else {
            None
        };
        if let Some(op) = op {
            self.next();
            self.skip_newlines();
            let value = self.parse_expr()?;
            return Ok(Stmt::Assign {
                target: lhs,
                op,
                value,
            });
        }
        let mut expr = lhs;
        if self.can_start_command_arg() {
            let args = self.parse_command_args()?;
            let mut call = Expr::Call {
                callee: Box::new(expr),
                args,
                block: None,
            };
            if self.is_sym("{") {
                let block = self.parse_block()?;
                call = attach_block(call, block);
            }
            expr = self.parse_keyword_suffix(call)?;
        }
        Ok(Stmt::Expr(expr))
    }

    fn can_start_command_arg(&self) -> bool {
        match self.peek() {
            Tok::Str { .. } | Tok::Num(_) | Tok::Ident(_) => true,
            Tok::Sym(s) if s == "[" || s == "(" => false,
            _ => false,
        }
    }

    fn is_named_arg_ahead(&self) -> bool {
        matches!(self.peek(), Tok::Ident(_) | Tok::Str { .. } | Tok::Num(_))
            && self.is_sym_at(1, ":")
    }

    fn is_kotlin_named_ahead(&self) -> bool {
        matches!(self.peek(), Tok::Ident(_)) && self.is_sym_at(1, "=")
    }

    fn parse_named_key(&mut self) -> Result<Expr> {
        let line = self.line();
        match self.next() {
            Tok::Ident(name) => Ok(Expr::str(name)),
            Tok::Str { value, interpolate } => Ok(Expr::Str { value, interpolate }),
            Tok::Num(raw) => Ok(Expr::str(raw)),
            other => bail!("invalid named argument key {:?} at line {}", other, line),
        }
    }

    fn parse_command_args(&mut self) -> Result<Vec<Expr>> {
        let mut args = Vec::new();
        loop {
            if self.is_named_arg_ahead() {
                let mut pairs = Vec::new();
                loop {
                    let key = self.parse_named_key()?;
                    self.expect_sym(":")?;
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    pairs.push((key, value));
                    if self.eat_sym(",") {
                        self.skip_newlines();
                        if self.is_named_arg_ahead() {
                            continue;
                        }
                    }
                    break;
                }
                args.push(Expr::Map(pairs));
                if self.eat_sym(",") {
                    self.skip_newlines();
                    continue;
                }
                break;
            }
            let arg = self.parse_expr()?;
            args.push(arg);
            if self.eat_sym(",") {
                self.skip_newlines();
                continue;
            }
            break;
        }
        Ok(args)
    }

    fn keyword_suffix_ahead(&self) -> bool {
        let is_kw = matches!(self.peek(), Tok::Ident(name) if name == "version" || name == "apply");
        if !is_kw {
            return false;
        }
        match self.peek_n(1) {
            Tok::Str { .. } | Tok::Num(_) | Tok::Ident(_) => true,
            Tok::Sym(s) => s == "(" || s == "[",
            _ => false,
        }
    }

    fn parse_keyword_suffix(&mut self, mut expr: Expr) -> Result<Expr> {
        loop {
            let kw = match self.peek() {
                Tok::Ident(name) if name == "version" || name == "apply" => name.clone(),
                _ => break,
            };
            // Don't treat `version = ...` or a named argument `apply ...:`
            // as a suffix.
            match self.peek_n(1) {
                Tok::Sym(s) if s == "=" || s == ":" || s == "+=" => break,
                Tok::Newline | Tok::Eof => break,
                Tok::Sym(s) if s == "}" || s == ")" || s == "," => break,
                _ => {}
            }
            self.next();
            let args = if self.is_sym("(") {
                self.parse_paren_args()?
            } else {
                vec![self.parse_expr()?]
            };
            expr = Expr::Keyword {
                receiver: Box::new(expr),
                keyword: kw,
                args,
            };
        }
        Ok(expr)
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_elvis()
    }

    fn parse_elvis(&mut self) -> Result<Expr> {
        let mut left = self.parse_ternary()?;
        while self.eat_sym("?:") {
            self.skip_newlines();
            let right = self.parse_ternary()?;
            left = Expr::Elvis {
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_ternary(&mut self) -> Result<Expr> {
        let cond = self.parse_or()?;
        if self.eat_sym("?") {
            self.skip_newlines();
            let then_expr = self.parse_expr()?;
            self.skip_newlines();
            self.expect_sym(":")?;
            self.skip_newlines();
            let else_expr = self.parse_expr()?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            })
        } else {
            Ok(cond)
        }
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.eat_sym("||") {
            self.skip_newlines();
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: "||".into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_equality()?;
        while self.eat_sym("&&") {
            self.skip_newlines();
            let right = self.parse_equality()?;
            left = Expr::Binary {
                op: "&&".into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr> {
        let mut left = self.parse_additive()?;
        loop {
            let op = if self.eat_sym("=~") {
                "=~"
            } else if self.eat_sym("==~") {
                "==~"
            } else if self.eat_sym("!~") {
                "!~"
            } else if self.eat_sym("==") {
                "=="
            } else if self.eat_sym("!=") {
                "!="
            } else {
                break;
            };
            self.skip_newlines();
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op: op.into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = if self.eat_sym("+") {
                "+"
            } else if self.eat_sym("-") {
                "-"
            } else if self.is_ident("to") {
                // Kotlin infix `key to value` used in manifest attributes.
                self.next();
                "to"
            } else {
                break;
            };
            // A newline after an operator is allowed.
            self.skip_newlines();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op: op.into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat_sym("*") {
                "*"
            } else if self.eat_sym("/") {
                "/"
            } else if self.eat_sym("%") {
                "%"
            } else {
                break;
            };
            self.skip_newlines();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op: op.into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        for op in ["!", "-", "+"] {
            if self.eat_sym(op) {
                let expr = self.parse_unary()?;
                return Ok(Expr::Unary {
                    op: op.into(),
                    expr: Box::new(expr),
                });
            }
        }
        self.parse_postfix()
    }

    /// Kotlin generic type arguments after a callee:
    /// `tasks.withType<JavaCompile>().configureEach { ... }`.
    /// Returns the simple type name (e.g. `JavaCompile`) when consumed.
    fn try_skip_type_args(&mut self) -> Option<String> {
        if !self.is_sym("<") {
            return None;
        }
        let save = self.pos;
        self.next();
        let mut depth = 1usize;
        let mut steps = 0usize;
        let mut names: Vec<String> = Vec::new();
        while depth > 0 {
            steps += 1;
            if steps > 64 {
                self.pos = save;
                return None;
            }
            match self.peek() {
                Tok::Sym(s) if s == "<" => {
                    depth += 1;
                    self.next();
                }
                Tok::Sym(s) if s == ">" => {
                    depth -= 1;
                    self.next();
                }
                Tok::Ident(name) => {
                    if depth == 1 {
                        names.push(name.clone());
                    }
                    self.next();
                }
                Tok::Sym(s)
                    if s == "." || s == "," || s == "?" || s == "*" || s == "[" || s == "]" =>
                {
                    self.next();
                }
                _ => {
                    self.pos = save;
                    return None;
                }
            }
        }
        // After generic arguments there must be a call, lambda or member.
        let ok = matches!(self.peek(), Tok::Sym(s) if s == "(" || s == "{" || s == ".");
        if !ok {
            self.pos = save;
            return None;
        }
        Some(names.join("."))
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat_sym(".") || self.eat_sym("*.") {
                self.skip_newlines();
                let line = self.line();
                let name = match self.next() {
                    Tok::Ident(name) => name,
                    Tok::Str { value, .. } => value,
                    other => bail!(
                        "expected member name after '.' at line {}, found {:?}",
                        line,
                        other
                    ),
                };
                expr = Expr::Member {
                    object: Box::new(expr),
                    name,
                };
            } else if self.is_sym("(") {
                let args = self.parse_paren_args()?;
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args,
                    block: None,
                };
            } else if self.is_sym("[") {
                self.next();
                self.skip_newlines();
                let index = self.parse_expr()?;
                self.skip_newlines();
                self.expect_sym("]")?;
                expr = Expr::Index {
                    object: Box::new(expr),
                    index: Box::new(index),
                };
            } else if self.is_sym("{") {
                let block = self.parse_block()?;
                expr = match expr {
                    Expr::Call {
                        callee,
                        args,
                        block: None,
                    } => Expr::Call {
                        callee,
                        args,
                        block: Some(block),
                    },
                    other => Expr::Call {
                        callee: Box::new(other),
                        args: Vec::new(),
                        block: Some(block),
                    },
                };
            } else if self.is_ident("as") && matches!(self.peek_n(1), Tok::Ident(_)) {
                self.next();
                let type_name = match self.next() {
                    Tok::Ident(name) => name,
                    _ => unreachable!(),
                };
                expr = Expr::Cast {
                    expr: Box::new(expr),
                    type_name,
                };
            } else if self.eat_sym("::") {
                // Kotlin class references such as PasswordCredentials::class
                // are not meaningful to the build model; consume them so the
                // surrounding call still parses.
                if matches!(self.peek(), Tok::Ident(_)) {
                    self.next();
                }
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args: Vec::new(),
                    block: None,
                };
            } else if let Some(type_name) = self.try_skip_type_args() {
                expr = Expr::Typed {
                    object: Box::new(expr),
                    type_name,
                };
            } else if self.keyword_suffix_ahead() && matches!(expr, Expr::Call { .. }) {
                // Plugin `version` / `apply` suffixes only belong to calls:
                // id("x") version "1.0" apply false. Restricting this to Call
                // prevents `id 'x' version '1.0'` from attaching the suffix to
                // the string literal argument instead of the `id` call.
                expr = self.parse_keyword_suffix(expr)?;
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_paren_args(&mut self) -> Result<Vec<Expr>> {
        self.expect_sym("(")?;
        self.skip_newlines();
        let mut args = Vec::new();
        if self.eat_sym(")") {
            return Ok(args);
        }
        loop {
            self.skip_newlines();
            if self.is_kotlin_named_ahead() {
                let mut pairs = Vec::new();
                loop {
                    let name = match self.next() {
                        Tok::Ident(name) => name,
                        _ => unreachable!(),
                    };
                    self.expect_sym("=")?;
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    pairs.push((Expr::str(name), value));
                    self.skip_newlines();
                    if self.is_sym(",") {
                        let save = self.pos;
                        self.next();
                        self.skip_newlines();
                        if self.is_kotlin_named_ahead() {
                            continue;
                        }
                        self.pos = save;
                    }
                    break;
                }
                args.push(Expr::Map(pairs));
            } else if self.is_named_arg_ahead() {
                // Groovy named arguments inside parentheses:
                // fileTree(dir: 'libs', include: ['*.jar'])
                let mut pairs = Vec::new();
                loop {
                    let key = self.parse_named_key()?;
                    self.expect_sym(":")?;
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    pairs.push((key, value));
                    self.skip_newlines();
                    if self.is_sym(",") {
                        let save = self.pos;
                        self.next();
                        self.skip_newlines();
                        if self.is_named_arg_ahead() {
                            continue;
                        }
                        self.pos = save;
                    }
                    break;
                }
                args.push(Expr::Map(pairs));
            } else {
                args.push(self.parse_expr()?);
            }
            self.skip_newlines();
            if self.eat_sym(",") {
                self.skip_newlines();
                if self.eat_sym(")") {
                    break;
                }
                continue;
            }
            self.expect_sym(")")?;
            break;
        }
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let line = self.line();
        match self.next() {
            Tok::Str { value, interpolate } => Ok(Expr::Str { value, interpolate }),
            Tok::Regex(pattern) => Ok(Expr::Regex(pattern)),
            Tok::Num(raw) => Ok(Expr::Num(raw)),
            Tok::Ident(name) => match name.as_str() {
                "true" => Ok(Expr::Bool(true)),
                "false" => Ok(Expr::Bool(false)),
                "null" => Ok(Expr::Null),
                "new" => {
                    self.skip_newlines();
                    let mut type_name = match self.next() {
                        Tok::Ident(part) => part,
                        other => bail!(
                            "expected type name after 'new' at line {}, found {:?}",
                            line,
                            other
                        ),
                    };
                    while self.eat_sym(".") {
                        match self.next() {
                            Tok::Ident(part) => {
                                type_name.push('.');
                                type_name.push_str(&part);
                            }
                            other => bail!(
                                "expected type name after '.' at line {}, found {:?}",
                                self.line(),
                                other
                            ),
                        }
                    }
                    let args = if self.is_sym("(") {
                        self.parse_paren_args()?
                    } else {
                        Vec::new()
                    };
                    Ok(Expr::Call {
                        callee: Box::new(Expr::Ident(type_name)),
                        args,
                        block: None,
                    })
                }
                _ => Ok(Expr::Ident(name)),
            },
            Tok::Sym(s) if s == "(" => {
                self.skip_newlines();
                let expr = self.parse_expr()?;
                self.skip_newlines();
                self.expect_sym(")")?;
                Ok(expr)
            }
            Tok::Sym(s) if s == "[" => self.parse_list_or_map(),
            Tok::Sym(s) if s == "{" => {
                self.pos -= 1;
                let block = self.parse_block()?;
                Ok(Expr::Closure(block))
            }
            other => bail!("unexpected token {:?} at line {}", other, line),
        }
    }

    fn parse_list_or_map(&mut self) -> Result<Expr> {
        self.skip_newlines();
        if self.eat_sym("]") {
            return Ok(Expr::List(Vec::new()));
        }
        if self.eat_sym(":") {
            self.skip_newlines();
            self.expect_sym("]")?;
            return Ok(Expr::Map(Vec::new()));
        }
        let first = self.parse_expr()?;
        self.skip_newlines();
        if self.eat_sym(":") {
            let key = map_key(first);
            self.skip_newlines();
            let value = self.parse_expr()?;
            let mut entries = vec![(key, value)];
            loop {
                self.skip_newlines();
                if self.eat_sym("]") {
                    break;
                }
                self.expect_sym(",")?;
                self.skip_newlines();
                if self.eat_sym("]") {
                    break;
                }
                let key_expr = self.parse_expr()?;
                let key = map_key(key_expr);
                self.skip_newlines();
                self.expect_sym(":")?;
                self.skip_newlines();
                let value = self.parse_expr()?;
                entries.push((key, value));
            }
            Ok(Expr::Map(entries))
        } else {
            let mut items = vec![first];
            loop {
                self.skip_newlines();
                if self.eat_sym("]") {
                    break;
                }
                self.expect_sym(",")?;
                self.skip_newlines();
                if self.eat_sym("]") {
                    break;
                }
                items.push(self.parse_expr()?);
            }
            Ok(Expr::List(items))
        }
    }
}

fn map_key(expr: Expr) -> Expr {
    match expr {
        Expr::Ident(name) => Expr::str(name),
        other => other,
    }
}

fn attach_block(call: Expr, block: Block) -> Expr {
    match call {
        Expr::Call {
            callee,
            args,
            block: None,
        } => Expr::Call {
            callee,
            args,
            block: Some(block),
        },
        other => Expr::Call {
            callee: Box::new(other),
            args: Vec::new(),
            block: Some(block),
        },
    }
}

pub fn parse_script(src: &str) -> Result<Script> {
    let tokens = Lexer::new(src).tokenize()?;
    let mut parser = Parser::new(tokens);
    parser.parse_script()
}

/// Parse a single expression, used for `${...}` string interpolation.
pub fn parse_expression(src: &str) -> Result<Expr> {
    let tokens = Lexer::new(src).tokenize()?;
    let mut parser = Parser::new(tokens);
    parser.skip_newlines();
    let expr = parser.parse_expr()?;
    parser.skip_newlines();
    if !matches!(parser.peek(), Tok::Eof) {
        return Err(anyhow!(
            "unexpected trailing tokens in expression `{}`",
            src
        ));
    }
    Ok(expr)
}

/// Render an expression back to a compact, path-like string. Used to detect a
/// few patterns such as `tasks.withType(JavaCompile)`.
pub fn expr_label(expr: &Expr) -> String {
    match expr {
        Expr::Ident(name) => name.clone(),
        Expr::Member { object, name } => format!("{}.{}", expr_label(object), name),
        Expr::Call { callee, args, .. } => {
            let joined: Vec<String> = args.iter().map(expr_label).collect();
            format!("{}({})", expr_label(callee), joined.join(","))
        }
        Expr::Index { object, index } => format!("{}[{}]", expr_label(object), expr_label(index)),
        Expr::Typed { object, type_name } => format!("{}<{}>", expr_label(object), type_name),
        Expr::Keyword {
            receiver,
            keyword,
            args,
        } => {
            let joined: Vec<String> = args.iter().map(expr_label).collect();
            format!("{} {} {}", expr_label(receiver), keyword, joined.join(","))
        }
        Expr::Str { value, .. } => format!("\"{}\"", value),
        Expr::Regex(pattern) => format!("/{}/", pattern),
        Expr::Num(n) => n.clone(),
        Expr::Bool(b) => b.to_string(),
        Expr::Null => "null".into(),
        Expr::List(items) => format!(
            "[{}]",
            items.iter().map(expr_label).collect::<Vec<_>>().join(",")
        ),
        Expr::Map(_) => "{map}".into(),
        Expr::Unary { op, expr } => format!("{}{}", op, expr_label(expr)),
        Expr::Binary { op, left, right } => {
            format!("{} {} {}", expr_label(left), op, expr_label(right))
        }
        Expr::Ternary { .. } => "{ternary}".into(),
        Expr::Elvis { left, right } => format!("{} ?: {}", expr_label(left), expr_label(right)),
        Expr::Closure(_) => "{closure}".into(),
        Expr::Cast { expr, type_name } => format!("{} as {}", expr_label(expr), type_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groovy_build_script() {
        let src = r#"
            plugins {
                id 'java'
                id 'application'
            }
            group = 'com.example'
            version = "1.0.${patch}"
            repositories {
                mavenCentral()
            }
            dependencies {
                implementation 'com.google.guava:guava:33.3.1-jre'
                implementation('org.slf4j:slf4j-api:2.0.16') {
                    exclude group: 'org.slf4j', module: 'slf4j-simple'
                }
                testImplementation 'org.junit.jupiter:junit-jupiter:5.11.4'
            }
            application {
                mainClass = 'com.example.App'
            }
            java {
                toolchain {
                    languageVersion = JavaLanguageVersion.of(27)
                }
            }
            jar {
                manifest {
                    attributes 'Main-Class': 'com.example.App', 'X-Test': 'yes'
                }
            }
        "#;
        let script = parse_script(src).unwrap();
        assert_eq!(script.stmts.len(), 8);
    }

    #[test]
    fn parses_kotlin_dsl_and_plugins() {
        let src = r#"
            plugins {
                java
                id("org.springframework.boot") version "3.4.0" apply false
                kotlin("jvm") version "2.1.0"
            }
            dependencies {
                implementation("com.google.guava:guava:33.3.1-jre")
                implementation(platform("org.junit:junit-bom:5.11.4"))
                implementation(libs.bundles.netty)
                testImplementation(libs.junit.jupiter)
            }
            tasks.withType<JavaCompile>().configureEach {
                options.release = 27
            }
            tasks.test {
                useJUnitPlatform()
            }
            sourceSets["main"].java.srcDirs("src/main/java", "src/generated/java")
            application {
                mainClass.set("com.example.App")
            }
        "#;
        let script = parse_script(src).unwrap();
        assert!(script.stmts.len() >= 6);
    }

    #[test]
    fn parses_groovy_named_args_in_parens() {
        let script = parse_script(
            "dependencies { implementation fileTree(dir: 'libs', include: ['*.jar'])\n implementation project(path: ':lib') }",
        )
        .unwrap();
        assert_eq!(script.stmts.len(), 1);
    }

    #[test]
    fn parses_conditionals_closures_and_casts() {
        let src = r#"
            def out = layout.buildDirectory.dir('generated')
            if (file("x.jar").isFile()) {
                compileOnly files("x.jar")
            } else {
                compileOnly("com.github.LyXith:create-fly-fly:pack-26.3-latest") {
                    transitive = false
                }
            }
            artifacts {
                from({ configurations.natives.collect { zipTree(it) } })
            }
            tasks.register('copy', Copy) {
                eachFile { details -> details.path = details.path.replaceFirst('^jni/', 'native/') }
                into out
            }
            options.release = java_version as int
            tasks.withType(JavaCompile).configureEach {
                options.release = java_version as int
                options.encoding = 'UTF-8'
            }
        "#;
        let script = parse_script(src).unwrap();
        assert_eq!(script.stmts.len(), 6);
        assert!(matches!(script.stmts[1], Stmt::If { .. }));
    }

    #[test]
    fn parses_throw_new_exception() {
        let src = r#"
            dependencies {
                def jar = providers.gradleProperty('jar').getOrElse("build/x.jar")
                if (!file(jar).isFile()) {
                    throw new GradleException(
                        "missing: ${jar}\n" +
                            "build it first")
                }
            }
        "#;
        let script = parse_script(src).unwrap();
        let Stmt::Expr(Expr::Call {
            block: Some(block), ..
        }) = &script.stmts[0]
        else {
            panic!("expected dependencies block");
        };
        assert!(matches!(block.stmts[0], Stmt::Assign { .. }));
        let Stmt::If { then_block, .. } = &block.stmts[1] else {
            panic!("expected if statement");
        };
        assert!(matches!(then_block.stmts[0], Stmt::Throw(_)));
    }

    #[test]
    fn parses_lists_maps_and_ternary() {
        let script =
            parse_script("x = cond ? [a: 1] : [1, 2, 3]\ny = project.findProperty('v') ?: '1.0'")
                .unwrap();
        assert_eq!(script.stmts.len(), 2);
    }
}
