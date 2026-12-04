//! Pure AST types, built-in spectral index constructors, unit-preservation
//! predicates, and canonical formula formatting for [`BandExpr`].

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{MAX_EXPR_BANDS_DIFF, op};

/// Sign convention for dual-epoch temporal scalar differencing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSign {
    /// Post minus Pre (`Epoch B - Epoch A`, e.g. `ΔNDVI`).
    #[default]
    PostMinusPre,
    /// Pre minus Post (`Epoch A - Epoch B`, e.g. USGS/EFFIS `dNBR`).
    PreMinusPost,
}

impl DiffSign {
    /// Apply this sign convention to `(epoch_a, epoch_b)` scalar values.
    #[must_use]
    pub fn apply(self, epoch_a: f64, epoch_b: f64) -> f64 {
        if !epoch_a.is_finite() || !epoch_b.is_finite() {
            return f64::NAN;
        }
        match self {
            Self::PostMinusPre => epoch_b - epoch_a,
            Self::PreMinusPost => epoch_a - epoch_b,
        }
    }

    /// Encode for GPU uniform consumption (`0 = PostMinusPre`, `1 = PreMinusPost`).
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::PostMinusPre => 0,
            Self::PreMinusPost => 1,
        }
    }
}

/// Unary mathematical operator in [`BandExpr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Neg,
    Abs,
    Sqrt,
    Ln,
    Log10,
}

impl UnaryOp {
    #[must_use]
    pub const fn opcode(self) -> u32 {
        match self {
            Self::Neg => op::NEG,
            Self::Abs => op::ABS,
            Self::Sqrt => op::SQRT,
            Self::Ln => op::LN,
            Self::Log10 => op::LOG10,
        }
    }

    #[must_use]
    pub const fn fn_name(self) -> &'static str {
        match self {
            Self::Neg => "-",
            Self::Abs => "abs",
            Self::Sqrt => "sqrt",
            Self::Ln => "ln",
            Self::Log10 => "log10",
        }
    }
}

/// Binary mathematical operator in [`BandExpr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Pow,
}

impl BinaryOp {
    #[must_use]
    pub const fn opcode(self) -> u32 {
        match self {
            Self::Add => op::ADD,
            Self::Sub => op::SUB,
            Self::Mul => op::MUL,
            Self::Div => op::DIV,
            Self::Min => op::MIN,
            Self::Max => op::MAX,
            Self::Pow => op::POW,
        }
    }
}

/// Pure AST for bounded scalar band math expressions.
#[derive(Clone, Debug, PartialEq)]
pub enum BandExpr {
    /// Reference to input band slot `0..MAX_EXPR_BANDS_SINGLE`.
    Band(u8),
    /// Finite numeric literal.
    Const(f64),
    /// Unary operation.
    Unary { op: UnaryOp, expr: Box<BandExpr> },
    /// Binary operation.
    Binary {
        op: BinaryOp,
        lhs: Box<BandExpr>,
        rhs: Box<BandExpr>,
    },
    /// Clamped value `clamp(expr, lo, hi)`.
    Clamp {
        expr: Box<BandExpr>,
        lo: Box<BandExpr>,
        hi: Box<BandExpr>,
    },
}

/// Validation / compilation error for [`BandExpr`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BandExprError {
    /// Band index exceeds `MAX_EXPR_BANDS_SINGLE - 1`.
    BandIndexOutOfRange { index: u8, max_bands: usize },
    /// Constant literal is NaN or infinite.
    NonFiniteConstant,
    /// Compiled bytecode exceeds `MAX_VM_OPS`.
    TooManyInstructions { count: usize, max: usize },
    /// Compiled constant table exceeds `MAX_VM_CONSTS`.
    TooManyConstants { count: usize, max: usize },
    /// Required operand stack depth exceeds `MAX_VM_STACK`.
    StackOverflow { depth: usize, max: usize },
    /// Expression uses `> MAX_EXPR_BANDS_DIFF` bands when diffability is required.
    NotDiffable {
        required_bands: usize,
        max_diff: usize,
    },
    /// Expression text could not be parsed.
    Parse(String),
}

impl fmt::Display for BandExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BandIndexOutOfRange { index, max_bands } => {
                write!(
                    f,
                    "band index b{index} exceeds maximum of {max_bands} bands"
                )
            }
            Self::NonFiniteConstant => write!(f, "expression contains a non-finite constant"),
            Self::TooManyInstructions { count, max } => {
                write!(f, "expression requires {count} VM ops (limit {max})")
            }
            Self::TooManyConstants { count, max } => {
                write!(f, "expression requires {count} constants (limit {max})")
            }
            Self::StackOverflow { depth, max } => {
                write!(f, "expression requires stack depth {depth} (limit {max})")
            }
            Self::NotDiffable {
                required_bands,
                max_diff,
            } => write!(
                f,
                "expression uses {required_bands} bands; dual-epoch diff supports at most {max_diff}"
            ),
            Self::Parse(msg) => write!(f, "invalid band expression: {msg}"),
        }
    }
}

impl std::error::Error for BandExprError {}

impl BandExpr {
    /// Single band passthrough (`b{idx}`).
    #[must_use]
    pub const fn band(idx: u8) -> Self {
        Self::Band(idx)
    }

    /// Finite constant literal.
    #[must_use]
    pub const fn constant(value: f64) -> Self {
        Self::Const(value)
    }

    /// Construct a unary expression.
    #[must_use]
    pub fn unary(op: UnaryOp, expr: Self) -> Self {
        Self::Unary {
            op,
            expr: Box::new(expr),
        }
    }

    /// Construct a binary expression.
    #[must_use]
    pub fn binary(op: BinaryOp, lhs: Self, rhs: Self) -> Self {
        Self::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }
    }

    /// Construct `clamp(expr, lo, hi)`.
    #[must_use]
    pub fn clamp(expr: Self, lo: Self, hi: Self) -> Self {
        Self::Clamp {
            expr: Box::new(expr),
            lo: Box::new(lo),
            hi: Box::new(hi),
        }
    }

    /// Normalized difference `(b{a} - b{b}) / (b{a} + b{b})`.
    ///
    /// Compiles to [`op::NDIFF`], clamping negative reflectance inputs to `0.0`
    /// so atmospheric-correction BOA offsets (e.g. Sentinel-2 Collection 1 L2A)
    /// stay bounded in `[-1, 1]` and yield `NaN` when both clamped operands sum
    /// below [`super::EXPR_DIV_EPS`].
    #[must_use]
    pub fn normalized_diff(a: u8, b: u8) -> Self {
        Self::binary(
            BinaryOp::Div,
            Self::binary(BinaryOp::Sub, Self::band(a), Self::band(b)),
            Self::binary(BinaryOp::Add, Self::band(a), Self::band(b)),
        )
    }

    /// Difference `b{a} - b{b}` (also used for `CHM = DSM - DEM`).
    #[must_use]
    pub fn difference(a: u8, b: u8) -> Self {
        Self::binary(BinaryOp::Sub, Self::band(a), Self::band(b))
    }

    /// Ratio `b{a} / b{b}`.
    #[must_use]
    pub fn ratio(a: u8, b: u8) -> Self {
        Self::binary(BinaryOp::Div, Self::band(a), Self::band(b))
    }

    /// Single-band passthrough `b0`.
    #[must_use]
    pub const fn single_band() -> Self {
        Self::Band(0)
    }

    /// Enhanced Vegetation Index:
    /// `2.5 * (b0 - b1) / (b0 + 6.0 * b1 - 7.5 * b2 + 1.0)` with `(b0=NIR, b1=Red, b2=Blue)`.
    #[must_use]
    pub fn evi() -> Self {
        let num = Self::binary(
            BinaryOp::Mul,
            Self::constant(2.5),
            Self::binary(BinaryOp::Sub, Self::band(0), Self::band(1)),
        );
        let denom = Self::binary(
            BinaryOp::Add,
            Self::binary(
                BinaryOp::Sub,
                Self::binary(
                    BinaryOp::Add,
                    Self::band(0),
                    Self::binary(BinaryOp::Mul, Self::constant(6.0), Self::band(1)),
                ),
                Self::binary(BinaryOp::Mul, Self::constant(7.5), Self::band(2)),
            ),
            Self::constant(1.0),
        );
        Self::binary(BinaryOp::Div, num, denom)
    }

    /// Soil-Adjusted Vegetation Index (`L = 0.5`):
    /// `1.5 * (b0 - b1) / (b0 + b1 + 0.5)` with `(b0=NIR, b1=Red)`.
    #[must_use]
    pub fn savi() -> Self {
        let num = Self::binary(
            BinaryOp::Mul,
            Self::constant(1.5),
            Self::binary(BinaryOp::Sub, Self::band(0), Self::band(1)),
        );
        let denom = Self::binary(
            BinaryOp::Add,
            Self::binary(BinaryOp::Add, Self::band(0), Self::band(1)),
            Self::constant(0.5),
        );
        Self::binary(BinaryOp::Div, num, denom)
    }

    /// Modified Soil-Adjusted Vegetation Index (MSAVI2):
    /// `(2 * b0 + 1 - sqrt(max((2 * b0 + 1)^2 - 8 * (b0 - b1), 0))) * 0.5`
    /// with `(b0=NIR, b1=Red)`.
    #[must_use]
    pub fn msavi() -> Self {
        let two_nir_plus_one = || {
            Self::binary(
                BinaryOp::Add,
                Self::binary(BinaryOp::Mul, Self::constant(2.0), Self::band(0)),
                Self::constant(1.0),
            )
        };
        let disc = Self::binary(
            BinaryOp::Sub,
            Self::binary(BinaryOp::Mul, two_nir_plus_one(), two_nir_plus_one()),
            Self::binary(
                BinaryOp::Mul,
                Self::constant(8.0),
                Self::binary(BinaryOp::Sub, Self::band(0), Self::band(1)),
            ),
        );
        let root = Self::unary(
            UnaryOp::Sqrt,
            Self::binary(BinaryOp::Max, disc, Self::constant(0.0)),
        );
        Self::binary(
            BinaryOp::Mul,
            Self::binary(BinaryOp::Sub, two_nir_plus_one(), root),
            Self::constant(0.5),
        )
    }

    /// SAR cross-pol ratio in dB: `10 * log10(b0 / b1)` (`b0=VV`, `b1=VH`).
    #[must_use]
    pub fn sar_ratio_db() -> Self {
        Self::binary(
            BinaryOp::Mul,
            Self::constant(10.0),
            Self::unary(UnaryOp::Log10, Self::ratio(0, 1)),
        )
    }

    /// Canopy Height Model: `b0 - b1` (`b0=DSM`, `b1=DEM`).
    #[must_use]
    pub fn chm() -> Self {
        Self::difference(0, 1)
    }

    /// Return the minimum number of input band slots (`1..=MAX_EXPR_BANDS_SINGLE`)
    /// required to evaluate this expression (highest referenced band index + 1,
    /// or `1` for constant-only expressions).
    #[must_use]
    pub fn required_bands(&self) -> usize {
        self.max_band_index().map_or(1, |idx| usize::from(idx) + 1)
    }

    /// Highest referenced band index, if any.
    #[must_use]
    pub fn max_band_index(&self) -> Option<u8> {
        match self {
            Self::Band(idx) => Some(*idx),
            Self::Const(_) => None,
            Self::Unary { expr, .. } => expr.max_band_index(),
            Self::Binary { lhs, rhs, .. } => match (lhs.max_band_index(), rhs.max_band_index()) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
            Self::Clamp { expr, lo, hi } => [
                expr.max_band_index(),
                lo.max_band_index(),
                hi.max_band_index(),
            ]
            .into_iter()
            .flatten()
            .max(),
        }
    }

    /// Return whether this expression can participate in dual-epoch temporal
    /// scalar differencing (`<= MAX_EXPR_BANDS_DIFF` bands).
    #[must_use]
    pub fn is_diffable(&self) -> bool {
        self.required_bands() <= MAX_EXPR_BANDS_DIFF
    }

    /// Return whether this expression preserves the physical unit of its input
    /// bands (single-band passthrough, linear offset, or same-unit difference
    /// such as `b0 - b1` / `CHM`).
    #[must_use]
    pub fn preserves_band_units(&self) -> bool {
        match self {
            Self::Band(_) => true,
            Self::Unary {
                op: UnaryOp::Neg | UnaryOp::Abs,
                expr,
            } => expr.preserves_band_units(),
            Self::Binary {
                op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Min | BinaryOp::Max,
                lhs,
                rhs,
            } => {
                (lhs.preserves_band_units() && rhs.preserves_band_units())
                    || (lhs.preserves_band_units() && matches!(rhs.as_ref(), Self::Const(_)))
                    || (rhs.preserves_band_units() && matches!(lhs.as_ref(), Self::Const(_)))
            }
            Self::Clamp { expr, lo, hi } => {
                expr.preserves_band_units()
                    && matches!(lo.as_ref(), Self::Const(_))
                    && matches!(hi.as_ref(), Self::Const(_))
            }
            _ => false,
        }
    }

    /// Format this expression with minimal parentheses.
    #[must_use]
    pub fn format_expr(&self) -> String {
        self.fmt_prec(0)
    }

    fn fmt_prec(&self, parent_prec: u8) -> String {
        match self {
            Self::Band(idx) => format!("b{idx}"),
            Self::Const(v) => format_const(*v),
            Self::Unary { op, expr } => match op {
                UnaryOp::Neg => {
                    let inner = expr.fmt_prec(3);
                    let s = format!("-{inner}");
                    if parent_prec > 3 { format!("({s})") } else { s }
                }
                _ => format!("{}({})", op.fn_name(), expr.fmt_prec(0)),
            },
            Self::Binary { op, lhs, rhs } => match op {
                BinaryOp::Min => format!("min({}, {})", lhs.fmt_prec(0), rhs.fmt_prec(0)),
                BinaryOp::Max => format!("max({}, {})", lhs.fmt_prec(0), rhs.fmt_prec(0)),
                BinaryOp::Pow => format!("pow({}, {})", lhs.fmt_prec(0), rhs.fmt_prec(0)),
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                    let (prec, sym, right_strict) = match op {
                        BinaryOp::Add => (1, "+", false),
                        BinaryOp::Sub => (1, "-", true),
                        BinaryOp::Mul => (2, "*", false),
                        BinaryOp::Div => (2, "/", true),
                        _ => unreachable!(),
                    };
                    let l = lhs.fmt_prec(prec);
                    let r = rhs.fmt_prec(if right_strict { prec + 1 } else { prec });
                    let s = format!("{l} {sym} {r}");
                    if prec < parent_prec {
                        format!("({s})")
                    } else {
                        s
                    }
                }
            },
            Self::Clamp { expr, lo, hi } => format!(
                "clamp({}, {}, {})",
                expr.fmt_prec(0),
                lo.fmt_prec(0),
                hi.fmt_prec(0)
            ),
        }
    }
}

impl fmt::Display for BandExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_expr())
    }
}

impl Serialize for BandExpr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.format_expr())
    }
}

impl<'de> Deserialize<'de> for BandExpr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

fn format_const(v: f64) -> String {
    if v == 0.0 {
        return "0".to_owned();
    }
    format!("{v}")
}
