//! Bounded stack-machine [`BandExpr`] AST, bytecode compiler, and native-`f64`
//! evaluator.
//!
//! Replaces closed `BandMathFormula` enums with a pure,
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

mod ast;
mod compiler;
mod parser;

pub use ast::{BandExpr, BandExprError, BinaryOp, DiffSign, UnaryOp};
pub use compiler::CompiledBandExpr;

/// Maximum input bands for a single-epoch [`BandExpr`] (bounded to the 4-slot
/// `R32Float` `ScratchTargetPool` MRT budget).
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
    /// Non-negative-clamped normalized difference:
    /// `(max(a, 0) - max(b, 0)) / (max(a, 0) + max(b, 0))`
    /// (`NaN` when `max(a, 0) + max(b, 0) < EXPR_DIV_EPS`).
    ///
    /// Guards negative atmospheric-correction BOA reflectance residuals
    /// (e.g., Sentinel-2 Collection 1 L2A `offset = -0.1`) so indices remain
    /// bounded in `[-1, 1]` instead of blowing up across zero.
    pub const NDIFF: u32 = 16;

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

#[cfg(test)]
#[path = "expr_tests.rs"]
mod tests;
