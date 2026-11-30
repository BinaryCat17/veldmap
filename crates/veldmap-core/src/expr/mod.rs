//! Bounded stack-machine [`BandExpr`] AST, bytecode compiler, and native-`f64`
//! evaluator.
//!
//! Replaces closed `BandMathFormula` enums with a pure, `serde`-free,
//! allocation-free-at-eval-time expression engine strictly bounded to:
//! - `<= 4` input bands for single-epoch evaluation (`MAX_EXPR_BANDS_SINGLE`)
//! - `<= 3` input bands for dual-epoch temporal diffing (`MAX_EXPR_BANDS_DIFF`)
//! - `<= 32` stack-machine instructions packed as `8 × vec4<u32>`
//! - `<= 16` constants packed as `4 × vec4<f32>` (with exact `f64` constants
//!   retained on CPU for zoom-invariant native-`f64` cursor/analytics/export)
//! - `<= 8` operand stack slots (`MAX_VM_STACK`)
//!
//! Both CPU (`CompiledBandExpr::eval_f64`) and WGSL (`band_math_common.wgsl`)
//! execute the exact same bytecode with identical `NaN`-safe semantics.

use std::fmt;

/// Maximum input bands for a single-epoch [`BandExpr`] (honors `wgpu`
/// `downlevel_defaults()` `max_color_attachments == 4`).
pub const MAX_EXPR_BANDS_SINGLE: usize = 4;

/// Maximum input bands for a dual-epoch diffable [`BandExpr`] (`N + 1 <= 4`
/// `R32Float` scratch targets).
pub const MAX_EXPR_BANDS_DIFF: usize = 3;

/// Maximum compiled stack-machine instructions (`8 × vec4<u32>`).
pub const MAX_VM_OPS: usize = 32;

/// Number of `vec4<u32>` uniform slots storing compiled instructions.
pub const VM_OP_VEC4_COUNT: usize = MAX_VM_OPS / 4;

/// Maximum unique constants in a compiled expression (`4 × vec4<f32>`).
pub const MAX_VM_CONSTS: usize = 16;

/// Number of `vec4<f32>` uniform slots storing compiled constants.
pub const VM_CONST_VEC4_COUNT: usize = MAX_VM_CONSTS / 4;

/// Maximum operand stack depth during VM execution.
pub const MAX_VM_STACK: usize = 8;

/// Denominator magnitude threshold below which division yields quiet `NaN`
/// (matching both WGSL and CPU evaluators).
pub const EXPR_DIV_EPS: f64 = 1e-6;

/// Stack-machine opcodes shared identically with `band_math_common.wgsl`.
pub mod op {
    /// Push input band `arg` (`0..4`).
    pub const PUSH_BAND: u32 = 1;
    /// Push constant `consts[arg]` (`0..16`).
    pub const PUSH_CONST: u32 = 2;
    /// Unary negation: `-x`.
    pub const NEG: u32 = 3;
    /// Unary absolute value: `abs(x)`.
    pub const ABS: u32 = 4;
    /// Unary square root: `sqrt(x)` (`NaN` when `x < 0`).
    pub const SQRT: u32 = 5;
    /// Natural logarithm: `ln(x)` (`NaN` when `x <= 0`).
    pub const LN: u32 = 6;
    /// Base-10 logarithm: `log10(x)` (`NaN` when `x <= 0`).
    pub const LOG10: u32 = 7;
    /// Binary addition: `a + b`.
    pub const ADD: u32 = 8;
    /// Binary subtraction: `a - b`.
    pub const SUB: u32 = 9;
    /// Binary multiplication: `a * b`.
    pub const MUL: u32 = 10;
    /// Guarded binary division: `a / b` (`NaN` when `|b| < EXPR_DIV_EPS`).
    pub const DIV: u32 = 11;
    /// `NaN`-propagating binary minimum: `min(a, b)`.
    pub const MIN: u32 = 12;
    /// `NaN`-propagating binary maximum: `max(a, b)`.
    pub const MAX: u32 = 13;
    /// `NaN`-propagating ternary clamp: `clamp(x, lo, hi)`.
    pub const CLAMP: u32 = 14;
    /// Guarded binary power: `pow(base, exp)` (`NaN` when `base < 0`).
    pub const POW: u32 = 15;

    /// Pack `(opcode, arg)` into a single `u32` VM instruction word.
    #[must_use]
    pub const fn encode(opcode: u32, arg: u32) -> u32 {
        (opcode & 0xFF) | (arg << 8)
    }

    /// Decode `(opcode, arg)` from a `u32` VM instruction word.
    #[must_use]
    pub const fn decode(inst: u32) -> (u32, u32) {
        (inst & 0xFF, inst >> 8)
    }
}

/// Sign convention for dual-epoch temporal scalar differencing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

    /// Short human-readable formula suffix (`"B - A"` or `"A - B"`).
    #[must_use]
    pub const fn short_formula(self) -> &'static str {
        match self {
            Self::PostMinusPre => "B - A",
            Self::PreMinusPost => "A - B",
        }
    }

    /// Format a signed epoch label pair (`"{b} - {a}"` or `"{a} - {b}"`).
    #[must_use]
    pub fn format_epoch_diff(self, label_a: &str, label_b: &str) -> String {
        match self {
            Self::PostMinusPre => format!("{label_b} \u{2212} {label_a}"),
            Self::PreMinusPost => format!("{label_a} \u{2212} {label_b}"),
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

    /// Compile and validate this AST into a bounded [`CompiledBandExpr`].
    pub fn compile(&self) -> Result<CompiledBandExpr, BandExprError> {
        let mut compiler = Compiler {
            ops: [0; MAX_VM_OPS],
            op_len: 0,
            consts_f64: [0.0; MAX_VM_CONSTS],
            const_len: 0,
            stack_depth: 0,
            max_stack_depth: 0,
            max_band: None,
        };
        compiler.emit(self)?;
        debug_assert_eq!(compiler.stack_depth, 1);
        let required_bands = compiler.max_band.map_or(1, |idx| usize::from(idx) + 1);
        Ok(CompiledBandExpr {
            ops: compiler.ops,
            op_len: compiler.op_len as u32,
            consts_f64: compiler.consts_f64,
            const_len: compiler.const_len as u32,
            required_bands: required_bands as u8,
        })
    }

    /// Compile and also enforce `required_bands <= MAX_EXPR_BANDS_DIFF`.
    pub fn compile_diffable(&self) -> Result<CompiledBandExpr, BandExprError> {
        let compiled = self.compile()?;
        if !compiled.is_diffable() {
            return Err(BandExprError::NotDiffable {
                required_bands: compiled.required_bands(),
                max_diff: MAX_EXPR_BANDS_DIFF,
            });
        }
        Ok(compiled)
    }

    /// Parse a user-entered formula string such as `"(b0 - b1) / (b0 + b1)"`,
    /// `"nd(b0, b1)"`, or `"2.5 * (b0 - b1) / (b0 + 6 * b1 - 7.5 * b2 + 1)"`.
    pub fn parse(input: &str) -> Result<Self, BandExprError> {
        let tokens = tokenize(input)?;
        if tokens.is_empty() {
            return Err(BandExprError::Parse("empty expression".to_owned()));
        }
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
        };
        let expr = parser.parse_add_sub()?;
        if parser.pos < parser.tokens.len() {
            return Err(BandExprError::Parse(format!(
                "unexpected trailing token `{}`",
                parser.tokens[parser.pos].describe()
            )));
        }
        // Validate bounds immediately so parsed expressions are always compilable.
        expr.compile()?;
        Ok(expr)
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

fn format_const(v: f64) -> String {
    if v == 0.0 {
        return "0".to_owned();
    }
    let s = format!("{v}");
    s
}

/// Validated, bounded stack-machine bytecode compiled from a [`BandExpr`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompiledBandExpr {
    ops: [u32; MAX_VM_OPS],
    op_len: u32,
    consts_f64: [f64; MAX_VM_CONSTS],
    const_len: u32,
    required_bands: u8,
}

impl CompiledBandExpr {
    /// Pre-compiled identity expression (`b0`), guaranteed valid with zero fallibility.
    #[must_use]
    pub const fn single_band() -> Self {
        let mut ops = [0u32; MAX_VM_OPS];
        ops[0] = op::encode(op::PUSH_BAND, 0);
        Self {
            ops,
            op_len: 1,
            consts_f64: [0.0; MAX_VM_CONSTS],
            const_len: 0,
            required_bands: 1,
        }
    }

    /// Compiled instruction words (`0..op_len`).
    #[must_use]
    pub fn ops(&self) -> &[u32] {
        &self.ops[..self.op_len as usize]
    }

    /// Number of valid instructions.
    #[must_use]
    pub const fn op_len(&self) -> u32 {
        self.op_len
    }

    /// Number of valid constants.
    #[must_use]
    pub const fn const_len(&self) -> u32 {
        self.const_len
    }

    /// Number of required input band slots (`1..=MAX_EXPR_BANDS_SINGLE`).
    #[must_use]
    pub const fn required_bands(&self) -> usize {
        self.required_bands as usize
    }

    /// Whether this compiled expression fits dual-epoch scalar diffing (`<= 3` bands).
    #[must_use]
    pub const fn is_diffable(&self) -> bool {
        (self.required_bands as usize) <= MAX_EXPR_BANDS_DIFF
    }

    /// Pack instructions into `[[u32; 4]; 8]` matching WGSL `array<vec4<u32>, 8>`
    /// 16-byte uniform array stride rules.
    #[must_use]
    pub fn packed_ops_vec4(&self) -> [[u32; 4]; VM_OP_VEC4_COUNT] {
        let mut out = [[0u32; 4]; VM_OP_VEC4_COUNT];
        for (i, &inst) in self.ops.iter().enumerate() {
            out[i / 4][i % 4] = inst;
        }
        out
    }

    /// Pack constants into `[[f32; 4]; 4]` matching WGSL `array<vec4<f32>, 4>`
    /// 16-byte uniform array stride rules.
    #[must_use]
    pub fn packed_consts_vec4(&self) -> [[f32; 4]; VM_CONST_VEC4_COUNT] {
        let mut out = [[0.0f32; 4]; VM_CONST_VEC4_COUNT];
        for (i, &c) in self.consts_f64.iter().enumerate() {
            out[i / 4][i % 4] = c as f32;
        }
        out
    }

    /// Evaluate this compiled bytecode in native `f64` precision on `bands`.
    ///
    /// Returns `f64::NAN` if any referenced input band is missing or non-finite,
    /// or if a guarded domain error occurs (division by `< EXPR_DIV_EPS`,
    /// `sqrt(< 0)`, `ln/log10(<= 0)`, `pow(< 0, _)`).
    #[must_use]
    pub fn eval_f64(&self, bands: &[f64]) -> f64 {
        let mut stack = [0.0f64; MAX_VM_STACK];
        let mut sp: usize = 0;

        for &inst in self.ops() {
            let (opcode, arg) = op::decode(inst);
            match opcode {
                op::PUSH_BAND => {
                    let idx = arg as usize;
                    let Some(&v) = bands.get(idx) else {
                        return f64::NAN;
                    };
                    if !v.is_finite() || sp >= MAX_VM_STACK {
                        return f64::NAN;
                    }
                    stack[sp] = v;
                    sp += 1;
                }
                op::PUSH_CONST => {
                    let idx = arg as usize;
                    if idx >= MAX_VM_CONSTS || sp >= MAX_VM_STACK {
                        return f64::NAN;
                    }
                    stack[sp] = self.consts_f64[idx];
                    sp += 1;
                }
                op::NEG => {
                    if sp < 1 {
                        return f64::NAN;
                    }
                    stack[sp - 1] = -stack[sp - 1];
                }
                op::ABS => {
                    if sp < 1 {
                        return f64::NAN;
                    }
                    stack[sp - 1] = stack[sp - 1].abs();
                }
                op::SQRT => {
                    if sp < 1 {
                        return f64::NAN;
                    }
                    let x = stack[sp - 1];
                    if !x.is_finite() || x < 0.0 {
                        return f64::NAN;
                    }
                    stack[sp - 1] = x.sqrt();
                }
                op::LN => {
                    if sp < 1 {
                        return f64::NAN;
                    }
                    let x = stack[sp - 1];
                    if !x.is_finite() || x <= 0.0 {
                        return f64::NAN;
                    }
                    stack[sp - 1] = x.ln();
                }
                op::LOG10 => {
                    if sp < 1 {
                        return f64::NAN;
                    }
                    let x = stack[sp - 1];
                    if !x.is_finite() || x <= 0.0 {
                        return f64::NAN;
                    }
                    stack[sp - 1] = x.log10();
                }
                op::ADD | op::SUB | op::MUL | op::DIV | op::MIN | op::MAX | op::POW => {
                    if sp < 2 {
                        return f64::NAN;
                    }
                    let b = stack[sp - 1];
                    let a = stack[sp - 2];
                    sp -= 1;
                    if !a.is_finite() || !b.is_finite() {
                        return f64::NAN;
                    }
                    let res = match opcode {
                        op::ADD => a + b,
                        op::SUB => a - b,
                        op::MUL => a * b,
                        op::DIV => {
                            if b.abs() < EXPR_DIV_EPS {
                                return f64::NAN;
                            }
                            a / b
                        }
                        op::MIN => a.min(b),
                        op::MAX => a.max(b),
                        op::POW => {
                            if a < 0.0 || (a == 0.0 && b <= 0.0) {
                                return f64::NAN;
                            }
                            a.powf(b)
                        }
                        _ => unreachable!(),
                    };
                    if !res.is_finite() {
                        return f64::NAN;
                    }
                    stack[sp - 1] = res;
                }
                op::CLAMP => {
                    if sp < 3 {
                        return f64::NAN;
                    }
                    let hi = stack[sp - 1];
                    let lo = stack[sp - 2];
                    let x = stack[sp - 3];
                    sp -= 2;
                    if !x.is_finite() || !lo.is_finite() || !hi.is_finite() || lo > hi {
                        return f64::NAN;
                    }
                    stack[sp - 1] = x.clamp(lo, hi);
                }
                _ => return f64::NAN,
            }
        }

        if sp == 1 && stack[0].is_finite() {
            stack[0]
        } else {
            f64::NAN
        }
    }
}

struct Compiler {
    ops: [u32; MAX_VM_OPS],
    op_len: usize,
    consts_f64: [f64; MAX_VM_CONSTS],
    const_len: usize,
    stack_depth: usize,
    max_stack_depth: usize,
    max_band: Option<u8>,
}

impl Compiler {
    fn push_op(
        &mut self,
        inst: u32,
        delta_pop: usize,
        delta_push: usize,
    ) -> Result<(), BandExprError> {
        if self.op_len >= MAX_VM_OPS {
            return Err(BandExprError::TooManyInstructions {
                count: self.op_len + 1,
                max: MAX_VM_OPS,
            });
        }
        self.stack_depth = self.stack_depth.saturating_sub(delta_pop) + delta_push;
        if self.stack_depth > MAX_VM_STACK {
            return Err(BandExprError::StackOverflow {
                depth: self.stack_depth,
                max: MAX_VM_STACK,
            });
        }
        self.max_stack_depth = self.max_stack_depth.max(self.stack_depth);
        self.ops[self.op_len] = inst;
        self.op_len += 1;
        Ok(())
    }

    fn intern_const(&mut self, value: f64) -> Result<u32, BandExprError> {
        if !value.is_finite() {
            return Err(BandExprError::NonFiniteConstant);
        }
        let bits = value.to_bits();
        for i in 0..self.const_len {
            if self.consts_f64[i].to_bits() == bits {
                return Ok(i as u32);
            }
        }
        if self.const_len >= MAX_VM_CONSTS {
            return Err(BandExprError::TooManyConstants {
                count: self.const_len + 1,
                max: MAX_VM_CONSTS,
            });
        }
        let idx = self.const_len as u32;
        self.consts_f64[self.const_len] = value;
        self.const_len += 1;
        Ok(idx)
    }

    fn emit(&mut self, expr: &BandExpr) -> Result<(), BandExprError> {
        match expr {
            BandExpr::Band(idx) => {
                if usize::from(*idx) >= MAX_EXPR_BANDS_SINGLE {
                    return Err(BandExprError::BandIndexOutOfRange {
                        index: *idx,
                        max_bands: MAX_EXPR_BANDS_SINGLE,
                    });
                }
                self.max_band = Some(self.max_band.map_or(*idx, |cur| cur.max(*idx)));
                self.push_op(op::encode(op::PUSH_BAND, u32::from(*idx)), 0, 1)
            }
            BandExpr::Const(v) => {
                let cidx = self.intern_const(*v)?;
                self.push_op(op::encode(op::PUSH_CONST, cidx), 0, 1)
            }
            BandExpr::Unary { op, expr } => {
                self.emit(expr)?;
                self.push_op(op::encode(op.opcode(), 0), 1, 1)
            }
            BandExpr::Binary { op, lhs, rhs } => {
                self.emit(lhs)?;
                self.emit(rhs)?;
                self.push_op(op::encode(op.opcode(), 0), 2, 1)
            }
            BandExpr::Clamp { expr, lo, hi } => {
                self.emit(expr)?;
                self.emit(lo)?;
                self.emit(hi)?;
                self.push_op(op::encode(op::CLAMP, 0), 3, 1)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recursive-descent expression parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Comma,
}

impl Token {
    fn describe(&self) -> String {
        match self {
            Self::Number(v) => format!("{v}"),
            Self::Ident(s) => s.clone(),
            Self::Plus => "+".to_owned(),
            Self::Minus => "-".to_owned(),
            Self::Star => "*".to_owned(),
            Self::Slash => "/".to_owned(),
            Self::Caret => "^".to_owned(),
            Self::LParen => "(".to_owned(),
            Self::RParen => ")".to_owned(),
            Self::Comma => ",".to_owned(),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Token>, BandExprError> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                out.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                out.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                out.push(Token::Star);
                i += 1;
            }
            b'/' => {
                out.push(Token::Slash);
                i += 1;
            }
            b'^' => {
                out.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            b')' => {
                out.push(Token::RParen);
                i += 1;
            }
            b',' => {
                out.push(Token::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let slice = &input[start..i];
                let num: f64 = slice
                    .parse()
                    .map_err(|_| BandExprError::Parse(format!("invalid number `{slice}`")))?;
                if !num.is_finite() {
                    return Err(BandExprError::NonFiniteConstant);
                }
                out.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => {
                return Err(BandExprError::Parse(format!(
                    "unexpected character `{}` at byte {i}",
                    input[i..].chars().next().unwrap_or('?')
                )));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &Token) -> Result<(), BandExprError> {
        match self.next() {
            Some(tok) if tok == expected => Ok(()),
            Some(tok) => Err(BandExprError::Parse(format!(
                "expected `{}`, found `{}`",
                expected.describe(),
                tok.describe()
            ))),
            None => Err(BandExprError::Parse(format!(
                "expected `{}`, reached end of expression",
                expected.describe()
            ))),
        }
    }

    fn parse_add_sub(&mut self) -> Result<BandExpr, BandExprError> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            match self.peek() {
                Some(Token::Plus) => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs = BandExpr::binary(BinaryOp::Add, lhs, rhs);
                }
                Some(Token::Minus) => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs = BandExpr::binary(BinaryOp::Sub, lhs, rhs);
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<BandExpr, BandExprError> {
        let mut lhs = self.parse_pow()?;
        loop {
            match self.peek() {
                Some(Token::Star) => {
                    self.next();
                    let rhs = self.parse_pow()?;
                    lhs = BandExpr::binary(BinaryOp::Mul, lhs, rhs);
                }
                Some(Token::Slash) => {
                    self.next();
                    let rhs = self.parse_pow()?;
                    lhs = BandExpr::binary(BinaryOp::Div, lhs, rhs);
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_pow(&mut self) -> Result<BandExpr, BandExprError> {
        let base = self.parse_unary()?;
        if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            let exp = self.parse_unary()?;
            Ok(BandExpr::binary(BinaryOp::Pow, base, exp))
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self) -> Result<BandExpr, BandExprError> {
        match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(Token::Minus) => {
                self.next();
                let inner = self.parse_unary()?;
                if let BandExpr::Const(v) = inner {
                    Ok(BandExpr::Const(-v))
                } else {
                    Ok(BandExpr::unary(UnaryOp::Neg, inner))
                }
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<BandExpr, BandExprError> {
        let Some(tok) = self.next() else {
            return Err(BandExprError::Parse(
                "unexpected end of expression".to_owned(),
            ));
        };
        match tok {
            Token::Number(v) => Ok(BandExpr::Const(*v)),
            Token::LParen => {
                let inner = self.parse_add_sub()?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Token::Ident(name) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.parse_call(name)
                } else {
                    parse_band_ident(name)
                }
            }
            other => Err(BandExprError::Parse(format!(
                "unexpected token `{}`",
                other.describe()
            ))),
        }
    }

    fn parse_call(&mut self, name: &str) -> Result<BandExpr, BandExprError> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        if !matches!(self.peek(), Some(Token::RParen)) {
            loop {
                args.push(self.parse_add_sub()?);
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;

        let take1 = |mut v: Vec<BandExpr>| -> Result<BandExpr, BandExprError> {
            if v.len() == 1 {
                Ok(v.remove(0))
            } else {
                Err(BandExprError::Parse(format!(
                    "`{name}` expects 1 argument, got {}",
                    v.len()
                )))
            }
        };
        let take2 = |mut v: Vec<BandExpr>| -> Result<(BandExpr, BandExpr), BandExprError> {
            if v.len() == 2 {
                let b = v.remove(1);
                let a = v.remove(0);
                Ok((a, b))
            } else {
                Err(BandExprError::Parse(format!(
                    "`{name}` expects 2 arguments, got {}",
                    v.len()
                )))
            }
        };

        match name {
            "abs" => Ok(BandExpr::unary(UnaryOp::Abs, take1(args)?)),
            "sqrt" => Ok(BandExpr::unary(UnaryOp::Sqrt, take1(args)?)),
            "ln" => Ok(BandExpr::unary(UnaryOp::Ln, take1(args)?)),
            "log10" => Ok(BandExpr::unary(UnaryOp::Log10, take1(args)?)),
            "min" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Min, a, b))
            }
            "max" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Max, a, b))
            }
            "pow" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Pow, a, b))
            }
            "nd" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(
                    BinaryOp::Div,
                    BandExpr::binary(BinaryOp::Sub, a.clone(), b.clone()),
                    BandExpr::binary(BinaryOp::Add, a, b),
                ))
            }
            "clamp" => {
                if args.len() != 3 {
                    return Err(BandExprError::Parse(format!(
                        "`clamp` expects 3 arguments, got {}",
                        args.len()
                    )));
                }
                let hi = args.remove(2);
                let lo = args.remove(1);
                let x = args.remove(0);
                Ok(BandExpr::clamp(x, lo, hi))
            }
            _ => Err(BandExprError::Parse(format!("unknown function `{name}`"))),
        }
    }
}

fn parse_band_ident(ident: &str) -> Result<BandExpr, BandExprError> {
    let digits = ident
        .strip_prefix("band")
        .or_else(|| ident.strip_prefix('b'))
        .ok_or_else(|| {
            BandExprError::Parse(format!("unknown identifier `{ident}` (expected b0..b3)"))
        })?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BandExprError::Parse(format!(
            "unknown identifier `{ident}` (expected b0..b3)"
        )));
    }
    let idx: u8 = digits
        .parse()
        .map_err(|_| BandExprError::Parse(format!("band index out of range: `{ident}`")))?;
    if usize::from(idx) >= MAX_EXPR_BANDS_SINGLE {
        return Err(BandExprError::BandIndexOutOfRange {
            index: idx,
            max_bands: MAX_EXPR_BANDS_SINGLE,
        });
    }
    Ok(BandExpr::Band(idx))
}

#[cfg(test)]
#[path = "expr_tests.rs"]
mod tests;
