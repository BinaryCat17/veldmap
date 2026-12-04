//! Bounded stack-machine bytecode compiler and native-`f64` VM evaluator for
//! [`BandExpr`].

use super::ast::{BandExpr, BandExprError, BinaryOp};
use super::{
    EXPR_DIV_EPS, MAX_EXPR_BANDS_DIFF, MAX_EXPR_BANDS_SINGLE, MAX_VM_CONSTS, MAX_VM_OPS,
    MAX_VM_STACK, VM_CONST_VEC4_COUNT, VM_OP_VEC4_COUNT, op,
};

impl BandExpr {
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
                op::ADD | op::SUB | op::MUL | op::DIV | op::MIN | op::MAX | op::POW | op::NDIFF => {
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
                        op::NDIFF => {
                            let a_pos = a.max(0.0);
                            let b_pos = b.max(0.0);
                            let denom = a_pos + b_pos;
                            if denom < EXPR_DIV_EPS {
                                return f64::NAN;
                            }
                            (a_pos - b_pos) / denom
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
        for (i, c) in self.consts_f64[..self.const_len].iter().enumerate() {
            if c.to_bits() == bits {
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
                if *op == BinaryOp::Div
                    && let (
                        BandExpr::Binary {
                            op: BinaryOp::Sub,
                            lhs: sub_a,
                            rhs: sub_b,
                        },
                        BandExpr::Binary {
                            op: BinaryOp::Add,
                            lhs: add_lhs,
                            rhs: add_rhs,
                        },
                    ) = (lhs.as_ref(), rhs.as_ref())
                    && ((sub_a == add_lhs && sub_b == add_rhs)
                        || (sub_a == add_rhs && sub_b == add_lhs))
                {
                    self.emit(sub_a)?;
                    self.emit(sub_b)?;
                    return self.push_op(op::encode(op::NDIFF, 0), 2, 1);
                }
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
