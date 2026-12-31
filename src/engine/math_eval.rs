//! Pure-Rust LaTeX & mathematical expression evaluator (symbolic + high-precision numeric).
//!
//! Designed for Covalence's `To Math` -> `= Calculate` workflow:
//! - Basic arithmetic (`+`, `-`, `*`, `\cdot`, `\times`, `/`, `\div`, `\frac{a}{b}`, `^`, `!`, `|x|`)
//! - Implicit multiplication (`2x`, `2\pi`, `3(x+1)`, `\sin(x)\cos(x)`)
//! - Built-in constants (`\pi`, `e`, `\tau`, `\phi`, `\infty`) and user variable bindings (`a = 3; a^2 =`)
//! - Functions (`\sin`, `\cos`, `\tan`, `\cot`, `\sec`, `\csc`, `\arcsin`, `\arccos`, `\arctan`,
//!   `\sinh`, `\cosh`, `\tanh`, `\ln`, `\log`, `\log_b`, `\sqrt`, `\sqrt[n]`, `\exp`, `abs`,
//!   `floor`, `ceil`, `\binom{n}{k}`, `gcd`, `lcm`, degrees `^\circ`)
//! - Symbolic differentiation (`\frac{d}{dx}`, `\frac{d^n}{dx^n}`, `(...)'`) + algebraic simplification
//! - Symbolic indefinite integration (`\int f(x) dx`) + exact & adaptive 15-pt Gauss-Kronrod
//!   definite integration (`\int_a^b f(x) dx`, including `\pm\infty` improper bounds)
//! - Summations (`\sum_{k=a}^{b}`), products (`\prod_{k=a}^{b}`), and limits (`\lim_{x \to a}`)

use std::collections::HashMap;
use std::f64::consts::{E, PI, TAU};

pub use crate::engine::math_cas::{
    is_plottable_math_expression, is_solvable_math_equation, parse_plot_expressions,
    sample_plot_curves, solve_field_equation, solve_math_equation, ParsedPlotCurve, ParsedPlotSet,
    SampledPlotCurve,
};

const PHI: f64 = 1.6180339887498948482;

/// Returns `true` if `raw` (optionally wrapped in `$...$` / `$$...$$`) ends with a standalone `=`
/// ready to be evaluated by the `Calculate` button.
pub fn expression_ends_with_equals(raw: &str) -> bool {
    let inner = strip_outer_math_delims(raw);
    let cleaned = trim_latex_trailing_space(inner);
    if !cleaned.ends_with('=') {
        return false;
    }
    let before = cleaned[..cleaned.len() - 1].trim_end();
    if before.is_empty() {
        return false;
    }
    // Reject comparison operators (`==`, `!=`, `<=`, `>=`, `:=`).
    !matches!(before.as_bytes().last(), Some(b'=' | b'!' | b'<' | b'>' | b':'))
}

/// Evaluates a math field ending with `=` and returns the new full field string with the computed
/// LaTeX result appended right after `=`.
pub fn evaluate_field_ending_with_equals(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let (prefix_delim, inner, suffix_delim) = split_outer_math_delims(trimmed);
    let cleaned = trim_latex_trailing_space(inner);
    if !cleaned.ends_with('=') {
        return Err("Expression does not end with '='".into());
    }
    let lhs_all = cleaned[..cleaned.len() - 1].trim();
    if lhs_all.is_empty() {
        return Err("Empty expression before '='".into());
    }

    let result_latex = evaluate_math_expression(lhs_all)?;
    let out = format!("{prefix_delim}{lhs_all} = {result_latex}{suffix_delim}");
    Ok(out)
}

/// Evaluates a LaTeX / plain-text math expression (with optional preceding variable definitions
/// separated by newlines or `;`) and returns the formatted LaTeX result.
pub fn evaluate_math_expression(input: &str) -> Result<String, String> {
    if let Some(cas_res) = crate::engine::math_cas::try_eval_extended_cas(input) {
        return cas_res;
    }

    let mut env: HashMap<String, f64> = HashMap::new();
    let mut sym_env: HashMap<String, Expr> = HashMap::new();

    // Split on newlines or `;` so multi-line definitions like `a = 3\nb = 4\na^2 + b^2` work!
    let segments: Vec<&str> = input
        .split(['\n', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return Err("Empty math expression".into());
    }

    for seg in &segments[..segments.len() - 1] {
        if let Some((name, rhs)) = split_assignment(seg) {
            let expr = parse_latex_expr(rhs)?;
            let subst = substitute_vars(&expr, &sym_env);
            let simp = simplify(&subst);
            if let Ok(v) = eval_numeric(&simp, &env) {
                if v.is_finite() {
                    env.insert(name.clone(), v);
                }
            }
            sym_env.insert(name, simp);
        }
    }

    let target = segments[segments.len() - 1];
    let expr = parse_latex_expr(target)?;
    let subst = substitute_vars(&expr, &sym_env);
    let allow_pi_sym = !contains_pi(&subst);
    let res = eval_expr_to_latex(&subst, &env, allow_pi_sym)?;
    // Never echo the exact same symbolic expression back when a numeric value is available!
    if normalize_for_cmp(&res) == normalize_for_cmp(target) && !has_any_free_var(&subst, &env) {
        if let Ok(v) = eval_numeric(&subst, &env) {
            return Ok(format_decimal(v));
        }
    }
    Ok(res)
}

fn contains_pi(expr: &Expr) -> bool {
    match expr {
        Expr::Const(MathConst::Pi | MathConst::Tau) => true,
        Expr::Num(_) | Expr::Const(_) | Expr::Var(_) => false,
        Expr::Neg(a) | Expr::Fact(a) => contains_pi(a),
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b)
        | Expr::Pow(a, b) => contains_pi(a) || contains_pi(b),
        Expr::Call(_, args) => args.iter().any(contains_pi),
        Expr::LogBase { base, arg } => contains_pi(base) || contains_pi(arg),
        Expr::Deriv { body, eval_at, .. } => {
            contains_pi(body) || eval_at.as_ref().is_some_and(|e| contains_pi(e))
        }
        Expr::Integral {
            lower, upper, body, ..
        } => {
            contains_pi(body)
                || lower.as_ref().is_some_and(|e| contains_pi(e))
                || upper.as_ref().is_some_and(|e| contains_pi(e))
        }
        Expr::Sum {
            lower, upper, body, ..
        }
        | Expr::Prod {
            lower, upper, body, ..
        } => contains_pi(lower) || contains_pi(upper) || contains_pi(body),
        Expr::Limit { target, body, .. } => contains_pi(target) || contains_pi(body),
    }
}

fn normalize_for_cmp(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(crate) fn split_outer_math_delims(s: &str) -> (&str, &str, &str) {
    if s.starts_with("$$") && s.ends_with("$$") && s.len() >= 4 {
        ("$$", &s[2..s.len() - 2], "$$")
    } else if s.starts_with('$') && s.ends_with('$') && s.len() >= 2 {
        ("$", &s[1..s.len() - 1], "$")
    } else if s.starts_with("\\[") && s.ends_with("\\]") && s.len() >= 4 {
        ("\\[", &s[2..s.len() - 2], "\\]")
    } else if s.starts_with("\\(") && s.ends_with("\\)") && s.len() >= 4 {
        ("\\(", &s[2..s.len() - 2], "\\)")
    } else {
        ("", s, "")
    }
}

pub(crate) fn strip_outer_math_delims(s: &str) -> &str {
    split_outer_math_delims(s.trim()).1
}

pub(crate) fn trim_latex_trailing_space(mut s: &str) -> &str {
    loop {
        let t = s.trim_end();
        if let Some(rest) = t.strip_suffix("\\,") {
            s = rest;
        } else if let Some(rest) = t.strip_suffix("\\;") {
            s = rest;
        } else if let Some(rest) = t.strip_suffix("\\!") {
            s = rest;
        } else if let Some(rest) = t.strip_suffix("\\quad") {
            s = rest;
        } else if let Some(rest) = t.strip_suffix("\\qquad") {
            s = rest;
        } else if let Some(rest) = t.strip_suffix("\\ ") {
            s = rest;
        } else {
            return t;
        }
    }
}

fn split_assignment(seg: &str) -> Option<(String, &str)> {
    let eq_idx = seg.find('=')?;
    let lhs = seg[..eq_idx].trim();
    let rhs = seg[eq_idx + 1..].trim();
    if rhs.is_empty() || lhs.is_empty() {
        return None;
    }
    let name = lhs.strip_prefix('\\').unwrap_or(lhs);
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
    {
        Some((name.to_string(), rhs))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Expr {
    Num(f64),
    Const(MathConst),
    Var(String),
    Neg(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Pow(Box<Expr>, Box<Expr>),
    Fact(Box<Expr>),
    Call(String, Vec<Expr>),
    LogBase {
        base: Box<Expr>,
        arg: Box<Expr>,
    },
    Deriv {
        var: String,
        order: u32,
        body: Box<Expr>,
        eval_at: Option<Box<Expr>>,
    },
    Integral {
        var: String,
        lower: Option<Box<Expr>>,
        upper: Option<Box<Expr>>,
        body: Box<Expr>,
    },
    Sum {
        var: String,
        lower: Box<Expr>,
        upper: Box<Expr>,
        body: Box<Expr>,
    },
    Prod {
        var: String,
        lower: Box<Expr>,
        upper: Box<Expr>,
        body: Box<Expr>,
    },
    Limit {
        var: String,
        target: Box<Expr>,
        body: Box<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MathConst {
    Pi,
    E,
    Tau,
    Phi,
    Inf,
}

impl MathConst {
    fn value(self) -> f64 {
        match self {
            Self::Pi => PI,
            Self::E => E,
            Self::Tau => TAU,
            Self::Phi => PHI,
            Self::Inf => f64::INFINITY,
        }
    }

    fn latex(self) -> &'static str {
        match self {
            Self::Pi => "\\pi",
            Self::E => "e",
            Self::Tau => "\\tau",
            Self::Phi => "\\phi",
            Self::Inf => "\\infty",
        }
    }
}

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Cmd(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    Underscore,
    Bang,
    Prime,
    Comma,
    Eq,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Pipe,
    Degree,
}

fn tokenize(input: &str) -> Result<Vec<Tok>, String> {
    let mut toks = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        // Unicode math symbols
        match ch {
            'π' => {
                toks.push(Tok::Cmd("pi".into()));
                i += 1;
                continue;
            }
            'τ' => {
                toks.push(Tok::Cmd("tau".into()));
                i += 1;
                continue;
            }
            'φ' | 'ϕ' => {
                toks.push(Tok::Cmd("phi".into()));
                i += 1;
                continue;
            }
            '∞' => {
                toks.push(Tok::Cmd("infty".into()));
                i += 1;
                continue;
            }
            '×' | '·' | '⋅' => {
                toks.push(Tok::Star);
                i += 1;
                continue;
            }
            '÷' => {
                toks.push(Tok::Slash);
                i += 1;
                continue;
            }
            '−' | '–' => {
                toks.push(Tok::Minus);
                i += 1;
                continue;
            }
            '√' => {
                toks.push(Tok::Cmd("sqrt".into()));
                i += 1;
                continue;
            }
            '∫' => {
                toks.push(Tok::Cmd("int".into()));
                i += 1;
                continue;
            }
            '∑' => {
                toks.push(Tok::Cmd("sum".into()));
                i += 1;
                continue;
            }
            '∏' => {
                toks.push(Tok::Cmd("prod".into()));
                i += 1;
                continue;
            }
            '°' => {
                toks.push(Tok::Degree);
                i += 1;
                continue;
            }
            '→' => {
                toks.push(Tok::Cmd("to".into()));
                i += 1;
                continue;
            }
            _ => {}
        }

        if ch == '\\' {
            i += 1;
            if i >= n {
                break;
            }
            let c = chars[i];
            if c.is_ascii_alphabetic() {
                let start = i;
                while i < n && chars[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let cmd: String = chars[start..i].iter().collect();
                // Skip visual sizing/spacing commands
                match cmd.as_str() {
                    "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
                    | "displaystyle" | "textstyle" | "quad" | "qquad" | "enspace" | "thinspace"
                    | "limits" | "nolimits" | "mathrm" | "operatorname" | "text" => {
                        // For `\left.` (invisible delimiter used in `\left. ... \right|_{x=2}`), skip the `.`
                        if cmd == "left" && i < n && chars[i] == '.' {
                            i += 1;
                        }
                        if cmd == "right" && i < n && chars[i] == '.' {
                            i += 1;
                        }
                        continue;
                    }
                    "cdot" | "times" | "ast" => toks.push(Tok::Star),
                    "div" => toks.push(Tok::Slash),
                    "circ" => toks.push(Tok::Degree),
                    "lvert" | "rvert" | "vert" => toks.push(Tok::Pipe),
                    "lbrace" => toks.push(Tok::LParen),
                    "rbrace" => toks.push(Tok::RParen),
                    _ => toks.push(Tok::Cmd(cmd)),
                }
            } else {
                // Single-char LaTeX escapes: `\,`, `\;`, `\!`, `\ `, `\{`, `\}`, `\|`
                match c {
                    ',' | ';' | '!' | ':' | ' ' => {}
                    '{' => toks.push(Tok::LParen),
                    '}' => toks.push(Tok::RParen),
                    '|' => toks.push(Tok::Pipe),
                    _ => {}
                }
                i += 1;
            }
            continue;
        }

        if ch.is_ascii_digit() || (ch == '.' && i + 1 < n && chars[i + 1].is_ascii_digit()) {
            let start = i;
            let mut seen_dot = ch == '.';
            i += 1;
            while i < n {
                let c = chars[i];
                if c.is_ascii_digit() {
                    i += 1;
                } else if c == '.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            // Scientific notation like `1.5e-3` ONLY when followed by +/- or digit
            if i < n && (chars[i] == 'e' || chars[i] == 'E') {
                let save = i;
                i += 1;
                if i < n && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                if i < n && chars[i].is_ascii_digit() {
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i = save;
                }
            }
            let s: String = chars[start..i].iter().collect();
            let v: f64 = s
                .parse()
                .map_err(|_| format!("Invalid number literal: {s}"))?;
            toks.push(Tok::Num(v));
            continue;
        }

        if ch.is_ascii_alphabetic() {
            let start = i;
            while i < n && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            // Recognize multi-letter function/constant keywords even without leading `\`
            if is_known_keyword(&word) {
                toks.push(Tok::Cmd(word.to_ascii_lowercase()));
            } else if word.len() > 1 && word.starts_with('d') && word.len() == 2 {
                // Differential like `dx`, `dt`, `du` -> keep as Ident("dx") so parser handles it cleanly
                toks.push(Tok::Ident(word));
            } else {
                // Split multi-letter product like `xy` or `abc` into single-letter idents for implicit mul!
                for c in word.chars() {
                    toks.push(Tok::Ident(c.to_string()));
                }
            }
            continue;
        }

        let tok = match ch {
            '+' => Tok::Plus,
            '-' => Tok::Minus,
            '*' => Tok::Star,
            '/' | ':' => Tok::Slash,
            '^' => Tok::Caret,
            '_' => Tok::Underscore,
            '!' => Tok::Bang,
            '\'' => Tok::Prime,
            ',' => Tok::Comma,
            '=' => Tok::Eq,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            '{' => Tok::LBrace,
            '}' => Tok::RBrace,
            '[' => Tok::LBracket,
            ']' => Tok::RBracket,
            '|' => Tok::Pipe,
            _ => {
                i += 1;
                continue;
            }
        };
        toks.push(tok);
        i += 1;
    }

    Ok(toks)
}

fn is_known_keyword(w: &str) -> bool {
    matches!(
        w.to_ascii_lowercase().as_str(),
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "arccot"
            | "arcsec"
            | "arccsc"
            | "asin"
            | "acos"
            | "atan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "coth"
            | "sech"
            | "csch"
            | "asinh"
            | "acosh"
            | "atanh"
            | "arcsinh"
            | "arccosh"
            | "arctanh"
            | "ln"
            | "log"
            | "lg"
            | "lb"
            | "exp"
            | "sqrt"
            | "cbrt"
            | "abs"
            | "floor"
            | "ceil"
            | "round"
            | "sign"
            | "sgn"
            | "min"
            | "max"
            | "gcd"
            | "lcm"
            | "pi"
            | "tau"
            | "phi"
            | "inf"
            | "infty"
            | "lim"
            | "sum"
            | "prod"
            | "int"
            | "binom"
            | "choose"
    )
}

fn is_unary_func(name: &str) -> bool {
    matches!(
        name,
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "arccot"
            | "arcsec"
            | "arccsc"
            | "asin"
            | "acos"
            | "atan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "coth"
            | "sech"
            | "csch"
            | "asinh"
            | "acosh"
            | "atanh"
            | "arcsinh"
            | "arccosh"
            | "arctanh"
            | "ln"
            | "log"
            | "lg"
            | "lb"
            | "exp"
            | "sqrt"
            | "cbrt"
            | "abs"
            | "floor"
            | "ceil"
            | "round"
            | "sign"
            | "sgn"
    )
}

fn is_multi_arg_func(name: &str) -> bool {
    matches!(name, "min" | "max" | "gcd" | "lcm")
}

// ---------------------------------------------------------------------------
// Recursive-Descent Parser
// ---------------------------------------------------------------------------

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

pub(crate) fn parse_latex_expr(input: &str) -> Result<Expr, String> {
    let toks = tokenize(input)?;
    if toks.is_empty() {
        return Err("Empty math expression".into());
    }
    let mut p = Parser { toks, pos: 0 };
    let expr = p.parse_add_sub()?;
    Ok(expr)
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn peek_n(&self, k: usize) -> Option<&Tok> {
        self.toks.get(self.pos + k)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, expected: &Tok) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_add_sub(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            match self.peek() {
                Some(Tok::Plus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    lhs = Expr::Add(Box::new(lhs), Box::new(rhs));
                }
                Some(Tok::Minus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    lhs = Expr::Sub(Box::new(lhs), Box::new(rhs));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(Tok::Star) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Mul(Box::new(lhs), Box::new(rhs));
                }
                Some(Tok::Slash) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Div(Box::new(lhs), Box::new(rhs));
                }
                Some(t) if self.starts_implicit_mul(t) => {
                    // Stop implicit mul before differential `dx` when inside an integral (handled in parse_integral)
                    let rhs = self.parse_power()?;
                    lhs = Expr::Mul(Box::new(lhs), Box::new(rhs));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn starts_implicit_mul(&self, tok: &Tok) -> bool {
        match tok {
            Tok::Num(_) | Tok::Ident(_) | Tok::LParen | Tok::LBrace | Tok::LBracket => true,
            Tok::Cmd(c) => !matches!(c.as_str(), "to" | "rightarrow"),
            _ => false,
        }
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                let inner = self.parse_unary()?;
                Ok(Expr::Neg(Box::new(inner)))
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Expr, String> {
        let mut base = self.parse_postfix()?;
        if self.eat(&Tok::Caret) {
            // Check for `^\circ` degree marker: `30^\circ` -> `30 * pi / 180`
            if self.eat(&Tok::Degree) {
                return Ok(Expr::Mul(
                    Box::new(base),
                    Box::new(Expr::Div(
                        Box::new(Expr::Const(MathConst::Pi)),
                        Box::new(Expr::Num(180.0)),
                    )),
                ));
            }
            if self.peek() == Some(&Tok::LBrace)
                && self.peek_n(1) == Some(&Tok::Degree)
                && self.peek_n(2) == Some(&Tok::RBrace)
            {
                self.pos += 3;
                return Ok(Expr::Mul(
                    Box::new(base),
                    Box::new(Expr::Div(
                        Box::new(Expr::Const(MathConst::Pi)),
                        Box::new(Expr::Num(180.0)),
                    )),
                ));
            }
            let exp = self.parse_power_arg()?;
            base = Expr::Pow(Box::new(base), Box::new(exp));
        }
        Ok(base)
    }

    fn parse_power_arg(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Tok::LBrace) {
            self.parse_braced()
        } else {
            self.parse_unary()
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                Some(Tok::Bang) => {
                    self.pos += 1;
                    expr = Expr::Fact(Box::new(expr));
                }
                Some(Tok::Degree) => {
                    self.pos += 1;
                    expr = Expr::Mul(
                        Box::new(expr),
                        Box::new(Expr::Div(
                            Box::new(Expr::Const(MathConst::Pi)),
                            Box::new(Expr::Num(180.0)),
                        )),
                    );
                }
                Some(Tok::Prime) => {
                    let mut order = 0u32;
                    while self.eat(&Tok::Prime) {
                        order += 1;
                    }
                    let var = detect_primary_var(&expr).unwrap_or_else(|| "x".into());
                    expr = Expr::Deriv {
                        var,
                        order,
                        body: Box::new(expr),
                        eval_at: None,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_braced(&mut self) -> Result<Expr, String> {
        if !self.eat(&Tok::LBrace) {
            return Err("Expected '{'".into());
        }
        let inner = self.parse_add_sub()?;
        self.eat(&Tok::RBrace);
        Ok(inner)
    }

    fn parse_group_or_atom(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Tok::LBrace) => self.parse_braced(),
            Some(Tok::LParen) => {
                self.pos += 1;
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RParen);
                Ok(inner)
            }
            Some(Tok::LBracket) => {
                self.pos += 1;
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RBracket);
                Ok(inner)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = self
            .next()
            .ok_or_else(|| "Unexpected end of expression".to_string())?;
        match tok {
            Tok::Num(v) => Ok(Expr::Num(v)),
            Tok::LParen => {
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RParen);
                Ok(inner)
            }
            Tok::LBrace => {
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RBrace);
                Ok(inner)
            }
            Tok::LBracket => {
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RBracket);
                Ok(inner)
            }
            Tok::Pipe => {
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::Pipe);
                Ok(Expr::Call("abs".into(), vec![inner]))
            }
            Tok::Ident(name) => {
                if name == "e" {
                    Ok(Expr::Const(MathConst::E))
                } else {
                    Ok(Expr::Var(name))
                }
            }
            Tok::Cmd(cmd) => self.parse_command(&cmd),
            other => Err(format!("Unexpected token: {other:?}")),
        }
    }

    fn parse_command(&mut self, cmd: &str) -> Result<Expr, String> {
        match cmd {
            "pi" => Ok(Expr::Const(MathConst::Pi)),
            "tau" => Ok(Expr::Const(MathConst::Tau)),
            "phi" | "varphi" => Ok(Expr::Const(MathConst::Phi)),
            "infty" | "inf" => Ok(Expr::Const(MathConst::Inf)),
            "frac" | "dfrac" | "tfrac" => self.parse_frac_or_deriv(),
            "sqrt" => {
                if self.eat(&Tok::LBracket) {
                    let n_expr = self.parse_add_sub()?;
                    self.eat(&Tok::RBracket);
                    let arg = self.parse_group_or_atom()?;
                    Ok(Expr::Pow(
                        Box::new(arg),
                        Box::new(Expr::Div(Box::new(Expr::Num(1.0)), Box::new(n_expr))),
                    ))
                } else {
                    let arg = self.parse_group_or_atom()?;
                    Ok(Expr::Call("sqrt".into(), vec![arg]))
                }
            }
            "binom" | "choose" => {
                let n_expr = self.parse_group_or_atom()?;
                let k_expr = self.parse_group_or_atom()?;
                Ok(Expr::Call("binom".into(), vec![n_expr, k_expr]))
            }
            "int" | "iint" => self.parse_integral(),
            "sum" => self.parse_big_op(false),
            "prod" => self.parse_big_op(true),
            "lim" => self.parse_limit(),
            "log" => {
                // Support `\log_{base}(arg)` as well as `\log(arg)`!
                if self.eat(&Tok::Underscore) {
                    let base = self.parse_group_or_atom()?;
                    let arg = self.parse_func_arg()?;
                    Ok(Expr::LogBase {
                        base: Box::new(base),
                        arg: Box::new(arg),
                    })
                } else {
                    self.parse_named_unary_func("log")
                }
            }
            name if is_unary_func(name) => self.parse_named_unary_func(name),
            name if is_multi_arg_func(name) => self.parse_multi_arg_func(name),
            // Any other Greek letter (e.g. `\alpha`, `\beta`, `\theta`, `\lambda`) is a variable!
            other => Ok(Expr::Var(other.to_string())),
        }
    }

    fn parse_named_unary_func(&mut self, name: &str) -> Result<Expr, String> {
        // Handle `\sin^2(x)` or `\sin^{-1}(x)`!
        let mut power: Option<Expr> = None;
        if self.eat(&Tok::Caret) {
            power = Some(self.parse_power_arg()?);
        }
        let arg = self.parse_func_arg()?;
        if let Some(p) = power {
            // Check for `^{-1}` -> inverse trig function!
            if let Ok(pv) = eval_numeric(&p, &HashMap::new()) {
                if (pv + 1.0).abs() < 1e-12 {
                    let inv = match name {
                        "sin" => Some("arcsin"),
                        "cos" => Some("arccos"),
                        "tan" => Some("arctan"),
                        "cot" => Some("arccot"),
                        "sec" => Some("arcsec"),
                        "csc" => Some("arccsc"),
                        "sinh" => Some("asinh"),
                        "cosh" => Some("acosh"),
                        "tanh" => Some("atanh"),
                        _ => None,
                    };
                    if let Some(inv_name) = inv {
                        return Ok(Expr::Call(inv_name.into(), vec![arg]));
                    }
                }
            }
            let call = Expr::Call(name.to_string(), vec![arg]);
            Ok(Expr::Pow(Box::new(call), Box::new(p)))
        } else {
            Ok(Expr::Call(name.to_string(), vec![arg]))
        }
    }

    fn parse_func_arg(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Tok::LParen) => {
                self.pos += 1;
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RParen);
                Ok(inner)
            }
            Some(Tok::LBrace) => self.parse_braced(),
            Some(Tok::LBracket) => {
                self.pos += 1;
                let inner = self.parse_add_sub()?;
                self.eat(&Tok::RBracket);
                Ok(inner)
            }
            _ => self.parse_power(),
        }
    }

    fn parse_multi_arg_func(&mut self, name: &str) -> Result<Expr, String> {
        let mut args = Vec::new();
        if self.eat(&Tok::LParen) {
            args.push(self.parse_add_sub()?);
            while self.eat(&Tok::Comma) {
                args.push(self.parse_add_sub()?);
            }
            self.eat(&Tok::RParen);
        } else {
            args.push(self.parse_group_or_atom()?);
        }
        Ok(Expr::Call(name.to_string(), args))
    }

    /// Parses `\frac{num}{den}` and recognizes derivative operators `\frac{d}{dx}`, `\frac{d^2}{dx^2}`,
    /// and `\frac{d expr}{dx}`!
    fn parse_frac_or_deriv(&mut self) -> Result<Expr, String> {
        let save = self.pos;
        if let Some((var, order, inline_body)) = self.try_parse_deriv_frac() {
            let body = if let Some(b) = inline_body {
                b
            } else {
                // Parse the differentiated expression (either grouped `(expr)` or full add_sub / mul_div)
                match self.peek() {
                    Some(Tok::LParen | Tok::LBracket | Tok::LBrace) => self.parse_group_or_atom()?,
                    _ => self.parse_mul_div()?,
                }
            };
            // Optional evaluation point `|_{x=2}`
            let eval_at = self.try_parse_eval_bar(&var)?;
            return Ok(Expr::Deriv {
                var,
                order,
                body: Box::new(body),
                eval_at: eval_at.map(Box::new),
            });
        }
        self.pos = save;
        let num = self.parse_group_or_atom()?;
        let den = self.parse_group_or_atom()?;
        Ok(Expr::Div(Box::new(num), Box::new(den)))
    }

    fn try_parse_deriv_frac(&mut self) -> Option<(String, u32, Option<Expr>)> {
        // Expect `{ d }` or `{ d^n }` or `{ d <expr> }` followed by `{ dx }` or `{ dx^n }`
        if !self.eat(&Tok::LBrace) {
            return None;
        }
        let num_start = self.pos;
        let mut depth = 1usize;
        while self.pos < self.toks.len() && depth > 0 {
            match self.toks[self.pos] {
                Tok::LBrace => depth += 1,
                Tok::RBrace => depth -= 1,
                _ => {}
            }
            self.pos += 1;
        }
        if depth != 0 {
            return None;
        }
        let num_end = self.pos - 1;

        if !self.eat(&Tok::LBrace) {
            return None;
        }
        let den_start = self.pos;
        depth = 1;
        while self.pos < self.toks.len() && depth > 0 {
            match self.toks[self.pos] {
                Tok::LBrace => depth += 1,
                Tok::RBrace => depth -= 1,
                _ => {}
            }
            self.pos += 1;
        }
        if depth != 0 {
            return None;
        }
        let num_toks = &self.toks[num_start..num_end];
        let den_toks = &self.toks[den_start..self.pos - 1];

        // Parse denominator: `dx`, `d x`, `d x^2`, `dx^2`
        let (var, den_order) = parse_differential_denom(den_toks)?;

        // Parse numerator:
        // Case A: `[Ident("d")]` -> order 1, no inline body
        // Case B: `[Ident("d"), Caret, Num(n)]` or `[Ident("d"), Caret, LBrace, Num(n), RBrace]` -> order n
        // Case C: `[Ident("d"), ...rest]` -> order 1, inline body = parse(rest)
        match num_toks {
            [Tok::Ident(d)] if d == "d" && den_order == 1 => Some((var, 1, None)),
            [Tok::Ident(d), Tok::Caret, Tok::Num(n)] if d == "d" => {
                let ord = (*n).round() as u32;
                if ord >= 1 && ord <= 8 && ord == den_order {
                    Some((var, ord, None))
                } else {
                    None
                }
            }
            [Tok::Ident(d), Tok::Caret, Tok::LBrace, Tok::Num(n), Tok::RBrace] if d == "d" => {
                let ord = (*n).round() as u32;
                if ord >= 1 && ord <= 8 && ord == den_order {
                    Some((var, ord, None))
                } else {
                    None
                }
            }
            [Tok::Ident(d), rest @ ..] if d == "d" && den_order == 1 && !rest.is_empty() => {
                let mut sub = Parser {
                    toks: rest.to_vec(),
                    pos: 0,
                };
                let body = sub.parse_add_sub().ok()?;
                Some((var, 1, Some(body)))
            }
            _ => None,
        }
    }

    fn try_parse_eval_bar(&mut self, expected_var: &str) -> Result<Option<Expr>, String> {
        let save = self.pos;
        if self.eat(&Tok::Pipe) && self.eat(&Tok::Underscore) {
            let braced = self.eat(&Tok::LBrace);
            // Match `x = expr` or just `expr`
            if let Some(Tok::Ident(v)) = self.peek().cloned() {
                if v == expected_var && self.peek_n(1) == Some(&Tok::Eq) {
                    self.pos += 2;
                    let val = self.parse_add_sub()?;
                    if braced {
                        self.eat(&Tok::RBrace);
                    }
                    return Ok(Some(val));
                }
            }
            let val = self.parse_add_sub()?;
            if braced {
                self.eat(&Tok::RBrace);
            }
            return Ok(Some(val));
        }
        self.pos = save;
        Ok(None)
    }

    fn parse_integral(&mut self) -> Result<Expr, String> {
        let mut lower: Option<Expr> = None;
        let mut upper: Option<Expr> = None;
        for _ in 0..2 {
            if self.eat(&Tok::Underscore) {
                lower = Some(self.parse_bound_arg()?);
            } else if self.eat(&Tok::Caret) {
                upper = Some(self.parse_bound_arg()?);
            }
        }

        // Collect integrand tokens until `dx` / `d x` (at nesting depth 0)
        let start = self.pos;
        let mut depth = 0usize;
        let mut diff_pos: Option<(usize, usize, String)> = None;
        let mut i = start;
        while i < self.toks.len() {
            match &self.toks[i] {
                Tok::LParen | Tok::LBrace | Tok::LBracket => depth += 1,
                Tok::RParen | Tok::RBrace | Tok::RBracket => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                Tok::Ident(s) if depth == 0 && s.len() == 2 && s.starts_with('d') => {
                    diff_pos = Some((i, i + 1, s[1..].to_string()));
                    break;
                }
                Tok::Ident(s) if depth == 0 && s == "d" => {
                    if let Some(Tok::Ident(v)) = self.toks.get(i + 1) {
                        diff_pos = Some((i, i + 2, v.clone()));
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }

        let (body, var) = if let Some((cut, after, v)) = diff_pos {
            let body_toks = self.toks[start..cut].to_vec();
            self.pos = after;
            let body = if body_toks.is_empty() {
                Expr::Num(1.0)
            } else {
                let mut sub = Parser {
                    toks: body_toks,
                    pos: 0,
                };
                sub.parse_add_sub()?
            };
            (body, v)
        } else {
            let body = self.parse_add_sub()?;
            let v = detect_primary_var(&body).unwrap_or_else(|| "x".into());
            (body, v)
        };

        Ok(Expr::Integral {
            var,
            lower: lower.map(Box::new),
            upper: upper.map(Box::new),
            body: Box::new(body),
        })
    }

    fn parse_big_op(&mut self, is_prod: bool) -> Result<Expr, String> {
        let mut var = "k".to_string();
        let mut lower: Option<Expr> = None;
        let mut upper: Option<Expr> = None;

        for _ in 0..2 {
            if self.eat(&Tok::Underscore) {
                let braced = self.eat(&Tok::LBrace);
                if let Some(Tok::Ident(v)) = self.peek().cloned() {
                    if self.peek_n(1) == Some(&Tok::Eq) {
                        var = v;
                        self.pos += 2;
                    }
                }
                lower = Some(self.parse_add_sub()?);
                if braced {
                    self.eat(&Tok::RBrace);
                }
            } else if self.eat(&Tok::Caret) {
                upper = Some(self.parse_bound_arg()?);
            }
        }

        let body = self.parse_mul_div()?;
        let lo = lower.ok_or_else(|| "Missing lower bound on sum/prod".to_string())?;
        let hi = upper.ok_or_else(|| "Missing upper bound on sum/prod".to_string())?;
        if is_prod {
            Ok(Expr::Prod {
                var,
                lower: Box::new(lo),
                upper: Box::new(hi),
                body: Box::new(body),
            })
        } else {
            Ok(Expr::Sum {
                var,
                lower: Box::new(lo),
                upper: Box::new(hi),
                body: Box::new(body),
            })
        }
    }

    fn parse_limit(&mut self) -> Result<Expr, String> {
        let mut var = "x".to_string();
        let mut target = Expr::Num(0.0);
        if self.eat(&Tok::Underscore) {
            let braced = self.eat(&Tok::LBrace);
            if let Some(Tok::Ident(v)) = self.peek().cloned() {
                var = v;
                self.pos += 1;
            }
            if matches!(
                self.peek(),
                Some(Tok::Cmd(c)) if c == "to" || c == "rightarrow"
            ) {
                self.pos += 1;
            }
            target = self.parse_add_sub()?;
            if braced {
                self.eat(&Tok::RBrace);
            }
        }
        let body = self.parse_add_sub()?;
        Ok(Expr::Limit {
            var,
            target: Box::new(target),
            body: Box::new(body),
        })
    }

    fn parse_bound_arg(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Tok::LBrace) {
            self.parse_braced()
        } else if self.eat(&Tok::Minus) {
            Ok(Expr::Neg(Box::new(self.parse_primary()?)))
        } else if self.eat(&Tok::Plus) {
            self.parse_primary()
        } else {
            self.parse_primary()
        }
    }
}

fn parse_differential_denom(toks: &[Tok]) -> Option<(String, u32)> {
    match toks {
        [Tok::Ident(s)] if s.len() == 2 && s.starts_with('d') => Some((s[1..].to_string(), 1)),
        [Tok::Ident(d), Tok::Ident(v)] if d == "d" => Some((v.clone(), 1)),
        [Tok::Ident(s), Tok::Caret, Tok::Num(n)] if s.len() == 2 && s.starts_with('d') => {
            Some((s[1..].to_string(), (*n).round() as u32))
        }
        [Tok::Ident(s), Tok::Caret, Tok::LBrace, Tok::Num(n), Tok::RBrace]
            if s.len() == 2 && s.starts_with('d') =>
        {
            Some((s[1..].to_string(), (*n).round() as u32))
        }
        [Tok::Ident(d), Tok::Ident(v), Tok::Caret, Tok::Num(n)] if d == "d" => {
            Some((v.clone(), (*n).round() as u32))
        }
        [Tok::Ident(d), Tok::Ident(v), Tok::Caret, Tok::LBrace, Tok::Num(n), Tok::RBrace]
            if d == "d" =>
        {
            Some((v.clone(), (*n).round() as u32))
        }
        _ => None,
    }
}

fn detect_primary_var(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Var(v) => Some(v.clone()),
        Expr::Num(_) | Expr::Const(_) => None,
        Expr::Neg(a) | Expr::Fact(a) => detect_primary_var(a),
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b)
        | Expr::Pow(a, b) => detect_primary_var(a).or_else(|| detect_primary_var(b)),
        Expr::Call(_, args) => args.iter().find_map(detect_primary_var),
        Expr::LogBase { base, arg } => detect_primary_var(arg).or_else(|| detect_primary_var(base)),
        Expr::Deriv { body, .. }
        | Expr::Integral { body, .. }
        | Expr::Sum { body, .. }
        | Expr::Prod { body, .. }
        | Expr::Limit { body, .. } => detect_primary_var(body),
    }
}

pub(crate) fn contains_var(expr: &Expr, var: &str) -> bool {
    match expr {
        Expr::Var(v) => v == var,
        Expr::Num(_) | Expr::Const(_) => false,
        Expr::Neg(a) | Expr::Fact(a) => contains_var(a, var),
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b)
        | Expr::Pow(a, b) => contains_var(a, var) || contains_var(b, var),
        Expr::Call(_, args) => args.iter().any(|a| contains_var(a, var)),
        Expr::LogBase { base, arg } => contains_var(base, var) || contains_var(arg, var),
        Expr::Deriv {
            var: bv,
            body,
            eval_at,
            ..
        } => {
            (bv != var && contains_var(body, var))
                || eval_at.as_ref().is_some_and(|e| contains_var(e, var))
        }
        Expr::Integral {
            var: bv,
            lower,
            upper,
            body,
        } => {
            (bv != var && contains_var(body, var))
                || lower.as_ref().is_some_and(|e| contains_var(e, var))
                || upper.as_ref().is_some_and(|e| contains_var(e, var))
        }
        Expr::Sum {
            var: bv,
            lower,
            upper,
            body,
        }
        | Expr::Prod {
            var: bv,
            lower,
            upper,
            body,
        } => {
            (bv != var && contains_var(body, var))
                || contains_var(lower, var)
                || contains_var(upper, var)
        }
        Expr::Limit {
            var: bv,
            target,
            body,
        } => (bv != var && contains_var(body, var)) || contains_var(target, var),
    }
}

pub(crate) fn has_any_free_var(expr: &Expr, env: &HashMap<String, f64>) -> bool {
    match expr {
        Expr::Var(v) => !env.contains_key(v),
        Expr::Num(_) | Expr::Const(_) => false,
        Expr::Neg(a) | Expr::Fact(a) => has_any_free_var(a, env),
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b)
        | Expr::Pow(a, b) => has_any_free_var(a, env) || has_any_free_var(b, env),
        Expr::Call(_, args) => args.iter().any(|a| has_any_free_var(a, env)),
        Expr::LogBase { base, arg } => has_any_free_var(base, env) || has_any_free_var(arg, env),
        Expr::Deriv {
            var,
            body,
            eval_at,
            ..
        } => {
            if let Some(ev) = eval_at {
                let mut env2 = env.clone();
                env2.insert(var.clone(), 0.0);
                has_any_free_var(ev, env) || has_any_free_var(body, &env2)
            } else {
                true
            }
        }
        Expr::Integral {
            var,
            lower,
            upper,
            body,
        } => {
            if let (Some(lo), Some(hi)) = (lower, upper) {
                let mut env2 = env.clone();
                env2.insert(var.clone(), 0.0);
                has_any_free_var(lo, env)
                    || has_any_free_var(hi, env)
                    || has_any_free_var(body, &env2)
            } else {
                true
            }
        }
        Expr::Sum {
            var,
            lower,
            upper,
            body,
        }
        | Expr::Prod {
            var,
            lower,
            upper,
            body,
        } => {
            let mut env2 = env.clone();
            env2.insert(var.clone(), 0.0);
            has_any_free_var(lower, env)
                || has_any_free_var(upper, env)
                || has_any_free_var(body, &env2)
        }
        Expr::Limit { var, target, body } => {
            let mut env2 = env.clone();
            env2.insert(var.clone(), 0.0);
            has_any_free_var(target, env) || has_any_free_var(body, &env2)
        }
    }
}

pub(crate) fn substitute_vars(expr: &Expr, map: &HashMap<String, Expr>) -> Expr {
    if map.is_empty() {
        return expr.clone();
    }
    match expr {
        Expr::Var(v) => map.get(v).cloned().unwrap_or_else(|| expr.clone()),
        Expr::Num(_) | Expr::Const(_) => expr.clone(),
        Expr::Neg(a) => Expr::Neg(Box::new(substitute_vars(a, map))),
        Expr::Fact(a) => Expr::Fact(Box::new(substitute_vars(a, map))),
        Expr::Add(a, b) => Expr::Add(
            Box::new(substitute_vars(a, map)),
            Box::new(substitute_vars(b, map)),
        ),
        Expr::Sub(a, b) => Expr::Sub(
            Box::new(substitute_vars(a, map)),
            Box::new(substitute_vars(b, map)),
        ),
        Expr::Mul(a, b) => Expr::Mul(
            Box::new(substitute_vars(a, map)),
            Box::new(substitute_vars(b, map)),
        ),
        Expr::Div(a, b) => Expr::Div(
            Box::new(substitute_vars(a, map)),
            Box::new(substitute_vars(b, map)),
        ),
        Expr::Pow(a, b) => Expr::Pow(
            Box::new(substitute_vars(a, map)),
            Box::new(substitute_vars(b, map)),
        ),
        Expr::Call(f, args) => Expr::Call(
            f.clone(),
            args.iter().map(|a| substitute_vars(a, map)).collect(),
        ),
        Expr::LogBase { base, arg } => Expr::LogBase {
            base: Box::new(substitute_vars(base, map)),
            arg: Box::new(substitute_vars(arg, map)),
        },
        Expr::Deriv {
            var,
            order,
            body,
            eval_at,
        } => {
            let mut m2 = map.clone();
            m2.remove(var);
            Expr::Deriv {
                var: var.clone(),
                order: *order,
                body: Box::new(substitute_vars(body, &m2)),
                eval_at: eval_at.as_ref().map(|e| Box::new(substitute_vars(e, map))),
            }
        }
        Expr::Integral {
            var,
            lower,
            upper,
            body,
        } => {
            let mut m2 = map.clone();
            m2.remove(var);
            Expr::Integral {
                var: var.clone(),
                lower: lower.as_ref().map(|e| Box::new(substitute_vars(e, map))),
                upper: upper.as_ref().map(|e| Box::new(substitute_vars(e, map))),
                body: Box::new(substitute_vars(body, &m2)),
            }
        }
        Expr::Sum {
            var,
            lower,
            upper,
            body,
        } => {
            let mut m2 = map.clone();
            m2.remove(var);
            Expr::Sum {
                var: var.clone(),
                lower: Box::new(substitute_vars(lower, map)),
                upper: Box::new(substitute_vars(upper, map)),
                body: Box::new(substitute_vars(body, &m2)),
            }
        }
        Expr::Prod {
            var,
            lower,
            upper,
            body,
        } => {
            let mut m2 = map.clone();
            m2.remove(var);
            Expr::Prod {
                var: var.clone(),
                lower: Box::new(substitute_vars(lower, map)),
                upper: Box::new(substitute_vars(upper, map)),
                body: Box::new(substitute_vars(body, &m2)),
            }
        }
        Expr::Limit { var, target, body } => {
            let mut m2 = map.clone();
            m2.remove(var);
            Expr::Limit {
                var: var.clone(),
                target: Box::new(substitute_vars(target, map)),
                body: Box::new(substitute_vars(body, &m2)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level Evaluation Dispatch (Symbolic + Numeric)
// ---------------------------------------------------------------------------

fn eval_expr_to_latex(
    expr: &Expr,
    env: &HashMap<String, f64>,
    allow_pi_sym: bool,
) -> Result<String, String> {
    // 1. Symbolic Derivative
    if let Expr::Deriv {
        var,
        order,
        body,
        eval_at,
    } = expr
    {
        let mut d = body.as_ref().clone();
        for _ in 0..*order {
            d = simplify(&diff(&d, var)?);
        }
        if let Some(ev) = eval_at {
            let mut m = HashMap::new();
            m.insert(var.clone(), ev.as_ref().clone());
            let sub = simplify(&substitute_vars(&d, &m));
            return eval_expr_to_latex(&sub, env, allow_pi_sym);
        }
        if !has_any_free_var(&d, env) {
            if let Ok(v) = eval_numeric(&d, env) {
                return Ok(format_exact_number(v, allow_pi_sym));
            }
        }
        return Ok(expr_to_latex(&d));
    }

    // 2. Indefinite Integral -> Symbolic Antiderivative + C
    if let Expr::Integral {
        var,
        lower: None,
        upper: None,
        body,
    } = expr
    {
        let simp_body = simplify(body);
        let anti = integrate_symbolic(&simp_body, var)
            .ok_or_else(|| "Could not find closed-form antiderivative".to_string())?;
        let clean = simplify(&anti);
        return Ok(format!("{} + C", expr_to_latex(&clean)));
    }

    // 3. Definite Integral -> try symbolic first for exact/clean result, verify with adaptive Gauss-Kronrod
    if let Expr::Integral {
        var,
        lower: Some(lo),
        upper: Some(hi),
        body,
    } = expr
    {
        if !has_any_free_var(expr, env) {
            let v = eval_numeric(expr, env)?;
            return Ok(format_exact_number(v, allow_pi_sym));
        }
        // Symbolic bounds (e.g. `\int_0^a x^2 dx`)
        let simp_body = simplify(body);
        if let Some(anti) = integrate_symbolic(&simp_body, var) {
            let mut m_hi = HashMap::new();
            m_hi.insert(var.clone(), hi.as_ref().clone());
            let mut m_lo = HashMap::new();
            m_lo.insert(var.clone(), lo.as_ref().clone());
            let f_hi = substitute_vars(&anti, &m_hi);
            let f_lo = substitute_vars(&anti, &m_lo);
            let res = simplify(&Expr::Sub(Box::new(f_hi), Box::new(f_lo)));
            return Ok(expr_to_latex(&res));
        }
        return Err("Cannot evaluate definite integral with unknown variables".into());
    }

    // 4. General Numeric or Symbolic Expression
    if !has_any_free_var(expr, env) {
        let v = eval_numeric(expr, env)?;
        Ok(format_exact_number(v, allow_pi_sym))
    } else {
        // Expand any nested derivatives/integrals and simplify symbolically!
        let expanded = expand_calculus(expr)?;
        let simp = simplify(&expanded);
        if !has_any_free_var(&simp, env) {
            let v = eval_numeric(&simp, env)?;
            Ok(format_exact_number(v, allow_pi_sym))
        } else if let Some(poly_tex) = crate::engine::math_cas::try_combine_like_poly_terms(&simp) {
            Ok(poly_tex)
        } else {
            Ok(expr_to_latex(&simp))
        }
    }
}

fn expand_calculus(expr: &Expr) -> Result<Expr, String> {
    match expr {
        Expr::Deriv {
            var,
            order,
            body,
            eval_at,
        } => {
            let mut d = expand_calculus(body)?;
            for _ in 0..*order {
                d = simplify(&diff(&d, var)?);
            }
            if let Some(ev) = eval_at {
                let mut m = HashMap::new();
                m.insert(var.clone(), expand_calculus(ev)?);
                d = simplify(&substitute_vars(&d, &m));
            }
            Ok(d)
        }
        Expr::Integral {
            var,
            lower: None,
            upper: None,
            body,
        } => {
            let b = simplify(&expand_calculus(body)?);
            integrate_symbolic(&b, var)
                .ok_or_else(|| "Could not integrate expression symbolically".to_string())
        }
        Expr::Neg(a) => Ok(Expr::Neg(Box::new(expand_calculus(a)?))),
        Expr::Add(a, b) => Ok(Expr::Add(
            Box::new(expand_calculus(a)?),
            Box::new(expand_calculus(b)?),
        )),
        Expr::Sub(a, b) => Ok(Expr::Sub(
            Box::new(expand_calculus(a)?),
            Box::new(expand_calculus(b)?),
        )),
        Expr::Mul(a, b) => Ok(Expr::Mul(
            Box::new(expand_calculus(a)?),
            Box::new(expand_calculus(b)?),
        )),
        Expr::Div(a, b) => Ok(Expr::Div(
            Box::new(expand_calculus(a)?),
            Box::new(expand_calculus(b)?),
        )),
        Expr::Pow(a, b) => Ok(Expr::Pow(
            Box::new(expand_calculus(a)?),
            Box::new(expand_calculus(b)?),
        )),
        Expr::Call(f, args) => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                out.push(expand_calculus(a)?);
            }
            Ok(Expr::Call(f.clone(), out))
        }
        _ => Ok(expr.clone()),
    }
}

// ---------------------------------------------------------------------------
// Symbolic Differentiation
// ---------------------------------------------------------------------------

fn diff(expr: &Expr, var: &str) -> Result<Expr, String> {
    if !contains_var(expr, var) {
        return Ok(Expr::Num(0.0));
    }
    match expr {
        Expr::Var(v) if v == var => Ok(Expr::Num(1.0)),
        Expr::Num(_) | Expr::Const(_) | Expr::Var(_) => Ok(Expr::Num(0.0)),
        Expr::Neg(u) => Ok(Expr::Neg(Box::new(diff(u, var)?))),
        Expr::Add(u, v) => Ok(Expr::Add(Box::new(diff(u, var)?), Box::new(diff(v, var)?))),
        Expr::Sub(u, v) => Ok(Expr::Sub(Box::new(diff(u, var)?), Box::new(diff(v, var)?))),
        Expr::Mul(u, v) => {
            let du = diff(u, var)?;
            let dv = diff(v, var)?;
            Ok(Expr::Add(
                Box::new(Expr::Mul(Box::new(du), v.clone())),
                Box::new(Expr::Mul(u.clone(), Box::new(dv))),
            ))
        }
        Expr::Div(u, v) => {
            let du = diff(u, var)?;
            let dv = diff(v, var)?;
            Ok(Expr::Div(
                Box::new(Expr::Sub(
                    Box::new(Expr::Mul(Box::new(du), v.clone())),
                    Box::new(Expr::Mul(u.clone(), Box::new(dv))),
                )),
                Box::new(Expr::Pow(v.clone(), Box::new(Expr::Num(2.0)))),
            ))
        }
        Expr::Pow(u, v) => {
            let u_has = contains_var(u, var);
            let v_has = contains_var(v, var);
            if u_has && !v_has {
                // Power rule: v * u^(v-1) * u'
                let du = diff(u, var)?;
                Ok(Expr::Mul(
                    Box::new(Expr::Mul(
                        v.clone(),
                        Box::new(Expr::Pow(
                            u.clone(),
                            Box::new(Expr::Sub(v.clone(), Box::new(Expr::Num(1.0)))),
                        )),
                    )),
                    Box::new(du),
                ))
            } else if !u_has && v_has {
                // Exponential rule: u^v * ln(u) * v' (or e^v * v')
                let dv = diff(v, var)?;
                if **u == Expr::Const(MathConst::E) {
                    Ok(Expr::Mul(Box::new(expr.clone()), Box::new(dv)))
                } else {
                    Ok(Expr::Mul(
                        Box::new(Expr::Mul(
                            Box::new(expr.clone()),
                            Box::new(Expr::Call("ln".into(), vec![u.as_ref().clone()])),
                        )),
                        Box::new(dv),
                    ))
                }
            } else {
                // General f(x)^g(x) = f^g * (g' ln f + g f'/f)
                let du = diff(u, var)?;
                let dv = diff(v, var)?;
                let term1 = Expr::Mul(
                    Box::new(dv),
                    Box::new(Expr::Call("ln".into(), vec![u.as_ref().clone()])),
                );
                let term2 = Expr::Div(
                    Box::new(Expr::Mul(v.clone(), Box::new(du))),
                    u.clone(),
                );
                Ok(Expr::Mul(
                    Box::new(expr.clone()),
                    Box::new(Expr::Add(Box::new(term1), Box::new(term2))),
                ))
            }
        }
        Expr::LogBase { base, arg } => {
            // d/dx log_b(u) = d/dx (ln(u) / ln(b))
            let eq = Expr::Div(
                Box::new(Expr::Call("ln".into(), vec![arg.as_ref().clone()])),
                Box::new(Expr::Call("ln".into(), vec![base.as_ref().clone()])),
            );
            diff(&eq, var)
        }
        Expr::Call(name, args) if args.len() == 1 => {
            let u = &args[0];
            let du = diff(u, var)?;
            let outer = match name.as_str() {
                "sin" => Expr::Call("cos".into(), vec![u.clone()]),
                "cos" => Expr::Neg(Box::new(Expr::Call("sin".into(), vec![u.clone()]))),
                "tan" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Pow(
                        Box::new(Expr::Call("cos".into(), vec![u.clone()])),
                        Box::new(Expr::Num(2.0)),
                    )),
                ),
                "cot" => Expr::Neg(Box::new(Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Pow(
                        Box::new(Expr::Call("sin".into(), vec![u.clone()])),
                        Box::new(Expr::Num(2.0)),
                    )),
                ))),
                "sec" => Expr::Mul(
                    Box::new(Expr::Call("sec".into(), vec![u.clone()])),
                    Box::new(Expr::Call("tan".into(), vec![u.clone()])),
                ),
                "csc" => Expr::Neg(Box::new(Expr::Mul(
                    Box::new(Expr::Call("csc".into(), vec![u.clone()])),
                    Box::new(Expr::Call("cot".into(), vec![u.clone()])),
                ))),
                "arcsin" | "asin" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Call(
                        "sqrt".into(),
                        vec![Expr::Sub(
                            Box::new(Expr::Num(1.0)),
                            Box::new(Expr::Pow(Box::new(u.clone()), Box::new(Expr::Num(2.0)))),
                        )],
                    )),
                ),
                "arccos" | "acos" => Expr::Neg(Box::new(Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Call(
                        "sqrt".into(),
                        vec![Expr::Sub(
                            Box::new(Expr::Num(1.0)),
                            Box::new(Expr::Pow(Box::new(u.clone()), Box::new(Expr::Num(2.0)))),
                        )],
                    )),
                ))),
                "arctan" | "atan" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Add(
                        Box::new(Expr::Num(1.0)),
                        Box::new(Expr::Pow(Box::new(u.clone()), Box::new(Expr::Num(2.0)))),
                    )),
                ),
                "sinh" => Expr::Call("cosh".into(), vec![u.clone()]),
                "cosh" => Expr::Call("sinh".into(), vec![u.clone()]),
                "tanh" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Pow(
                        Box::new(Expr::Call("cosh".into(), vec![u.clone()])),
                        Box::new(Expr::Num(2.0)),
                    )),
                ),
                "ln" => Expr::Div(Box::new(Expr::Num(1.0)), Box::new(u.clone())),
                "log" | "lg" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Mul(
                        Box::new(u.clone()),
                        Box::new(Expr::Call("ln".into(), vec![Expr::Num(10.0)])),
                    )),
                ),
                "lb" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Mul(
                        Box::new(u.clone()),
                        Box::new(Expr::Call("ln".into(), vec![Expr::Num(2.0)])),
                    )),
                ),
                "exp" => Expr::Call("exp".into(), vec![u.clone()]),
                "sqrt" => Expr::Div(
                    Box::new(Expr::Num(1.0)),
                    Box::new(Expr::Mul(
                        Box::new(Expr::Num(2.0)),
                        Box::new(Expr::Call("sqrt".into(), vec![u.clone()])),
                    )),
                ),
                "abs" => Expr::Div(
                    Box::new(u.clone()),
                    Box::new(Expr::Call("abs".into(), vec![u.clone()])),
                ),
                _ => return Err(format!("Cannot differentiate function '{name}'")),
            };
            Ok(Expr::Mul(Box::new(outer), Box::new(du)))
        }
        _ => Err("Cannot differentiate this expression".into()),
    }
}

// ---------------------------------------------------------------------------
// Symbolic Indefinite Integration
// ---------------------------------------------------------------------------

fn integrate_symbolic(expr: &Expr, var: &str) -> Option<Expr> {
    let e = simplify(expr);
    // Constant wrt var: \int c dx = c * x
    if !contains_var(&e, var) {
        return Some(simplify(&Expr::Mul(
            Box::new(e),
            Box::new(Expr::Var(var.to_string())),
        )));
    }

    match &e {
        Expr::Var(v) if v == var => Some(Expr::Div(
            Box::new(Expr::Pow(
                Box::new(Expr::Var(var.to_string())),
                Box::new(Expr::Num(2.0)),
            )),
            Box::new(Expr::Num(2.0)),
        )),
        Expr::Neg(a) => Some(simplify(&Expr::Neg(Box::new(integrate_symbolic(a, var)?)))),
        Expr::Add(a, b) => Some(simplify(&Expr::Add(
            Box::new(integrate_symbolic(a, var)?),
            Box::new(integrate_symbolic(b, var)?),
        ))),
        Expr::Sub(a, b) => Some(simplify(&Expr::Sub(
            Box::new(integrate_symbolic(a, var)?),
            Box::new(integrate_symbolic(b, var)?),
        ))),
        // Constant multiple pulling out: \int c * f(x) dx = c * \int f(x) dx
        Expr::Mul(a, b) if !contains_var(a, var) => Some(simplify(&Expr::Mul(
            a.clone(),
            Box::new(integrate_symbolic(b, var)?),
        ))),
        Expr::Mul(a, b) if !contains_var(b, var) => Some(simplify(&Expr::Mul(
            b.clone(),
            Box::new(integrate_symbolic(a, var)?),
        ))),
        Expr::Div(a, b) if !contains_var(b, var) => Some(simplify(&Expr::Div(
            Box::new(integrate_symbolic(a, var)?),
            b.clone(),
        ))),
        // Power rule for linear inner function: \int (ax+b)^n dx
        Expr::Pow(base, exp) if !contains_var(exp, var) => {
            let (a, _b) = match_linear(base, var)?;
            let inv_a = Expr::Div(Box::new(Expr::Num(1.0)), Box::new(a));
            if let Ok(nv) = eval_numeric(exp, &HashMap::new()) {
                if (nv + 1.0).abs() < 1e-12 {
                    return Some(simplify(&Expr::Mul(
                        Box::new(inv_a),
                        Box::new(Expr::Call(
                            "ln".into(),
                            vec![Expr::Call("abs".into(), vec![base.as_ref().clone()])],
                        )),
                    )));
                }
            }
            let np1 = simplify(&Expr::Add(exp.clone(), Box::new(Expr::Num(1.0))));
            Some(simplify(&Expr::Mul(
                Box::new(inv_a),
                Box::new(Expr::Div(
                    Box::new(Expr::Pow(base.clone(), Box::new(np1.clone()))),
                    Box::new(np1),
                )),
            )))
        }
        // Exponential: \int c^(ax+b) dx
        Expr::Pow(base, exp) if !contains_var(base, var) => {
            let (a, _b) = match_linear(exp, var)?;
            let denom = if **base == Expr::Const(MathConst::E) {
                a
            } else {
                Expr::Mul(
                    Box::new(a),
                    Box::new(Expr::Call("ln".into(), vec![base.as_ref().clone()])),
                )
            };
            Some(simplify(&Expr::Div(Box::new(e.clone()), Box::new(denom))))
        }
        // 1 / (ax+b) -> (1/a) ln|ax+b|; 1 / (x^n) -> x^(1-n)/(1-n); 1 / (a^2 + x^2) -> (1/a) arctan(x/a)
        Expr::Div(num, den) if !contains_var(num, var) => {
            if let Some((a, _b)) = match_linear(den, var) {
                return Some(simplify(&Expr::Mul(
                    Box::new(Expr::Div(num.clone(), Box::new(a))),
                    Box::new(Expr::Call(
                        "ln".into(),
                        vec![Expr::Call("abs".into(), vec![den.as_ref().clone()])],
                    )),
                )));
            }
            if let Expr::Pow(base, exp) = den.as_ref() {
                if !contains_var(exp, var) {
                    let rewritten = Expr::Mul(
                        num.clone(),
                        Box::new(Expr::Pow(base.clone(), Box::new(Expr::Neg(exp.clone())))),
                    );
                    return integrate_symbolic(&rewritten, var);
                }
            }
            // \int c / (k + x^2) dx = (c / sqrt(k)) arctan(x / sqrt(k))
            if let Expr::Add(p, q) = den.as_ref() {
                if let Some((k_expr, x_is_sq)) = match_const_plus_x_sq(p, q, var) {
                    if x_is_sq {
                        let a_expr = simplify(&Expr::Call("sqrt".into(), vec![k_expr]));
                        return Some(simplify(&Expr::Mul(
                            Box::new(Expr::Div(num.clone(), Box::new(a_expr.clone()))),
                            Box::new(Expr::Call(
                                "arctan".into(),
                                vec![Expr::Div(
                                    Box::new(Expr::Var(var.to_string())),
                                    Box::new(a_expr),
                                )],
                            )),
                        )));
                    }
                }
            }
            None
        }
        // Standard elementary functions with linear inner argument f(ax + b)
        Expr::Call(name, args) if args.len() == 1 => {
            let arg = &args[0];
            let (a, _b) = match_linear(arg, var)?;
            let inv_a = Expr::Div(Box::new(Expr::Num(1.0)), Box::new(a));
            let base_anti = match name.as_str() {
                "sin" => Expr::Neg(Box::new(Expr::Call("cos".into(), vec![arg.clone()]))),
                "cos" => Expr::Call("sin".into(), vec![arg.clone()]),
                "tan" => Expr::Neg(Box::new(Expr::Call(
                    "ln".into(),
                    vec![Expr::Call(
                        "abs".into(),
                        vec![Expr::Call("cos".into(), vec![arg.clone()])],
                    )],
                ))),
                "exp" => Expr::Call("exp".into(), vec![arg.clone()]),
                "sinh" => Expr::Call("cosh".into(), vec![arg.clone()]),
                "cosh" => Expr::Call("sinh".into(), vec![arg.clone()]),
                "sqrt" => Expr::Mul(
                    Box::new(Expr::Div(Box::new(Expr::Num(2.0)), Box::new(Expr::Num(3.0)))),
                    Box::new(Expr::Pow(
                        Box::new(arg.clone()),
                        Box::new(Expr::Div(Box::new(Expr::Num(3.0)), Box::new(Expr::Num(2.0)))),
                    )),
                ),
                "ln" => Expr::Sub(
                    Box::new(Expr::Mul(
                        Box::new(arg.clone()),
                        Box::new(Expr::Call("ln".into(), vec![arg.clone()])),
                    )),
                    Box::new(arg.clone()),
                ),
                _ => return None,
            };
            Some(simplify(&Expr::Mul(Box::new(inv_a), Box::new(base_anti))))
        }
        // Products: try expanding polynomial products first, then simple u-sub / integration by parts!
        Expr::Mul(u, v) => {
            // Try expanding distributive product like `x * (x + 1)` -> `x^2 + x`
            if let Some(expanded) = expand_simple_product(u, v) {
                if let Some(res) = integrate_symbolic(&expanded, var) {
                    return Some(res);
                }
            }
            // Integration by parts: `x * exp(a*x)`, `x * sin(a*x)`, `x * cos(a*x)`, `x^n * ln(x)`
            if let Some(ibp) = try_integration_by_parts(u, v, var)
                .or_else(|| try_integration_by_parts(v, u, var))
            {
                return Some(ibp);
            }
            // Simple u-substitution: `u'(x) * f(u(x))`
            if let Some(usub) = try_u_substitution(&e, var) {
                return Some(usub);
            }
            None
        }
        _ => None,
    }
}

/// Checks if `expr` is linear in `var`: `a * var + b` where `a != 0` and neither `a` nor `b` depends on `var`.
fn match_linear(expr: &Expr, var: &str) -> Option<(Expr, Expr)> {
    let e = simplify(expr);
    if !contains_var(&e, var) {
        return None;
    }
    let d1 = simplify(&diff(&e, var).ok()?);
    if contains_var(&d1, var) {
        return None;
    }
    if let Expr::Num(v) = d1 {
        if v.abs() < 1e-12 {
            return None;
        }
    }
    let mut m = HashMap::new();
    m.insert(var.to_string(), Expr::Num(0.0));
    let b = simplify(&substitute_vars(&e, &m));
    Some((d1, b))
}

fn match_const_plus_x_sq(p: &Expr, q: &Expr, var: &str) -> Option<(Expr, bool)> {
    let is_x_sq = |e: &Expr| -> bool {
        matches!(e, Expr::Pow(b, ex) if **b == Expr::Var(var.to_string()) && matches!(ex.as_ref(), Expr::Num(v) if (*v - 2.0).abs() < 1e-12))
    };
    if !contains_var(p, var) && is_x_sq(q) {
        Some((p.clone(), true))
    } else if !contains_var(q, var) && is_x_sq(p) {
        Some((q.clone(), true))
    } else {
        None
    }
}

fn expand_simple_product(u: &Expr, v: &Expr) -> Option<Expr> {
    match (u, v) {
        (Expr::Add(a, b), other) => Some(Expr::Add(
            Box::new(Expr::Mul(a.clone(), Box::new(other.clone()))),
            Box::new(Expr::Mul(b.clone(), Box::new(other.clone()))),
        )),
        (Expr::Sub(a, b), other) => Some(Expr::Sub(
            Box::new(Expr::Mul(a.clone(), Box::new(other.clone()))),
            Box::new(Expr::Mul(b.clone(), Box::new(other.clone()))),
        )),
        (other, Expr::Add(a, b)) => Some(Expr::Add(
            Box::new(Expr::Mul(Box::new(other.clone()), a.clone())),
            Box::new(Expr::Mul(Box::new(other.clone()), b.clone())),
        )),
        (other, Expr::Sub(a, b)) => Some(Expr::Sub(
            Box::new(Expr::Mul(Box::new(other.clone()), a.clone())),
            Box::new(Expr::Mul(Box::new(other.clone()), b.clone())),
        )),
        _ => None,
    }
}

fn try_integration_by_parts(poly: &Expr, other: &Expr, var: &str) -> Option<Expr> {
    // Only apply when `poly` is `x` or `x^n` (small integer n <= 3) or `ln(x)`
    if let Expr::Call(name, args) = other {
        if name == "ln" && args.len() == 1 && args[0] == Expr::Var(var.to_string()) {
            // \int x^n ln(x) dx = x^(n+1)/(n+1) * ln(x) - x^(n+1)/(n+1)^2
            let v_anti = integrate_symbolic(poly, var)?;
            let term1 = Expr::Mul(Box::new(v_anti.clone()), Box::new(other.clone()));
            let term2 = integrate_symbolic(
                &simplify(&Expr::Div(
                    Box::new(v_anti),
                    Box::new(Expr::Var(var.to_string())),
                )),
                var,
            )?;
            return Some(simplify(&Expr::Sub(Box::new(term1), Box::new(term2))));
        }
    }
    let is_simple_poly = matches!(poly, Expr::Var(v) if v == var)
        || matches!(poly, Expr::Pow(b, ex) if **b == Expr::Var(var.to_string()) && matches!(ex.as_ref(), Expr::Num(n) if (*n - 2.0).abs() < 1e-12));
    if !is_simple_poly {
        return None;
    }
    // Check `other` is integrable directly (`sin`, `cos`, `exp`, `e^(ax)`)
    let v_anti = integrate_symbolic(other, var)?;
    let du = simplify(&diff(poly, var).ok()?);
    let rem = simplify(&Expr::Mul(Box::new(du), Box::new(v_anti.clone())));
    let rem_int = integrate_symbolic(&rem, var)?;
    Some(simplify(&Expr::Sub(
        Box::new(Expr::Mul(Box::new(poly.clone()), Box::new(v_anti))),
        Box::new(rem_int),
    )))
}

fn try_u_substitution(expr: &Expr, var: &str) -> Option<Expr> {
    // Look for candidate inner expressions `u(x)` inside `sin(u)`, `cos(u)`, `e^u`, `u^n`
    let mut candidates = Vec::new();
    collect_sub_candidates(expr, var, &mut candidates);
    for u in candidates {
        if !contains_var(&u, var) || u == Expr::Var(var.to_string()) {
            continue;
        }
        let du = simplify(&diff(&u, var).ok()?);
        if let Expr::Num(v) = du {
            if v.abs() < 1e-12 {
                continue;
            }
        }
        // Replace `u` with fresh dummy var `__u` in `expr / du`
        let quotient = simplify(&Expr::Div(Box::new(expr.clone()), Box::new(du)));
        let replaced = replace_subexpr(&quotient, &u, &Expr::Var("__u".into()));
        if !contains_var(&replaced, var) {
            if let Some(anti_u) = integrate_symbolic(&replaced, "__u") {
                let mut m = HashMap::new();
                m.insert("__u".into(), u);
                return Some(simplify(&substitute_vars(&anti_u, &m)));
            }
        }
    }
    None
}

fn collect_sub_candidates(expr: &Expr, var: &str, out: &mut Vec<Expr>) {
    match expr {
        Expr::Call(_, args) => {
            for a in args {
                if contains_var(a, var) {
                    out.push(a.clone());
                }
                collect_sub_candidates(a, var, out);
            }
        }
        Expr::Pow(b, e) => {
            if contains_var(b, var) {
                out.push(b.as_ref().clone());
            }
            if contains_var(e, var) {
                out.push(e.as_ref().clone());
            }
            collect_sub_candidates(b, var, out);
            collect_sub_candidates(e, var, out);
        }
        Expr::Mul(a, b) | Expr::Div(a, b) | Expr::Add(a, b) | Expr::Sub(a, b) => {
            collect_sub_candidates(a, var, out);
            collect_sub_candidates(b, var, out);
        }
        Expr::Neg(a) => collect_sub_candidates(a, var, out),
        _ => {}
    }
}

fn replace_subexpr(expr: &Expr, target: &Expr, replacement: &Expr) -> Expr {
    if expr == target {
        return replacement.clone();
    }
    match expr {
        Expr::Neg(a) => Expr::Neg(Box::new(replace_subexpr(a, target, replacement))),
        Expr::Add(a, b) => Expr::Add(
            Box::new(replace_subexpr(a, target, replacement)),
            Box::new(replace_subexpr(b, target, replacement)),
        ),
        Expr::Sub(a, b) => Expr::Sub(
            Box::new(replace_subexpr(a, target, replacement)),
            Box::new(replace_subexpr(b, target, replacement)),
        ),
        Expr::Mul(a, b) => Expr::Mul(
            Box::new(replace_subexpr(a, target, replacement)),
            Box::new(replace_subexpr(b, target, replacement)),
        ),
        Expr::Div(a, b) => Expr::Div(
            Box::new(replace_subexpr(a, target, replacement)),
            Box::new(replace_subexpr(b, target, replacement)),
        ),
        Expr::Pow(a, b) => Expr::Pow(
            Box::new(replace_subexpr(a, target, replacement)),
            Box::new(replace_subexpr(b, target, replacement)),
        ),
        Expr::Call(f, args) => Expr::Call(
            f.clone(),
            args.iter()
                .map(|a| replace_subexpr(a, target, replacement))
                .collect(),
        ),
        _ => expr.clone(),
    }
}

// ---------------------------------------------------------------------------
// Algebraic Simplifier
// ---------------------------------------------------------------------------

pub(crate) fn simplify(expr: &Expr) -> Expr {
    let mut cur = simplify_once(expr);
    for _ in 0..4 {
        let next = simplify_once(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn is_zero(e: &Expr) -> bool {
    matches!(e, Expr::Num(v) if v.abs() < 1e-12)
}

fn is_one(e: &Expr) -> bool {
    matches!(e, Expr::Num(v) if (*v - 1.0).abs() < 1e-12)
}

fn is_neg_one(e: &Expr) -> bool {
    matches!(e, Expr::Num(v) if (*v + 1.0).abs() < 1e-12)
}

fn extract_coeff(e: &Expr) -> (f64, Expr) {
    match e {
        Expr::Neg(a) => {
            let (c, base) = extract_coeff(a);
            (-c, base)
        }
        Expr::Mul(a, b) => {
            if let Expr::Num(c) = a.as_ref() {
                (*c, b.as_ref().clone())
            } else if let Expr::Num(c) = b.as_ref() {
                (*c, a.as_ref().clone())
            } else {
                (1.0, e.clone())
            }
        }
        _ => (1.0, e.clone()),
    }
}

fn simplify_once(expr: &Expr) -> Expr {
    match expr {
        Expr::Num(v) => {
            if v.abs() < 1e-12 {
                Expr::Num(0.0)
            } else {
                Expr::Num(*v)
            }
        }
        Expr::Const(_) | Expr::Var(_) => expr.clone(),
        Expr::Neg(a) => {
            let sa = simplify_once(a);
            match sa {
                Expr::Num(v) => Expr::Num(-v),
                Expr::Neg(inner) => *inner,
                Expr::Mul(x, y) => {
                    if let Expr::Num(c) = *x {
                        simplify_once(&Expr::Mul(Box::new(Expr::Num(-c)), y))
                    } else {
                        Expr::Neg(Box::new(Expr::Mul(x, y)))
                    }
                }
                other => Expr::Neg(Box::new(other)),
            }
        }
        Expr::Add(a, b) => {
            let sa = simplify_once(a);
            let sb = simplify_once(b);
            if is_zero(&sa) {
                return sb;
            }
            if is_zero(&sb) {
                return sa;
            }
            if let (Expr::Num(x), Expr::Num(y)) = (&sa, &sb) {
                return Expr::Num(x + y);
            }
            if let Expr::Neg(inner) = sb {
                return simplify_once(&Expr::Sub(Box::new(sa), inner));
            }
            // Combine like terms: c1*X + c2*X = (c1+c2)*X
            let (c1, b1) = extract_coeff(&sa);
            let (c2, b2) = extract_coeff(&sb);
            if b1 == b2 {
                return simplify_once(&Expr::Mul(Box::new(Expr::Num(c1 + c2)), Box::new(b1)));
            }
            Expr::Add(Box::new(sa), Box::new(sb))
        }
        Expr::Sub(a, b) => {
            let sa = simplify_once(a);
            let sb = simplify_once(b);
            if is_zero(&sb) {
                return sa;
            }
            if is_zero(&sa) {
                return simplify_once(&Expr::Neg(Box::new(sb)));
            }
            if let (Expr::Num(x), Expr::Num(y)) = (&sa, &sb) {
                return Expr::Num(x - y);
            }
            if let Expr::Neg(inner) = sb {
                return simplify_once(&Expr::Add(Box::new(sa), inner));
            }
            let (c1, b1) = extract_coeff(&sa);
            let (c2, b2) = extract_coeff(&sb);
            if b1 == b2 {
                return simplify_once(&Expr::Mul(Box::new(Expr::Num(c1 - c2)), Box::new(b1)));
            }
            Expr::Sub(Box::new(sa), Box::new(sb))
        }
        Expr::Mul(a, b) => {
            let sa = simplify_once(a);
            let sb = simplify_once(b);
            if is_zero(&sa) || is_zero(&sb) {
                return Expr::Num(0.0);
            }
            if is_one(&sa) {
                return sb;
            }
            if is_one(&sb) {
                return sa;
            }
            if is_neg_one(&sa) {
                return simplify_once(&Expr::Neg(Box::new(sb)));
            }
            if is_neg_one(&sb) {
                return simplify_once(&Expr::Neg(Box::new(sa)));
            }
            if let (Expr::Num(x), Expr::Num(y)) = (&sa, &sb) {
                return Expr::Num(x * y);
            }
            // Pull numeric factor to the left & fold nested numeric factors
            if let Expr::Num(_) = sb {
                return simplify_once(&Expr::Mul(Box::new(sb), Box::new(sa)));
            }
            if let (Expr::Num(c1), Expr::Mul(inner_a, inner_b)) = (&sa, &sb) {
                if let Expr::Num(c2) = inner_a.as_ref() {
                    return simplify_once(&Expr::Mul(
                        Box::new(Expr::Num(c1 * c2)),
                        inner_b.clone(),
                    ));
                }
            }
            if let (Expr::Mul(inner_a, inner_b), other) = (&sa, &sb) {
                if let Expr::Num(c1) = inner_a.as_ref() {
                    if let Expr::Mul(oa, ob) = other {
                        if let Expr::Num(c2) = oa.as_ref() {
                            return simplify_once(&Expr::Mul(
                                Box::new(Expr::Num(c1 * c2)),
                                Box::new(Expr::Mul(inner_b.clone(), ob.clone())),
                            ));
                        }
                    }
                }
            }
            // Pull negation out
            if let Expr::Neg(inner) = sa {
                return simplify_once(&Expr::Neg(Box::new(Expr::Mul(inner, Box::new(sb)))));
            }
            if let Expr::Neg(inner) = sb {
                return simplify_once(&Expr::Neg(Box::new(Expr::Mul(Box::new(sa), inner))));
            }
            // Cancel with division: `a * (b / c)` -> `(a * b) / c`, `(a / b) * c` -> `(a * c) / b`
            if let Expr::Div(num, den) = sb {
                return simplify_once(&Expr::Div(
                    Box::new(Expr::Mul(Box::new(sa), num)),
                    den,
                ));
            }
            if let Expr::Div(num, den) = sa {
                return simplify_once(&Expr::Div(
                    Box::new(Expr::Mul(num, Box::new(sb))),
                    den,
                ));
            }
            // Combine powers with same base: `x * x = x^2`, `x^a * x^b = x^(a+b)`
            let (base1, exp1) = match &sa {
                Expr::Pow(u, e) => (u.as_ref().clone(), e.as_ref().clone()),
                _ => (sa.clone(), Expr::Num(1.0)),
            };
            let (base2, exp2) = match &sb {
                Expr::Pow(u, e) => (u.as_ref().clone(), e.as_ref().clone()),
                _ => (sb.clone(), Expr::Num(1.0)),
            };
            if base1 == base2 {
                return simplify_once(&Expr::Pow(
                    Box::new(base1),
                    Box::new(Expr::Add(Box::new(exp1), Box::new(exp2))),
                ));
            }
            Expr::Mul(Box::new(sa), Box::new(sb))
        }
        Expr::Div(a, b) => {
            let sa = simplify_once(a);
            let sb = simplify_once(b);
            if is_zero(&sa) {
                return Expr::Num(0.0);
            }
            if is_one(&sb) {
                return sa;
            }
            if is_neg_one(&sb) {
                return simplify_once(&Expr::Neg(Box::new(sa)));
            }
            if sa == sb {
                return Expr::Num(1.0);
            }
            // Reduce integer fraction (p / q) cleanly without turning 1/3 into float 0.3333333
            if let (Expr::Num(x), Expr::Num(y)) = (&sa, &sb) {
                if y.abs() > 1e-12 {
                    let q = x / y;
                    if (q - q.round()).abs() < 1e-11 {
                        return Expr::Num(q.round());
                    }
                    if (x - x.round()).abs() < 1e-11 && (y - y.round()).abs() < 1e-11 {
                        let xi = x.round() as i64;
                        let yi = y.round() as i64;
                        let g = gcd_i64(xi.abs(), yi.abs());
                        let (mut nx, mut ny) = (xi / g, yi / g);
                        if ny < 0 {
                            nx = -nx;
                            ny = -ny;
                        }
                        if ny == 1 {
                            return Expr::Num(nx as f64);
                        }
                        return Expr::Div(Box::new(Expr::Num(nx as f64)), Box::new(Expr::Num(ny as f64)));
                    }
                    return Expr::Num(q);
                }
            }
            // Cancel common factor in `(c1 * X) / (c2 * Y)` when X == Y or c1, c2 are divisible
            let (c1, b1) = extract_coeff(&sa);
            let (c2, b2) = extract_coeff(&sb);
            if b1 == b2 && c2.abs() > 1e-12 {
                return simplify_once(&Expr::Div(Box::new(Expr::Num(c1)), Box::new(Expr::Num(c2))));
            }
            // Cancel `X^a / X^b` -> `X^(a-b)`
            let (base1, exp1) = match &b1 {
                Expr::Pow(u, e) => (u.as_ref().clone(), e.as_ref().clone()),
                _ => (b1.clone(), Expr::Num(1.0)),
            };
            let (base2, exp2) = match &b2 {
                Expr::Pow(u, e) => (u.as_ref().clone(), e.as_ref().clone()),
                _ => (b2.clone(), Expr::Num(1.0)),
            };
            if base1 == base2 && c2.abs() > 1e-12 {
                let coeff = simplify_once(&Expr::Div(Box::new(Expr::Num(c1)), Box::new(Expr::Num(c2))));
                let pow = simplify_once(&Expr::Pow(
                    Box::new(base1),
                    Box::new(Expr::Sub(Box::new(exp1), Box::new(exp2))),
                ));
                return simplify_once(&Expr::Mul(Box::new(coeff), Box::new(pow)));
            }
            // Reduce numeric factor `(c1 * X) / c2` -> `(c1/c2) * X` if clean integer or gcd > 1
            if let (Expr::Mul(ma, mb), Expr::Num(den)) = (&sa, &sb) {
                if let Expr::Num(num) = ma.as_ref() {
                    if (num - num.round()).abs() < 1e-11 && (den - den.round()).abs() < 1e-11 && den.abs() > 1e-12 {
                        let ni = num.round() as i64;
                        let di = den.round() as i64;
                        let g = gcd_i64(ni.abs(), di.abs());
                        if g > 1 {
                            let (mut nn, mut nd) = (ni / g, di / g);
                            if nd < 0 {
                                nn = -nn;
                                nd = -nd;
                            }
                            let top = simplify_once(&Expr::Mul(Box::new(Expr::Num(nn as f64)), mb.clone()));
                            if nd == 1 {
                                return top;
                            }
                            return Expr::Div(Box::new(top), Box::new(Expr::Num(nd as f64)));
                        }
                    }
                }
            }
            Expr::Div(Box::new(sa), Box::new(sb))
        }
        Expr::Pow(a, b) => {
            let sa = simplify_once(a);
            let sb = simplify_once(b);
            if is_zero(&sb) {
                return Expr::Num(1.0);
            }
            if is_one(&sb) {
                return sa;
            }
            if is_zero(&sa) {
                return Expr::Num(0.0);
            }
            if is_one(&sa) {
                return Expr::Num(1.0);
            }
            if let (Expr::Num(x), Expr::Num(y)) = (&sa, &sb) {
                let r = x.powf(*y);
                if r.is_finite() && (r - r.round()).abs() < 1e-10 {
                    return Expr::Num(r.round());
                }
            }
            if let Expr::Pow(inner, e1) = sa {
                return simplify_once(&Expr::Pow(
                    inner,
                    Box::new(Expr::Mul(e1, Box::new(sb))),
                ));
            }
            Expr::Pow(Box::new(sa), Box::new(sb))
        }
        Expr::Call(f, args) => {
            let sargs: Vec<Expr> = args.iter().map(simplify_once).collect();
            if f == "sqrt" && sargs.len() == 1 {
                if let Expr::Num(v) = sargs[0] {
                    if v >= 0.0 {
                        let r = v.sqrt();
                        if (r - r.round()).abs() < 1e-11 {
                            return Expr::Num(r.round());
                        }
                    }
                }
            }
            if f == "ln" && sargs.len() == 1 && sargs[0] == Expr::Const(MathConst::E) {
                return Expr::Num(1.0);
            }
            Expr::Call(f.clone(), sargs)
        }
        Expr::LogBase { base, arg } => Expr::LogBase {
            base: Box::new(simplify_once(base)),
            arg: Box::new(simplify_once(arg)),
        },
        Expr::Fact(a) => Expr::Fact(Box::new(simplify_once(a))),
        _ => expr.clone(),
    }
}

// ---------------------------------------------------------------------------
// High-Precision Numeric Evaluator (with Adaptive 15-pt Gauss-Kronrod Quadrature)
// ---------------------------------------------------------------------------

pub(crate) fn eval_numeric(expr: &Expr, env: &HashMap<String, f64>) -> Result<f64, String> {
    match expr {
        Expr::Num(v) => Ok(*v),
        Expr::Const(c) => Ok(c.value()),
        Expr::Var(v) => env
            .get(v)
            .copied()
            .ok_or_else(|| format!("Unknown variable '{v}'")),
        Expr::Neg(a) => Ok(-eval_numeric(a, env)?),
        Expr::Add(a, b) => Ok(eval_numeric(a, env)? + eval_numeric(b, env)?),
        Expr::Sub(a, b) => Ok(eval_numeric(a, env)? - eval_numeric(b, env)?),
        Expr::Mul(a, b) => Ok(eval_numeric(a, env)? * eval_numeric(b, env)?),
        Expr::Div(a, b) => {
            let den = eval_numeric(b, env)?;
            if den == 0.0 {
                return Err("Division by zero".into());
            }
            Ok(eval_numeric(a, env)? / den)
        }
        Expr::Pow(a, b) => {
            let base = eval_numeric(a, env)?;
            let exp = eval_numeric(b, env)?;
            if base < 0.0 && (exp - exp.round()).abs() < 1e-12 {
                Ok(base.powi(exp.round() as i32))
            } else if base < 0.0 {
                // Handle odd roots like `(-8)^(1/3) = -2`
                let inv = 1.0 / exp;
                if (inv - inv.round()).abs() < 1e-9 && (inv.round() as i64).abs() % 2 == 1 {
                    Ok(-(-base).powf(exp))
                } else {
                    Err("Complex power result".into())
                }
            } else {
                Ok(base.powf(exp))
            }
        }
        Expr::Fact(a) => {
            let v = eval_numeric(a, env)?;
            if v < 0.0 && (v - v.round()).abs() < 1e-12 {
                return Err("Factorial of negative integer".into());
            }
            if v >= 0.0 && v <= 170.0 && (v - v.round()).abs() < 1e-12 {
                let n = v.round() as u64;
                let mut acc = 1.0_f64;
                for k in 2..=n {
                    acc *= k as f64;
                }
                Ok(acc)
            } else {
                Ok(lanczos_gamma(v + 1.0))
            }
        }
        Expr::LogBase { base, arg } => {
            let b = eval_numeric(base, env)?;
            let x = eval_numeric(arg, env)?;
            if b <= 0.0 || (b - 1.0).abs() < 1e-15 || x <= 0.0 {
                return Err("Logarithm domain error".into());
            }
            Ok(x.ln() / b.ln())
        }
        Expr::Call(name, args) => eval_func(name, args, env),
        Expr::Deriv {
            var,
            order,
            body,
            eval_at,
        } => {
            let mut d = body.as_ref().clone();
            for _ in 0..*order {
                d = simplify(&diff(&d, var)?);
            }
            if let Some(ev) = eval_at {
                let x0 = eval_numeric(ev, env)?;
                let mut env2 = env.clone();
                env2.insert(var.clone(), x0);
                eval_numeric(&d, &env2)
            } else {
                eval_numeric(&d, env)
            }
        }
        Expr::Integral {
            var,
            lower: Some(lo),
            upper: Some(hi),
            body,
        } => {
            let a = eval_numeric(lo, env)?;
            let b = eval_numeric(hi, env)?;
            if (a - b).abs() < 1e-15 {
                return Ok(0.0);
            }
            // Try adaptive 15-point Gauss-Kronrod quadrature (handles finite AND +/-infty bounds!)
            let mut env_mut = env.clone();
            let mut f = |x: f64| -> f64 {
                env_mut.insert(var.clone(), x);
                eval_numeric(body, &env_mut).unwrap_or(f64::NAN)
            };
            integrate_adaptive_gk15(&mut f, a, b)
        }
        Expr::Integral { .. } => Err("Indefinite integral has no single numeric value".into()),
        Expr::Sum {
            var,
            lower,
            upper,
            body,
        } => {
            let a = eval_numeric(lower, env)?.round() as i64;
            let b = eval_numeric(upper, env)?.round() as i64;
            if (b - a).abs() > 100_000 {
                return Err("Summation range too large".into());
            }
            let mut env2 = env.clone();
            let mut total = 0.0;
            for k in a..=b {
                env2.insert(var.clone(), k as f64);
                total += eval_numeric(body, &env2)?;
            }
            Ok(total)
        }
        Expr::Prod {
            var,
            lower,
            upper,
            body,
        } => {
            let a = eval_numeric(lower, env)?.round() as i64;
            let b = eval_numeric(upper, env)?.round() as i64;
            if (b - a).abs() > 100_000 {
                return Err("Product range too large".into());
            }
            let mut env2 = env.clone();
            let mut total = 1.0;
            for k in a..=b {
                env2.insert(var.clone(), k as f64);
                total *= eval_numeric(body, &env2)?;
            }
            Ok(total)
        }
        Expr::Limit { var, target, body } => {
            let a = eval_numeric(target, env)?;
            eval_limit_numeric(body, var, a, env)
        }
    }
}

fn eval_func(name: &str, args: &[Expr], env: &HashMap<String, f64>) -> Result<f64, String> {
    let vals: Result<Vec<f64>, String> = args.iter().map(|a| eval_numeric(a, env)).collect();
    let v = vals?;
    let x = *v.first().ok_or_else(|| format!("Missing arg for {name}"))?;
    let res = match name {
        "sin" => x.sin(),
        "cos" => x.cos(),
        "tan" => x.tan(),
        "cot" => 1.0 / x.tan(),
        "sec" => 1.0 / x.cos(),
        "csc" => 1.0 / x.sin(),
        "arcsin" | "asin" => x.asin(),
        "arccos" | "acos" => x.acos(),
        "arctan" | "atan" => x.atan(),
        "arccot" => (PI * 0.5) - x.atan(),
        "arcsec" => (1.0 / x).acos(),
        "arccsc" => (1.0 / x).asin(),
        "sinh" => x.sinh(),
        "cosh" => x.cosh(),
        "tanh" => x.tanh(),
        "coth" => 1.0 / x.tanh(),
        "sech" => 1.0 / x.cosh(),
        "csch" => 1.0 / x.sinh(),
        "asinh" | "arcsinh" => x.asinh(),
        "acosh" | "arccosh" => x.acosh(),
        "atanh" | "arctanh" => x.atanh(),
        "ln" => {
            if x <= 0.0 {
                return Err("ln domain error".into());
            }
            x.ln()
        }
        "log" | "lg" => {
            if x <= 0.0 {
                return Err("log domain error".into());
            }
            x.log10()
        }
        "lb" => {
            if x <= 0.0 {
                return Err("log2 domain error".into());
            }
            x.log2()
        }
        "exp" => x.exp(),
        "sqrt" => {
            if x < 0.0 {
                return Err("sqrt of negative number".into());
            }
            x.sqrt()
        }
        "cbrt" => x.cbrt(),
        "abs" => x.abs(),
        "floor" => x.floor(),
        "ceil" => x.ceil(),
        "round" => x.round(),
        "sign" | "sgn" => {
            if x > 0.0 {
                1.0
            } else if x < 0.0 {
                -1.0
            } else {
                0.0
            }
        }
        "min" => v.into_iter().fold(f64::INFINITY, f64::min),
        "max" => v.into_iter().fold(f64::NEG_INFINITY, f64::max),
        "gcd" => {
            let y = *v.get(1).ok_or_else(|| "gcd needs 2 args".to_string())?;
            gcd_i64(x.round().abs() as i64, y.round().abs() as i64) as f64
        }
        "lcm" => {
            let y = *v.get(1).ok_or_else(|| "lcm needs 2 args".to_string())?;
            let a = x.round().abs() as i64;
            let b = y.round().abs() as i64;
            let g = gcd_i64(a, b);
            if g == 0 {
                0.0
            } else {
                ((a / g) * b) as f64
            }
        }
        "binom" => {
            let k = *v.get(1).ok_or_else(|| "binom needs 2 args".to_string())?;
            if k < 0.0 || k > x {
                0.0
            } else {
                let n_i = x.round() as u64;
                let k_i = (k.round() as u64).min(n_i - k.round() as u64);
                let mut acc = 1.0_f64;
                for i in 1..=k_i {
                    acc = acc * (n_i - k_i + i) as f64 / i as f64;
                }
                acc.round()
            }
        }
        _ => return Err(format!("Unknown function '{name}'")),
    };
    if res.is_nan() {
        Err(format!("Domain error in {name}"))
    } else {
        Ok(res)
    }
}

fn eval_limit_numeric(
    body: &Expr,
    var: &str,
    target: f64,
    env: &HashMap<String, f64>,
) -> Result<f64, String> {
    let mut env2 = env.clone();
    if target.is_infinite() {
        let sign = target.signum();
        let mut prev = f64::NAN;
        for &mag in &[1e2, 1e4, 1e6, 1e8] {
            env2.insert(var.to_string(), sign * mag);
            if let Ok(v) = eval_numeric(body, &env2) {
                if v.is_finite() {
                    if prev.is_finite() && (v - prev).abs() < 1e-6 * (1.0 + v.abs()) {
                        return Ok(v);
                    }
                    prev = v;
                }
            }
        }
        return if prev.is_finite() {
            Ok(prev)
        } else {
            Err("Limit does not converge".into())
        };
    }

    // Try direct substitution first
    env2.insert(var.to_string(), target);
    if let Ok(v) = eval_numeric(body, &env2) {
        if v.is_finite() {
            return Ok(v);
        }
    }

    // Approach from both sides with shrinking h
    let mut best_r = f64::NAN;
    let mut best_l = f64::NAN;
    for &h in &[1e-3, 1e-5, 1e-7] {
        env2.insert(var.to_string(), target + h);
        if let Ok(vr) = eval_numeric(body, &env2) {
            if vr.is_finite() {
                best_r = vr;
            }
        }
        env2.insert(var.to_string(), target - h);
        if let Ok(vl) = eval_numeric(body, &env2) {
            if vl.is_finite() {
                best_l = vl;
            }
        }
    }
    if best_r.is_finite() && best_l.is_finite() && (best_r - best_l).abs() < 1e-3 * (1.0 + best_r.abs()) {
        Ok(0.5 * (best_r + best_l))
    } else if best_r.is_finite() {
        Ok(best_r)
    } else if best_l.is_finite() {
        Ok(best_l)
    } else {
        Err("Limit does not exist".into())
    }
}

/// Adaptive 15-point Gauss-Kronrod quadrature (G7, K15) supporting finite AND improper `±∞` limits.
fn integrate_adaptive_gk15<F: FnMut(f64) -> f64>(f: &mut F, a: f64, b: f64) -> Result<f64, String> {
    if a > b {
        return Ok(-integrate_adaptive_gk15(f, b, a)?);
    }
    if a.is_infinite() && b.is_infinite() {
        // Map (-∞, ∞) -> (-1, 1) via x = t / (1 - t^2), dx = (1 + t^2) / (1 - t^2)^2 dt
        let mut g = |t: f64| -> f64 {
            let u = 1.0 - t * t;
            if u.abs() < 1e-14 {
                return 0.0;
            }
            let x = t / u;
            let jac = (1.0 + t * t) / (u * u);
            let y = f(x) * jac;
            if y.is_finite() { y } else { 0.0 }
        };
        return gk15_recurse(&mut g, -1.0, 1.0, 1e-9, 14);
    }
    if b.is_infinite() {
        // Map [a, ∞) -> [0, 1) via x = a + t/(1 - t), dx = 1/(1 - t)^2 dt
        let mut g = |t: f64| -> f64 {
            let u = 1.0 - t;
            if u.abs() < 1e-14 {
                return 0.0;
            }
            let x = a + t / u;
            let y = f(x) / (u * u);
            if y.is_finite() { y } else { 0.0 }
        };
        return gk15_recurse(&mut g, 0.0, 1.0, 1e-9, 14);
    }
    if a.is_infinite() {
        // Map (-∞, b] -> (0, 1] via x = b - (1 - t)/t, dx = 1/t^2 dt
        let mut g = |t: f64| -> f64 {
            if t.abs() < 1e-14 {
                return 0.0;
            }
            let x = b - (1.0 - t) / t;
            let y = f(x) / (t * t);
            if y.is_finite() { y } else { 0.0 }
        };
        return gk15_recurse(&mut g, 0.0, 1.0, 1e-9, 14);
    }
    gk15_recurse(f, a, b, 1e-10, 14)
}

fn gk15_rule<F: FnMut(f64) -> f64>(f: &mut F, a: f64, b: f64) -> (f64, f64) {
    // Nodes & weights on [-1, 1] (symmetric; 0 plus 7 positive nodes)
    const XGK: [f64; 8] = [
        0.991455371120812639206854697526329,
        0.949107912342758524526189684047851,
        0.864864423359769072789712788640926,
        0.741531185599394439863864773280788,
        0.586087235467691130294144838258730,
        0.405845151377397166906606412076961,
        0.207784955007898467600689403773245,
        0.0,
    ];
    const WGK: [f64; 8] = [
        0.022935322010529224963732008058970,
        0.063092092629978553290700663189204,
        0.104790010322250183839876322541518,
        0.140653259715525918745189590510238,
        0.169004726639267902826583426598550,
        0.190350578064785409913256402421014,
        0.204432940075298892414161999234649,
        0.209482141084727828012999174891714,
    ];
    const WG: [f64; 4] = [
        0.129484966168869693270611432679082,
        0.279705391489276667901467771423780,
        0.381830050505118944950369775488975,
        0.417959183673469387755102040816327,
    ];

    let center = 0.5 * (a + b);
    let half = 0.5 * (b - a);
    let fc = f(center);
    let mut res_k = WGK[7] * fc;
    let mut res_g = WG[3] * fc;

    for j in 0..7 {
        let dx = half * XGK[j];
        let fsum = f(center - dx) + f(center + dx);
        res_k += WGK[j] * fsum;
        if j % 2 == 1 {
            res_g += WG[j / 2] * fsum;
        }
    }
    let val = res_k * half;
    let err = ((res_k - res_g) * half).abs();
    (val, err)
}

fn gk15_recurse<F: FnMut(f64) -> f64>(
    f: &mut F,
    a: f64,
    b: f64,
    tol: f64,
    depth: u32,
) -> Result<f64, String> {
    let (val, err) = gk15_rule(f, a, b);
    if !val.is_finite() {
        return Err("Integral did not converge".into());
    }
    if err <= tol * (1.0 + val.abs()) || depth == 0 {
        return Ok(val);
    }
    let mid = 0.5 * (a + b);
    let left = gk15_recurse(f, a, mid, tol * 0.5, depth - 1)?;
    let right = gk15_recurse(f, mid, b, tol * 0.5, depth - 1)?;
    Ok(left + right)
}

fn lanczos_gamma(z: f64) -> f64 {
    const P: [f64; 9] = [
        0.99999999999980993,
        676.5203681218851,
        -1259.1392167224028,
        771.32342877765313,
        -176.61502916214059,
        12.507343278686905,
        -0.13857109526572012,
        9.9843695780195716e-6,
        1.5056327351493116e-7,
    ];
    if z < 0.5 {
        return PI / ((PI * z).sin() * lanczos_gamma(1.0 - z));
    }
    let z = z - 1.0;
    let mut x = P[0];
    for (i, &c) in P.iter().enumerate().skip(1) {
        x += c / (z + i as f64);
    }
    let t = z + 7.5;
    (2.0 * PI).sqrt() * t.powf(z + 0.5) * (-t).exp() * x
}

fn gcd_i64(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

// ---------------------------------------------------------------------------
// Smart Exact LaTeX Formatting
// ---------------------------------------------------------------------------

pub(crate) fn format_decimal(v: f64) -> String {
    if v.abs() < 1e-11 {
        return "0".into();
    }
    let s = format!("{:.6}", v);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".into()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn format_exact_number(v: f64, allow_pi_sym: bool) -> String {
    if v.is_infinite() {
        return if v.is_sign_positive() {
            "\\infty".into()
        } else {
            "-\\infty".into()
        };
    }
    if v.abs() < 1e-11 {
        return "0".into();
    }
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e14 {
        return format!("{}", v.round() as i64);
    }
    // Check clean rational multiple of π ONLY when π wasn't already explicitly in the input
    // (so `\arccos(0) = \frac{\pi}{2}`, while `2\pi = 6.283185` evaluates π for the user!)
    if allow_pi_sym {
        if let Some((p, q)) = best_rational(v / PI, 1e-8, 36) {
            if p != 0 {
                return format_symbolic_multiple(p, q, "\\pi");
            }
        }
    }
    // Check clean rational multiple of √2 or √3 (e.g. `\frac{\sqrt{2}}{2}`, `\frac{\sqrt{3}}{2}`)
    for (rad, tex) in [(2.0_f64.sqrt(), "\\sqrt{2}"), (3.0_f64.sqrt(), "\\sqrt{3}")] {
        if let Some((p, q)) = best_rational(v / rad, 1e-8, 12) {
            if p != 0 {
                return format_symbolic_multiple(p, q, tex);
            }
        }
    }
    // Check clean rational p/q (for repeating decimals like 1/3, 2/3, 1/6, 3/7)
    if let Some((p, q)) = best_rational(v, 1e-9, 256) {
        if q == 1 {
            return format!("{p}");
        }
        let is_short_dec = matches!(q, 2 | 4 | 5 | 8 | 10 | 20 | 25 | 50 | 100);
        if !is_short_dec {
            return if p < 0 {
                format!("-\\frac{{{}}}{{{}}}", -p, q)
            } else {
                format!("\\frac{{{}}}{{{}}}", p, q)
            };
        }
    }
    format_decimal(v)
}

fn format_symbolic_multiple(p: i64, q: i64, sym: &str) -> String {
    let neg = p < 0;
    let ap = p.abs();
    let sign = if neg { "-" } else { "" };
    let num = if ap == 1 {
        sym.to_string()
    } else {
        format!("{ap}{sym}")
    };
    if q == 1 {
        format!("{sign}{num}")
    } else {
        format!("{sign}\\frac{{{num}}}{{{q}}}")
    }
}

fn best_rational(x: f64, tol: f64, max_den: i64) -> Option<(i64, i64)> {
    if !x.is_finite() || x.abs() > 1e9 {
        return None;
    }
    let sign = if x < 0.0 { -1 } else { 1 };
    let ax = x.abs();
    let mut h0: i64 = 0;
    let mut h1: i64 = 1;
    let mut k0: i64 = 1;
    let mut k1: i64 = 0;
    let mut r = ax;
    for _ in 0..24 {
        let a = r.floor() as i64;
        let h2 = a.checked_mul(h1)?.checked_add(h0)?;
        let k2 = a.checked_mul(k1)?.checked_add(k0)?;
        if k2 > max_den {
            break;
        }
        h0 = h1;
        h1 = h2;
        k0 = k1;
        k1 = k2;
        let approx = h1 as f64 / k1 as f64;
        if (ax - approx).abs() <= tol * (1.0 + ax) {
            let g = gcd_i64(h1, k1);
            return Some((sign * (h1 / g), k1 / g));
        }
        let rem = r - a as f64;
        if rem.abs() < 1e-12 {
            break;
        }
        r = 1.0 / rem;
    }
    None
}

pub(crate) fn expr_to_latex(expr: &Expr) -> String {
    expr_to_latex_prec(expr, 0)
}

fn expr_to_latex_prec(expr: &Expr, parent_prec: u8) -> String {
    match expr {
        Expr::Num(v) => {
            if (v - v.round()).abs() < 1e-10 && v.abs() < 1e14 {
                format!("{}", v.round() as i64)
            } else {
                let s = format!("{:.6}", v);
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            }
        }
        Expr::Const(c) => c.latex().to_string(),
        Expr::Var(v) => {
            if v.len() > 1 {
                format!("\\{v}")
            } else {
                v.clone()
            }
        }
        Expr::Neg(a) => {
            let inner = expr_to_latex_prec(a, 3);
            let s = format!("-{inner}");
            if parent_prec > 2 {
                format!("({s})")
            } else {
                s
            }
        }
        Expr::Add(a, b) => {
            let s = format!("{} + {}", expr_to_latex_prec(a, 1), expr_to_latex_prec(b, 1));
            if parent_prec > 1 {
                format!("({s})")
            } else {
                s
            }
        }
        Expr::Sub(a, b) => {
            let s = format!("{} - {}", expr_to_latex_prec(a, 1), expr_to_latex_prec(b, 2));
            if parent_prec > 1 {
                format!("({s})")
            } else {
                s
            }
        }
        Expr::Mul(a, b) => {
            let lhs = expr_to_latex_prec(a, 2);
            let rhs = expr_to_latex_prec(b, 2);
            let need_dot = matches!(b.as_ref(), Expr::Num(_))
                || (matches!(a.as_ref(), Expr::Var(_)) && matches!(b.as_ref(), Expr::Var(_)));
            let s = if need_dot {
                format!("{lhs} \\cdot {rhs}")
            } else {
                format!("{lhs}{rhs}")
            };
            if parent_prec > 2 {
                format!("({s})")
            } else {
                s
            }
        }
        Expr::Div(a, b) => {
            format!("\\frac{{{}}}{{{}}}", expr_to_latex(a), expr_to_latex(b))
        }
        Expr::Pow(a, b) => {
            let base = expr_to_latex_prec(a, 4);
            let exp = expr_to_latex(b);
            format!("{base}^{{{exp}}}")
        }
        Expr::Fact(a) => format!("{}!", expr_to_latex_prec(a, 4)),
        Expr::LogBase { base, arg } => {
            format!("\\log_{{{}}}({})", expr_to_latex(base), expr_to_latex(arg))
        }
        Expr::Call(name, args) => match name.as_str() {
            "sqrt" if args.len() == 1 => format!("\\sqrt{{{}}}", expr_to_latex(&args[0])),
            "abs" if args.len() == 1 => format!("|{}|", expr_to_latex(&args[0])),
            "exp" if args.len() == 1 => format!("e^{{{}}}", expr_to_latex(&args[0])),
            _ => {
                let joined: Vec<String> = args.iter().map(expr_to_latex).collect();
                format!("\\{name}({})", joined.join(", "))
            }
        },
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_trailing_equals_and_ignores_comparisons() {
        assert!(expression_ends_with_equals("2 + 3 ="));
        assert!(expression_ends_with_equals("$\\int_0^1 x^2 dx =$"));
        assert!(expression_ends_with_equals("$$\\sin(\\pi/2) = \\,$$"));
        assert!(!expression_ends_with_equals("2 + 3 = 5"));
        assert!(!expression_ends_with_equals("x == 0"));
        assert!(!expression_ends_with_equals("a <= b"));
        assert!(!expression_ends_with_equals("="));
    }

    #[test]
    fn evaluates_arithmetic_constants_functions_and_variables() {
        assert_eq!(evaluate_math_expression("2 + 3 * 4").unwrap(), "14");
        assert_eq!(evaluate_math_expression("\\frac{1}{3} + \\frac{1}{6}").unwrap(), "0.5");
        assert_eq!(evaluate_math_expression("5!").unwrap(), "120");
        assert_eq!(evaluate_math_expression("\\sin(\\pi/2)").unwrap(), "1");
        assert_eq!(evaluate_math_expression("\\cos(\\pi)").unwrap(), "-1");
        assert_eq!(evaluate_math_expression("\\sin(30^\\circ)").unwrap(), "0.5");
        assert_eq!(evaluate_math_expression("2\\pi").unwrap(), "6.283185");
        assert_eq!(evaluate_math_expression("\\arccos(0)").unwrap(), "\\frac{\\pi}{2}");
        assert_eq!(evaluate_math_expression("\\ln(e^3)").unwrap(), "3");
        assert_eq!(evaluate_math_expression("\\log_{2}(32)").unwrap(), "5");
        assert_eq!(evaluate_math_expression("\\sqrt[3]{27}").unwrap(), "3");
        assert_eq!(evaluate_math_expression("\\binom{6}{2}").unwrap(), "15");
        assert_eq!(evaluate_math_expression("a = 3; b = 4; \\sqrt{a^2 + b^2}").unwrap(), "5");
    }

    #[test]
    fn evaluates_derivatives_and_integrals() {
        assert_eq!(
            evaluate_math_expression("\\frac{d}{dx}(x^3 + 2x)").unwrap(),
            "3x^{2} + 2"
        );
        assert_eq!(
            evaluate_math_expression("\\frac{d^2}{dx^2}(x^4)").unwrap(),
            "12x^{2}"
        );
        assert_eq!(
            evaluate_math_expression("\\frac{d}{dx}(\\sin(2x))").unwrap(),
            "2\\cos(2x)"
        );
        assert_eq!(
            evaluate_math_expression("\\int_{0}^{1} x^{2} \\, dx").unwrap(),
            "\\frac{1}{3}"
        );
        assert_eq!(
            evaluate_math_expression("\\int_{0}^{\\pi} \\sin(x) dx").unwrap(),
            "2"
        );
        assert_eq!(
            evaluate_math_expression("\\int x^{2} dx").unwrap(),
            "\\frac{x^{3}}{3} + C"
        );
        assert_eq!(
            evaluate_math_expression("\\sum_{k=1}^{10} k").unwrap(),
            "55"
        );
        assert_eq!(
            evaluate_math_expression("\\lim_{x \\to 0} \\frac{\\sin(x)}{x}").unwrap(),
            "1"
        );
    }

    #[test]
    fn evaluates_field_preserving_delims() {
        assert_eq!(
            evaluate_field_ending_with_equals("$2 + 3 =$").unwrap(),
            "$2 + 3 = 5$"
        );
        assert_eq!(
            evaluate_field_ending_with_equals("\\int_0^1 x^2 dx =").unwrap(),
            "\\int_0^1 x^2 dx = \\frac{1}{3}"
        );
    }
}
