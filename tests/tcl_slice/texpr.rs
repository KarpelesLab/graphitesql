//! Tcl's `expr` for the simple arithmetic SQLite's test scripts do around
//! their SQL (loop bounds, computed values, test-name suffixes): integers
//! (64-bit; overflow is unsupported rather than promoted to a bignum),
//! doubles, strings, the usual operators and a few math functions.
//! Anything else — or anything non-deterministic such as `rand()` — is an
//! `Err`, which makes the caller skip the construct.

use super::tcl::{self, Resolver, TVal};

#[derive(Debug, Clone)]
enum Node {
    Lit(TVal),
    Var(String),
    Cmd(String),
    /// A `"…"` operand, substituted when evaluated.
    Quoted(String),
    Unary(&'static str, Box<Node>),
    Binary(&'static str, Box<Node>, Box<Node>),
    Ternary(Box<Node>, Box<Node>, Box<Node>),
    Call(String, Vec<Node>),
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

const BINOPS: &[(&str, u8)] = &[
    ("||", 1),
    ("&&", 2),
    ("|", 3),
    ("^", 4),
    ("&", 5),
    ("==", 6),
    ("!=", 6),
    ("eq", 6),
    ("ne", 6),
    ("in", 6),
    ("ni", 6),
    ("<=", 7),
    (">=", 7),
    ("<", 7),
    (">", 7),
    ("<<", 8),
    (">>", 8),
    ("+", 9),
    ("-", 9),
    ("*", 10),
    ("/", 10),
    ("%", 10),
    ("**", 11),
];

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn ternary(&mut self) -> Result<Node, String> {
        let c = self.binary(1)?;
        self.ws();
        if self.b.get(self.i) == Some(&b'?') {
            self.i += 1;
            let a = self.ternary()?;
            self.ws();
            if self.b.get(self.i) != Some(&b':') {
                return Err("expr: missing :".into());
            }
            self.i += 1;
            let b = self.ternary()?;
            return Ok(Node::Ternary(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
    }

    fn peek_op(&mut self) -> Option<(&'static str, u8)> {
        self.ws();
        let rest = &self.s[self.i..];
        // Longest match first.
        let mut best: Option<(&'static str, u8)> = None;
        for &(op, p) in BINOPS {
            if rest.starts_with(op) && best.is_none_or(|(b, _)| op.len() > b.len()) {
                // Word operators must not run into an identifier.
                if op.as_bytes()[0].is_ascii_alphabetic()
                    && rest
                        .as_bytes()
                        .get(op.len())
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    continue;
                }
                best = Some((op, p));
            }
        }
        best
    }

    fn binary(&mut self, min: u8) -> Result<Node, String> {
        let mut lhs = self.unary()?;
        while let Some((op, p)) = self.peek_op() {
            if p < min {
                break;
            }
            self.i += op.len();
            // `**` is right-associative.
            let next = if op == "**" { p } else { p + 1 };
            let rhs = self.binary(next)?;
            lhs = Node::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Node, String> {
        self.ws();
        match self.b.get(self.i) {
            Some(b'-') => {
                self.i += 1;
                Ok(Node::Unary("-", Box::new(self.unary()?)))
            }
            Some(b'+') => {
                self.i += 1;
                Ok(Node::Unary("+", Box::new(self.unary()?)))
            }
            Some(b'!') => {
                self.i += 1;
                Ok(Node::Unary("!", Box::new(self.unary()?)))
            }
            Some(b'~') => {
                self.i += 1;
                Ok(Node::Unary("~", Box::new(self.unary()?)))
            }
            _ => self.primary(),
        }
    }

    fn primary(&mut self) -> Result<Node, String> {
        self.ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("expr: missing operand".into());
        };
        match c {
            b'(' => {
                self.i += 1;
                let n = self.ternary()?;
                self.ws();
                if self.b.get(self.i) != Some(&b')') {
                    return Err("expr: missing )".into());
                }
                self.i += 1;
                Ok(n)
            }
            b'$' => {
                let Some((name, j)) = tcl::var_ref(self.s, self.i)? else {
                    return Err("expr: lone $".into());
                };
                self.i = j;
                Ok(Node::Var(name))
            }
            b'[' => {
                let j = tcl::bracket_end(self.b, self.i)?;
                let n = Node::Cmd(self.s[self.i + 1..j - 1].to_string());
                self.i = j;
                Ok(n)
            }
            b'"' => {
                let mut j = self.i + 1;
                while j < self.b.len() && self.b[j] != b'"' {
                    match self.b[j] {
                        b'\\' => j += 2,
                        b'[' => j = tcl::bracket_end(self.b, j)?,
                        _ => j += 1,
                    }
                }
                if j >= self.b.len() {
                    return Err("expr: unterminated string".into());
                }
                let n = Node::Quoted(self.s[self.i + 1..j].to_string());
                self.i = j + 1;
                Ok(n)
            }
            b'{' => {
                let mut depth = 0;
                let mut j = self.i;
                while j < self.b.len() {
                    match self.b[j] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if j >= self.b.len() {
                    return Err("expr: unterminated brace".into());
                }
                let n = Node::Lit(TVal::Str(self.s[self.i + 1..j].to_string()));
                self.i = j + 1;
                Ok(n)
            }
            b'0'..=b'9' | b'.' => {
                let st = self.i;
                let b = self.b;
                if b[st] == b'0' && matches!(b.get(st + 1), Some(b'x' | b'X' | b'b' | b'o')) {
                    let mut j = st + 2;
                    while j < b.len() && b[j].is_ascii_hexdigit() {
                        j += 1;
                    }
                    self.i = j;
                    let radix = match b[st + 1] {
                        b'x' | b'X' => 16,
                        b'b' => 2,
                        _ => 8,
                    };
                    let v = i64::from_str_radix(&self.s[st + 2..j], radix)
                        .map_err(|_| "expr: bad number")?;
                    return Ok(Node::Lit(TVal::Int(v)));
                }
                let mut j = st;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                let mut float = false;
                if j < b.len() && b[j] == b'.' {
                    float = true;
                    j += 1;
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
                    let mut k = j + 1;
                    if k < b.len() && (b[k] == b'+' || b[k] == b'-') {
                        k += 1;
                    }
                    if k < b.len() && b[k].is_ascii_digit() {
                        float = true;
                        j = k;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                }
                self.i = j;
                let t = &self.s[st..j];
                if float {
                    Ok(Node::Lit(TVal::Dbl(
                        t.parse().map_err(|_| "expr: bad number")?,
                    )))
                } else {
                    Ok(Node::Lit(TVal::Int(
                        t.parse().map_err(|_| "expr: integer overflow")?,
                    )))
                }
            }
            c if c.is_ascii_alphabetic() => {
                let st = self.i;
                let mut j = st;
                while j < self.b.len() && (self.b[j].is_ascii_alphanumeric() || self.b[j] == b'_') {
                    j += 1;
                }
                let name = self.s[st..j].to_string();
                self.i = j;
                self.ws();
                if self.b.get(self.i) == Some(&b'(') {
                    self.i += 1;
                    let mut args = Vec::new();
                    self.ws();
                    if self.b.get(self.i) == Some(&b')') {
                        self.i += 1;
                    } else {
                        loop {
                            args.push(self.ternary()?);
                            self.ws();
                            match self.b.get(self.i) {
                                Some(b',') => self.i += 1,
                                Some(b')') => {
                                    self.i += 1;
                                    break;
                                }
                                _ => return Err("expr: bad call".into()),
                            }
                        }
                    }
                    return Ok(Node::Call(name, args));
                }
                match name.as_str() {
                    "true" | "yes" | "on" => Ok(Node::Lit(TVal::Int(1))),
                    "false" | "no" | "off" => Ok(Node::Lit(TVal::Int(0))),
                    _ => Err(format!("expr: bareword {name}")),
                }
            }
            _ => Err(format!("expr: unexpected {}", c as char)),
        }
    }
}

/// A number parsed from a string the way `expr` would.
fn numeric(v: &TVal) -> Option<TVal> {
    match v {
        TVal::Int(_) | TVal::Dbl(_) => Some(v.clone()),
        TVal::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            let (neg, body) = match t.as_bytes()[0] {
                b'-' => (true, &t[1..]),
                b'+' => (false, &t[1..]),
                _ => (false, t),
            };
            if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
                let v = i64::from_str_radix(h, 16).ok()?;
                return Some(TVal::Int(if neg { -v } else { v }));
            }
            if body.bytes().all(|c| c.is_ascii_digit()) {
                return t.parse().ok().map(TVal::Int);
            }
            if body
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-'))
                && body.bytes().any(|c| c.is_ascii_digit())
            {
                return t.parse().ok().map(TVal::Dbl);
            }
            None
        }
    }
}

fn num(v: &TVal) -> Result<TVal, String> {
    numeric(v).ok_or_else(|| format!("expr: non-numeric {:?}", v.to_str()))
}

fn as_f64(v: &TVal) -> f64 {
    match v {
        TVal::Int(i) => *i as f64,
        TVal::Dbl(d) => *d,
        TVal::Str(_) => f64::NAN,
    }
}

fn truth(v: &TVal) -> Result<bool, String> {
    if let Some(n) = numeric(v) {
        return Ok(match n {
            TVal::Int(i) => i != 0,
            TVal::Dbl(d) => d != 0.0,
            TVal::Str(_) => unreachable!(),
        });
    }
    match v.to_str().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Ok(true),
        "false" | "no" | "off" => Ok(false),
        s => Err(format!("expr: not a boolean {s:?}")),
    }
}

fn int_of(v: &TVal) -> Result<i64, String> {
    match num(v)? {
        TVal::Int(i) => Ok(i),
        _ => Err("expr: integer expected".into()),
    }
}

fn arith(op: &str, a: TVal, b: TVal) -> Result<TVal, String> {
    let (a, b) = (num(&a)?, num(&b)?);
    let ovf = || "expr: integer overflow".to_string();
    if let (TVal::Int(x), TVal::Int(y)) = (&a, &b) {
        let (x, y) = (*x, *y);
        return Ok(TVal::Int(match op {
            "+" => x.checked_add(y).ok_or_else(ovf)?,
            "-" => x.checked_sub(y).ok_or_else(ovf)?,
            "*" => x.checked_mul(y).ok_or_else(ovf)?,
            "/" | "%" => {
                if y == 0 {
                    return Err("expr: divide by zero".into());
                }
                let q = x.checked_div(y).ok_or_else(ovf)?;
                let q = if (x % y != 0) && ((x < 0) != (y < 0)) {
                    q - 1
                } else {
                    q
                };
                if op == "/" { q } else { x - q * y }
            }
            "**" => {
                if y < 0 {
                    return Err("expr: negative exponent".into());
                }
                x.checked_pow(u32::try_from(y).map_err(|_| ovf())?)
                    .ok_or_else(ovf)?
            }
            "<<" => x
                .checked_shl(u32::try_from(y).map_err(|_| ovf())?)
                .ok_or_else(ovf)?,
            ">>" => x >> y.min(63),
            "&" => x & y,
            "|" => x | y,
            "^" => x ^ y,
            _ => return Err(format!("expr: op {op}")),
        }));
    }
    let (x, y) = (as_f64(&a), as_f64(&b));
    Ok(TVal::Dbl(match op {
        "+" => x + y,
        "-" => x - y,
        "*" => x * y,
        "/" => {
            if y == 0.0 {
                return Err("expr: divide by zero".into());
            }
            x / y
        }
        "**" => x.powf(y),
        _ => return Err(format!("expr: op {op} on doubles")),
    }))
}

fn compare(a: &TVal, b: &TVal) -> std::cmp::Ordering {
    match (numeric(a), numeric(b)) {
        (Some(TVal::Int(x)), Some(TVal::Int(y))) => x.cmp(&y),
        (Some(x), Some(y)) => as_f64(&x)
            .partial_cmp(&as_f64(&y))
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => a.to_str().cmp(&b.to_str()),
    }
}

fn eval(n: &Node, r: &mut dyn Resolver) -> Result<TVal, String> {
    Ok(match n {
        Node::Lit(v) => v.clone(),
        Node::Var(name) => r.var(name)?,
        Node::Cmd(s) => r.cmd(s)?,
        Node::Quoted(s) => TVal::Str(tcl::substitute(s, r)?),
        Node::Unary(op, x) => {
            let v = eval(x, r)?;
            match *op {
                "-" => match num(&v)? {
                    TVal::Int(i) => TVal::Int(i.checked_neg().ok_or("expr: overflow")?),
                    TVal::Dbl(d) => TVal::Dbl(-d),
                    TVal::Str(_) => unreachable!(),
                },
                "+" => num(&v)?,
                "!" => TVal::Int(i64::from(!truth(&v)?)),
                _ => TVal::Int(!int_of(&v)?),
            }
        }
        Node::Ternary(c, a, b) => {
            if truth(&eval(c, r)?)? {
                eval(a, r)?
            } else {
                eval(b, r)?
            }
        }
        Node::Binary(op, a, b) => match *op {
            "&&" => TVal::Int(i64::from(truth(&eval(a, r)?)? && truth(&eval(b, r)?)?)),
            "||" => TVal::Int(i64::from(truth(&eval(a, r)?)? || truth(&eval(b, r)?)?)),
            _ => {
                let (x, y) = (eval(a, r)?, eval(b, r)?);
                use std::cmp::Ordering::*;
                match *op {
                    "==" => TVal::Int(i64::from(compare(&x, &y) == Equal)),
                    "!=" => TVal::Int(i64::from(compare(&x, &y) != Equal)),
                    "<" => TVal::Int(i64::from(compare(&x, &y) == Less)),
                    ">" => TVal::Int(i64::from(compare(&x, &y) == Greater)),
                    "<=" => TVal::Int(i64::from(compare(&x, &y) != Greater)),
                    ">=" => TVal::Int(i64::from(compare(&x, &y) != Less)),
                    "eq" => TVal::Int(i64::from(x.to_str() == y.to_str())),
                    "ne" => TVal::Int(i64::from(x.to_str() != y.to_str())),
                    "in" | "ni" => {
                        let l = tcl::parse_list(&y.to_str())?;
                        let found = l.contains(&x.to_str());
                        TVal::Int(i64::from(found == (*op == "in")))
                    }
                    _ => arith(op, x, y)?,
                }
            }
        },
        Node::Call(f, args) => {
            let vals: Vec<TVal> = args.iter().map(|a| eval(a, r)).collect::<Result<_, _>>()?;
            let one = || -> Result<TVal, String> {
                match vals.as_slice() {
                    [v] => num(v),
                    _ => Err(format!("expr: {f}() arity")),
                }
            };
            match f.as_str() {
                "abs" => match one()? {
                    TVal::Int(i) => TVal::Int(i.checked_abs().ok_or("expr: overflow")?),
                    v => TVal::Dbl(as_f64(&v).abs()),
                },
                "int" | "wide" | "entier" => match one()? {
                    TVal::Int(i) => TVal::Int(i),
                    v => {
                        let d = as_f64(&v).trunc();
                        if !(-9.2e18..9.2e18).contains(&d) {
                            return Err("expr: int() overflow".into());
                        }
                        TVal::Int(d as i64)
                    }
                },
                "double" => TVal::Dbl(as_f64(&one()?)),
                "round" => match one()? {
                    TVal::Int(i) => TVal::Int(i),
                    v => {
                        let d = as_f64(&v).round();
                        if !(-9.2e18..9.2e18).contains(&d) {
                            return Err("expr: round() overflow".into());
                        }
                        TVal::Int(d as i64)
                    }
                },
                "floor" => TVal::Dbl(as_f64(&one()?).floor()),
                "ceil" => TVal::Dbl(as_f64(&one()?).ceil()),
                "sqrt" => TVal::Dbl(as_f64(&one()?).sqrt()),
                "exp" => TVal::Dbl(as_f64(&one()?).exp()),
                "log" => TVal::Dbl(as_f64(&one()?).ln()),
                "log10" => TVal::Dbl(as_f64(&one()?).log10()),
                "pow" | "fmod" | "hypot" | "atan2" if vals.len() == 2 => {
                    let (x, y) = (as_f64(&num(&vals[0])?), as_f64(&num(&vals[1])?));
                    TVal::Dbl(match f.as_str() {
                        "pow" => x.powf(y),
                        "fmod" => x % y,
                        "hypot" => x.hypot(y),
                        _ => x.atan2(y),
                    })
                }
                "min" | "max" if !vals.is_empty() => {
                    let mut best = num(&vals[0])?;
                    for v in &vals[1..] {
                        let v = num(v)?;
                        let o = compare(&v, &best);
                        if (f == "min" && o.is_lt()) || (f == "max" && o.is_gt()) {
                            best = v;
                        }
                    }
                    best
                }
                _ => return Err(format!("expr: function {f}")),
            }
        }
    })
}

/// Evaluate a Tcl expression.
pub fn expr(src: &str, r: &mut dyn Resolver) -> Result<TVal, String> {
    let mut p = Parser {
        s: src,
        b: src.as_bytes(),
        i: 0,
    };
    let n = p.ternary()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("expr: trailing {:?}", &src[p.i..]));
    }
    let v = eval(&n, r)?;
    // A bare string operand comes back as itself; anything numeric-looking
    // is canonicalized the way `expr` would.
    Ok(match v {
        TVal::Str(s) => match numeric(&TVal::Str(s.clone())) {
            Some(n) if matches!(n, TVal::Int(_)) && s.trim() == n.to_str() => n,
            _ => TVal::Str(s),
        },
        v => v,
    })
}

/// A string as `expr` reads a number, if it is one.
pub fn to_number(s: &str) -> Option<TVal> {
    numeric(&TVal::Str(s.to_string()))
}

/// Whether `v` is true as an `if`/`while` condition.
pub fn is_true(v: &TVal) -> Result<bool, String> {
    truth(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoVars;
    impl Resolver for NoVars {
        fn var(&mut self, name: &str) -> Result<TVal, String> {
            match name {
                "i" => Ok(TVal::Str("7".into())),
                _ => Err("no".into()),
            }
        }
        fn cmd(&mut self, _: &str) -> Result<TVal, String> {
            Err("no".into())
        }
    }

    #[test]
    fn arithmetic() {
        let e = |s: &str| expr(s, &mut NoVars).map(|v| v.to_str());
        assert_eq!(e("1+2*3").unwrap(), "7");
        assert_eq!(e("$i+1").unwrap(), "8");
        assert_eq!(e("-7/2").unwrap(), "-4");
        assert_eq!(e("-7%2").unwrap(), "1");
        assert_eq!(e("7/2.0").unwrap(), "3.5");
        assert_eq!(e("2**10").unwrap(), "1024");
        assert_eq!(e("$i<10 && $i>3").unwrap(), "1");
        assert_eq!(e("$i==7 ? \"a\" : \"b\"").unwrap(), "a");
        assert_eq!(e("int(3.7)+abs(-2)").unwrap(), "5");
        assert_eq!(e("1<<4").unwrap(), "16");
        assert!(e("rand()").is_err());
    }
}
