//! Bytecode data structures for the Drift Script VM

use std::sync::{Arc, Mutex};

use crate::promise::PromiseHandle;
use crate::value::{DriftFunction, DriftValue};

/// OpCode encoding: 4 bytes per instruction
/// - Byte 0: opcode discriminant
/// - Bytes 1-2: u16 operand (little-endian)
/// - Byte 3: sub-opcode (for BinaryOp/UnaryOp variants)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpCode {
    // Stack manipulation
    PushConst = 0,
    Pop = 1,
    Dup = 2,
    // Local variables
    LoadLocal = 3,
    StoreLocal = 4,
    // Upvalues
    LoadUpvalue = 5,
    StoreUpvalue = 6,
    CloseUpvalue = 7,
    // Globals
    LoadGlobal = 8,
    StoreGlobal = 9,
    // Control flow
    Jump = 10,
    JumpIfFalse = 11,
    JumpIfTrue = 12,
    // Calls
    Call = 13,
    Return = 14,
    // Exception handling
    Throw = 15,
    TryPush = 16,
    TryPop = 17,
    // Operators
    BinaryOp = 18,
    UnaryOp = 19,
    // Composite values
    NewArray = 20,
    NewObject = 21,
    GetMember = 22,
    SetMember = 23,
    GetIndex = 24,
    SetIndex = 25,
    // Closures
    NewFunction = 26,
    NewLambda = 27,
    // Async
    Await = 28,
    // Module-level init
    ModuleInit = 29,
    MergeObject = 30,
    MergeArray = 31,
    NewRegex = 32,
}

impl OpCode {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::PushConst),
            1 => Some(Self::Pop),
            2 => Some(Self::Dup),
            3 => Some(Self::LoadLocal),
            4 => Some(Self::StoreLocal),
            5 => Some(Self::LoadUpvalue),
            6 => Some(Self::StoreUpvalue),
            7 => Some(Self::CloseUpvalue),
            8 => Some(Self::LoadGlobal),
            9 => Some(Self::StoreGlobal),
            10 => Some(Self::Jump),
            11 => Some(Self::JumpIfFalse),
            12 => Some(Self::JumpIfTrue),
            13 => Some(Self::Call),
            14 => Some(Self::Return),
            15 => Some(Self::Throw),
            16 => Some(Self::TryPush),
            17 => Some(Self::TryPop),
            18 => Some(Self::BinaryOp),
            19 => Some(Self::UnaryOp),
            20 => Some(Self::NewArray),
            21 => Some(Self::NewObject),
            22 => Some(Self::GetMember),
            23 => Some(Self::SetMember),
            24 => Some(Self::GetIndex),
            25 => Some(Self::SetIndex),
            26 => Some(Self::NewFunction),
            27 => Some(Self::NewLambda),
            28 => Some(Self::Await),
            29 => Some(Self::ModuleInit),
            30 => Some(Self::MergeObject),
            31 => Some(Self::MergeArray),
            32 => Some(Self::NewRegex),
            _ => None,
        }
    }
}

/// Binary operation sub-codes (stored in byte 3 of BinaryOp instructions)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BinaryOpCode {
    Eq = 0,
    NotEq = 1,
    StrictEq = 2,
    StrictNotEq = 3,
    Lt = 4,
    Gt = 5,
    Lte = 6,
    Gte = 7,
    Add = 8,
    Sub = 9,
    Mul = 10,
    Div = 11,
    Rem = 12,
    Pow = 13,
    And = 14,
    Or = 15,
}

impl BinaryOpCode {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Eq),
            1 => Some(Self::NotEq),
            2 => Some(Self::StrictEq),
            3 => Some(Self::StrictNotEq),
            4 => Some(Self::Lt),
            5 => Some(Self::Gt),
            6 => Some(Self::Lte),
            7 => Some(Self::Gte),
            8 => Some(Self::Add),
            9 => Some(Self::Sub),
            10 => Some(Self::Mul),
            11 => Some(Self::Div),
            12 => Some(Self::Rem),
            13 => Some(Self::Pow),
            14 => Some(Self::And),
            15 => Some(Self::Or),
            _ => None,
        }
    }
}

/// Unary operation sub-codes (stored in byte 3 of UnaryOp instructions)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UnaryOpCode {
    Not = 0,
    Negate = 1,
    Plus = 2,
    Typeof = 3,
}

impl UnaryOpCode {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Not),
            1 => Some(Self::Negate),
            2 => Some(Self::Plus),
            3 => Some(Self::Typeof),
            _ => None,
        }
    }
}

/// Packed instruction: 4 bytes
/// ```text
/// | byte 0        | byte 1-2      | byte 3         |
/// | opcode        | operand (u16) | sub-op/sign-ext |
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instruction(pub u32);

impl Instruction {
    pub fn new(op: OpCode, operand: u16, sub_op: u8) -> Self {
        let packed = (op as u32) | ((operand as u32) << 8) | ((sub_op as u32) << 24);
        Self(packed)
    }

    pub fn new_no_op(op: OpCode) -> Self {
        Self(op as u32)
    }

    pub fn new_with_u16(op: OpCode, operand: u16) -> Self {
        Self::new(op, operand, 0)
    }

    pub fn new_jump(op: OpCode, offset: i16) -> Self {
        Self::new(op, offset as u16, 0)
    }

    pub fn opcode(&self) -> OpCode {
        OpCode::from_byte((self.0 & 0xFF) as u8).unwrap_or(OpCode::Return)
    }

    pub fn operand(&self) -> u16 {
        ((self.0 >> 8) & 0xFFFF) as u16
    }

    pub fn operand_signed(&self) -> i16 {
        self.operand() as i16
    }

    pub fn sub_op(&self) -> u8 {
        ((self.0 >> 24) & 0xFF) as u8
    }
}

/// A compiled chunk of bytecode for a function or module
#[derive(Default)]
pub struct Chunk {
    pub code: Vec<Instruction>,
    pub constants: Vec<DriftValue>,
    pub globals: Vec<String>,
    pub line_info: Vec<(usize, u32)>,
    pub local_count: u16,
    pub upvalue_count: u16,
    pub arg_count: u16,
}

impl Chunk {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write(&mut self, inst: Instruction, line: u32) {
        self.code.push(inst);
        if self.line_info.last().is_some_and(|(_, l)| *l == line) {
            return;
        }
        self.line_info.push((self.code.len() - 1, line));
    }

    pub fn add_constant(&mut self, value: DriftValue) -> u16 {
        for (i, existing) in self.constants.iter().enumerate() {
            if Self::values_eq(existing, &value) {
                return i as u16;
            }
        }
        let idx = self.constants.len();
        self.constants.push(value);
        idx as u16
    }

    pub fn add_global(&mut self, name: String) -> u16 {
        for (i, existing) in self.globals.iter().enumerate() {
            if existing == &name {
                return i as u16;
            }
        }
        let idx = self.globals.len();
        self.globals.push(name);
        idx as u16
    }

    fn values_eq(a: &DriftValue, b: &DriftValue) -> bool {
        match (a, b) {
            (DriftValue::Null, DriftValue::Null) => true,
            (DriftValue::Undefined, DriftValue::Undefined) => true,
            (DriftValue::Bool(x), DriftValue::Bool(y)) => x == y,
            (DriftValue::Number(x), DriftValue::Number(y)) => x.to_bits() == y.to_bits(),
            (DriftValue::String(x), DriftValue::String(y)) => x == y,
            _ => false,
        }
    }

    pub fn len(&self) -> usize {
        self.code.len()
    }

    pub fn is_empty(&self) -> bool {
        self.code.is_empty()
    }
}

impl std::fmt::Debug for Chunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chunk")
            .field("instructions", &self.code.len())
            .field("constants", &self.constants.len())
            .field("globals", &self.globals.len())
            .field("locals", &self.local_count)
            .field("upvalues", &self.upvalue_count)
            .finish()
    }
}

/// A stack frame for an executing function
pub struct CallFrame {
    pub chunk: Arc<Chunk>,
    pub ip: usize,
    pub stack_start: usize,
    pub upvalues: Vec<Arc<Mutex<Upvalue>>>,
    pub closure_env: Option<Arc<crate::environment::Environment>>,
}

impl CallFrame {
    pub fn new(
        chunk: Arc<Chunk>,
        stack_start: usize,
        upvalues: Vec<Arc<Mutex<Upvalue>>>,
        closure_env: Option<Arc<crate::environment::Environment>>,
    ) -> Self {
        Self {
            chunk,
            ip: 0,
            stack_start,
            upvalues,
            closure_env,
        }
    }
}

/// Captured variable from an enclosing scope (Lua/clox model)
pub enum Upvalue {
    Open(usize),
    Closed(DriftValue),
}

/// Result of a VM execution run
#[derive(Debug)]
pub enum VmResult {
    Complete(DriftValue),
    Suspended(PromiseHandle),
    Error(crate::interpreter::RuntimeError),
    DelegateToTreeWalker(Box<DelegateToTreeWalkerData>),
}

/// Data for tree-walker delegation (boxed to keep VmResult small)
#[derive(Debug)]
pub struct DelegateToTreeWalkerData {
    pub func: DriftFunction,
    pub args: Vec<DriftValue>,
}

/// Compile-time reference to a local variable
#[derive(Debug, Clone)]
pub struct Local {
    pub name: String,
    pub depth: usize,
    pub captured: bool,
}

/// Compile-time reference to an upvalue
#[derive(Debug, Clone)]
pub struct UpvalueRef {
    pub index: u16,
    pub is_local: bool,
}

impl Chunk {
    /// Patch a jump instruction at `offset` to jump to the current end of code
    pub fn patch_jump(&mut self, offset: usize) {
        let target = self.code.len() as i16;
        let current = offset as i16;
        let delta = target - current - 1;
        let inst = &mut self.code[offset];
        *inst = Instruction::new_jump(inst.opcode(), delta);
    }

    /// Patch a jump instruction at `offset` to jump to `target` offset
    pub fn patch_jump_to(&mut self, offset: usize, target: usize) {
        let delta = target as i16 - offset as i16 - 1;
        let inst = &mut self.code[offset];
        *inst = Instruction::new_jump(inst.opcode(), delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_instruction_pack_roundtrip() {
        let inst = Instruction::new(OpCode::PushConst, 42, 0);
        assert_eq!(inst.opcode(), OpCode::PushConst);
        assert_eq!(inst.operand(), 42);
        assert_eq!(inst.sub_op(), 0);
    }

    #[test]
    fn test_instruction_jump_signed() {
        let inst = Instruction::new_jump(OpCode::Jump, -5);
        assert_eq!(inst.opcode(), OpCode::Jump);
        assert_eq!(inst.operand_signed(), -5);
    }

    #[test]
    fn test_instruction_binary_op() {
        let inst = Instruction::new(OpCode::BinaryOp, 0, BinaryOpCode::Add as u8);
        assert_eq!(inst.opcode(), OpCode::BinaryOp);
        assert_eq!(inst.sub_op(), BinaryOpCode::Add as u8);
    }

    #[test]
    fn test_chunk_constant_dedup() {
        let mut chunk = Chunk::new();
        let idx1 = chunk.add_constant(DriftValue::Number(42.0));
        let idx2 = chunk.add_constant(DriftValue::Number(42.0));
        assert_eq!(idx1, idx2);
        assert_eq!(chunk.constants.len(), 1);
    }

    #[test]
    fn test_chunk_global_dedup() {
        let mut chunk = Chunk::new();
        let idx1 = chunk.add_global("x".to_string());
        let idx2 = chunk.add_global("x".to_string());
        assert_eq!(idx1, idx2);
        assert_eq!(chunk.globals.len(), 1);
    }

    #[test]
    fn test_chunk_line_info() {
        let mut chunk = Chunk::new();
        chunk.write(Instruction::new_no_op(OpCode::Pop), 1);
        chunk.write(Instruction::new_no_op(OpCode::Pop), 1);
        chunk.write(Instruction::new_no_op(OpCode::Return), 2);
        assert_eq!(chunk.line_info.len(), 2);
        assert_eq!(chunk.line_info[0], (0, 1));
        assert_eq!(chunk.line_info[1], (2, 2));
    }

    #[test]
    fn test_chunk_patch_jump() {
        let mut chunk = Chunk::new();
        chunk.write(Instruction::new_jump(OpCode::Jump, 0), 1);
        chunk.write(Instruction::new_no_op(OpCode::Pop), 1);
        chunk.write(Instruction::new_no_op(OpCode::Return), 1);
        chunk.patch_jump(0);
        assert_eq!(chunk.code[0].operand_signed(), 2);
    }
}
