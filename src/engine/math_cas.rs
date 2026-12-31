//! Pure-Rust Extended Computer Algebra System (CAS) & 2D Mathematical Function Plot Sampler.
//!
//! Zero external crates, zero Python:
//! - Equation & Linear System Solver (exact linear/quadratic/rational roots, Brent+Newton
//!   transcendental root-finding, 2x2 & 3x3 exact rational Gaussian elimination)
//! - Algebraic `expand(...)`, `factor(...)`, `simplify(...)`, and like-term polynomial reduction
//! - Exact rational Matrix algebra (`\begin{pmatrix}`, `\begin{bmatrix}`, `\begin{vmatrix}`,
//!   `+`, `-`, `*`/`\cdot`, `^T`, `\det`, `^{-1}`, `tr`)
//! - Physical Units & Dimensional Analysis (SI + common STEM units, `\text{...}`/`\mathrm{...}`,
//!   derived SI auto-simplification, `in`/`\to` conversions, strict dimensional mismatch errors)
//! - 2D Function Plotting parser & discontinuity-aware adaptive curve sampler

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::f64::consts::PI;

use crate::engine::math_eval::{
    contains_var, eval_numeric, expr_to_latex, format_decimal, format_exact_number,
    parse_latex_expr, simplify, split_outer_math_delims, strip_outer_math_delims,
    trim_latex_trailing_space, Expr,
};

// ===========================================================================
// 1. Exact Rational Numbers (i128 / i128)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Rat {
    pub num: i128,
    pub den: i128,
}

impl Rat {
    pub const ZERO: Self = Self { num: 0, den: 1 };
    pub const ONE: Self = Self { num: 1, den: 1 };

    pub fn new(num: i128, den: i128) -> Option<Self> {
        if den == 0 {
            return None;
        }
        if num == 0 {
            return Some(Self::ZERO);
        }
        let (n, d) = if den < 0 {
            (num.checked_neg()?, den.checked_neg()?)
        } else {
            (num, den)
        };
        let g = gcd_u128(n.unsigned_abs(), d.unsigned_abs()) as i128;
        Some(Self {
            num: n / g,
            den: d / g,
        })
    }

    pub fn from_f64(v: f64) -> Option<Self> {
        if !v.is_finite() || v.abs() > 1e12 {
            return None;
        }
        if v.abs() < 1e-12 {
            return Some(Self::ZERO);
        }
        if (v - v.round()).abs() < 1e-10 {
            return Some(Self {
                num: v.round() as i128,
                den: 1,
            });
        }
        // Continued fraction approximation up to denominator 10_000
        let sign = if v < 0.0 { -1i128 } else { 1i128 };
        let ax = v.abs();
        let mut h0: i128 = 0;
        let mut h1: i128 = 1;
        let mut k0: i128 = 1;
        let mut k1: i128 = 0;
        let mut r = ax;
        for _ in 0..24 {
            let a = r.floor() as i128;
            let h2 = a.checked_mul(h1)?.checked_add(h0)?;
            let k2 = a.checked_mul(k1)?.checked_add(k0)?;
            if k2 > 10_000 {
                break;
            }
            h0 = h1;
            h1 = h2;
            k0 = k1;
            k1 = k2;
            let approx = h1 as f64 / k1 as f64;
            if (ax - approx).abs() <= 1e-9 * (1.0 + ax) {
                return Self::new(sign * h1, k1);
            }
            let rem = r - a as f64;
            if rem.abs() < 1e-12 {
                break;
            }
            r = 1.0 / rem;
        }
        None
    }

    pub fn is_zero(self) -> bool {
        self.num == 0
    }

    pub fn is_one(self) -> bool {
        self.num == 1 && self.den == 1
    }

    pub fn is_neg_one(self) -> bool {
        self.num == -1 && self.den == 1
    }

    pub fn is_neg(self) -> bool {
        self.num < 0
    }

    pub fn abs(self) -> Self {
        Self {
            num: self.num.abs(),
            den: self.den,
        }
    }

    pub fn neg(self) -> Option<Self> {
        Some(Self {
            num: self.num.checked_neg()?,
            den: self.den,
        })
    }

    pub fn add(self, rhs: Self) -> Option<Self> {
        let g = gcd_u128(self.den.unsigned_abs(), rhs.den.unsigned_abs()) as i128;
        let a = self.num.checked_mul(rhs.den / g)?;
        let b = rhs.num.checked_mul(self.den / g)?;
        let den = (self.den / g).checked_mul(rhs.den)?;
        Self::new(a.checked_add(b)?, den)
    }

    pub fn sub(self, rhs: Self) -> Option<Self> {
        self.add(rhs.neg()?)
    }

    pub fn mul(self, rhs: Self) -> Option<Self> {
        let g1 = gcd_u128(self.num.unsigned_abs(), rhs.den.unsigned_abs()) as i128;
        let g2 = gcd_u128(rhs.num.unsigned_abs(), self.den.unsigned_abs()) as i128;
        let n = (self.num / g1).checked_mul(rhs.num / g2)?;
        let d = (self.den / g2).checked_mul(rhs.den / g1)?;
        Self::new(n, d)
    }

    pub fn div(self, rhs: Self) -> Option<Self> {
        if rhs.num == 0 {
            return None;
        }
        self.mul(Self::new(rhs.den, rhs.num)?)
    }

    pub fn to_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    pub fn to_latex(self) -> String {
        if self.den == 1 {
            format!("{}", self.num)
        } else if self.num < 0 {
            format!("-\\frac{{{}}}{{{}}}", -self.num, self.den)
        } else {
            format!("\\frac{{{}}}{{{}}}", self.num, self.den)
        }
    }
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

fn lcm_i128(a: i128, b: i128) -> Option<i128> {
    let ua = a.unsigned_abs();
    let ub = b.unsigned_abs();
    if ua == 0 || ub == 0 {
        return Some(1);
    }
    let g = gcd_u128(ua, ub);
    ((ua / g).checked_mul(ub))?.try_into().ok()
}

fn isqrt_i128(n: i128) -> Option<i128> {
    if n < 0 {
        return None;
    }
    let r = (n as f64).sqrt().round() as i128;
    for cand in (r.saturating_sub(2))..=(r.saturating_add(2)) {
        if cand >= 0 && cand.checked_mul(cand) == Some(n) {
            return Some(cand);
        }
    }
    None
}

/// Factors a positive integer `n` into `(k, d)` such that `n = k^2 * d` with `d` square-free.
fn pull_square_factor(n: i128) -> (i128, i128) {
    if n <= 1 {
        return (1, n.max(0));
    }
    let mut k = 1i128;
    let mut rem = n;
    let mut f = 2i128;
    while f * f <= rem && f <= 10_000 {
        while rem % (f * f) == 0 {
            rem /= f * f;
            k *= f;
        }
        f += if f == 2 { 1 } else { 2 };
    }
    (k, rem)
}

// ===========================================================================
// 2. Multivariate & Univariate Exact Polynomials (Expand, Factor, Simplify)
// ===========================================================================

type Monomial = BTreeMap<String, u32>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Poly {
    terms: BTreeMap<Monomial, Rat>,
}

impl Poly {
    fn zero() -> Self {
        Self {
            terms: BTreeMap::new(),
        }
    }

    fn constant(c: Rat) -> Self {
        let mut p = Self::zero();
        if !c.is_zero() {
            p.terms.insert(BTreeMap::new(), c);
        }
        p
    }

    fn var(name: &str) -> Self {
        let mut m = BTreeMap::new();
        m.insert(name.to_string(), 1);
        let mut p = Self::zero();
        p.terms.insert(m, Rat::ONE);
        p
    }

    fn add(&self, other: &Self) -> Option<Self> {
        let mut out = self.clone();
        for (m, &c) in &other.terms {
            let cur = out.terms.get(m).copied().unwrap_or(Rat::ZERO);
            let sum = cur.add(c)?;
            if sum.is_zero() {
                out.terms.remove(m);
            } else {
                out.terms.insert(m.clone(), sum);
            }
        }
        Some(out)
    }

    fn neg(&self) -> Option<Self> {
        let mut out = Self::zero();
        for (m, &c) in &self.terms {
            out.terms.insert(m.clone(), c.neg()?);
        }
        Some(out)
    }

    fn sub(&self, other: &Self) -> Option<Self> {
        self.add(&other.neg()?)
    }

    fn mul(&self, other: &Self) -> Option<Self> {
        if self.terms.len() * other.terms.len() > 4096 {
            return None;
        }
        let mut out = Self::zero();
        for (m1, &c1) in &self.terms {
            for (m2, &c2) in &other.terms {
                let mut m = m1.clone();
                for (v, &e) in m2 {
                    *m.entry(v.clone()).or_insert(0) += e;
                }
                let prod = c1.mul(c2)?;
                let cur = out.terms.get(&m).copied().unwrap_or(Rat::ZERO);
                let sum = cur.add(prod)?;
                if sum.is_zero() {
                    out.terms.remove(&m);
                } else {
                    out.terms.insert(m, sum);
                }
            }
        }
        Some(out)
    }

    fn scale(&self, s: Rat) -> Option<Self> {
        if s.is_zero() {
            return Some(Self::zero());
        }
        let mut out = Self::zero();
        for (m, &c) in &self.terms {
            out.terms.insert(m.clone(), c.mul(s)?);
        }
        Some(out)
    }

    fn pow(&self, mut exp: u32) -> Option<Self> {
        if exp > 16 {
            return None;
        }
        let mut res = Self::constant(Rat::ONE);
        let mut base = self.clone();
        while exp > 0 {
            if exp & 1 == 1 {
                res = res.mul(&base)?;
            }
            exp >>= 1;
            if exp > 0 {
                base = base.mul(&base)?;
            }
        }
        Some(res)
    }

    fn vars(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for m in self.terms.keys() {
            for v in m.keys() {
                set.insert(v.clone());
            }
        }
        set.into_iter().collect()
    }

    fn to_unipoly(&self, var: &str) -> Option<UniPoly> {
        let mut max_deg = 0usize;
        for m in self.terms.keys() {
            if m.len() > 1 || (m.len() == 1 && !m.contains_key(var)) {
                return None;
            }
            if let Some(&e) = m.get(var) {
                max_deg = max_deg.max(e as usize);
            }
        }
        let mut coeffs = vec![Rat::ZERO; max_deg + 1];
        for (m, &c) in &self.terms {
            let deg = m.get(var).copied().unwrap_or(0) as usize;
            coeffs[deg] = coeffs[deg].add(c)?;
        }
        Some(UniPoly::from_coeffs(coeffs))
    }

    pub(crate) fn to_latex(&self) -> String {
        if self.terms.is_empty() {
            return "0".into();
        }
        let mut items: Vec<(&Monomial, Rat)> = self.terms.iter().map(|(m, &c)| (m, c)).collect();
        items.sort_by(|(m1, _), (m2, _)| {
            let d1: u32 = m1.values().sum();
            let d2: u32 = m2.values().sum();
            d2.cmp(&d1).then_with(|| {
                // Higher power of earlier variable first (e.g. x^2 before xy before y^2)
                let v1: Vec<(&String, u32)> = m1.iter().map(|(k, &v)| (k, v)).collect();
                let v2: Vec<(&String, u32)> = m2.iter().map(|(k, &v)| (k, v)).collect();
                for ((k1, e1), (k2, e2)) in v1.iter().zip(v2.iter()) {
                    match k1.cmp(k2) {
                        std::cmp::Ordering::Equal => match e2.cmp(e1) {
                            std::cmp::Ordering::Equal => continue,
                            other => return other,
                        },
                        other => return other,
                    }
                }
                v1.len().cmp(&v2.len())
            })
        });

        let mut out = String::new();
        for (idx, (mono, c)) in items.into_iter().enumerate() {
            let neg = c.is_neg();
            let abs_c = c.abs();
            if idx == 0 {
                if neg {
                    out.push('-');
                }
            } else if neg {
                out.push_str(" - ");
            } else {
                out.push_str(" + ");
            }

            if mono.is_empty() {
                out.push_str(&abs_c.to_latex());
            } else {
                if !abs_c.is_one() {
                    out.push_str(&abs_c.to_latex());
                }
                for (v, &e) in mono {
                    let v_tex = if v.len() > 1 {
                        format!("\\{v}")
                    } else {
                        v.clone()
                    };
                    if e == 1 {
                        out.push_str(&v_tex);
                    } else if e < 10 {
                        out.push_str(&format!("{v_tex}^{e}"));
                    } else {
                        out.push_str(&format!("{v_tex}^{{{e}}}"));
                    }
                }
            }
        }
        out
    }
}

pub(crate) fn expr_to_poly(expr: &Expr) -> Option<Poly> {
    match expr {
        Expr::Num(v) => Some(Poly::constant(Rat::from_f64(*v)?)),
        Expr::Var(v) => Some(Poly::var(v)),
        Expr::Neg(a) => expr_to_poly(a)?.neg(),
        Expr::Add(a, b) => expr_to_poly(a)?.add(&expr_to_poly(b)?),
        Expr::Sub(a, b) => expr_to_poly(a)?.sub(&expr_to_poly(b)?),
        Expr::Mul(a, b) => expr_to_poly(a)?.mul(&expr_to_poly(b)?),
        Expr::Div(a, b) => {
            let pb = expr_to_poly(b)?;
            if pb.terms.len() == 1 && pb.terms.contains_key(&BTreeMap::new()) {
                let c = pb.terms[&BTreeMap::new()];
                expr_to_poly(a)?.scale(Rat::ONE.div(c)?)
            } else {
                None
            }
        }
        Expr::Pow(a, b) => {
            let pb = expr_to_poly(b)?;
            if pb.terms.is_empty() {
                return Some(Poly::constant(Rat::ONE));
            }
            if pb.terms.len() == 1 && pb.terms.contains_key(&BTreeMap::new()) {
                let c = pb.terms[&BTreeMap::new()];
                if c.den == 1 && c.num >= 0 && c.num <= 16 {
                    return expr_to_poly(a)?.pow(c.num as u32);
                }
            }
            None
        }
        _ => None,
    }
}

/// Univariate polynomial `coeffs[0] + coeffs[1]*x + ... + coeffs[d]*x^d`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UniPoly {
    coeffs: Vec<Rat>,
}

impl UniPoly {
    fn from_coeffs(mut coeffs: Vec<Rat>) -> Self {
        while coeffs.last().is_some_and(|c| c.is_zero()) {
            coeffs.pop();
        }
        Self { coeffs }
    }

    fn degree(&self) -> usize {
        self.coeffs.len().saturating_sub(1)
    }

    fn is_zero(&self) -> bool {
        self.coeffs.is_empty()
    }

    fn leading(&self) -> Rat {
        self.coeffs.last().copied().unwrap_or(Rat::ZERO)
    }

    fn eval_rat(&self, x: Rat) -> Option<Rat> {
        let mut acc = Rat::ZERO;
        for &c in self.coeffs.iter().rev() {
            acc = acc.mul(x)?.add(c)?;
        }
        Some(acc)
    }

    fn eval_f64(&self, x: f64) -> f64 {
        let mut acc = 0.0;
        for &c in self.coeffs.iter().rev() {
            acc = acc * x + c.to_f64();
        }
        acc
    }

    fn scale(&self, s: Rat) -> Option<Self> {
        if s.is_zero() {
            return Some(Self { coeffs: Vec::new() });
        }
        let mut out = Vec::with_capacity(self.coeffs.len());
        for &c in &self.coeffs {
            out.push(c.mul(s)?);
        }
        Some(Self::from_coeffs(out))
    }

    fn monic(&self) -> Option<Self> {
        if self.is_zero() {
            return Some(self.clone());
        }
        self.scale(Rat::ONE.div(self.leading())?)
    }

    /// Returns `(quotient, remainder)` of polynomial long division over Q.
    fn div_rem(&self, divisor: &Self) -> Option<(Self, Self)> {
        if divisor.is_zero() {
            return None;
        }
        let mut rem = self.coeffs.clone();
        let d_deg = divisor.degree();
        let d_lead = divisor.leading();
        if rem.len() <= d_deg {
            return Some((Self { coeffs: Vec::new() }, Self::from_coeffs(rem)));
        }
        let mut q = vec![Rat::ZERO; rem.len() - d_deg];
        while rem.len() > d_deg {
            let r_deg = rem.len() - 1;
            let r_lead = rem[r_deg];
            if !r_lead.is_zero() {
                let factor = r_lead.div(d_lead)?;
                let shift = r_deg - d_deg;
                q[shift] = factor;
                for i in 0..=d_deg {
                    let sub = divisor.coeffs[i].mul(factor)?;
                    rem[shift + i] = rem[shift + i].sub(sub)?;
                }
            }
            rem.pop();
        }
        Some((Self::from_coeffs(q), Self::from_coeffs(rem)))
    }

    fn gcd(a: &Self, b: &Self) -> Option<Self> {
        let mut x = a.monic()?;
        let mut y = b.monic()?;
        let mut iters = 0;
        while !y.is_zero() && iters < 64 {
            let (_, r) = x.div_rem(&y)?;
            x = y;
            y = r.monic()?;
            iters += 1;
        }
        x.monic()
    }

    /// Clears denominators and divides out integer GCD, ensuring positive leading integer coeff.
    /// Returns `(content_rat, primitive_int_coeffs)`.
    fn to_primitive_int(&self) -> Option<(Rat, Vec<i128>)> {
        if self.is_zero() {
            return Some((Rat::ZERO, Vec::new()));
        }
        let mut den_lcm = 1i128;
        for &c in &self.coeffs {
            den_lcm = lcm_i128(den_lcm, c.den)?;
        }
        let mut ints: Vec<i128> = Vec::with_capacity(self.coeffs.len());
        for &c in &self.coeffs {
            let v = c.num.checked_mul(den_lcm / c.den)?;
            ints.push(v);
        }
        let mut g = 0u128;
        for &v in &ints {
            if v != 0 {
                g = if g == 0 {
                    v.unsigned_abs()
                } else {
                    gcd_u128(g, v.unsigned_abs())
                };
            }
        }
        let g = (g.max(1)) as i128;
        let sign = if *ints.last().unwrap_or(&1) < 0 { -1 } else { 1 };
        let div = g * sign;
        for v in &mut ints {
            *v /= div;
        }
        let content = Rat::new(sign * g, den_lcm)?;
        Some((content, ints))
    }

    fn to_latex(&self, var: &str) -> String {
        let mut p = Poly::zero();
        for (deg, &c) in self.coeffs.iter().enumerate() {
            if !c.is_zero() {
                let mut m = BTreeMap::new();
                if deg > 0 {
                    m.insert(var.to_string(), deg as u32);
                }
                p.terms.insert(m, c);
            }
        }
        p.to_latex()
    }
}

fn divisors_i128(n: i128) -> Vec<i128> {
    let a = n.unsigned_abs();
    if a == 0 {
        return vec![1];
    }
    let limit = (a as f64).sqrt() as u128;
    let mut small = Vec::new();
    let mut large = Vec::new();
    let mut d = 1u128;
    while d <= limit && small.len() < 128 {
        if a % d == 0 {
            small.push(d as i128);
            let q = a / d;
            if q != d {
                large.push(q as i128);
            }
        }
        d += 1;
    }
    large.reverse();
    small.extend(large);
    small
}

/// Finds a rational root `p/q` of a primitive integer polynomial `ints[0] + ... + ints[d] x^d`.
fn find_rational_root(ints: &[i128]) -> Option<Rat> {
    if ints.len() < 2 {
        return None;
    }
    let c0 = ints[0];
    let cn = *ints.last()?;
    if c0 == 0 {
        return Some(Rat::ZERO);
    }
    let ps = divisors_i128(c0);
    let qs = divisors_i128(cn);
    let up = UniPoly::from_coeffs(ints.iter().map(|&v| Rat { num: v, den: 1 }).collect());
    for &p in &ps {
        for &q in &qs {
            if gcd_u128(p.unsigned_abs(), q.unsigned_abs()) != 1 {
                continue;
            }
            for sign in [1i128, -1i128] {
                if let Some(cand) = Rat::new(sign * p, q) {
                    if up.eval_rat(cand).is_some_and(|v| v.is_zero()) {
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

fn format_int_poly_factor(ints: &[i128], var: &str) -> String {
    let up = UniPoly::from_coeffs(ints.iter().map(|&v| Rat { num: v, den: 1 }).collect());
    up.to_latex(var)
}

/// Factors a univariate polynomial over Q into clean LaTeX:
/// e.g. `x^2 - 5x + 6` -> `(x - 2)(x - 3)`, `2x^2 + 5x + 2` -> `(2x + 1)(x + 2)`.
fn factor_unipoly(up: &UniPoly, var: &str) -> String {
    if up.is_zero() {
        return "0".into();
    }
    if up.degree() == 0 {
        return up.coeffs[0].to_latex();
    }
    let Some((content, mut ints)) = up.to_primitive_int() else {
        return up.to_latex(var);
    };

    // Pull out x^k factor
    let mut x_pow = 0usize;
    while x_pow < ints.len() && ints[x_pow] == 0 {
        x_pow += 1;
    }
    if x_pow > 0 {
        ints.drain(0..x_pow);
    }

    let mut linear_roots: Vec<Rat> = Vec::new();
    while ints.len() > 2 {
        let Some(root) = find_rational_root(&ints) else {
            break;
        };
        // Divide by primitive linear factor (q*x - p)
        let q = root.den;
        let p = root.num;
        let lin = UniPoly::from_coeffs(vec![Rat { num: -p, den: 1 }, Rat { num: q, den: 1 }]);
        let cur = UniPoly::from_coeffs(ints.iter().map(|&v| Rat { num: v, den: 1 }).collect());
        if let Some((quot, rem)) = cur.div_rem(&lin) {
            if rem.is_zero() {
                if let Some((_, q_ints)) = quot.to_primitive_int() {
                    linear_roots.push(root);
                    ints = q_ints;
                    continue;
                }
            }
        }
        break;
    }

    // Build factor list (factor_ints, multiplicity)
    let mut factors: Vec<(Vec<i128>, u32)> = Vec::new();
    // Sort roots ascending for clean canonical output: `(x - 2)(x - 3)` or `(x - 3)(x + 3)`
    // Wait: for `(x - 3)(x + 3)`, roots are +3 and -3; sorting by (den, -num) puts (x - 3) before (x + 3)
    // and for (2, 3) putting smaller positive root first `(x - 2)(x - 3)`!
    linear_roots.sort_by(|a, b| {
        // Put roots with larger den (like 2x + 1 -> -1/2) first or sort nicely:
        // If both positive: ascending (2 then 3 -> (x-2)(x-3))
        // If opposite signs with equal abs (3 and -3): positive first -> (x-3)(x+3)
        // If both negative (-2 and -1/2): larger den first -> (2x+1)(x+2)
        if a.den != b.den {
            return b.den.cmp(&a.den);
        }
        if a.num > 0 && b.num > 0 {
            a.num.cmp(&b.num)
        } else if a.num < 0 && b.num < 0 {
            b.num.cmp(&a.num)
        } else {
            b.num.cmp(&a.num)
        }
    });

    for r in linear_roots {
        let f_ints = vec![-r.num, r.den];
        if let Some(slot) = factors.iter_mut().find(|(fi, _)| *fi == f_ints) {
            slot.1 += 1;
        } else {
            factors.push((f_ints, 1));
        }
    }

    if ints.len() >= 2 {
        // Ensure leading coefficient positive
        if *ints.last().unwrap_or(&1) < 0 {
            for v in &mut ints {
                *v = -*v;
            }
        }
        if let Some(slot) = factors.iter_mut().find(|(fi, _)| *fi == ints) {
            slot.1 += 1;
        } else {
            factors.push((ints, 1));
        }
    }

    // If nothing actually factored (single factor, no x^k, unit content), return standard form
    if x_pow == 0 && factors.len() == 1 && factors[0].1 == 1 && content.is_one() {
        return up.to_latex(var);
    }

    let mut out = String::new();
    let has_other = x_pow > 0 || !factors.is_empty();
    if content.is_neg_one() && has_other {
        out.push('-');
    } else if !content.is_one() || !has_other {
        out.push_str(&content.to_latex());
    }

    if x_pow == 1 {
        out.push_str(var);
    } else if x_pow > 1 {
        if x_pow < 10 {
            out.push_str(&format!("{var}^{x_pow}"));
        } else {
            out.push_str(&format!("{var}^{{{x_pow}}}"));
        }
    }

    let need_parens = x_pow > 0 || factors.len() > 1 || factors.iter().any(|(_, m)| *m > 1) || !content.is_one();
    for (fi, mult) in factors {
        let inner = format_int_poly_factor(&fi, var);
        if need_parens {
            out.push('(');
            out.push_str(&inner);
            out.push(')');
        } else {
            out.push_str(&inner);
        }
        if mult > 1 {
            if mult < 10 {
                out.push_str(&format!("^{mult}"));
            } else {
                out.push_str(&format!("^{{{mult}}}"));
            }
        }
    }
    out
}

/// Factors simple multivariate polynomials (common monomial factor or difference of squares `a^2 - b^2`).
fn factor_multipoly(p: &Poly) -> String {
    if p.terms.len() == 2 {
        let items: Vec<(&Monomial, Rat)> = p.terms.iter().map(|(m, &c)| (m, c)).collect();
        let (m0, c0) = items[0];
        let (m1, c1) = items[1];
        // Check difference of squares: c0 * M0 - c1 * M1
        if (c0.num > 0) != (c1.num > 0) {
            let (pos_m, pos_c, neg_m, neg_c) = if c0.num > 0 {
                (m0, c0, m1, c1.abs())
            } else {
                (m1, c1, m0, c0.abs())
            };
            let even_pos = pos_m.values().all(|&e| e % 2 == 0);
            let even_neg = neg_m.values().all(|&e| e % 2 == 0);
            if even_pos && even_neg {
                if let (Some(pn), Some(pd), Some(nn), Some(nd)) = (
                    isqrt_i128(pos_c.num),
                    isqrt_i128(pos_c.den),
                    isqrt_i128(neg_c.num),
                    isqrt_i128(neg_c.den),
                ) {
                    if let (Some(rc_pos), Some(rc_neg)) = (Rat::new(pn, pd), Rat::new(nn, nd)) {
                        let half_pos: Monomial =
                            pos_m.iter().map(|(k, &e)| (k.clone(), e / 2)).collect();
                        let half_neg: Monomial =
                            neg_m.iter().map(|(k, &e)| (k.clone(), e / 2)).collect();
                        let mut a_poly = Poly::zero();
                        a_poly.terms.insert(half_pos, rc_pos);
                        let mut b_poly = Poly::zero();
                        b_poly.terms.insert(half_neg, rc_neg);
                        if let (Some(diff), Some(sum)) = (a_poly.sub(&b_poly), a_poly.add(&b_poly)) {
                            return format!("({})({})", diff.to_latex(), sum.to_latex());
                        }
                    }
                }
            }
        }
    }
    p.to_latex()
}

pub(crate) fn try_combine_like_poly_terms(expr: &Expr) -> Option<String> {
    let p = expr_to_poly(expr)?;
    Some(p.to_latex())
}

fn cas_expand(arg_str: &str) -> Result<String, String> {
    let expr = parse_latex_expr(arg_str)?;
    if let Some(p) = expr_to_poly(&expr) {
        return Ok(p.to_latex());
    }
    let exp = expand_expr_general(&expr);
    let simp = simplify(&exp);
    Ok(expr_to_latex(&simp))
}

fn expand_expr_general(expr: &Expr) -> Expr {
    match expr {
        Expr::Neg(a) => Expr::Neg(Box::new(expand_expr_general(a))),
        Expr::Add(a, b) => Expr::Add(
            Box::new(expand_expr_general(a)),
            Box::new(expand_expr_general(b)),
        ),
        Expr::Sub(a, b) => Expr::Sub(
            Box::new(expand_expr_general(a)),
            Box::new(expand_expr_general(b)),
        ),
        Expr::Mul(a, b) => {
            let ea = expand_expr_general(a);
            let eb = expand_expr_general(b);
            match (ea, eb) {
                (Expr::Add(x, y), r) => Expr::Add(
                    Box::new(expand_expr_general(&Expr::Mul(x, Box::new(r.clone())))),
                    Box::new(expand_expr_general(&Expr::Mul(y, Box::new(r)))),
                ),
                (Expr::Sub(x, y), r) => Expr::Sub(
                    Box::new(expand_expr_general(&Expr::Mul(x, Box::new(r.clone())))),
                    Box::new(expand_expr_general(&Expr::Mul(y, Box::new(r)))),
                ),
                (l, Expr::Add(x, y)) => Expr::Add(
                    Box::new(expand_expr_general(&Expr::Mul(Box::new(l.clone()), x))),
                    Box::new(expand_expr_general(&Expr::Mul(Box::new(l), y))),
                ),
                (l, Expr::Sub(x, y)) => Expr::Sub(
                    Box::new(expand_expr_general(&Expr::Mul(Box::new(l.clone()), x))),
                    Box::new(expand_expr_general(&Expr::Mul(Box::new(l), y))),
                ),
                (l, r) => Expr::Mul(Box::new(l), Box::new(r)),
            }
        }
        Expr::Pow(a, b) => {
            let ea = expand_expr_general(a);
            if let Expr::Num(n) = b.as_ref() {
                if (*n - n.round()).abs() < 1e-10 && *n >= 2.0 && *n <= 8.0 {
                    let k = n.round() as u32;
                    let mut acc = ea.clone();
                    for _ in 1..k {
                        acc = expand_expr_general(&Expr::Mul(Box::new(acc), Box::new(ea.clone())));
                    }
                    return acc;
                }
            }
            Expr::Pow(Box::new(ea), b.clone())
        }
        other => other.clone(),
    }
}

fn cas_factor(arg_str: &str) -> Result<String, String> {
    let expr = parse_latex_expr(arg_str)?;
    let poly = expr_to_poly(&expr)
        .ok_or_else(|| "factor() requires a polynomial expression".to_string())?;
    let vars = poly.vars();
    if vars.is_empty() {
        return Ok(poly.to_latex());
    }
    if vars.len() == 1 {
        if let Some(up) = poly.to_unipoly(&vars[0]) {
            return Ok(factor_unipoly(&up, &vars[0]));
        }
    }
    Ok(factor_multipoly(&poly))
}

fn cas_simplify(arg_str: &str) -> Result<String, String> {
    let expr = parse_latex_expr(arg_str)?;
    // Rational function P(x)/Q(x) cancellation via exact Euclidean polynomial GCD!
    if let Expr::Div(num, den) = &expr {
        if let (Some(pn), Some(pd)) = (expr_to_poly(num), expr_to_poly(den)) {
            let mut vars = pn.vars();
            for v in pd.vars() {
                if !vars.contains(&v) {
                    vars.push(v);
                }
            }
            if vars.len() == 1 {
                let var = &vars[0];
                if let (Some(un), Some(ud)) = (pn.to_unipoly(var), pd.to_unipoly(var)) {
                    if !ud.is_zero() {
                        if let Some(g) = UniPoly::gcd(&un, &ud) {
                            if let (Some((rn, _)), Some((rd, _))) = (un.div_rem(&g), ud.div_rem(&g))
                            {
                                if rd.degree() == 0 && !rd.is_zero() {
                                    if let Some(inv) = Rat::ONE.div(rd.coeffs[0]) {
                                        if let Some(final_p) = rn.scale(inv) {
                                            return Ok(final_p.to_latex(var));
                                        }
                                    }
                                }
                                // Make denominator leading coeff positive integer
                                let scale = if rd.leading().is_neg() {
                                    Rat { num: -1, den: 1 }
                                } else {
                                    Rat::ONE
                                };
                                let rn2 = rn.scale(scale).unwrap_or(rn);
                                let rd2 = rd.scale(scale).unwrap_or(rd);
                                return Ok(format!(
                                    "\\frac{{{}}}{{{}}}",
                                    rn2.to_latex(var),
                                    rd2.to_latex(var)
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(p) = expr_to_poly(&expr) {
        return Ok(p.to_latex());
    }
    let simp = simplify(&expr);
    if !crate::engine::math_eval::has_any_free_var(&simp, &HashMap::new()) {
        if let Ok(v) = eval_numeric(&simp, &HashMap::new()) {
            return Ok(format_exact_number(v, true));
        }
    }
    Ok(expr_to_latex(&simp))
}

// ===========================================================================
// 3. Equation & Linear System Solver
// ===========================================================================

fn split_top_level(s: &str, seps: &[char]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut env_depth = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with("\\begin{") {
            env_depth += 1;
        } else if s[i..].starts_with("\\end{") && env_depth > 0 {
            env_depth -= 1;
        }
        let ch = s[i..].chars().next().unwrap();
        match ch {
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && env_depth == 0 && seps.contains(&ch) {
            let t = cur.trim().to_string();
            if !t.is_empty() {
                out.push(t);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
        i += ch.len_utf8();
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

/// Extracts equations from either `\begin{cases} eq1 \\ eq2 \end{cases}` or `;`/`\n`-separated lines.
fn extract_equations(input: &str) -> Vec<(String, String)> {
    let trimmed = strip_outer_math_delims(input).trim();
    let body = if let Some(rest) = trimmed.strip_prefix("\\begin{cases}") {
        rest.strip_suffix("\\end{cases}").unwrap_or(rest)
    } else {
        trimmed
    };

    // Split on `\\` if inside cases, or `;` / `\n` otherwise
    let parts: Vec<String> = if trimmed.contains("\\begin{cases}") {
        body.split("\\\\")
            .map(|s| s.replace('&', " ").trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        split_top_level(body, &[';', '\n'])
    };

    let mut eqs = Vec::new();
    for p in parts {
        // Must have exactly one top-level `=` (and not `==`, `<=`, `>=`, `!=`)
        let eq_positions: Vec<usize> = p
            .match_indices('=')
            .filter(|&(idx, _)| {
                let prev = idx.checked_sub(1).and_then(|k| p.as_bytes().get(k)).copied();
                let next = p.as_bytes().get(idx + 1).copied();
                !matches!(prev, Some(b'=' | b'!' | b'<' | b'>' | b':'))
                    && !matches!(next, Some(b'='))
            })
            .map(|(idx, _)| idx)
            .collect();
        if eq_positions.len() != 1 {
            return Vec::new();
        }
        let eq_idx = eq_positions[0];
        let lhs = p[..eq_idx].trim();
        let rhs = p[eq_idx + 1..].trim();
        if lhs.is_empty() || rhs.is_empty() {
            return Vec::new();
        }
        eqs.push((lhs.to_string(), rhs.to_string()));
    }
    eqs
}

fn collect_free_vars(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Var(v) => {
            out.insert(v.clone());
        }
        Expr::Num(_) | Expr::Const(_) => {}
        Expr::Neg(a) | Expr::Fact(a) => collect_free_vars(a, out),
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b)
        | Expr::Pow(a, b) => {
            collect_free_vars(a, out);
            collect_free_vars(b, out);
        }
        Expr::Call(_, args) => {
            for a in args {
                collect_free_vars(a, out);
            }
        }
        Expr::LogBase { base, arg } => {
            collect_free_vars(base, out);
            collect_free_vars(arg, out);
        }
        Expr::Deriv {
            var, body, eval_at, ..
        } => {
            let mut sub = BTreeSet::new();
            collect_free_vars(body, &mut sub);
            if let Some(ev) = eval_at {
                sub.remove(var);
                collect_free_vars(ev, &mut sub);
            }
            out.extend(sub);
        }
        Expr::Integral {
            var,
            lower,
            upper,
            body,
        } => {
            let mut sub = BTreeSet::new();
            collect_free_vars(body, &mut sub);
            if lower.is_some() && upper.is_some() {
                sub.remove(var);
            }
            if let Some(l) = lower {
                collect_free_vars(l, &mut sub);
            }
            if let Some(u) = upper {
                collect_free_vars(u, &mut sub);
            }
            out.extend(sub);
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
            let mut sub = BTreeSet::new();
            collect_free_vars(body, &mut sub);
            sub.remove(var);
            collect_free_vars(lower, &mut sub);
            collect_free_vars(upper, &mut sub);
            out.extend(sub);
        }
        Expr::Limit { var, target, body } => {
            let mut sub = BTreeSet::new();
            collect_free_vars(body, &mut sub);
            sub.remove(var);
            collect_free_vars(target, &mut sub);
            out.extend(sub);
        }
    }
}

fn looks_like_func_def_lhs(lhs: &str) -> bool {
    let t = lhs.trim();
    if t == "y" {
        return true;
    }
    // `f(x)`, `g(x)`, `h(t)`, `p(x)`, etc.
    if let Some(lp) = t.find('(') {
        if t.ends_with(')') && lp >= 1 && lp <= 2 {
            let fname = &t[..lp];
            let arg = t[lp + 1..t.len() - 1].trim();
            if fname.chars().all(|c| c.is_ascii_alphabetic())
                && arg.len() == 1
                && arg.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when `raw` is a solvable math equation (e.g. `2x + 5 = 11`, `x^2 - 5x + 6 = 0`,
/// `\sin(x) = 0.5`) or a 2x2 / 3x3 linear system (`x + y = 5; 2x - y = 1` or `\begin{cases}...\end{cases}`),
/// and has NOT already been solved (`\implies`) or ended with trailing `=`.
pub fn is_solvable_math_equation(raw: &str) -> bool {
    let inner = strip_outer_math_delims(raw).trim();
    if inner.is_empty()
        || inner.contains("\\implies")
        || inner.contains("\\Rightarrow")
        || inner.contains('⇒')
        || crate::engine::math_eval::expression_ends_with_equals(raw)
        || inner.contains("\\begin{pmatrix}")
        || inner.contains("\\begin{bmatrix}")
        || inner.contains("\\begin{vmatrix}")
    {
        return false;
    }
    let eqs = extract_equations(inner);
    if eqs.is_empty() || eqs.len() > 4 {
        return false;
    }
    if eqs.len() == 1 {
        let (lhs, rhs) = &eqs[0];
        if looks_like_func_def_lhs(lhs) {
            // `y = x^2` or `f(x) = x^2` is a function definition (plottable), not an equation to solve!
            return false;
        }
        let Ok(el) = parse_latex_expr(lhs) else {
            return false;
        };
        let Ok(er) = parse_latex_expr(rhs) else {
            return false;
        };
        let mut vars = BTreeSet::new();
        collect_free_vars(&el, &mut vars);
        collect_free_vars(&er, &mut vars);
        if vars.len() != 1 {
            return false;
        }
        // Reject already-solved `x = 3` or `3 = x`
        if matches!(&el, Expr::Var(_)) && !contains_var(&er, vars.iter().next().unwrap()) {
            return false;
        }
        if matches!(&er, Expr::Var(_)) && !contains_var(&el, vars.iter().next().unwrap()) {
            return false;
        }
        return true;
    }

    // Multi-equation system: check if linear with matching unknown count (2..=4)
    let mut vars = BTreeSet::new();
    for (lhs, rhs) in &eqs {
        let Ok(el) = parse_latex_expr(lhs) else {
            return false;
        };
        let Ok(er) = parse_latex_expr(rhs) else {
            return false;
        };
        collect_free_vars(&el, &mut vars);
        collect_free_vars(&er, &mut vars);
    }
    vars.len() == eqs.len() && vars.len() >= 2 && vars.len() <= 4
}

/// Solves a focused equation field and appends ` \implies <solution>` preserving outer `$` delimiters.
pub fn solve_field_equation(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let (prefix, inner, suffix) = split_outer_math_delims(trimmed);
    let cleaned = trim_latex_trailing_space(inner).trim();
    let sol = solve_math_equation(cleaned)?;
    Ok(format!("{prefix}{cleaned} \\implies {sol}{suffix}"))
}

/// Solves a single-variable equation (`LHS = RHS`) or 2x2 / 3x3 linear system (`;` / `\begin{cases}`).
pub fn solve_math_equation(input: &str) -> Result<String, String> {
    let trimmed = strip_outer_math_delims(input).trim();
    // Support optional explicit target variable `solve(eq, x)`
    let (eq_part, explicit_var) = split_solve_var_arg(trimmed);
    let eqs = extract_equations(eq_part);
    if eqs.is_empty() {
        return Err("Expected an equation of the form LHS = RHS".into());
    }
    if eqs.len() == 1 {
        let (lhs_s, rhs_s) = &eqs[0];
        let lhs = parse_latex_expr(lhs_s)?;
        let rhs = parse_latex_expr(rhs_s)?;
        let mut vars = BTreeSet::new();
        collect_free_vars(&lhs, &mut vars);
        collect_free_vars(&rhs, &mut vars);
        let var = if let Some(v) = explicit_var {
            v
        } else if vars.len() == 1 {
            vars.into_iter().next().unwrap()
        } else if vars.is_empty() {
            return Err("No unknown variable to solve for".into());
        } else {
            return Err(format!(
                "Multiple unknowns ({}) in a single equation",
                vars.into_iter().collect::<Vec<_>>().join(", ")
            ));
        };
        solve_single_variable(&lhs, &rhs, &var)
    } else {
        solve_linear_system(&eqs)
    }
}

fn split_solve_var_arg(s: &str) -> (&str, Option<String>) {
    let parts = split_top_level(s, &[',']);
    if parts.len() == 2 {
        let v = parts[1].trim();
        if v.len() == 1 && v.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
            if let Some(idx) = s.rfind(',') {
                return (s[..idx].trim(), Some(v.to_string()));
            }
        }
    }
    (s, None)
}

fn solve_single_variable(lhs: &Expr, rhs: &Expr, var: &str) -> Result<String, String> {
    let diff_expr = simplify(&Expr::Sub(Box::new(lhs.clone()), Box::new(rhs.clone())));

    // 1. Exact Polynomial Solver (Degree 1, 2, and 3+ via Rational Root Theorem + deflation)
    if let Some(poly) = expr_to_poly(&diff_expr) {
        if let Some(up) = poly.to_unipoly(var) {
            return solve_univariate_poly(&up, var);
        }
    }

    // 2. Transcendental / General Root-Finding (Brent + Newton polish)
    let roots = find_numerical_roots(&diff_expr, var)?;
    if roots.is_empty() {
        return Err("No real solution found".into());
    }
    let formatted: Vec<String> = roots
        .into_iter()
        .map(|r| format_exact_number(r, true))
        .collect();
    Ok(format!("{var} = {}", formatted.join(",\\; ")))
}

fn solve_univariate_poly(up: &UniPoly, var: &str) -> Result<String, String> {
    if up.is_zero() {
        return Ok(format!("{var} \\in \\mathbb{{R}}"));
    }
    match up.degree() {
        0 => Err("No solution (contradiction)".into()),
        1 => {
            // a*x + b = 0 -> x = -b/a
            let b = up.coeffs[0];
            let a = up.coeffs[1];
            let root = b.neg().and_then(|nb| nb.div(a)).ok_or("Arithmetic overflow")?;
            Ok(format!("{var} = {}", root.to_latex()))
        }
        2 => solve_quadratic(up.coeffs[2], up.coeffs[1], up.coeffs[0], var),
        _ => {
            let mut rem = up.clone();
            let mut exact_roots: Vec<Rat> = Vec::new();
            let mut extra_latex: Vec<String> = Vec::new();

            // Pull out x = 0 roots
            let mut zero_found = false;
            while rem.coeffs.first().is_some_and(|c| c.is_zero()) {
                rem.coeffs.remove(0);
                zero_found = true;
            }
            if zero_found {
                exact_roots.push(Rat::ZERO);
            }

            // Deflate all rational roots
            while rem.degree() >= 3 {
                let Some((_, ints)) = rem.to_primitive_int() else {
                    break;
                };
                let Some(root) = find_rational_root(&ints) else {
                    break;
                };
                let lin = UniPoly::from_coeffs(vec![
                    Rat {
                        num: -root.num,
                        den: 1,
                    },
                    Rat {
                        num: root.den,
                        den: 1,
                    },
                ]);
                if let Some((q, r)) = rem.div_rem(&lin) {
                    if r.is_zero() {
                        if !exact_roots.contains(&root) {
                            exact_roots.push(root);
                        }
                        rem = q;
                        continue;
                    }
                }
                break;
            }

            if rem.degree() == 1 {
                if let Some(r) = rem.coeffs[0].neg().and_then(|nb| nb.div(rem.coeffs[1])) {
                    if !exact_roots.contains(&r) {
                        exact_roots.push(r);
                    }
                }
            } else if rem.degree() == 2 {
                let q_roots = quadratic_root_strings(rem.coeffs[2], rem.coeffs[1], rem.coeffs[0]);
                for s in q_roots {
                    if !extra_latex.contains(&s) {
                        extra_latex.push(s);
                    }
                }
            } else if rem.degree() >= 3 {
                // Numerical Brent polish on deflated residual polynomial
                let num_roots = find_poly_numeric_roots(&rem);
                for nr in num_roots {
                    extra_latex.push(format_exact_number(nr, false));
                }
            }

            exact_roots.sort();
            let mut all: Vec<String> = exact_roots.into_iter().map(|r| r.to_latex()).collect();
            for s in extra_latex {
                if !all.contains(&s) {
                    all.push(s);
                }
            }
            if all.is_empty() {
                Err("No real solution found".into())
            } else {
                Ok(format!("{var} = {}", all.join(",\\; ")))
            }
        }
    }
}

fn solve_quadratic(a: Rat, b: Rat, c: Rat, var: &str) -> Result<String, String> {
    let parts = quadratic_root_strings(a, b, c);
    if parts.is_empty() {
        return Err("No solution".into());
    }
    Ok(format!("{var} = {}", parts.join(",\\; ")))
}

/// Returns exact simplified LaTeX root string(s) for `a x^2 + b x + c = 0`.
fn quadratic_root_strings(a: Rat, b: Rat, c: Rat) -> Vec<String> {
    // Clear denominators to primitive integers (A x^2 + B x + C = 0, A > 0)
    let up = UniPoly::from_coeffs(vec![c, b, a]);
    let Some((_, ints)) = up.to_primitive_int() else {
        return Vec::new();
    };
    if ints.len() < 3 {
        return Vec::new();
    }
    let ic = ints[0];
    let ib = ints[1];
    let ia = ints[2]; // guaranteed > 0

    let disc = ib * ib - 4 * ia * ic;
    let two_a = 2 * ia;

    if disc == 0 {
        if let Some(r) = Rat::new(-ib, two_a) {
            return vec![r.to_latex()];
        }
    }

    if disc > 0 {
        if let Some(sd) = isqrt_i128(disc) {
            // Exact rational roots sorted ascending
            if let (Some(r1), Some(r2)) = (Rat::new(-ib - sd, two_a), Rat::new(-ib + sd, two_a)) {
                return if r1 <= r2 {
                    vec![r1.to_latex(), r2.to_latex()]
                } else {
                    vec![r2.to_latex(), r1.to_latex()]
                };
            }
        }
        // Exact simplified radical form: (-ib ± k*sqrt(d)) / (2*ia)
        let (k, d) = pull_square_factor(disc);
        let g = gcd_u128(
            gcd_u128(ib.unsigned_abs(), k.unsigned_abs()),
            two_a.unsigned_abs(),
        ) as i128;
        let nb = -ib / g;
        let nk = k / g;
        let nden = two_a / g;
        let rad = if nk == 1 {
            format!("\\sqrt{{{d}}}")
        } else {
            format!("{nk}\\sqrt{{{d}}}")
        };
        let s = if nb == 0 {
            if nden == 1 {
                format!("\\pm {rad}")
            } else {
                format!("\\pm \\frac{{{rad}}}{{{nden}}}")
            }
        } else if nden == 1 {
            format!("{nb} \\pm {rad}")
        } else {
            format!("\\frac{{{nb} \\pm {rad}}}{{{nden}}}")
        };
        return vec![s];
    }

    // Complex conjugate roots (disc < 0): (-ib ± k*sqrt(d)*i) / (2*ia)
    let (k, d) = pull_square_factor(-disc);
    let g = gcd_u128(
        gcd_u128(ib.unsigned_abs(), k.unsigned_abs()),
        two_a.unsigned_abs(),
    ) as i128;
    let nb = -ib / g;
    let nk = k / g;
    let nden = two_a / g;
    let imag = match (nk, d) {
        (1, 1) => "i".to_string(),
        (k, 1) => format!("{k}i"),
        (1, d) => format!("\\sqrt{{{d}}}i"),
        (k, d) => format!("{k}\\sqrt{{{d}}}i"),
    };
    let s = if nb == 0 {
        if nden == 1 {
            format!("\\pm {imag}")
        } else {
            format!("\\pm \\frac{{{imag}}}{{{nden}}}")
        }
    } else if nden == 1 {
        format!("{nb} \\pm {imag}")
    } else {
        format!("\\frac{{{nb} \\pm {imag}}}{{{nden}}}")
    };
    vec![s]
}

fn find_poly_numeric_roots(up: &UniPoly) -> Vec<f64> {
    let f = |x: f64| up.eval_f64(x);
    scan_and_refine_roots(&f, &[(-50.0, 50.0, 800)], 6)
}

fn find_numerical_roots(expr: &Expr, var: &str) -> Result<Vec<f64>, String> {
    let f = |x: f64| -> f64 {
        let mut local = HashMap::with_capacity(1);
        local.insert(var.to_string(), x);
        match eval_numeric(expr, &local) {
            Ok(v) if v.is_finite() => v,
            _ => f64::NAN,
        }
    };

    // 1. Try principal domain `[-pi, pi]` first (keeps periodic trig equations like `sin(x) = 0.5`
    //    crisp & focused instead of returning 20 redundant periods!)
    let mut roots = scan_and_refine_roots(&f, &[(-PI, PI, 320)], 6);
    if !roots.is_empty() {
        return Ok(roots);
    }
    // 2. Widen to `[-20, 20]` plus dense positive near-zero `(1e-6, 20]` for `\ln(x)` / `\sqrt{x}`
    roots = scan_and_refine_roots(
        &f,
        &[(1e-6, 20.0, 400), (-20.0, 20.0, 400)],
        6,
    );
    if !roots.is_empty() {
        return Ok(roots);
    }
    // 3. Final wide scan `[-200, 200]`
    roots = scan_and_refine_roots(
        &f,
        &[(1e-6, 200.0, 500), (-200.0, 200.0, 500)],
        4,
    );
    Ok(roots)
}

fn scan_and_refine_roots<F: Fn(f64) -> f64>(
    f: &F,
    ranges: &[(f64, f64, usize)],
    max_roots: usize,
) -> Vec<f64> {
    let mut roots: Vec<f64> = Vec::new();
    for &(lo, hi, steps) in ranges {
        let dx = (hi - lo) / steps as f64;
        let mut prev_x = lo;
        let mut prev_y = f(lo);
        for i in 1..=steps {
            let x = lo + dx * i as f64;
            let y = f(x);
            if prev_y.is_finite() && prev_y.abs() < 1e-10 {
                push_unique_root(&mut roots, prev_x, f);
            } else if prev_y.is_finite() && y.is_finite() && prev_y * y < 0.0 {
                if let Some(r) = brent_root(f, prev_x, x, 1e-12) {
                    push_unique_root(&mut roots, r, f);
                }
            }
            if roots.len() >= max_roots {
                break;
            }
            prev_x = x;
            prev_y = y;
        }
        if !roots.is_empty() {
            break;
        }
    }
    roots.sort_by(|a, b| a.total_cmp(b));
    roots
}

fn push_unique_root<F: Fn(f64) -> f64>(roots: &mut Vec<f64>, cand: f64, f: &F) {
    if !cand.is_finite() {
        return;
    }
    // Polish with 3 secant/Newton steps
    let mut x = cand;
    for _ in 0..4 {
        let fx = f(x);
        if !fx.is_finite() || fx.abs() < 1e-14 {
            break;
        }
        let h = (x.abs() * 1e-6).max(1e-7);
        let df = (f(x + h) - f(x - h)) / (2.0 * h);
        if df.is_finite() && df.abs() > 1e-12 {
            let nx = x - fx / df;
            if (nx - x).abs() < 0.5 && f(nx).abs() < fx.abs() {
                x = nx;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    let val = f(x);
    if !val.is_finite() || val.abs() > 1e-6 {
        return;
    }
    let x = if x.abs() < 1e-11 { 0.0 } else { x };
    if roots.iter().all(|&r| (r - x).abs() > 1e-5) {
        roots.push(x);
    }
}

/// Brent's bracketed root-finding algorithm (guaranteed superlinear convergence, zero external crates).
fn brent_root<F: Fn(f64) -> f64>(f: &F, mut a: f64, mut b: f64, tol: f64) -> Option<f64> {
    let mut fa = f(a);
    let mut fb = f(b);
    if !fa.is_finite() || !fb.is_finite() || fa * fb > 0.0 {
        return None;
    }
    if fa.abs() < fb.abs() {
        std::mem::swap(&mut a, &mut b);
        std::mem::swap(&mut fa, &mut fb);
    }
    let mut c = a;
    let mut fc = fa;
    let mut d = b - a;
    let mut mflag = true;

    for _ in 0..80 {
        if fb.abs() < 1e-13 || (b - a).abs() < tol {
            return Some(b);
        }
        let mut s = if (fa - fc).abs() > 1e-15 && (fb - fc).abs() > 1e-15 {
            a * fb * fc / ((fa - fb) * (fa - fc))
                + b * fa * fc / ((fb - fa) * (fb - fc))
                + c * fa * fb / ((fc - fa) * (fc - fb))
        } else {
            b - fb * (b - a) / (fb - fa)
        };
        let lo = (3.0 * a + b) * 0.25;
        let (b1, b2) = if lo < b { (lo, b) } else { (b, lo) };
        let cond1 = !(s > b1 && s < b2);
        let cond2 = mflag && (s - b).abs() >= (b - c).abs() * 0.5;
        let cond3 = !mflag && (s - b).abs() >= (c - d).abs() * 0.5;
        let cond4 = mflag && (b - c).abs() < tol;
        let cond5 = !mflag && (c - d).abs() < tol;
        if cond1 || cond2 || cond3 || cond4 || cond5 || !s.is_finite() {
            s = 0.5 * (a + b);
            mflag = true;
        } else {
            mflag = false;
        }
        let fs = f(s);
        if !fs.is_finite() {
            return None;
        }
        d = c;
        c = b;
        fc = fb;
        if fa * fs < 0.0 {
            b = s;
            fb = fs;
        } else {
            a = s;
            fa = fs;
        }
        if fa.abs() < fb.abs() {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut fa, &mut fb);
        }
    }
    Some(b)
}

/// Solves a 2x2, 3x3, or 4x4 linear system via exact rational Gaussian elimination.
fn solve_linear_system(eqs: &[(String, String)]) -> Result<String, String> {
    let mut polys: Vec<Poly> = Vec::with_capacity(eqs.len());
    let mut var_set: BTreeSet<String> = BTreeSet::new();

    for (lhs_s, rhs_s) in eqs {
        let lhs = parse_latex_expr(lhs_s)?;
        let rhs = parse_latex_expr(rhs_s)?;
        let diff = Expr::Sub(Box::new(lhs), Box::new(rhs));
        let poly = expr_to_poly(&diff)
            .ok_or_else(|| "System equations must be linear polynomials".to_string())?;
        for m in poly.terms.keys() {
            let deg: u32 = m.values().sum();
            if deg > 1 {
                return Err("Nonlinear systems are not supported".into());
            }
            for v in m.keys() {
                var_set.insert(v.clone());
            }
        }
        polys.push(poly);
    }

    let vars: Vec<String> = var_set.into_iter().collect();
    let n = vars.len();
    if n == 0 || n != polys.len() {
        return Err(format!(
            "Expected {n} equations for {n} unknowns (got {})",
            polys.len()
        ));
    }

    // Build augmented matrix [A | b] where A * x = b (so b = -const_term)
    let mut aug: Vec<Vec<Rat>> = vec![vec![Rat::ZERO; n + 1]; n];
    for (r, p) in polys.iter().enumerate() {
        for (m, &c) in &p.terms {
            if m.is_empty() {
                aug[r][n] = c.neg().ok_or("Arithmetic overflow")?;
            } else if let Some((v, _)) = m.iter().next() {
                if let Some(col) = vars.iter().position(|x| x == v) {
                    aug[r][col] = c;
                }
            }
        }
    }

    // Exact rational Gauss-Jordan elimination
    for col in 0..n {
        let Some(pivot_row) = (col..n).find(|&r| !aug[r][col].is_zero()) else {
            // Check inconsistent vs underdetermined
            let inconsistent = (col..n).any(|r| !aug[r][n].is_zero());
            return Err(if inconsistent {
                "No solution (inconsistent system)".into()
            } else {
                "Infinitely many solutions (dependent system)".into()
            });
        };
        aug.swap(col, pivot_row);
        let piv = aug[col][col];
        for j in col..=n {
            aug[col][j] = aug[col][j].div(piv).ok_or("Division overflow")?;
        }
        for r in 0..n {
            if r != col && !aug[r][col].is_zero() {
                let factor = aug[r][col];
                for j in col..=n {
                    let prod = factor.mul(aug[col][j]).ok_or("Overflow")?;
                    aug[r][j] = aug[r][j].sub(prod).ok_or("Overflow")?;
                }
            }
        }
    }

    let parts: Vec<String> = vars
        .iter()
        .enumerate()
        .map(|(i, v)| format!("{v} = {}", aug[i][n].to_latex()))
        .collect();
    Ok(parts.join(",\\; "))
}

// ===========================================================================
// 4. Matrix Operations (`pmatrix`, `bmatrix`, `vmatrix`, `+`, `-`, `*`, `^T`, `\det`, `^{-1}`, `tr`)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct RatMatrix {
    rows: usize,
    cols: usize,
    data: Vec<Rat>,
    delim: &'static str, // "pmatrix" or "bmatrix"
}

#[derive(Debug, Clone)]
enum MatVal {
    Scalar(Rat),
    Matrix(RatMatrix),
}

impl RatMatrix {
    fn get(&self, r: usize, c: usize) -> Rat {
        self.data[r * self.cols + c]
    }

    fn set(&mut self, r: usize, c: usize, v: Rat) {
        self.data[r * self.cols + c] = v;
    }

    fn identity(n: usize, delim: &'static str) -> Self {
        let mut data = vec![Rat::ZERO; n * n];
        for i in 0..n {
            data[i * n + i] = Rat::ONE;
        }
        Self {
            rows: n,
            cols: n,
            data,
            delim,
        }
    }

    fn add(&self, other: &Self, sign: i128) -> Result<Self, String> {
        if self.rows != other.rows || self.cols != other.cols {
            return Err(format!(
                "Matrix dimension mismatch: {}x{} vs {}x{}",
                self.rows, self.cols, other.rows, other.cols
            ));
        }
        let s = Rat { num: sign, den: 1 };
        let mut data = Vec::with_capacity(self.data.len());
        for (&a, &b) in self.data.iter().zip(&other.data) {
            let term = b.mul(s).ok_or("Overflow")?;
            data.push(a.add(term).ok_or("Overflow")?);
        }
        Ok(Self {
            rows: self.rows,
            cols: self.cols,
            data,
            delim: self.delim,
        })
    }

    fn scale(&self, k: Rat) -> Result<Self, String> {
        let mut data = Vec::with_capacity(self.data.len());
        for &a in &self.data {
            data.push(a.mul(k).ok_or("Overflow")?);
        }
        Ok(Self {
            rows: self.rows,
            cols: self.cols,
            data,
            delim: self.delim,
        })
    }

    fn mul(&self, other: &Self) -> Result<Self, String> {
        if self.cols != other.rows {
            return Err(format!(
                "Cannot multiply {}x{} by {}x{} matrix",
                self.rows, self.cols, other.rows, other.cols
            ));
        }
        let mut data = vec![Rat::ZERO; self.rows * other.cols];
        for r in 0..self.rows {
            for c in 0..other.cols {
                let mut acc = Rat::ZERO;
                for k in 0..self.cols {
                    let prod = self.get(r, k).mul(other.get(k, c)).ok_or("Overflow")?;
                    acc = acc.add(prod).ok_or("Overflow")?;
                }
                data[r * other.cols + c] = acc;
            }
        }
        Ok(Self {
            rows: self.rows,
            cols: other.cols,
            data,
            delim: self.delim,
        })
    }

    fn transpose(&self) -> Self {
        let mut data = vec![Rat::ZERO; self.rows * self.cols];
        for r in 0..self.rows {
            for c in 0..self.cols {
                data[c * self.rows + r] = self.get(r, c);
            }
        }
        Self {
            rows: self.cols,
            cols: self.rows,
            data,
            delim: self.delim,
        }
    }

    fn trace(&self) -> Result<Rat, String> {
        if self.rows != self.cols {
            return Err("Trace requires a square matrix".into());
        }
        let mut acc = Rat::ZERO;
        for i in 0..self.rows {
            acc = acc.add(self.get(i, i)).ok_or("Overflow")?;
        }
        Ok(acc)
    }

    fn determinant(&self) -> Result<Rat, String> {
        if self.rows != self.cols {
            return Err("Determinant requires a square matrix".into());
        }
        let n = self.rows;
        let mut m = self.clone();
        let mut det = Rat::ONE;
        for col in 0..n {
            let Some(piv_row) = (col..n).find(|&r| !m.get(r, col).is_zero()) else {
                return Ok(Rat::ZERO);
            };
            if piv_row != col {
                for j in col..n {
                    let tmp = m.get(col, j);
                    m.set(col, j, m.get(piv_row, j));
                    m.set(piv_row, j, tmp);
                }
                det = det.neg().ok_or("Overflow")?;
            }
            let piv = m.get(col, col);
            det = det.mul(piv).ok_or("Overflow")?;
            for r in (col + 1)..n {
                let factor = m.get(r, col).div(piv).ok_or("Overflow")?;
                if !factor.is_zero() {
                    for j in col..n {
                        let sub = factor.mul(m.get(col, j)).ok_or("Overflow")?;
                        let nv = m.get(r, j).sub(sub).ok_or("Overflow")?;
                        m.set(r, j, nv);
                    }
                }
            }
        }
        Ok(det)
    }

    fn inverse(&self) -> Result<Self, String> {
        if self.rows != self.cols {
            return Err("Inverse requires a square matrix".into());
        }
        let n = self.rows;
        let mut aug: Vec<Vec<Rat>> = vec![vec![Rat::ZERO; 2 * n]; n];
        for r in 0..n {
            for c in 0..n {
                aug[r][c] = self.get(r, c);
            }
            aug[r][n + r] = Rat::ONE;
        }
        for col in 0..n {
            let Some(piv_row) = (col..n).find(|&r| !aug[r][col].is_zero()) else {
                return Err("Matrix is singular (det = 0)".into());
            };
            aug.swap(col, piv_row);
            let piv = aug[col][col];
            for j in col..(2 * n) {
                aug[col][j] = aug[col][j].div(piv).ok_or("Overflow")?;
            }
            for r in 0..n {
                if r != col && !aug[r][col].is_zero() {
                    let factor = aug[r][col];
                    for j in col..(2 * n) {
                        let sub = factor.mul(aug[col][j]).ok_or("Overflow")?;
                        aug[r][j] = aug[r][j].sub(sub).ok_or("Overflow")?;
                    }
                }
            }
        }
        let mut data = Vec::with_capacity(n * n);
        for row in &aug {
            data.extend_from_slice(&row[n..(2 * n)]);
        }
        Ok(Self {
            rows: n,
            cols: n,
            data,
            delim: self.delim,
        })
    }

    fn pow_i32(&self, exp: i32) -> Result<Self, String> {
        if self.rows != self.cols {
            return Err("Matrix exponentiation requires a square matrix".into());
        }
        if exp == 0 {
            return Ok(Self::identity(self.rows, self.delim));
        }
        let mut base = if exp < 0 {
            self.inverse()?
        } else {
            self.clone()
        };
        let mut e = exp.unsigned_abs();
        if e > 16 {
            return Err("Matrix exponent too large".into());
        }
        let mut res = Self::identity(self.rows, self.delim);
        while e > 0 {
            if e & 1 == 1 {
                res = res.mul(&base)?;
            }
            e >>= 1;
            if e > 0 {
                base = base.mul(&base)?;
            }
        }
        Ok(res)
    }

    fn to_latex(&self) -> String {
        let mut rows_str = Vec::with_capacity(self.rows);
        for r in 0..self.rows {
            let cells: Vec<String> = (0..self.cols)
                .map(|c| self.get(r, c).to_latex())
                .collect();
            rows_str.push(cells.join(" & "));
        }
        format!(
            "\\begin{{{}}} {} \\end{{{}}}",
            self.delim,
            rows_str.join(" \\\\ "),
            self.delim
        )
    }
}

fn contains_matrix_syntax(s: &str) -> bool {
    s.contains("\\begin{pmatrix}")
        || s.contains("\\begin{bmatrix}")
        || s.contains("\\begin{vmatrix}")
        || s.contains("\\det")
        || s.contains("\\operatorname{tr}")
        || s.contains("\\text{tr}")
        || s.contains("\\mathrm{tr}")
}

#[derive(Debug, Clone)]
enum MatTok {
    Matrix(RatMatrix, bool), // bool = is_vmatrix (take det immediately)
    Num(Rat),
    Ident(String),
    Det,
    Tr,
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Transpose,
    Frac,
}

fn parse_matrix_literal(body: &str, env_name: &str) -> Result<RatMatrix, String> {
    let delim = if env_name == "bmatrix" {
        "bmatrix"
    } else {
        "pmatrix"
    };
    let row_strs: Vec<&str> = body
        .split("\\\\")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if row_strs.is_empty() {
        return Err("Empty matrix".into());
    }
    let mut rows_data: Vec<Vec<Rat>> = Vec::with_capacity(row_strs.len());
    let mut expected_cols: Option<usize> = None;
    for r_str in row_strs {
        let cells: Vec<&str> = r_str.split('&').map(str::trim).collect();
        if let Some(ec) = expected_cols {
            if cells.len() != ec {
                return Err("Inconsistent matrix column count".into());
            }
        } else {
            expected_cols = Some(cells.len());
        }
        let mut row_vals = Vec::with_capacity(cells.len());
        for cell in cells {
            let expr = parse_latex_expr(cell)?;
            let v = eval_numeric(&expr, &HashMap::new())?;
            let r = Rat::from_f64(v)
                .ok_or_else(|| format!("Non-rational matrix entry: {cell}"))?;
            row_vals.push(r);
        }
        rows_data.push(row_vals);
    }
    let cols = expected_cols.unwrap_or(0);
    let rows = rows_data.len();
    let data = rows_data.into_iter().flatten().collect();
    Ok(RatMatrix {
        rows,
        cols,
        data,
        delim,
    })
}

fn tokenize_matrix_expr(input: &str) -> Result<Vec<MatTok>, String> {
    let mut toks = Vec::new();
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        let ch = input[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if input[i..].starts_with("\\begin{") {
            let name_start = i + 7;
            let Some(name_end_rel) = input[name_start..].find('}') else {
                return Err("Unclosed \\begin{".into());
            };
            let env_name = input[name_start..name_start + name_end_rel].trim();
            let body_start = name_start + name_end_rel + 1;
            let end_tag = format!("\\end{{{env_name}}}");
            let Some(body_end_rel) = input[body_start..].find(&end_tag) else {
                return Err(format!("Missing {end_tag}"));
            };
            let body = &input[body_start..body_start + body_end_rel];
            let mat = parse_matrix_literal(body, env_name)?;
            let is_vmat = env_name == "vmatrix";
            toks.push(MatTok::Matrix(mat, is_vmat));
            i = body_start + body_end_rel + end_tag.len();
            continue;
        }
        if ch == '\\' {
            i += 1;
            let start = i;
            while i < n && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let cmd = &input[start..i];
            match cmd {
                "det" => toks.push(MatTok::Det),
                "top" => toks.push(MatTok::Transpose),
                "cdot" | "times" | "ast" => toks.push(MatTok::Star),
                "div" => toks.push(MatTok::Slash),
                "frac" | "dfrac" | "tfrac" => toks.push(MatTok::Frac),
                "operatorname" | "text" | "mathrm" => {
                    // Check for `{tr}` or `{T}`
                    while i < n && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < n && bytes[i] == b'{' {
                        let s0 = i + 1;
                        if let Some(rel) = input[s0..].find('}') {
                            let inner = input[s0..s0 + rel].trim();
                            i = s0 + rel + 1;
                            if inner == "tr" {
                                toks.push(MatTok::Tr);
                            } else if inner == "T" {
                                toks.push(MatTok::Transpose);
                            }
                            continue;
                        }
                    }
                }
                "left" | "right" | "big" | "Big" | "quad" | "qquad" => {}
                "" => {
                    if i < n {
                        i += 1; // skip `\,`, `\;`, etc.
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let v: f64 = input[start..i].parse().map_err(|_| "Bad number")?;
            toks.push(MatTok::Num(Rat::from_f64(v).ok_or("Bad rational")?));
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = i;
            while i < n && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &input[start..i];
            match word {
                "det" => toks.push(MatTok::Det),
                "tr" => toks.push(MatTok::Tr),
                "T" => toks.push(MatTok::Transpose),
                _ => toks.push(MatTok::Ident(word.to_string())),
            }
            continue;
        }
        match ch {
            '+' => toks.push(MatTok::Plus),
            '-' | '−' => toks.push(MatTok::Minus),
            '*' | '·' | '×' => toks.push(MatTok::Star),
            '/' => toks.push(MatTok::Slash),
            '^' => toks.push(MatTok::Caret),
            '(' => toks.push(MatTok::LParen),
            ')' => toks.push(MatTok::RParen),
            '{' => toks.push(MatTok::LBrace),
            '}' => toks.push(MatTok::RBrace),
            _ => {}
        }
        i += ch.len_utf8();
    }
    Ok(toks)
}

struct MatParser<'a> {
    toks: Vec<MatTok>,
    pos: usize,
    env: &'a HashMap<String, MatVal>,
}

impl<'a> MatParser<'a> {
    fn peek(&self) -> Option<&MatTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<MatTok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_add_sub(&mut self) -> Result<MatVal, String> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            match self.peek() {
                Some(MatTok::Plus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    lhs = mat_add(lhs, rhs, 1)?;
                }
                Some(MatTok::Minus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    lhs = mat_add(lhs, rhs, -1)?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<MatVal, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(MatTok::Star) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = mat_mul(lhs, rhs)?;
                }
                Some(MatTok::Slash) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = mat_div(lhs, rhs)?;
                }
                Some(
                    MatTok::Matrix(_, _)
                    | MatTok::LParen
                    | MatTok::Det
                    | MatTok::Tr
                    | MatTok::Ident(_)
                    | MatTok::Frac,
                ) => {
                    let rhs = self.parse_power()?;
                    lhs = mat_mul(lhs, rhs)?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<MatVal, String> {
        match self.peek() {
            Some(MatTok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(MatTok::Minus) => {
                self.pos += 1;
                let v = self.parse_unary()?;
                match v {
                    MatVal::Scalar(r) => Ok(MatVal::Scalar(r.neg().ok_or("Overflow")?)),
                    MatVal::Matrix(m) => Ok(MatVal::Matrix(m.scale(Rat { num: -1, den: 1 })?)),
                }
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<MatVal, String> {
        let mut base = self.parse_primary()?;
        while matches!(self.peek(), Some(MatTok::Caret)) {
            self.pos += 1;
            let braced = matches!(self.peek(), Some(MatTok::LBrace));
            if braced {
                self.pos += 1;
            }
            if matches!(self.peek(), Some(MatTok::Transpose)) {
                self.pos += 1;
                if braced && matches!(self.peek(), Some(MatTok::RBrace)) {
                    self.pos += 1;
                }
                base = match base {
                    MatVal::Matrix(m) => MatVal::Matrix(m.transpose()),
                    MatVal::Scalar(r) => MatVal::Scalar(r),
                };
                continue;
            }
            let exp_val = self.parse_unary()?;
            if braced && matches!(self.peek(), Some(MatTok::RBrace)) {
                self.pos += 1;
            }
            let MatVal::Scalar(er) = exp_val else {
                return Err("Matrix exponent must be an integer".into());
            };
            if er.den != 1 {
                return Err("Matrix exponent must be an integer".into());
            }
            let exp_i = er.num as i32;
            base = match base {
                MatVal::Matrix(m) => MatVal::Matrix(m.pow_i32(exp_i)?),
                MatVal::Scalar(r) => {
                    let v = r.to_f64().powi(exp_i);
                    MatVal::Scalar(Rat::from_f64(v).ok_or("Scalar power overflow")?)
                }
            };
        }
        Ok(base)
    }

    fn parse_primary(&mut self) -> Result<MatVal, String> {
        let tok = self.next().ok_or("Unexpected end of matrix expression")?;
        match tok {
            MatTok::Matrix(m, is_vmat) => {
                if is_vmat {
                    Ok(MatVal::Scalar(m.determinant()?))
                } else {
                    Ok(MatVal::Matrix(m))
                }
            }
            MatTok::Num(r) => Ok(MatVal::Scalar(r)),
            MatTok::Ident(name) => self
                .env
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("Unknown matrix/variable: {name}")),
            MatTok::LParen => {
                let inner = self.parse_add_sub()?;
                if matches!(self.peek(), Some(MatTok::RParen)) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            MatTok::LBrace => {
                let inner = self.parse_add_sub()?;
                if matches!(self.peek(), Some(MatTok::RBrace)) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            MatTok::Frac => {
                let num = self.parse_primary()?;
                let den = self.parse_primary()?;
                mat_div(num, den)
            }
            MatTok::Det => {
                let arg = self.parse_power()?;
                match arg {
                    MatVal::Matrix(m) => Ok(MatVal::Scalar(m.determinant()?)),
                    MatVal::Scalar(r) => Ok(MatVal::Scalar(r)),
                }
            }
            MatTok::Tr => {
                let arg = self.parse_power()?;
                match arg {
                    MatVal::Matrix(m) => Ok(MatVal::Scalar(m.trace()?)),
                    MatVal::Scalar(r) => Ok(MatVal::Scalar(r)),
                }
            }
            other => Err(format!("Unexpected matrix token: {other:?}")),
        }
    }
}

fn mat_add(a: MatVal, b: MatVal, sign: i128) -> Result<MatVal, String> {
    match (a, b) {
        (MatVal::Matrix(ma), MatVal::Matrix(mb)) => Ok(MatVal::Matrix(ma.add(&mb, sign)?)),
        (MatVal::Scalar(sa), MatVal::Scalar(sb)) => {
            let term = sb.mul(Rat { num: sign, den: 1 }).ok_or("Overflow")?;
            Ok(MatVal::Scalar(sa.add(term).ok_or("Overflow")?))
        }
        _ => Err("Cannot add a scalar and a matrix".into()),
    }
}

fn mat_mul(a: MatVal, b: MatVal) -> Result<MatVal, String> {
    match (a, b) {
        (MatVal::Matrix(ma), MatVal::Matrix(mb)) => Ok(MatVal::Matrix(ma.mul(&mb)?)),
        (MatVal::Scalar(s), MatVal::Matrix(m)) | (MatVal::Matrix(m), MatVal::Scalar(s)) => {
            Ok(MatVal::Matrix(m.scale(s)?))
        }
        (MatVal::Scalar(sa), MatVal::Scalar(sb)) => {
            Ok(MatVal::Scalar(sa.mul(sb).ok_or("Overflow")?))
        }
    }
}

fn mat_div(a: MatVal, b: MatVal) -> Result<MatVal, String> {
    match (a, b) {
        (MatVal::Scalar(sa), MatVal::Scalar(sb)) => {
            Ok(MatVal::Scalar(sa.div(sb).ok_or("Division by zero")?))
        }
        (MatVal::Matrix(m), MatVal::Scalar(s)) => {
            let inv = Rat::ONE.div(s).ok_or("Division by zero")?;
            Ok(MatVal::Matrix(m.scale(inv)?))
        }
        _ => Err("Cannot divide by a matrix (use M^{-1})".into()),
    }
}

pub(crate) fn try_eval_matrix_expression(input: &str) -> Option<Result<String, String>> {
    if !contains_matrix_syntax(input) {
        return None;
    }
    let segs = split_top_level(input, &[';', '\n']);
    if segs.is_empty() {
        return None;
    }
    let mut env: HashMap<String, MatVal> = HashMap::new();
    for seg in &segs[..segs.len() - 1] {
        if let Some(eq) = seg.find('=') {
            let name = seg[..eq].trim();
            let rhs = seg[eq + 1..].trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric()) {
                match eval_mat_single(rhs, &env) {
                    Ok(v) => {
                        env.insert(name.to_string(), v);
                    }
                    Err(e) => return Some(Err(e)),
                }
            }
        }
    }
    let target = segs.last().unwrap();
    Some(eval_mat_single(target, &env).map(|v| match v {
        MatVal::Scalar(r) => r.to_latex(),
        MatVal::Matrix(m) => m.to_latex(),
    }))
}

fn eval_mat_single(src: &str, env: &HashMap<String, MatVal>) -> Result<MatVal, String> {
    let toks = tokenize_matrix_expr(src)?;
    if toks.is_empty() {
        return Err("Empty matrix expression".into());
    }
    let mut parser = MatParser { toks, pos: 0, env };
    parser.parse_add_sub()
}

// ===========================================================================
// 5. Physical Units & Dimensional Analysis
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Dim {
    m: i8,
    s: i8,
    kg: i8,
    a: i8,
    mol: i8,
    k: i8,
}

impl Dim {
    const ZERO: Self = Self {
        m: 0,
        s: 0,
        kg: 0,
        a: 0,
        mol: 0,
        k: 0,
    };

    fn is_zero(self) -> bool {
        self == Self::ZERO
    }

    fn add(self, o: Self) -> Self {
        Self {
            m: self.m + o.m,
            s: self.s + o.s,
            kg: self.kg + o.kg,
            a: self.a + o.a,
            mol: self.mol + o.mol,
            k: self.k + o.k,
        }
    }

    fn sub(self, o: Self) -> Self {
        Self {
            m: self.m - o.m,
            s: self.s - o.s,
            kg: self.kg - o.kg,
            a: self.a - o.a,
            mol: self.mol - o.mol,
            k: self.k - o.k,
        }
    }

    fn scale(self, k: i8) -> Self {
        Self {
            m: self.m * k,
            s: self.s * k,
            kg: self.kg * k,
            a: self.a * k,
            mol: self.mol * k,
            k: self.k * k,
        }
    }

    fn to_latex_unit(self) -> String {
        match (self.m, self.s, self.kg, self.a, self.mol, self.k) {
            (0, 0, 0, 0, 0, 0) => String::new(),
            (1, 0, 0, 0, 0, 0) => "\\text{ m}".into(),
            (0, 1, 0, 0, 0, 0) => "\\text{ s}".into(),
            (0, 0, 1, 0, 0, 0) => "\\text{ kg}".into(),
            (0, 0, 0, 1, 0, 0) => "\\text{ A}".into(),
            (0, 0, 0, 0, 1, 0) => "\\text{ mol}".into(),
            (0, 0, 0, 0, 0, 1) => "\\text{ K}".into(),
            (1, -1, 0, 0, 0, 0) => "\\text{ m/s}".into(),
            (1, -2, 0, 0, 0, 0) => "\\text{ m/s}^2".into(),
            (2, 0, 0, 0, 0, 0) => "\\text{ m}^2".into(),
            (3, 0, 0, 0, 0, 0) => "\\text{ m}^3".into(),
            (1, -2, 1, 0, 0, 0) => "\\text{ N}".into(),
            (2, -2, 1, 0, 0, 0) => "\\text{ J}".into(),
            (2, -3, 1, 0, 0, 0) => "\\text{ W}".into(),
            (-1, -2, 1, 0, 0, 0) => "\\text{ Pa}".into(),
            (0, -1, 0, 0, 0, 0) => "\\text{ Hz}".into(),
            (2, -3, 1, -1, 0, 0) => "\\text{ V}".into(),
            (2, -3, 1, -2, 0, 0) => "\\text{ }\\Omega".into(),
            (0, 1, 0, 1, 0, 0) => "\\text{ C}".into(),
            (-2, 4, -1, 2, 0, 0) => "\\text{ F}".into(),
            (0, -2, 1, -1, 0, 0) => "\\text{ T}".into(),
            (-3, 0, 0, 0, 1, 0) => "\\text{ mol/m}^3".into(),
            _ => {
                let bases = [
                    ("kg", self.kg),
                    ("m", self.m),
                    ("s", self.s),
                    ("A", self.a),
                    ("mol", self.mol),
                    ("K", self.k),
                ];
                let mut num = Vec::new();
                let mut den = Vec::new();
                for (name, e) in bases {
                    if e > 0 {
                        if e == 1 {
                            num.push(format!("\\text{{{name}}}"));
                        } else {
                            num.push(format!("\\text{{{name}}}^{e}"));
                        }
                    } else if e < 0 {
                        let ae = -e;
                        if ae == 1 {
                            den.push(format!("\\text{{{name}}}"));
                        } else {
                            den.push(format!("\\text{{{name}}}^{ae}"));
                        }
                    }
                }
                match (num.is_empty(), den.is_empty()) {
                    (false, true) => format!("\\;{}", num.join("\\cdot ")),
                    (true, false) => format!("\\;1/({})", den.join("\\cdot ")),
                    (false, false) => {
                        if den.len() == 1 {
                            format!("\\;{}/{}", num.join("\\cdot "), den[0])
                        } else {
                            format!("\\;{}/({})", num.join("\\cdot "), den.join("\\cdot "))
                        }
                    }
                    (true, true) => String::new(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Qty {
    val: f64,
    dim: Dim,
}

fn lookup_unit(name: &str) -> Option<(f64, Dim)> {
    const L: Dim = Dim { m: 1, ..Dim::ZERO };
    const T: Dim = Dim { s: 1, ..Dim::ZERO };
    const M: Dim = Dim { kg: 1, ..Dim::ZERO };
    const FORCE: Dim = Dim { m: 1, s: -2, kg: 1, ..Dim::ZERO };
    const ENERGY: Dim = Dim { m: 2, s: -2, kg: 1, ..Dim::ZERO };
    const POWER: Dim = Dim { m: 2, s: -3, kg: 1, ..Dim::ZERO };
    const PRESS: Dim = Dim { m: -1, s: -2, kg: 1, ..Dim::ZERO };
    const FREQ: Dim = Dim { s: -1, ..Dim::ZERO };
    const CURR: Dim = Dim { a: 1, ..Dim::ZERO };
    const VOLT: Dim = Dim { m: 2, s: -3, kg: 1, a: -1, ..Dim::ZERO };
    const OHM: Dim = Dim { m: 2, s: -3, kg: 1, a: -2, ..Dim::ZERO };
    const CHARGE: Dim = Dim { s: 1, a: 1, ..Dim::ZERO };
    const CAP: Dim = Dim { m: -2, s: 4, kg: -1, a: 2, ..Dim::ZERO };
    const TESLA: Dim = Dim { s: -2, kg: 1, a: -1, ..Dim::ZERO };
    const MOL: Dim = Dim { mol: 1, ..Dim::ZERO };
    const MOLAR: Dim = Dim { m: -3, mol: 1, ..Dim::ZERO };

    let res = match name {
        // Length
        "m" => (1.0, L),
        "km" => (1e3, L),
        "cm" => (1e-2, L),
        "mm" => (1e-3, L),
        "um" | "µm" | "μm" => (1e-6, L),
        "nm" => (1e-9, L),
        "in" => (0.0254, L),
        "ft" => (0.3048, L),
        "mi" => (1609.344, L),
        // Time
        "s" => (1.0, T),
        "ms" => (1e-3, T),
        "us" | "µs" | "μs" => (1e-6, T),
        "min" => (60.0, T),
        "h" | "hr" => (3600.0, T),
        "d" | "day" => (86400.0, T),
        // Mass
        "kg" => (1.0, M),
        "g" => (1e-3, M),
        "mg" => (1e-6, M),
        "t" => (1e3, M),
        "lb" => (0.45359237, M),
        // Force
        "N" => (1.0, FORCE),
        "kN" => (1e3, FORCE),
        // Energy
        "J" => (1.0, ENERGY),
        "kJ" => (1e3, ENERGY),
        "MJ" => (1e6, ENERGY),
        "eV" => (1.602176634e-19, ENERGY),
        "cal" => (4.184, ENERGY),
        "kcal" => (4184.0, ENERGY),
        "kWh" => (3.6e6, ENERGY),
        // Power
        "W" => (1.0, POWER),
        "kW" => (1e3, POWER),
        "MW" => (1e6, POWER),
        // Pressure
        "Pa" => (1.0, PRESS),
        "kPa" => (1e3, PRESS),
        "MPa" => (1e6, PRESS),
        "bar" => (1e5, PRESS),
        "atm" => (101325.0, PRESS),
        // Frequency
        "Hz" => (1.0, FREQ),
        "kHz" => (1e3, FREQ),
        "MHz" => (1e6, FREQ),
        "GHz" => (1e9, FREQ),
        // Electric
        "A" => (1.0, CURR),
        "mA" => (1e-3, CURR),
        "V" => (1.0, VOLT),
        "kV" => (1e3, VOLT),
        "Ohm" | "Ω" | "Omega" => (1.0, OHM),
        "kOhm" | "kΩ" | "kOmega" => (1e3, OHM),
        "C" => (1.0, CHARGE),
        "F" => (1.0, CAP),
        "uF" | "µF" | "μF" => (1e-6, CAP),
        "T" => (1.0, TESLA),
        // Chemistry
        "mol" => (1.0, MOL),
        "mmol" => (1e-3, MOL),
        "M" => (1000.0, MOLAR),
        // Angles
        "rad" => (1.0, Dim::ZERO),
        "deg" => (PI / 180.0, Dim::ZERO),
        _ => return None,
    };
    Some(res)
}

fn is_unambiguous_multi_unit(w: &str) -> bool {
    matches!(
        w,
        "km" | "cm"
            | "mm"
            | "um"
            | "µm"
            | "μm"
            | "nm"
            | "ft"
            | "mi"
            | "ms"
            | "us"
            | "µs"
            | "μs"
            | "min"
            | "hr"
            | "kg"
            | "mg"
            | "lb"
            | "kN"
            | "kJ"
            | "MJ"
            | "eV"
            | "cal"
            | "kcal"
            | "kWh"
            | "kW"
            | "MW"
            | "Pa"
            | "kPa"
            | "MPa"
            | "bar"
            | "atm"
            | "Hz"
            | "kHz"
            | "MHz"
            | "GHz"
            | "mA"
            | "kV"
            | "Ohm"
            | "Ω"
            | "Omega"
            | "kOhm"
            | "kΩ"
            | "kOmega"
            | "uF"
            | "µF"
            | "μF"
            | "mol"
            | "mmol"
            | "deg"
            | "rad"
    )
}

#[derive(Debug, Clone)]
enum UnitTok {
    Num(f64),
    Unit(f64, Dim),
    /// A compound unit block from `\text{ m/s}` where a trailing `^n` binds to the last atom (`s`).
    CompoundUnit {
        prefix_scale: f64,
        prefix_dim: Dim,
        last_scale: f64,
        last_dim: Dim,
        last_in_den: bool,
    },
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Frac,
    LBrace,
    RBrace,
}

fn parse_compound_unit_text(text: &str) -> Option<(f64, Dim, f64, Dim, bool)> {
    // Parse simple unit expressions like `m/s`, `m/s^2`, `kg*m/s^2`, `km/h`, `\mu m`, `k\Omega`
    let cleaned = text
        .replace("\\mu ", "µ")
        .replace("\\mu", "µ")
        .replace("\\Omega", "Ω")
        .replace("\\cdot", "*")
        .replace('·', "*")
        .replace('×', "*");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Split into numerator and optional denominator on `/`
    let mut parts = trimmed.split('/');
    let num_str = parts.next()?.trim();
    let den_str = parts.next().map(str::trim);
    if parts.next().is_some() {
        return None;
    }

    let parse_prod = |s: &str| -> Option<Vec<(f64, Dim, i8)>> {
        let mut atoms = Vec::new();
        for tok in s.split(|c: char| c == '*' || c.is_whitespace()).filter(|t| !t.is_empty()) {
            let (u_name, exp) = if let Some(ci) = tok.find('^') {
                let u = &tok[..ci];
                let e_str = tok[ci + 1..].trim_matches(|c| c == '{' || c == '}');
                let e: i8 = e_str.parse().ok()?;
                (u, e)
            } else {
                (tok, 1i8)
            };
            let (sc, dim) = lookup_unit(u_name)?;
            atoms.push((sc, dim, exp));
        }
        if atoms.is_empty() {
            None
        } else {
            Some(atoms)
        }
    };

    let num_atoms = parse_prod(num_str)?;
    let den_atoms = if let Some(ds) = den_str {
        parse_prod(ds)?
    } else {
        Vec::new()
    };

    let mut prefix_scale = 1.0_f64;
    let mut prefix_dim = Dim::ZERO;
    let last_in_den = !den_atoms.is_empty();

    if last_in_den {
        for &(sc, dim, e) in &num_atoms {
            prefix_scale *= sc.powi(e as i32);
            prefix_dim = prefix_dim.add(dim.scale(e));
        }
        for &(sc, dim, e) in &den_atoms[..den_atoms.len() - 1] {
            prefix_scale /= sc.powi(e as i32);
            prefix_dim = prefix_dim.sub(dim.scale(e));
        }
        let &(lsc, ldim, le) = den_atoms.last()?;
        if le == 1 {
            Some((prefix_scale, prefix_dim, lsc, ldim, true))
        } else {
            prefix_scale /= lsc.powi(le as i32);
            prefix_dim = prefix_dim.sub(ldim.scale(le));
            Some((prefix_scale, prefix_dim, 1.0, Dim::ZERO, false))
        }
    } else {
        for &(sc, dim, e) in &num_atoms[..num_atoms.len() - 1] {
            prefix_scale *= sc.powi(e as i32);
            prefix_dim = prefix_dim.add(dim.scale(e));
        }
        let &(lsc, ldim, le) = num_atoms.last()?;
        if le == 1 {
            Some((prefix_scale, prefix_dim, lsc, ldim, false))
        } else {
            prefix_scale *= lsc.powi(le as i32);
            prefix_dim = prefix_dim.add(ldim.scale(le));
            Some((prefix_scale, prefix_dim, 1.0, Dim::ZERO, false))
        }
    }
}

fn split_unit_conversion(input: &str) -> (&str, Option<&str>) {
    // Support `... \to <unit>`, `... \rightarrow <unit>`, `... -> <unit>`, `... in <unit>`
    // (avoiding `\lim_{x \to ...}`!)
    if input.contains("\\lim") {
        return (input, None);
    }
    for sep in ["\\rightarrow", "\\to", "->", "→"] {
        if let Some(idx) = input.rfind(sep) {
            let lhs = input[..idx].trim();
            let rhs = input[idx + sep.len()..].trim();
            if !lhs.is_empty() && !rhs.is_empty() {
                return (lhs, Some(rhs));
            }
        }
    }
    // Check ` in ` (as a standalone keyword, not `5 in` where `in` is inches at the end!)
    if let Some(idx) = input.rfind(" in ") {
        let lhs = input[..idx].trim();
        let rhs = input[idx + 4..].trim();
        if !lhs.is_empty() && !rhs.is_empty() {
            return (lhs, Some(rhs));
        }
    }
    (input, None)
}

fn format_target_unit_latex(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("\\text{") || t.starts_with("\\mathrm{") || t.contains("\\Omega") || t.contains("\\mu") {
        format!("\\;{t}")
    } else {
        format!("\\text{{ {t}}}")
    }
}

/// Checks if `input` is a physical-units expression; if so, evaluates it (returning `Some(Ok(...))`
/// or `Some(Err("Dimensional mismatch..."))`). Returns `None` for pure algebraic/calculus math.
pub(crate) fn try_eval_unit_expression(input: &str) -> Option<Result<String, String>> {
    // Reject calculus, matrices, CAS commands, equations
    if input.contains("\\int")
        || input.contains("\\sum")
        || input.contains("\\prod")
        || input.contains("\\lim")
        || input.contains("\\begin{")
        || input.contains('=')
        || input.contains("solve(")
        || input.contains("expand(")
        || input.contains("factor(")
        || input.contains("simplify(")
    {
        return None;
    }

    let (expr_str, target_opt) = split_unit_conversion(input);
    let (toks, saw_unit) = tokenize_unit_expr(expr_str)?;
    if !saw_unit && target_opt.is_none() {
        return None;
    }

    let mut parser = UnitParser { toks, pos: 0 };
    let qty = match parser.parse_add_sub() {
        Ok(q) if parser.pos == parser.toks.len() => q,
        Ok(_) => return None,
        Err(e) => return Some(Err(e)),
    };

    if let Some(target_raw) = target_opt {
        let target_clean = target_raw
            .strip_prefix("\\text{")
            .and_then(|s| s.strip_suffix('}'))
            .or_else(|| {
                target_raw
                    .strip_prefix("\\mathrm{")
                    .and_then(|s| s.strip_suffix('}'))
            })
            .unwrap_or(target_raw);
        let Some((ps, pd, ls, ld, lin)) = parse_compound_unit_text(target_clean) else {
            return Some(Err(format!("Unknown target unit: {target_raw}")));
        };
        let (t_scale, t_dim) = if lin {
            (ps / ls, pd.sub(ld))
        } else {
            (ps * ls, pd.add(ld))
        };
        if qty.dim != t_dim {
            return Some(Err(format!(
                "Dimensional mismatch: cannot convert {} to {}",
                qty.dim.to_latex_unit().trim(),
                target_clean.trim()
            )));
        }
        let converted = qty.val / t_scale;
        let num_str = format_decimal(converted);
        let unit_tex = format_target_unit_latex(target_clean);
        return Some(Ok(format!("{num_str}{unit_tex}")));
    }

    let num_str = format_decimal(qty.val);
    let unit_tex = qty.dim.to_latex_unit();
    Some(Ok(format!("{num_str}{unit_tex}")))
}

fn tokenize_unit_expr(input: &str) -> Option<(Vec<UnitTok>, bool)> {
    let mut toks = Vec::new();
    let mut saw_unit = false;
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        let ch = input[i..].chars().next()?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            i += 1;
            let start = i;
            while i < n && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let cmd = &input[start..i];
            match cmd {
                "text" | "mathrm" => {
                    while i < n && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < n && bytes[i] == b'{' {
                        let s0 = i + 1;
                        let rel = input[s0..].find('}')?;
                        let inner = &input[s0..s0 + rel];
                        i = s0 + rel + 1;
                        let inner_tr = inner.trim();
                        if inner_tr.is_empty() {
                            continue;
                        }
                        let (ps, pd, ls, ld, lin) = parse_compound_unit_text(inner_tr)?;
                        toks.push(UnitTok::CompoundUnit {
                            prefix_scale: ps,
                            prefix_dim: pd,
                            last_scale: ls,
                            last_dim: ld,
                            last_in_den: lin,
                        });
                        saw_unit = true;
                        continue;
                    }
                    return None;
                }
                "Omega" => {
                    let (sc, d) = lookup_unit("Omega")?;
                    toks.push(UnitTok::Unit(sc, d));
                    saw_unit = true;
                }
                "mu" => {
                    // Look ahead for `m`, `s`, `F`
                    while i < n && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < n {
                        let next_c = input[i..].chars().next()?;
                        let u = format!("µ{next_c}");
                        if let Some((sc, d)) = lookup_unit(&u) {
                            i += next_c.len_utf8();
                            toks.push(UnitTok::Unit(sc, d));
                            saw_unit = true;
                            continue;
                        }
                    }
                    return None;
                }
                "cdot" | "times" | "ast" => toks.push(UnitTok::Star),
                "div" => toks.push(UnitTok::Slash),
                "frac" | "dfrac" | "tfrac" => toks.push(UnitTok::Frac),
                "left" | "right" | "quad" | "qquad" => {}
                "" => {
                    if i < n {
                        i += 1;
                    }
                }
                _ => return None, // Unknown LaTeX command (e.g. `\sin`, `\pi`) -> let standard evaluator handle it
            }
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            // Scientific notation e.g. `1e3`
            if i < n && (bytes[i] == b'e' || bytes[i] == b'E') {
                let save = i;
                i += 1;
                if i < n && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                if i < n && bytes[i].is_ascii_digit() {
                    while i < n && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i = save;
                }
            }
            let v: f64 = input[start..i].parse().ok()?;
            toks.push(UnitTok::Num(v));
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == 'Ω' || ch == 'µ' || ch == 'μ' {
            let start = i;
            while i < n {
                let c = input[i..].chars().next()?;
                if c.is_ascii_alphabetic() || c == 'Ω' || c == 'µ' || c == 'μ' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            let word = &input[start..i];
            // Handle `k\Omega` -> `k` followed by `\Omega`
            if word == "k" && input[i..].starts_with("\\Omega") {
                i += 6;
                let (sc, d) = lookup_unit("kOmega")?;
                toks.push(UnitTok::Unit(sc, d));
                saw_unit = true;
                continue;
            }
            let (sc, d) = lookup_unit(word)?;
            // For single-letter units (`m`, `s`, `g`, `A`, `V`, ...), require either prior numeric/unit
            // context (e.g. `5 m`, `m/s`, `2 A * 5 \Omega`) or multi-letter unambiguous unit so plain
            // algebraic `a + b` or `t^2` isn't mistaken for units!
            if word.len() == 1 && !is_unambiguous_multi_unit(word) {
                let prev_supports = matches!(
                    toks.last(),
                    Some(
                        UnitTok::Num(_)
                            | UnitTok::Unit(_, _)
                            | UnitTok::CompoundUnit { .. }
                            | UnitTok::Star
                            | UnitTok::Slash
                            | UnitTok::RParen
                    )
                );
                if !prev_supports {
                    return None;
                }
            }
            toks.push(UnitTok::Unit(sc, d));
            saw_unit = true;
            continue;
        }
        match ch {
            '+' => toks.push(UnitTok::Plus),
            '-' | '−' => toks.push(UnitTok::Minus),
            '*' | '·' | '×' => toks.push(UnitTok::Star),
            '/' => toks.push(UnitTok::Slash),
            '^' => toks.push(UnitTok::Caret),
            '(' => toks.push(UnitTok::LParen),
            ')' => toks.push(UnitTok::RParen),
            '{' => toks.push(UnitTok::LBrace),
            '}' => toks.push(UnitTok::RBrace),
            _ => return None,
        }
        i += ch.len_utf8();
    }
    Some((toks, saw_unit))
}

struct UnitParser {
    toks: Vec<UnitTok>,
    pos: usize,
}

impl UnitParser {
    fn peek(&self) -> Option<&UnitTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<UnitTok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_add_sub(&mut self) -> Result<Qty, String> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            match self.peek() {
                Some(UnitTok::Plus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    if lhs.dim != rhs.dim {
                        return Err(format!(
                            "Dimensional mismatch: cannot add {} and {}",
                            lhs.dim.to_latex_unit().trim(),
                            rhs.dim.to_latex_unit().trim()
                        ));
                    }
                    lhs.val += rhs.val;
                }
                Some(UnitTok::Minus) => {
                    self.pos += 1;
                    let rhs = self.parse_mul_div()?;
                    if lhs.dim != rhs.dim {
                        return Err(format!(
                            "Dimensional mismatch: cannot subtract {} and {}",
                            lhs.dim.to_latex_unit().trim(),
                            rhs.dim.to_latex_unit().trim()
                        ));
                    }
                    lhs.val -= rhs.val;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<Qty, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(UnitTok::Star) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = Qty {
                        val: lhs.val * rhs.val,
                        dim: lhs.dim.add(rhs.dim),
                    };
                }
                Some(UnitTok::Slash) => {
                    self.pos += 1;
                    // For `5 km / 20 min`, bind `20 min` together as a single denominator quantity!
                    let rhs = self.parse_quantity_atom()?;
                    if rhs.val.abs() < 1e-30 {
                        return Err("Division by zero".into());
                    }
                    lhs = Qty {
                        val: lhs.val / rhs.val,
                        dim: lhs.dim.sub(rhs.dim),
                    };
                }
                Some(
                    UnitTok::Unit(_, _)
                    | UnitTok::CompoundUnit { .. }
                    | UnitTok::LParen
                    | UnitTok::Frac,
                ) => {
                    let rhs = self.parse_power()?;
                    lhs = Qty {
                        val: lhs.val * rhs.val,
                        dim: lhs.dim.add(rhs.dim),
                    };
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    /// Parses a number with any immediately attached unit(s) (e.g. `20 min`, `9.81 m/s^2`, `s^2`)
    /// so `5 km / 20 min` divides by `(20 min)`, not `(20) * min`!
    fn parse_quantity_atom(&mut self) -> Result<Qty, String> {
        let mut q = self.parse_unary()?;
        while matches!(
            self.peek(),
            Some(UnitTok::Unit(_, _) | UnitTok::CompoundUnit { .. })
        ) {
            let u = self.parse_power()?;
            q = Qty {
                val: q.val * u.val,
                dim: q.dim.add(u.dim),
            };
        }
        Ok(q)
    }

    fn parse_unary(&mut self) -> Result<Qty, String> {
        match self.peek() {
            Some(UnitTok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(UnitTok::Minus) => {
                self.pos += 1;
                let mut q = self.parse_unary()?;
                q.val = -q.val;
                Ok(q)
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Qty, String> {
        // Special-case `CompoundUnit` (`\text{ m/s}^2`): exponent applies to `last_dim` (`s`)!
        if let Some(UnitTok::CompoundUnit {
            prefix_scale,
            prefix_dim,
            last_scale,
            last_dim,
            last_in_den,
        }) = self.peek().cloned()
        {
            self.pos += 1;
            let exp = if matches!(self.peek(), Some(UnitTok::Caret)) {
                self.pos += 1;
                self.parse_int_exponent()?
            } else {
                1
            };
            let (val, dim) = if last_in_den {
                (
                    prefix_scale / last_scale.powi(exp as i32),
                    prefix_dim.sub(last_dim.scale(exp)),
                )
            } else {
                (
                    prefix_scale * last_scale.powi(exp as i32),
                    prefix_dim.add(last_dim.scale(exp)),
                )
            };
            return Ok(Qty { val, dim });
        }

        let mut base = self.parse_primary()?;
        if matches!(self.peek(), Some(UnitTok::Caret)) {
            self.pos += 1;
            if base.dim.is_zero() {
                let exp = self.parse_unary()?;
                if !exp.dim.is_zero() {
                    return Err("Exponent must be dimensionless".into());
                }
                base.val = base.val.powf(exp.val);
            } else {
                let exp = self.parse_int_exponent()?;
                base.val = base.val.powi(exp as i32);
                base.dim = base.dim.scale(exp);
            }
        }
        Ok(base)
    }

    fn parse_int_exponent(&mut self) -> Result<i8, String> {
        let braced = matches!(self.peek(), Some(UnitTok::LBrace));
        if braced {
            self.pos += 1;
        }
        let q = self.parse_unary()?;
        if braced && matches!(self.peek(), Some(UnitTok::RBrace)) {
            self.pos += 1;
        }
        if !q.dim.is_zero() || (q.val - q.val.round()).abs() > 1e-9 || q.val.abs() > 6.0 {
            return Err("Unit exponent must be a small integer".into());
        }
        Ok(q.val.round() as i8)
    }

    fn parse_primary(&mut self) -> Result<Qty, String> {
        let tok = self.next().ok_or("Unexpected end of unit expression")?;
        match tok {
            UnitTok::Num(v) => Ok(Qty {
                val: v,
                dim: Dim::ZERO,
            }),
            UnitTok::Unit(sc, dim) => Ok(Qty { val: sc, dim }),
            UnitTok::LParen => {
                let inner = self.parse_add_sub()?;
                if matches!(self.peek(), Some(UnitTok::RParen)) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            UnitTok::LBrace => {
                let inner = self.parse_add_sub()?;
                if matches!(self.peek(), Some(UnitTok::RBrace)) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            UnitTok::Frac => {
                let num = self.parse_primary()?;
                let den = self.parse_primary()?;
                if den.val.abs() < 1e-30 {
                    return Err("Division by zero".into());
                }
                Ok(Qty {
                    val: num.val / den.val,
                    dim: num.dim.sub(den.dim),
                })
            }
            other => Err(format!("Unexpected token in unit expression: {other:?}")),
        }
    }
}

// ===========================================================================
// 6. Extended CAS Top-Level Entry Hook (for `evaluate_math_expression`)
// ===========================================================================

/// Intercepts extended CAS commands (`solve(...)`, `expand(...)`, `factor(...)`, `simplify(...)`),
/// matrix expressions, and physical unit expressions before standard scalar/calculus evaluation.
pub(crate) fn try_eval_extended_cas(input: &str) -> Option<Result<String, String>> {
    let trimmed = strip_outer_math_delims(input).trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Named CAS commands: `solve(...)`, `expand(...)`, `factor(...)`, `simplify(...)`
    for (cmd, func) in [
        ("solve", solve_math_equation as fn(&str) -> Result<String, String>),
        ("expand", cas_expand),
        ("factor", cas_factor),
        ("simplify", cas_simplify),
    ] {
        if let Some(inner) = strip_named_call(trimmed, cmd) {
            return Some(func(inner));
        }
    }

    // 2. Matrix operations (`pmatrix`, `bmatrix`, `vmatrix`, `\det`, `tr`)
    if let Some(res) = try_eval_matrix_expression(trimmed) {
        return Some(res);
    }

    // 3. Physical units & dimensional analysis
    if let Some(res) = try_eval_unit_expression(trimmed) {
        return Some(res);
    }

    None
}

fn strip_named_call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s
        .strip_prefix(&format!("\\{name}"))
        .or_else(|| s.strip_prefix(&format!("\\operatorname{{{name}}}")))
        .or_else(|| s.strip_prefix(&format!("\\text{{{name}}}")))
        .or_else(|| s.strip_prefix(name))?
        .trim_start();
    if !rest.starts_with('(') || !rest.ends_with(')') {
        return None;
    }
    // Verify the opening `(` matches the final `)` (not `expand(a) + expand(b)`)
    let mut depth = 0usize;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && idx < rest.len() - 1 {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(rest[1..rest.len() - 1].trim())
}

// ===========================================================================
// 7. 2D Mathematical Function Plot Parser & Adaptive Discontinuity-Safe Sampler
// ===========================================================================

#[derive(Debug, Clone)]
pub struct ParsedPlotCurve {
    pub label: String,
    pub var: String,
    expr: Expr,
}

#[derive(Debug, Clone)]
pub struct ParsedPlotSet {
    pub curves: Vec<ParsedPlotCurve>,
    pub inline_domain: Option<(f64, f64)>,
}

#[derive(Debug, Clone)]
pub struct SampledPlotCurve {
    pub label: String,
    /// Disjoint continuous `(x, y)` polylines split across NaN/Inf/vertical asymptotes.
    pub segments: Vec<Vec<(f64, f64)>>,
}

/// Extracts an optional trailing inline domain like `[-5, 5]`, `x \in [-2\pi, 2\pi]`, or `, [-3, 3]`.
fn strip_inline_domain(s: &str) -> (&str, Option<(f64, f64)>) {
    let trimmed = s.trim();
    if !trimmed.ends_with(']') {
        return (trimmed, None);
    }
    let Some(lb) = trimmed.rfind('[') else {
        return (trimmed, None);
    };
    let inside = &trimmed[lb + 1..trimmed.len() - 1];
    let parts = split_top_level(inside, &[',']);
    if parts.len() != 2 {
        return (trimmed, None);
    }
    let Ok(e0) = parse_latex_expr(&parts[0]) else {
        return (trimmed, None);
    };
    let Ok(e1) = parse_latex_expr(&parts[1]) else {
        return (trimmed, None);
    };
    let env = HashMap::new();
    let (Ok(lo), Ok(hi)) = (eval_numeric(&e0, &env), eval_numeric(&e1, &env)) else {
        return (trimmed, None);
    };
    if !lo.is_finite() || !hi.is_finite() || hi <= lo {
        return (trimmed, None);
    }

    let mut before = trimmed[..lb].trim_end();
    // Strip optional prefix connectors before `[a, b]`: `x \in`, `t \in`, `\in`, `on`, `for x in`, `,`, `;`
    // (NEVER strip a bare trailing `x` or `t` that belongs to the expression itself, e.g. `g(x) = x [-5, 5]`!)
    let mut had_membership = false;
    for suffix in ["\\in", "∈", " in", " on"] {
        if let Some(rest) = before.strip_suffix(suffix) {
            before = rest.trim_end();
            had_membership = true;
            break;
        }
    }
    if had_membership {
        for var_pref in ["for x", "for t", "x", "t"] {
            if let Some(rest) = before.strip_suffix(var_pref) {
                if !rest
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                {
                    before = rest.trim_end();
                    break;
                }
            }
        }
    }
    loop {
        let b = before.trim_end();
        if let Some(r) = b
            .strip_suffix("\\,")
            .or_else(|| b.strip_suffix("\\;"))
            .or_else(|| b.strip_suffix(','))
            .or_else(|| b.strip_suffix(';'))
        {
            before = r.trim_end();
        } else {
            break;
        }
    }
    let before = before.trim();
    if before.is_empty() {
        return (trimmed, None);
    }
    (before, Some((lo, hi)))
}

/// Parses a plottable LaTeX/math expression (`y = ...`, `f(x) = ...; g(x) = ...`, bare `\sin(x)`,
/// optional inline domain `[-5, 5]`). Returns `None` for non-plottable inputs.
pub fn parse_plot_expressions(raw: &str) -> Option<ParsedPlotSet> {
    let inner = strip_outer_math_delims(raw).trim();
    if inner.is_empty()
        || inner.contains("\\begin{")
        || inner.contains("\\implies")
        || inner.contains("\\Rightarrow")
        || inner.contains("solve(")
        || inner.contains("expand(")
        || inner.contains("factor(")
        || inner.contains("simplify(")
        || crate::engine::math_eval::expression_ends_with_equals(raw)
    {
        return None;
    }
    // Don't treat physical units as functions to plot
    if try_eval_unit_expression(inner).is_some() {
        return None;
    }

    let (expr_body, inline_domain) = strip_inline_domain(inner);
    let segments = split_top_level(expr_body, &[';', '\n']);
    if segments.is_empty() || segments.len() > 6 {
        return None;
    }

    let mut curves = Vec::with_capacity(segments.len());
    for seg in segments {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        // Check for `y = rhs` or `f(x) = rhs`
        let (label, var, rhs_str, explicit_fn) = if let Some(eq) = seg.find('=') {
            let lhs = seg[..eq].trim();
            let rhs = seg[eq + 1..].trim();
            if rhs.is_empty() || rhs.contains('=') {
                return None;
            }
            if lhs == "y" {
                ("y".to_string(), "x".to_string(), rhs, true)
            } else if let Some(lp) = lhs.find('(') {
                if lhs.ends_with(')') && lp >= 1 && lp <= 3 {
                    let fname = lhs[..lp].trim();
                    let arg = lhs[lp + 1..lhs.len() - 1].trim();
                    if fname.chars().all(|c| c.is_ascii_alphanumeric())
                        && arg.len() == 1
                        && arg.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    {
                        (lhs.to_string(), arg.to_string(), rhs, true)
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            } else {
                // Equation like `x^2 - 5x + 6 = 0` or `2x + 5 = 11` is NOT a function plot!
                return None;
            }
        } else {
            (seg.to_string(), "x".to_string(), seg, false)
        };

        let expr = parse_latex_expr(rhs_str).ok()?;
        let mut free_vars = BTreeSet::new();
        collect_free_vars(&expr, &mut free_vars);
        // Must have at most 1 free variable (matching `var`, or `x`/`t` for bare expressions)
        let eff_var = if free_vars.is_empty() {
            if !explicit_fn {
                // Bare constant like `2 + 3` -> not plottable!
                return None;
            }
            var
        } else if free_vars.len() == 1 {
            let only = free_vars.into_iter().next().unwrap();
            if explicit_fn {
                if only != var {
                    return None;
                }
                var
            } else if only == "x" || only == "t" {
                only
            } else {
                return None;
            }
        } else {
            return None;
        };

        curves.push(ParsedPlotCurve {
            label,
            var: eff_var,
            expr,
        });
    }

    if curves.is_empty() {
        None
    } else {
        Some(ParsedPlotSet {
            curves,
            inline_domain,
        })
    }
}

/// Returns `true` if `raw` is a plottable 2D function expression (`y = ...`, `f(x) = ...`,
/// multi-curve `;`-separated functions, or bare expression in `x`, with optional `[a, b]` domain).
pub fn is_plottable_math_expression(raw: &str) -> bool {
    parse_plot_expressions(raw).is_some()
}

/// Samples all curves in `raw` across `[x_min, x_max]` with adaptive midpoint refinement and
/// vertical-asymptote / discontinuity guards (`1/x`, `\tan(x)` split cleanly with zero streaks).
///
/// Returns `(sampled_curves, resolved_y_min, resolved_y_max)`.
pub fn sample_plot_curves(
    raw: &str,
    x_min: f64,
    x_max: f64,
    y_min_opt: Option<f64>,
    y_max_opt: Option<f64>,
    num_samples: usize,
) -> Option<(Vec<SampledPlotCurve>, f64, f64)> {
    if !x_min.is_finite() || !x_max.is_finite() || x_max <= x_min {
        return None;
    }
    let parsed = parse_plot_expressions(raw)?;
    let n = num_samples.clamp(120, 640);
    let dx = (x_max - x_min) / n as f64;

    // 1. Initial uniform sampling of all curves
    let mut raw_samples: Vec<Vec<(f64, f64)>> = Vec::with_capacity(parsed.curves.len());
    let mut finite_ys: Vec<f64> = Vec::new();
    let mut env = HashMap::with_capacity(1);

    for curve in &parsed.curves {
        let mut pts = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let x = x_min + dx * i as f64;
            env.insert(curve.var.clone(), x);
            let y = match eval_numeric(&curve.expr, &env) {
                Ok(v) if v.is_finite() && v.abs() < 1e9 => v,
                _ => f64::NAN,
            };
            if y.is_finite() {
                finite_ys.push(y);
            }
            pts.push((x, y));
        }
        raw_samples.push(pts);
    }

    // 2. Determine clean y-range (explicit or robust percentile auto-fit)
    let (y_min, y_max) = match (y_min_opt, y_max_opt) {
        (Some(lo), Some(hi)) if lo.is_finite() && hi.is_finite() && hi > lo => (lo, hi),
        _ => compute_robust_y_range(&mut finite_ys, x_max - x_min),
    };
    let y_span = (y_max - y_min).max(1e-6);

    // 3. Split across discontinuities / vertical asymptotes + adaptive steep-region refinement + boundary clip
    let mut out_curves = Vec::with_capacity(parsed.curves.len());
    for (ci, curve) in parsed.curves.iter().enumerate() {
        let samples = &raw_samples[ci];
        let mut eval_at = |x: f64| -> f64 {
            env.insert(curve.var.clone(), x);
            match eval_numeric(&curve.expr, &env) {
                Ok(v) if v.is_finite() && v.abs() < 1e9 => v,
                _ => f64::NAN,
            }
        };

        let mut segments: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut cur: Vec<(f64, f64)> = Vec::new();
        let y_lo_guard = y_min - y_span * 1.5;
        let y_hi_guard = y_max + y_span * 1.5;

        for w in samples.windows(2) {
            let (x0, y0) = w[0];
            let (x1, y1) = w[1];

            if !y0.is_finite() || !y1.is_finite() {
                if cur.len() >= 2 {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                continue;
            }

            // Asymptote / jump discontinuity guard:
            // Check large jumps OR sign-flips crossing the viewport
            let dy = (y1 - y0).abs();
            let opposite_sides =
                (y0 < y_min && y1 > y_max) || (y0 > y_max && y1 < y_min);
            if opposite_sides || dy > y_span * 0.55 {
                let xm = 0.5 * (x0 + x1);
                let ym = eval_at(xm);
                let is_discont = !ym.is_finite()
                    || ym < y_lo_guard
                    || ym > y_hi_guard
                    || (ym - 0.5 * (y0 + y1)).abs() > dy * 0.42
                    || (opposite_sides && (ym - y0).abs() > y_span * 0.5 && (y1 - ym).abs() > y_span * 0.5);
                if is_discont {
                    if cur.len() >= 2 {
                        segments.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                    continue;
                }
            }

            // Both endpoints completely outside same side of plot viewport -> skip cleanly
            if (y0 > y_max && y1 > y_max) || (y0 < y_min && y1 < y_min) {
                if cur.len() >= 2 {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                continue;
            }

            // Subdivide steep continuous intervals once or twice for silky-smooth curves near poles/extrema
            let sub_steps: usize = if dy > y_span * 0.18 {
                4
            } else if dy > y_span * 0.08 {
                2
            } else {
                1
            };

            let mut sx0 = x0;
            let mut sy0 = y0;
            for k in 1..=sub_steps {
                let sx1 = if k == sub_steps {
                    x1
                } else {
                    x0 + (x1 - x0) * (k as f64 / sub_steps as f64)
                };
                let sy1 = if k == sub_steps { y1 } else { eval_at(sx1) };

                if !sy0.is_finite() || !sy1.is_finite() {
                    if cur.len() >= 2 {
                        segments.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                    sx0 = sx1;
                    sy0 = sy1;
                    continue;
                }

                // Re-check discontinuity at sub-interval scale (catches tight vertical asymptotes!)
                let sdy = (sy1 - sy0).abs();
                if (sy0 < y_min && sy1 > y_max)
                    || (sy0 > y_max && sy1 < y_min)
                    || sdy > y_span * 0.85
                {
                    let sm = eval_at(0.5 * (sx0 + sx1));
                    if !sm.is_finite()
                        || sm.abs() > y_max.abs().max(y_min.abs()) + y_span * 3.0
                        || (sm - 0.5 * (sy0 + sy1)).abs() > sdy * 0.45
                    {
                        if cur.len() >= 2 {
                            segments.push(std::mem::take(&mut cur));
                        } else {
                            cur.clear();
                        }
                        sx0 = sx1;
                        sy0 = sy1;
                        continue;
                    }
                }

                if let Some(((cx0, cy0), (cx1, cy1))) =
                    clip_segment_y((sx0, sy0), (sx1, sy1), y_min, y_max)
                {
                    if cur.is_empty() {
                        cur.push((cx0, cy0));
                    } else if let Some(&(lx, ly)) = cur.last() {
                        if (lx - cx0).abs() > 1e-9 || (ly - cy0).abs() > 1e-9 {
                            if cur.len() >= 2 {
                                segments.push(std::mem::take(&mut cur));
                            } else {
                                cur.clear();
                            }
                            cur.push((cx0, cy0));
                        }
                    }
                    cur.push((cx1, cy1));
                    // If the segment exited the top/bottom boundary, end the current polyline cleanly
                    if sy1 < y_min || sy1 > y_max {
                        if cur.len() >= 2 {
                            segments.push(std::mem::take(&mut cur));
                        } else {
                            cur.clear();
                        }
                    }
                } else if cur.len() >= 2 {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }

                sx0 = sx1;
                sy0 = sy1;
            }
        }
        if cur.len() >= 2 {
            segments.push(cur);
        }

        out_curves.push(SampledPlotCurve {
            label: curve.label.clone(),
            segments,
        });
    }

    Some((out_curves, y_min, y_max))
}

fn clip_segment_y(
    p0: (f64, f64),
    p1: (f64, f64),
    y_min: f64,
    y_max: f64,
) -> Option<((f64, f64), (f64, f64))> {
    let (mut x0, mut y0) = p0;
    let (mut x1, mut y1) = p1;
    if (y0 < y_min && y1 < y_min) || (y0 > y_max && y1 > y_max) {
        return None;
    }
    let dy = y1 - y0;
    if dy.abs() < 1e-14 {
        return Some(((x0, y0.clamp(y_min, y_max)), (x1, y1.clamp(y_min, y_max))));
    }
    if y0 < y_min {
        let t = (y_min - y0) / dy;
        x0 += t * (x1 - x0);
        y0 = y_min;
    } else if y0 > y_max {
        let t = (y_max - y0) / dy;
        x0 += t * (x1 - x0);
        y0 = y_max;
    }
    let dy2 = y1 - y0;
    if dy2.abs() >= 1e-14 {
        if y1 < y_min {
            let t = (y_min - y0) / dy2;
            x1 = x0 + t * (x1 - x0);
            y1 = y_min;
        } else if y1 > y_max {
            let t = (y_max - y0) / dy2;
            x1 = x0 + t * (x1 - x0);
            y1 = y_max;
        }
    }
    Some(((x0, y0), (x1, y1)))
}

fn compute_robust_y_range(ys: &mut [f64], x_span: f64) -> (f64, f64) {
    if ys.is_empty() {
        return (-5.0, 5.0);
    }
    ys.sort_by(|a, b| a.total_cmp(b));
    let n = ys.len();
    let raw_min = ys[0];
    let raw_max = ys[n - 1];
    let p05 = ys[(n as f64 * 0.05) as usize];
    let p95 = ys[((n as f64 * 0.95) as usize).min(n - 1)];
    let p25 = ys[(n as f64 * 0.25) as usize];
    let p75 = ys[((n as f64 * 0.75) as usize).min(n - 1)];
    let iqr = (p75 - p25).max(0.5);

    // If extreme values blow up (like `1/x` or `tan(x)`), clamp around the IQR instead of raw min/max!
    let mut lo = if raw_min < p25 - 4.0 * iqr {
        p05.max(p25 - 2.5 * iqr)
    } else {
        raw_min
    };
    let mut hi = if raw_max > p75 + 4.0 * iqr {
        p95.min(p75 + 2.5 * iqr)
    } else {
        raw_max
    };

    // Cap extreme non-asymptote spans sensibly relative to x_span if huge
    let max_reasonable = (x_span * 4.0).max(20.0);
    if hi - lo > max_reasonable * 4.0 && (p95 - p05) < max_reasonable {
        lo = p05;
        hi = p95;
    }

    if (hi - lo).abs() < 1e-6 {
        let c = 0.5 * (lo + hi);
        lo = c - 2.0;
        hi = c + 2.0;
    } else {
        let pad = (hi - lo) * 0.14;
        lo -= pad;
        hi += pad;
    }

    // Include 0 if the curve sits close to the x-axis so the x-axis stays nicely visible
    let span = hi - lo;
    if lo > 0.0 && lo < span * 0.35 {
        lo = -span * 0.08;
    }
    if hi < 0.0 && -hi < span * 0.35 {
        hi = span * 0.08;
    }

    (lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::math_eval::{
        evaluate_field_ending_with_equals, evaluate_math_expression,
    };

    #[test]
    fn solves_linear_quadratic_cubic_transcendental_and_linear_systems() {
        assert!(is_solvable_math_equation("$2x + 5 = 11$"));
        assert!(is_solvable_math_equation("$x^2 - 5x + 6 = 0$"));
        assert!(is_solvable_math_equation("$\\sin(x) = 0.5$"));
        assert!(is_solvable_math_equation("x + y = 5; 2x - y = 1"));
        assert!(is_solvable_math_equation(
            "\\begin{cases} x + y = 5 \\\\ 2x - y = 1 \\end{cases}"
        ));
        // Already solved, function definitions, or trailing `=` are NOT flagged for `[= Solve]`
        assert!(!is_solvable_math_equation("x = 3"));
        assert!(!is_solvable_math_equation("y = x^2 - 2"));
        assert!(!is_solvable_math_equation("f(x) = x^2 - 2"));
        assert!(!is_solvable_math_equation("2 + 3 ="));
        assert!(!is_solvable_math_equation("$x^2 - 5x + 6 = 0 \\implies x = 2,\\; 3$"));

        // Exact linear & quadratic
        assert_eq!(solve_math_equation("2x + 5 = 11").unwrap(), "x = 3");
        assert_eq!(solve_math_equation("x^2 - 5x + 6 = 0").unwrap(), "x = 2,\\; 3");
        assert_eq!(solve_math_equation("x^2 - 2x - 1 = 0").unwrap(), "x = 1 \\pm \\sqrt{2}");
        assert_eq!(solve_math_equation("x^2 + 1 = 0").unwrap(), "x = \\pm i");
        assert_eq!(
            solve_math_equation("x^3 - 6x^2 + 11x - 6 = 0").unwrap(),
            "x = 1,\\; 2,\\; 3"
        );
        // `solve(...) =` via `evaluate_field_ending_with_equals` & `solve_field_equation`
        assert_eq!(
            evaluate_field_ending_with_equals("solve(x^2 - 5x + 6 = 0) =").unwrap(),
            "solve(x^2 - 5x + 6 = 0) = x = 2,\\; 3"
        );
        assert_eq!(
            solve_field_equation("$x^2 - 5x + 6 = 0$").unwrap(),
            "$x^2 - 5x + 6 = 0 \\implies x = 2,\\; 3$"
        );

        // Transcendental equations via Brent + Newton
        let sin_sol = solve_math_equation("\\sin(x) = 0.5").unwrap();
        assert!(
            sin_sol.contains("\\frac{\\pi}{6}"),
            "expected pi/6 in sin(x)=0.5 solution, got {sin_sol}"
        );
        let exp_sol = solve_math_equation("e^x = 5").unwrap();
        assert!(
            exp_sol.contains("1.60943"),
            "expected ln(5)≈1.609438, got {exp_sol}"
        );
        let ln_sol = solve_math_equation("\\ln(x) = 2").unwrap();
        assert!(
            ln_sol.contains("7.38905"),
            "expected e^2≈7.389056, got {ln_sol}"
        );

        // 2x2 & 3x3 linear systems (semicolon and \begin{cases})
        assert_eq!(
            solve_math_equation("x + y = 5; 2x - y = 1").unwrap(),
            "x = 2,\\; y = 3"
        );
        assert_eq!(
            solve_math_equation("\\begin{cases} x + y = 5 \\\\ 2x - y = 1 \\end{cases}").unwrap(),
            "x = 2,\\; y = 3"
        );
        assert_eq!(
            solve_math_equation("x + y + z = 6; 2x - y + z = 3; x + 2y - z = 2").unwrap(),
            "x = 1,\\; y = 2,\\; z = 3"
        );
    }

    #[test]
    fn expands_factors_simplifies_and_combines_like_terms() {
        assert_eq!(
            evaluate_math_expression("expand((x + 2)^3)").unwrap(),
            "x^3 + 6x^2 + 12x + 8"
        );
        assert_eq!(
            evaluate_math_expression("factor(x^2 - 5x + 6)").unwrap(),
            "(x - 2)(x - 3)"
        );
        assert_eq!(
            evaluate_math_expression("factor(x^2 - 9)").unwrap(),
            "(x - 3)(x + 3)"
        );
        assert_eq!(
            evaluate_math_expression("factor(2x^2 + 5x + 2)").unwrap(),
            "(2x + 1)(x + 2)"
        );
        assert_eq!(
            evaluate_math_expression("simplify(\\frac{x^2 - 1}{x - 1})").unwrap(),
            "x + 1"
        );
        assert_eq!(
            evaluate_math_expression("3x^2 + 2x - x^2 + 5x").unwrap(),
            "2x^2 + 7x"
        );
    }

    #[test]
    fn evaluates_matrices_det_inverse_transpose_and_trace() {
        assert_eq!(
            evaluate_math_expression(
                "\\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix} + \\begin{pmatrix} 5 & 6 \\\\ 7 & 8 \\end{pmatrix}"
            )
            .unwrap(),
            "\\begin{pmatrix} 6 & 8 \\\\ 10 & 12 \\end{pmatrix}"
        );
        assert_eq!(
            evaluate_math_expression(
                "\\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix} \\cdot \\begin{pmatrix} 2 & 0 \\\\ 1 & 3 \\end{pmatrix}"
            )
            .unwrap(),
            "\\begin{pmatrix} 4 & 6 \\\\ 10 & 12 \\end{pmatrix}"
        );
        assert_eq!(
            evaluate_math_expression(
                "\\begin{pmatrix} 1 & 2 & 3 \\\\ 4 & 5 & 6 \\end{pmatrix}^T"
            )
            .unwrap(),
            "\\begin{pmatrix} 1 & 4 \\\\ 2 & 5 \\\\ 3 & 6 \\end{pmatrix}"
        );
        assert_eq!(
            evaluate_math_expression("\\begin{vmatrix} 3 & 1 \\\\ 2 & 5 \\end{vmatrix}").unwrap(),
            "13"
        );
        assert_eq!(
            evaluate_math_expression("\\det(\\begin{bmatrix} 1 & 2 \\\\ 3 & 4 \\end{bmatrix})")
                .unwrap(),
            "-2"
        );
        assert_eq!(
            evaluate_math_expression("\\begin{pmatrix} 4 & 7 \\\\ 2 & 6 \\end{pmatrix}^{-1}")
                .unwrap(),
            "\\begin{pmatrix} \\frac{3}{5} & -\\frac{7}{10} \\\\ -\\frac{1}{5} & \\frac{2}{5} \\end{pmatrix}"
        );
        assert_eq!(
            evaluate_math_expression(
                "\\operatorname{tr}(\\begin{pmatrix} 2 & 9 \\\\ 1 & 7 \\end{pmatrix})"
            )
            .unwrap(),
            "9"
        );
        assert!(evaluate_math_expression("\\begin{pmatrix} 1 & 2 \\\\ 2 & 4 \\end{pmatrix}^{-1}").is_err());
    }

    #[test]
    fn evaluates_physical_units_conversions_and_rejects_mismatches() {
        assert_eq!(
            evaluate_math_expression("10\\text{ kg} \\cdot 9.81\\text{ m/s}^2").unwrap(),
            "98.1\\text{ N}"
        );
        assert_eq!(
            evaluate_math_expression("2\\text{ A} \\cdot 5\\text{ }\\Omega").unwrap(),
            "10\\text{ V}"
        );
        assert_eq!(
            evaluate_math_expression("5\\text{ km} / 20\\text{ min}").unwrap(),
            "4.166667\\text{ m/s}"
        );
        assert_eq!(
            evaluate_math_expression("5 km / 20 min").unwrap(),
            "4.166667\\text{ m/s}"
        );
        assert_eq!(
            evaluate_math_expression("100 km/h in m/s").unwrap(),
            "27.777778\\text{ m/s}"
        );
        assert_eq!(
            evaluate_math_expression("5 km \\to m").unwrap(),
            "5000\\text{ m}"
        );
        assert_eq!(
            evaluate_math_expression("10 N * 5 m").unwrap(),
            "50\\text{ J}"
        );
        assert_eq!(
            evaluate_math_expression("100 J / 5 s").unwrap(),
            "20\\text{ W}"
        );
        assert_eq!(
            evaluate_math_expression("12 V / 3 A").unwrap(),
            "4\\text{ }\\Omega"
        );
        // Dimensional mismatch MUST return an error, never a bogus scalar!
        let err = evaluate_math_expression("5 m + 3 s").unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("dimensional mismatch"),
            "expected dimensional mismatch error, got {err}"
        );
    }

    #[test]
    fn parses_plottable_expressions_and_splits_vertical_asymptotes() {
        assert!(is_plottable_math_expression("$y = x^2 - 2$"));
        assert!(is_plottable_math_expression("$f(x) = x^2 - 2; g(x) = x$"));
        assert!(is_plottable_math_expression("\\sin(x)"));
        assert!(is_plottable_math_expression("x^3 - 3x [-4, 4]"));
        assert!(!is_plottable_math_expression("2 + 3 ="));
        assert!(!is_plottable_math_expression("x^2 - 5x + 6 = 0"));
        assert!(!is_plottable_math_expression("5 km / 20 min"));

        let parsed = parse_plot_expressions("f(x) = x^2 - 2; g(x) = x [-5, 5]").unwrap();
        assert_eq!(parsed.curves.len(), 2);
        assert_eq!(parsed.inline_domain, Some((-5.0, 5.0)));

        // Discontinuity guard on `1/x`: MUST split across x = 0 into >= 2 separate branches
        // with NO segment jumping across x = 0 from negative y to positive y!
        let (curves, ymin, ymax) =
            sample_plot_curves("y = \\frac{1}{x}", -5.0, 5.0, None, None, 240).unwrap();
        assert_eq!(curves.len(), 1);
        assert!(
            curves[0].segments.len() >= 2,
            "1/x must split across vertical asymptote x=0, got {} segment(s)",
            curves[0].segments.len()
        );
        assert!(ymin > -30.0 && ymax < 30.0, "auto y-range should stay bounded: [{ymin}, {ymax}]");
        for seg in &curves[0].segments {
            for w in seg.windows(2) {
                assert!(
                    !(w[0].0 < 0.0 && w[1].0 > 0.0),
                    "no segment may cross x=0 asymptote of 1/x!"
                );
            }
        }

        // Discontinuity guard on `\tan(x)` over [-4, 4]: splits across -pi/2 and +pi/2 (>= 3 branches)
        let (tan_curves, _, _) =
            sample_plot_curves("\\tan(x)", -4.0, 4.0, Some(-6.0), Some(6.0), 300).unwrap();
        assert!(
            tan_curves[0].segments.len() >= 3,
            "tan(x) on [-4, 4] should have >= 3 branches, got {}",
            tan_curves[0].segments.len()
        );
    }
}
