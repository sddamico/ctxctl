//! Finds the files an inline Python script writes, from its text alone.
//!
//! It reads only what runs exactly once: statements at the left margin, with paths made of literals
//! and of variables that hold them.

use std::collections::BTreeMap;
use std::iter::Peekable;
use std::str::Chars;

/// Parentheses to follow inside one path, and parts to join in each, before giving up on it.
const MAX_NESTING: usize = 3;
const MAX_PARTS: usize = 8;

/// The longest path Linux takes. Longer values aren't followed, or `p = p + p` could fill the memory.
pub(crate) const MAX_PATH_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    /// `None` when the text isn't the value: an f-string, bytes or an escape.
    Str(Option<String>),
    /// An operator, with `==` and `+=` kept whole.
    Op(String),
    Other,
}

/// One simple statement.
#[derive(Default)]
struct Statement {
    /// Whether it runs exactly once: not indented, nor after the colon of `if x:`.
    runs_once: bool,
    tokens: Vec<Token>,
}

pub(crate) fn is_interpreter(command: &str) -> bool {
    command
        .strip_prefix("python")
        .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// Where Python gets its code from, when the command has it.
pub(crate) enum Code {
    Stdin,
    /// Index of the argument after `-c`.
    Argument(usize),
}

pub(crate) fn code_argument<'a>(args: impl Iterator<Item = &'a str>) -> Option<Code> {
    for (index, arg) in args.enumerate() {
        match arg {
            "-" => return Some(Code::Stdin),
            "-c" => return Some(Code::Argument(index.saturating_add(1))),
            // Options that take no value.
            "-I" | "-u" | "-B" | "-E" | "-s" | "-S" | "-O" | "-q" => {}
            _ => return None,
        }
    }
    Some(Code::Stdin)
}

pub(crate) fn written_paths(code: &str) -> Vec<String> {
    let Some(statements) = statements(code) else {
        return Vec::new();
    };
    let mut vars = BTreeMap::new();
    let mut moved = false;
    let mut written = Vec::new();
    for statement in statements {
        let tokens = statement.tokens.as_slice();
        forget_bound_names(tokens, &mut vars);
        if !statement.runs_once {
            forget_assigned_names(tokens, &mut vars);
            continue;
        }
        moved |= tokens.iter().any(|t| is_name(t, "chdir"));
        written.extend(
            (0..tokens.len())
                .filter_map(|at| write_at(tokens, at, &vars))
                .filter(|path| !moved || path.starts_with('/')),
        );
        match tokens {
            [Token::Name(name), Token::Op(op), value @ ..] if op == "=" => match path_value(value, &vars, 0) {
                Some((path, [])) => {
                    vars.insert(name.clone(), path);
                }
                _ => forget_assigned_names(tokens, &mut vars),
            },
            _ => forget_assigned_names(tokens, &mut vars),
        }
    }
    written
}

/// The path written by a call that starts at `at`: `open(path, "w")`, `path.write_text(...)` or
/// `path.open("w")`.
fn write_at(tokens: &[Token], at: usize, vars: &BTreeMap<String, String>) -> Option<String> {
    if at
        .checked_sub(1)
        .and_then(|before| tokens.get(before))
        .is_some_and(|t| is_op(t, "."))
    {
        return None;
    }
    let tokens = tokens.get(at..)?;
    if let [open, paren, args @ ..] = tokens
        && is_name(open, "open")
        && is_op(paren, "(")
    {
        let (path, rest) = path_value(args, vars, 0)?;
        let mode = match rest {
            [comma, mode, ..] if is_op(comma, ",") && matches!(mode, Token::Str(_)) => mode,
            [comma, name, equals, mode, ..] if is_op(comma, ",") && is_name(name, "mode") && is_op(equals, "=") => mode,
            _ => return None,
        };
        return is_write_mode(mode).then_some(path);
    }
    let (path, rest) = path_value(tokens, vars, 0)?;
    match rest {
        [dot, Token::Name(method), paren, args @ ..] if is_op(dot, ".") && is_op(paren, "(") => {
            let writes = match method.as_str() {
                "write_text" | "write_bytes" => true,
                "open" => args.first().is_some_and(is_write_mode),
                _ => false,
            };
            writes.then_some(path)
        }
        _ => None,
    }
}

fn is_write_mode(token: &Token) -> bool {
    matches!(token, Token::Str(Some(mode))
        if mode.contains(['w', 'a', 'x', '+']) && mode.chars().all(|c| "rwaxbt+".contains(c)))
}

/// Reads a path at the start of `tokens`, and returns it with the tokens after it.
fn path_value<'t>(
    tokens: &'t [Token],
    vars: &BTreeMap<String, String>,
    nesting: usize,
) -> Option<(String, &'t [Token])> {
    let (mut path, mut rest) = path_term(tokens, vars, nesting)?;
    for _ in 1..MAX_PARTS {
        let [Token::Op(op), after @ ..] = rest else {
            break;
        };
        if op != "/" && op != "+" {
            break;
        }
        let (next, after) = path_term(after, vars, nesting)?;
        path = match op.as_str() {
            "/" if next.starts_with('/') => next,
            "/" => format!("{path}/{next}"),
            _ => path + &next,
        };
        rest = after;
    }
    // Adjacent strings join, and the value isn't worth chasing further.
    let is_whole = !matches!(rest.first(), Some(Token::Str(_)));
    (is_whole && path.len() <= MAX_PATH_BYTES).then_some((path, rest))
}

fn path_term<'t>(
    tokens: &'t [Token],
    vars: &BTreeMap<String, String>,
    nesting: usize,
) -> Option<(String, &'t [Token])> {
    let tokens = match tokens {
        [module, dot, rest @ ..] if is_name(module, "pathlib") && is_op(dot, ".") => rest,
        _ => tokens,
    };
    let inner = match tokens {
        [Token::Str(value), rest @ ..] => return Some((value.clone()?, rest)),
        [path, paren, inner @ ..] if is_name(path, "Path") && is_op(paren, "(") => inner,
        [paren, inner @ ..] if is_op(paren, "(") => inner,
        [Token::Name(name), rest @ ..] => return Some((vars.get(name)?.clone(), rest)),
        _ => return None,
    };
    let nesting = nesting.checked_add(1).filter(|&n| n <= MAX_NESTING)?;
    match path_value(inner, vars, nesting)? {
        (path, [paren, rest @ ..]) if is_op(paren, ")") => Some((path, rest)),
        _ => None,
    }
}

/// Drops names that `for x in`, `as x` and `x :=` give a value this module doesn't follow.
fn forget_bound_names(tokens: &[Token], vars: &mut BTreeMap<String, String>) {
    let mut in_for = false;
    for (at, token) in tokens.iter().enumerate() {
        let Token::Name(name) = token else {
            continue;
        };
        let after_as = at
            .checked_sub(1)
            .and_then(|before| tokens.get(before))
            .is_some_and(|t| is_name(t, "as"));
        let walrus = at
            .checked_add(1)
            .and_then(|next| tokens.get(next))
            .is_some_and(|t| is_op(t, ":="));
        match name.as_str() {
            "for" => in_for = true,
            "in" => in_for = false,
            _ if in_for || after_as || walrus => {
                vars.remove(name);
            }
            _ => {}
        }
    }
}

fn forget_assigned_names(tokens: &[Token], vars: &mut BTreeMap<String, String>) {
    let mut depth = 0usize;
    let mut last_assignment = 0;
    for (at, token) in tokens.iter().enumerate() {
        if let Token::Op(op) = token {
            match op.as_str() {
                "(" | "[" | "{" => depth = depth.saturating_add(1),
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "==" | "!=" | "<=" | ">=" => {}
                _ if depth == 0 && op.ends_with('=') => last_assignment = at,
                _ => {}
            }
        }
    }
    for token in tokens.iter().take(last_assignment) {
        if let Token::Name(name) = token {
            vars.remove(name);
        }
    }
}

fn is_name(token: &Token, expected: &str) -> bool {
    matches!(token, Token::Name(name) if name == expected)
}

fn is_op(token: &Token, expected: &str) -> bool {
    matches!(token, Token::Op(op) if op == expected)
}

/// `None` when the code can't be split up, so Python would refuse it too.
fn statements(code: &str) -> Option<Vec<Statement>> {
    let mut statements = Vec::new();
    let mut chars = code.chars().peekable();
    let mut depth = 0usize;
    let mut current = Statement {
        runs_once: !chars.peek().is_some_and(|c| c.is_whitespace() && *c != '\n'),
        tokens: Vec::new(),
    };
    while let Some(c) = chars.next() {
        match c {
            '\n' if depth == 0 => {
                let runs_once = !matches!(chars.peek(), Some(' ' | '\t'));
                statements.push(std::mem::replace(
                    &mut current,
                    Statement {
                        runs_once,
                        ..Statement::default()
                    },
                ));
            }
            ';' if depth == 0 => {
                // `if x: a; b` guards `b` too.
                let runs_once = current.runs_once;
                statements.push(std::mem::replace(
                    &mut current,
                    Statement {
                        runs_once,
                        ..Statement::default()
                    },
                ));
            }
            '\\' => {
                chars.next_if_eq(&'\n')?;
            }
            '#' => while chars.next_if(|&c| c != '\n').is_some() {},
            '"' | '\'' => {
                current.tokens.push(string(c, "", &mut chars)?);
            }
            _ if c.is_alphabetic() || c == '_' => {
                let mut name = String::from(c);
                while let Some(c) = chars.next_if(|c| c.is_alphanumeric() || *c == '_') {
                    name.push(c);
                }
                if let Some(quote) = chars.next_if(|c| matches!(c, '"' | '\'')) {
                    current.tokens.push(string(quote, &name, &mut chars)?);
                    continue;
                }
                if current.tokens.is_empty() && opens_block(&name) {
                    current.runs_once = false;
                }
                current.tokens.push(Token::Name(name));
            }
            _ if c.is_whitespace() => {}
            _ if c.is_ascii_digit() => {
                while chars
                    .next_if(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
                    .is_some()
                {}
                current.tokens.push(Token::Other);
            }
            _ => {
                match c {
                    '(' | '[' | '{' => depth = depth.saturating_add(1),
                    ')' | ']' | '}' => depth = depth.checked_sub(1)?,
                    _ => {}
                }
                let mut op = String::from(c);
                if "=!<>+-*/%&|^:@".contains(c) {
                    op.extend(chars.next_if_eq(&'='));
                }
                current.tokens.push(Token::Op(op));
            }
        }
    }
    statements.push(current);
    (depth == 0).then_some(statements)
}

fn opens_block(keyword: &str) -> bool {
    matches!(
        keyword,
        "if" | "elif" | "else" | "for" | "while" | "def" | "class" | "try" | "except" | "finally" | "async" | "match"
    )
}

/// Reads a string after its opening quote. `None` means it never ends.
fn string(quote: char, prefix: &str, chars: &mut Peekable<Chars<'_>>) -> Option<Token> {
    let prefix = prefix.to_ascii_lowercase();
    let mut is_plain = matches!(prefix.as_str(), "" | "r" | "u");
    let mut triple = false;
    if chars.next_if_eq(&quote).is_some() {
        if chars.next_if_eq(&quote).is_none() {
            return Some(Token::Str(is_plain.then(String::new)));
        }
        triple = true;
    }
    let mut text = String::new();
    let mut closing = 0u8;
    loop {
        let c = chars.next()?;
        closing = if c == quote { closing.saturating_add(1) } else { 0 };
        if !triple && closing == 1 {
            break;
        }
        if closing == 3 {
            text.truncate(text.len().saturating_sub(2));
            break;
        }
        if c == '\n' && !triple {
            return None;
        }
        text.push(c);
        if c == '\\' {
            text.push(chars.next()?);
            is_plain &= prefix == "r";
        }
    }
    Some(Token::Str(is_plain.then_some(text)))
}
