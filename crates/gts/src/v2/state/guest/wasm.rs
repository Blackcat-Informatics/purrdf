// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Wasm Core 1 integer adapter. Decode and type-check the entire admitted
//! module before allocating the instance or exposing the transaction.

use super::{Cost, Error, Fuel, Handle, Plain, Runtime, discard, take};

/// WebAssembly Core 1 integer subset and target-specific memory accounting.
pub const RUNTIME: Runtime<'static> = Runtime {
    build: if usize::BITS == 64 {
        "purrdf-wasm-core-1.0.0-64"
    } else {
        "purrdf-wasm-core-1.0.0-32"
    },
    features: "integer-core-1",
    meter: 2,
};

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
const PAGE: u64 = 65_536;

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let (item, remaining) = self.0.split_at_checked(n).ok_or(Error::Invalid)?;
        self.0 = remaining;
        Ok(item)
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn leb(&mut self, width: u32, signed: bool) -> Result<u64, Error> {
        let mut value = 0;
        for shift in (0..width).step_by(7) {
            let next = self.byte()?;
            let payload = next & 127;
            let left = width - shift;
            if left < 7 {
                let mask = 127 >> (7 - left);
                let extension = if signed && payload & (1 << (left - 1)) != 0 {
                    127 ^ mask
                } else {
                    0
                };
                if payload & !mask != extension {
                    return Err(Error::Invalid);
                }
            }
            value |= u64::from(payload) << shift;
            if next < 128 {
                if signed && payload & 64 != 0 && shift + 7 < 64 {
                    value |= u64::MAX << (shift + 7);
                }
                return Ok(value);
            }
        }
        Err(Error::Invalid)
    }

    fn index(&mut self) -> Result<usize, Error> {
        usize::try_from(self.leb(32, false)?).map_err(|_| Error::Overflow)
    }

    fn vector_length(&mut self, minimum_size: usize) -> Result<usize, Error> {
        let count = self.index()?;
        if count > self.0.len() / minimum_size {
            return Err(Error::Invalid);
        }
        Ok(count)
    }

    fn record(&mut self) -> Result<Self, Error> {
        let n = self.index()?;
        self.take(n).map(Self)
    }

    fn name(&mut self) -> Result<&'a str, Error> {
        std::str::from_utf8(self.record()?.0).map_err(Error::GuestWasmUtf8)
    }

    fn finish(self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }

    fn integer(&mut self) -> Result<u8, Error> {
        match self.byte()? {
            t @ (I32 | I64) => Ok(t),
            0x7d | 0x7c | 0x7b | 0x70 | 0x6f => Err(Error::Unsupported),
            _ => Err(Error::Invalid),
        }
    }
}

#[derive(Clone, Copy)]
enum Op<'a> {
    Constant(u64),
    Get(usize),
    Set(usize, bool),
    Global(usize, bool),
    Drop,
    Select,
    Unary(u8),
    Compare(u8),
    Math(u8),
    Load {
        offset: usize,
        width: usize,
        signed: bool,
        narrow: bool,
    },
    Store {
        offset: usize,
        width: usize,
    },
    Size,
    Grow,
    Host(&'a str, usize),
    Call(usize),
    If(usize),
    Jump(usize, bool),
    Table(usize, usize),
    Nop,
    Trap,
}

#[derive(Clone, Copy)]
struct Signature<'a> {
    params: &'a [u8],
    result: Option<u8>,
}

#[derive(Clone, Copy)]
struct Global {
    kind: u8,
    mutable: bool,
    value: u64,
}

#[derive(Clone, Copy)]
struct Label {
    target: usize,
    height: usize,
    value: Option<u8>,
}

#[derive(Default)]
struct Function<'a> {
    code: Vec<Op<'a>>,
    labels: Vec<Label>,
    tables: Vec<usize>,
    params: usize,
    result: bool,
    locals: usize,
    peak: usize,
}

#[derive(Default)]
struct Program<'a> {
    globals: Vec<Global>,
    functions: Vec<Function<'a>>,
    entry: usize,
    bytes: u64,
    limit: u64,
    data: Vec<(usize, &'a [u8])>,
}

#[derive(Default)]
struct Module<'a> {
    types: Vec<Signature<'a>>,
    imports: Vec<(&'a str, usize)>,
    signatures: Vec<Signature<'a>>,
    program: Program<'a>,
}

impl Cursor<'_> {
    fn constant(&mut self, kind: u8) -> Result<u64, Error> {
        let value = match (kind, self.byte()?) {
            (I32, 0x41) => self.leb(32, true)? & u64::from(u32::MAX),
            (I64, 0x42) => self.leb(64, true)?,
            (_, 0x43 | 0x44) => return Err(Error::Unsupported),
            _ => return Err(Error::Invalid),
        };
        if self.byte()? != 0x0b {
            return Err(Error::Invalid);
        }
        Ok(value)
    }
}

impl<'a> Module<'a> {
    fn signature(&self, section: &mut Cursor<'_>) -> Result<Signature<'a>, Error> {
        self.types
            .get(section.index()?)
            .copied()
            .ok_or(Error::Invalid)
    }

    fn exports(
        &mut self,
        section: &mut Cursor<'a>,
        entry: &str,
        fuel: &mut Fuel<'_>,
    ) -> Result<(), Error> {
        let count = section.vector_length(3)?;
        let mut names: Vec<&str> = Vec::new();
        fuel.reserve(Cost::CompilerMemory, &mut names, count)?;
        let mut memory = false;
        let mut found = false;
        for i in 0..count {
            fuel.charge(Cost::Compilation, 1)?;
            let name = section.name()?;
            fuel.charge(
                Cost::Compilation,
                (i as u64)
                    .checked_mul(name.len() as u64 + 1)
                    .ok_or(Error::Overflow)?,
            )?;
            if names.contains(&name) {
                return Err(Error::Invalid);
            }
            names.push(name);
            let kind = section.byte()?;
            let index = section.index()?;
            match kind {
                0 => {
                    if let Some(local) = index.checked_sub(self.imports.len()) {
                        let signature = self.signatures.get(local).ok_or(Error::Invalid)?;
                        if name == entry {
                            if signature.params != [I32] || signature.result != Some(I32) {
                                return Err(Error::Invalid);
                            }
                            self.program.entry = local;
                            found = true;
                        }
                    }
                }
                2 if index == 0 => memory |= name == "memory",
                3 if index < self.program.globals.len() => (),
                _ => return Err(Error::Invalid),
            }
        }
        if !memory || !found {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

fn compile<'a>(bytes: &'a [u8], handle: &mut Handle<'_, '_>) -> Result<Program<'a>, Error> {
    let mut input = Cursor(bytes);
    if input.take(8)? != b"\0asm\x01\0\0\0" {
        return Err(Error::Invalid);
    }
    let mut last = 0;
    let mut module = Module::default();
    let mut memory = false;
    let mut exported = false;
    while !input.0.is_empty() {
        handle.fuel.charge(Cost::Compilation, 1)?;
        let id = input.byte()?;
        let mut section = input.record()?;
        if id == 0 {
            section.name()?;
            continue;
        }
        if id <= last {
            return Err(Error::Invalid);
        }
        last = id;
        match id {
            1 => {
                let count = section.vector_length(3)?;
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.types, count)?;
                for _ in 0..count {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    if section.byte()? != 0x60 {
                        return Err(Error::Invalid);
                    }
                    let n = section.vector_length(1)?;
                    handle.fuel.charge(Cost::Compilation, n as u64)?;
                    let params = section.take(n)?;
                    let mut types = Cursor(params);
                    for _ in 0..n {
                        types.integer()?;
                    }
                    let result = match section.index()? {
                        0 => None,
                        1 => Some(section.integer()?),
                        _ => return Err(Error::Unsupported),
                    };
                    module.types.push(Signature { params, result });
                }
            }
            2 => {
                let count = section.vector_length(4)?;
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.imports, count)?;
                for _ in 0..count {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    if section.name()? != "gts" {
                        return Err(Error::Unsupported);
                    }
                    let name = section.name()?;
                    if section.byte()? != 0 {
                        return Err(Error::Unsupported);
                    }
                    let arity = match name {
                        "read" | "write" => 6,
                        "input" | "output" | "observe" | "effect" => 4,
                        _ => return Err(Error::Unsupported),
                    };
                    handle.authorize_import(name)?;
                    let signature = module.signature(&mut section)?;
                    if signature.params != &[I32; 6][..arity] || signature.result != Some(I32) {
                        return Err(Error::Invalid);
                    }
                    module.imports.push((name, arity));
                }
            }
            3 => {
                let count = section.vector_length(1)?;
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.signatures, count)?;
                for _ in 0..count {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    let signature = module.signature(&mut section)?;
                    module.signatures.push(signature);
                }
            }
            5 => {
                if section.index()? != 1 || section.byte()? != 1 {
                    return Err(Error::Unsupported);
                }
                let min = section.leb(32, false)?;
                let max = section.leb(32, false)?;
                if min > max || max > PAGE {
                    return Err(Error::Invalid);
                }
                module.program.bytes = min * PAGE;
                module.program.limit = max * PAGE;
                memory = true;
            }
            6 => {
                let count = section.vector_length(5)?;
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.program.globals, count)?;
                for _ in 0..count {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    let kind = section.integer()?;
                    let mutable = match section.byte()? {
                        0 => false,
                        1 => true,
                        _ => return Err(Error::Invalid),
                    };
                    let value = section.constant(kind)?;
                    module.program.globals.push(Global {
                        kind,
                        mutable,
                        value,
                    });
                }
            }
            7 => {
                module.exports(&mut section, handle.operation.entry, &mut handle.fuel)?;
                exported = true;
            }
            10 => {
                let count = section.vector_length(3)?;
                if count != module.signatures.len() || !memory || !exported {
                    return Err(Error::Invalid);
                }
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.program.functions, count)?;
                for signature in &module.signatures {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    let body = body(section.record()?, *signature, &module, &mut handle.fuel)?;
                    module.program.functions.push(body);
                }
            }
            11 => {
                let count = section.vector_length(5)?;
                handle
                    .fuel
                    .reserve(Cost::CompilerMemory, &mut module.program.data, count)?;
                for _ in 0..count {
                    handle.fuel.charge(Cost::Compilation, 1)?;
                    if section.index()? != 0 {
                        return Err(Error::Unsupported);
                    }
                    let at =
                        usize::try_from(section.constant(I32)?).map_err(|_| Error::Overflow)?;
                    module.program.data.push((at, section.record()?.0));
                }
            }
            4 | 9 => {
                if section.index()? != 0 {
                    return Err(Error::Unsupported);
                }
            }
            8 | 12..=13 => return Err(Error::Unsupported),
            _ => return Err(Error::Invalid),
        }
        section.finish()?;
    }
    if module.program.functions.is_empty() {
        return Err(Error::Invalid);
    }
    Ok(module.program)
}

// Core 1 validation keeps the innermost operand floor and the type of
// each branch destination. Only an unreachable suffix may pop unknowns.
struct Block {
    kind: u8,
    label: usize,
    floor: usize,
    result: Option<u8>,
    unreachable: bool,
    start: usize,
}

#[derive(Default)]
struct Validation {
    slots: Vec<u8>,
    blocks: Vec<Block>,
}

const UNKNOWN: u8 = 0;

impl Validation {
    fn pop(&mut self, want: u8) -> Result<u8, Error> {
        let block = self.blocks.last().ok_or(Error::Invalid)?;
        if self.slots.len() == block.floor {
            return if block.unreachable {
                Ok(want)
            } else {
                Err(Error::Invalid)
            };
        }
        let actual = self.slots.pop().ok_or(Error::Invalid)?;
        if actual == UNKNOWN || actual == want {
            Ok(want)
        } else if want == UNKNOWN {
            Ok(actual)
        } else {
            Err(Error::Invalid)
        }
    }

    fn stop(&mut self) -> Result<(), Error> {
        let top = self.blocks.last_mut().ok_or(Error::Invalid)?;
        self.slots.truncate(top.floor);
        top.unreachable = true;
        Ok(())
    }

    fn enter(
        &mut self,
        kind: u8,
        result: Option<u8>,
        function: &mut Function<'_>,
        fuel: &mut Fuel<'_>,
    ) -> Result<(), Error> {
        if self.blocks.len() > 1024 {
            return Err(Error::Capacity {
                resource: super::Resource::Work,
                requested: self.blocks.len() as u64,
            });
        }
        fuel.reserve(Cost::CompilerMemory, &mut self.blocks, 1)?;
        fuel.reserve(Cost::CompilerMemory, &mut function.labels, 1)?;
        let floor = self.slots.len();
        let label = function.labels.len();
        let start = function.code.len();
        let repeat = kind == 0x03;
        function.labels.push(Label {
            target: start + 1,
            height: floor,
            value: if repeat { None } else { result },
        });
        self.blocks.push(Block {
            kind,
            label,
            floor,
            result,
            unreachable: false,
            start,
        });
        Ok(())
    }

    fn end(
        &mut self,
        alternative: bool,
        function: &mut Function<'_>,
    ) -> Result<Op<'static>, Error> {
        let result = self.blocks.last().ok_or(Error::Invalid)?.result;
        if let Some(kind) = result {
            self.pop(kind)?;
        }
        let block = self.blocks.last_mut().ok_or(Error::Invalid)?;
        if self.slots.len() != block.floor {
            return Err(Error::Invalid);
        }
        let after = function.code.len() + 1;
        if block.kind == 0x04 {
            function.code[block.start] = Op::If(after);
        }
        if alternative {
            if block.kind != 0x04 {
                return Err(Error::Invalid);
            }
            block.kind = 0x05;
            block.unreachable = false;
            return Ok(Op::Jump(block.label, false));
        }
        if block.kind == 0x04 && result.is_some() {
            return Err(Error::Invalid);
        }
        if block.kind != 0x03 {
            function.labels[block.label].target = after;
        }
        if let Some(kind) = result {
            self.slots.push(kind);
        }
        self.blocks.pop();
        Ok(Op::Nop)
    }

    fn label(&self, depth: usize) -> Result<usize, Error> {
        self.blocks
            .iter()
            .rev()
            .nth(depth)
            .map(|block| block.label)
            .ok_or(Error::Invalid)
    }
}

fn body<'a>(
    mut code: Cursor<'_>,
    signature: Signature<'_>,
    module: &Module<'a>,
    fuel: &mut Fuel<'_>,
) -> Result<Function<'a>, Error> {
    let mut locals = Vec::new();
    fuel.charge(Cost::Compilation, signature.params.len() as u64)?;
    fuel.reserve(Cost::CompilerMemory, &mut locals, signature.params.len())?;
    locals.extend_from_slice(signature.params);
    for _ in 0..code.vector_length(2)? {
        fuel.charge(Cost::Compilation, 1)?;
        let count = code.index()?;
        let kind = code.integer()?;
        fuel.charge(Cost::Compilation, count as u64)?;
        let n = (locals.len() as u64) + (count as u64);
        if n > u64::from(u32::MAX) {
            return Err(Error::Invalid);
        }
        fuel.reserve(Cost::CompilerMemory, &mut locals, count)?;
        locals.resize(usize::try_from(n).map_err(|_| Error::Overflow)?, kind);
    }
    let mut function = Function {
        params: signature.params.len(),
        result: signature.result.is_some(),
        locals: locals.len(),
        ..Function::default()
    };
    let mut stack = Validation::default();
    fuel.reserve(Cost::CompilerMemory, &mut function.code, code.0.len())?;
    fuel.reserve(Cost::CompilerMemory, &mut stack.slots, code.0.len())?;
    stack.enter(0, signature.result, &mut function, fuel)?;
    while !stack.blocks.is_empty() {
        fuel.charge(Cost::Compilation, 1)?;
        let op = code.byte()?;
        let instruction = match op {
            0x00 => {
                stack.stop()?;
                Op::Trap
            }
            0x01 => Op::Nop,
            0x02..=0x04 => {
                let result = if code.0.first() == Some(&0x40) {
                    code.byte()?;
                    None
                } else {
                    Some(code.integer()?)
                };
                if op == 0x04 {
                    stack.pop(I32)?;
                }
                stack.enter(op, result, &mut function, fuel)?;
                Op::Nop
            }
            0x05 | 0x0b => stack.end(op == 0x05, &mut function)?,
            0x0c | 0x0d | 0x0f => {
                let conditional = op == 0x0d;
                if conditional {
                    stack.pop(I32)?;
                }
                let label = if op == 0x0f {
                    0
                } else {
                    stack.label(code.index()?)?
                };
                if let Some(value) = function.labels[label].value {
                    stack.pop(value)?;
                    if conditional {
                        stack.slots.push(value);
                    }
                }
                if !conditional {
                    stack.stop()?;
                }
                Op::Jump(label, conditional)
            }
            0x0e => {
                stack.pop(I32)?;
                let count = code.vector_length(1)?;
                let start = function.tables.len();
                fuel.reserve(Cost::CompilerMemory, &mut function.tables, count + 1)?;
                let mut value = None;
                for i in 0..=count {
                    fuel.charge(Cost::Compilation, 1)?;
                    let label = stack.label(code.index()?)?;
                    let kind = function.labels[label].value;
                    if i > 0 && value != kind {
                        return Err(Error::Invalid);
                    }
                    value = kind;
                    function.tables.push(label);
                }
                if let Some(kind) = value {
                    stack.pop(kind)?;
                }
                stack.stop()?;
                Op::Table(start, count)
            }
            0x10 => {
                let index = code.index()?;
                if let Some(&(name, argc)) = module.imports.get(index) {
                    for _ in 0..argc {
                        stack.pop(I32)?;
                    }
                    stack.slots.push(I32);
                    Op::Host(name, argc)
                } else {
                    let index = index - module.imports.len();
                    let callee = module.signatures.get(index).ok_or(Error::Invalid)?;
                    fuel.charge(Cost::Compilation, callee.params.len() as u64)?;
                    for &kind in callee.params.iter().rev() {
                        stack.pop(kind)?;
                    }
                    stack.slots.extend(callee.result);
                    Op::Call(index)
                }
            }
            0x1a => {
                stack.pop(UNKNOWN)?;
                Op::Drop
            }
            0x1b => {
                stack.pop(I32)?;
                let right = stack.pop(UNKNOWN)?;
                let kind = stack.pop(right)?;
                stack.slots.push(kind);
                Op::Select
            }
            0x20..=0x22 => {
                let i = code.index()?;
                let kind = *locals.get(i).ok_or(Error::Invalid)?;
                if op == 0x20 {
                    stack.slots.push(kind);
                    Op::Get(i)
                } else {
                    stack.pop(kind)?;
                    if op == 0x22 {
                        stack.slots.push(kind);
                    }
                    Op::Set(i, op == 0x22)
                }
            }
            0x23..=0x24 => {
                let i = code.index()?;
                let global = module.program.globals.get(i).ok_or(Error::Invalid)?;
                if op == 0x23 {
                    stack.slots.push(global.kind);
                } else if global.mutable {
                    stack.pop(global.kind)?;
                } else {
                    return Err(Error::Invalid);
                }
                Op::Global(i, op == 0x24)
            }
            0x28..=0x29 | 0x2c..=0x37 | 0x3a..=0x3e => {
                let narrow = matches!(op, 0x28 | 0x2c..=0x2f | 0x36 | 0x3a..=0x3b);
                let kind = if narrow { I32 } else { I64 };
                let shift = match op {
                    0x2c | 0x2d | 0x30 | 0x31 | 0x3a | 0x3c => 0,
                    0x2e | 0x2f | 0x32 | 0x33 | 0x3b | 0x3d => 1,
                    0x29 | 0x37 => 3,
                    _ => 2,
                };
                if code.index()? > shift {
                    return Err(Error::Invalid);
                }
                let width = 1 << shift;
                let offset = code.index()?;
                if op >= 0x36 {
                    stack.pop(kind)?;
                    stack.pop(I32)?;
                    Op::Store { offset, width }
                } else {
                    stack.pop(I32)?;
                    stack.slots.push(kind);
                    Op::Load {
                        offset,
                        width,
                        signed: matches!(op, 0x2c | 0x2e | 0x30 | 0x32 | 0x34),
                        narrow,
                    }
                }
            }
            0x3f | 0x40 => {
                if code.byte()? != 0 {
                    return Err(Error::Invalid);
                }
                if op == 0x40 {
                    stack.pop(I32)?;
                }
                stack.slots.push(I32);
                if op == 0x40 { Op::Grow } else { Op::Size }
            }
            0x41 | 0x42 => {
                let width = if op == 0x41 { 32 } else { 64 };
                stack.slots.push(if width == 32 { I32 } else { I64 });
                Op::Constant(code.leb(width, true)? & (u64::MAX >> (64 - width)))
            }
            0x45 | 0x50 | 0x67..=0x69 | 0x79..=0x7b | 0xa7 | 0xac | 0xad => {
                stack.pop(if matches!(op, 0x50 | 0x79..=0x7b | 0xa7) {
                    I64
                } else {
                    I32
                })?;
                stack
                    .slots
                    .push(if matches!(op, 0x79..=0x7b | 0xac | 0xad) {
                        I64
                    } else {
                        I32
                    });
                Op::Unary(op)
            }
            0x46..=0x4f | 0x51..=0x5a => {
                let kind = if op < 0x51 { I32 } else { I64 };
                stack.pop(kind)?;
                stack.pop(kind)?;
                stack.slots.push(I32);
                Op::Compare(op)
            }
            0x6a..=0x78 | 0x7c..=0x8a => {
                let kind = if op < 0x7c { I32 } else { I64 };
                stack.pop(kind)?;
                stack.pop(kind)?;
                stack.slots.push(kind);
                Op::Math(op)
            }
            0x06..=0x0a | 0x16..=0x19 | 0x1d..=0x1f | 0x27 | 0xc5..=0xcf | 0xd7..=0xfa | 0xff => {
                return Err(Error::Invalid);
            }
            _ => return Err(Error::Unsupported),
        };
        function.code.push(instruction);
        function.peak = function.peak.max(stack.slots.len());
    }
    code.finish()?;
    Ok(function)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "i32.wrap_i64 and i32 operand extraction retain exactly the low 32 bits"
)]
fn unary(op: u8, x: u64) -> Result<u64, Error> {
    let low = x as u32;
    Ok(match op {
        0x45 | 0x50 => u64::from(x == 0),
        0x67 => u64::from(low.leading_zeros()),
        0x68 => u64::from(low.trailing_zeros()),
        0x69 => u64::from(low.count_ones()),
        0x79 => u64::from(x.leading_zeros()),
        0x7a => u64::from(x.trailing_zeros()),
        0x7b => u64::from(x.count_ones()),
        0xa7 | 0xad => u64::from(low),
        0xac => i64::from(low.cast_signed()).cast_unsigned(),
        _ => return Err(Error::Invalid),
    })
}

fn compare(op: u8, left: u64, right: u64) -> Result<u64, Error> {
    let (offset, sign) = if op < 0x51 {
        (op - 0x46, 1u64 << 31)
    } else {
        (op - 0x51, 1u64 << 63)
    };
    // Toggling the high bit maps signed order onto unsigned order.
    let (a, b) = if offset >= 2 && offset.is_multiple_of(2) {
        (left ^ sign, right ^ sign)
    } else {
        (left, right)
    };
    Ok(u64::from(match offset {
        0 => a == b,
        1 => a != b,
        2 | 3 => a < b,
        4 | 5 => a > b,
        6 | 7 => a <= b,
        8 | 9 => a >= b,
        _ => return Err(Error::Invalid),
    }))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "Wasm numeric instructions reinterpret fixed-width integer bit patterns"
)]
pub(in crate::v2::state) fn arithmetic(op: u8, a: u64, b: u64) -> Result<u64, Error> {
    macro_rules! apply {
        ($base:literal, $u:ty, $s:ty) => {{
            let (a, b) = (a as $u, b as $u);
            match op - $base {
                0 => a.wrapping_add(b),
                1 => a.wrapping_sub(b),
                2 => a.wrapping_mul(b),
                3 => (a as $s).checked_div(b as $s).ok_or(Error::Trap)? as $u,
                4 => a.checked_div(b).ok_or(Error::Trap)?,
                5 if b != 0 => (a as $s).wrapping_rem(b as $s) as $u,
                6 => a.checked_rem(b).ok_or(Error::Trap)?,
                7 => a & b,
                8 => a | b,
                9 => a ^ b,
                10 => a.wrapping_shl(b as u32),
                11 => (a as $s).wrapping_shr(b as u32) as $u,
                12 => a.wrapping_shr(b as u32),
                13 => a.rotate_left(b as u32),
                14 => a.rotate_right(b as u32),
                _ => return Err(Error::Trap),
            }
        }};
    }
    Ok(if op < 0x7c {
        u64::from(apply!(0x6a, u32, i32))
    } else {
        apply!(0x7c, u64, i64)
    })
}

fn region(
    memory: &mut [u8],
    address: u64,
    offset: usize,
    length: usize,
) -> Result<&mut [u8], Error> {
    let start = usize::try_from(address)
        .map_err(|_| Error::Trap)?
        .checked_add(offset)
        .ok_or(Error::Trap)?;
    let end = start.checked_add(length).ok_or(Error::Trap)?;
    memory.get_mut(start..end).ok_or(Error::Trap)
}

fn call(
    handle: &mut Handle<'_, '_>,
    name: &str,
    args: &[u64],
    memory: &mut [u8],
) -> Result<u64, Error> {
    handle.fuel.charge(Cost::Calls, 1)?;
    let [1, parameters @ .., address, length] = args else {
        return Err(Error::Trap);
    };
    let buffer = region(
        memory,
        *address,
        0,
        usize::try_from(*length).map_err(|_| Error::Trap)?,
    )?;
    let mut storage = [0; 3];
    let operands = storage.get_mut(..parameters.len()).ok_or(Error::Invalid)?;
    for (slot, &value) in operands.iter_mut().zip(parameters) {
        *slot = u32::try_from(value).map_err(|_| Error::Trap)?;
    }
    match name {
        "read" | "input" | "observe" => {
            let data = handle.read(name, operands, buffer.len())?;
            buffer[..data.0.len()].copy_from_slice(&data.0);
            #[cfg(test)]
            if name == "read" {
                super::READ_BYTES.set(super::READ_BYTES.get() + data.0.len());
            }
            Ok(data.0.len() as u64)
        }
        _ => {
            handle.write(name, operands, buffer)?;
            Ok(*length)
        }
    }
}

struct Words(Vec<u64>);

impl Drop for Words {
    fn drop(&mut self) {
        purrdf_hash::wipe_secret(&mut self.0);
    }
}

struct Frame {
    function: usize,
    base: usize,
    pc: usize,
}

// Keep both allocations charged while copying. Resizing a Vec in place
// can let the allocator release the previous plaintext without a wipe.
fn replace_plain<T: Copy + Default>(
    values: &mut Vec<T>,
    target: u64,
    fuel: &mut Fuel<'_>,
) -> Result<(), Error> {
    if target <= values.capacity() as u64 {
        return Ok(());
    }
    let width = size_of::<T>() as u64;
    fuel.charge(
        Cost::Memory,
        target.checked_mul(width).ok_or(Error::Overflow)?,
    )?;
    fuel.meter
        .debit(super::Resource::Work, (values.len() as u64) * width)?;
    let mut fresh = Vec::new();
    fresh.try_reserve_exact(usize::try_from(target).map_err(|_| Error::Unsupported)?)?;
    fresh.extend_from_slice(values);
    purrdf_hash::wipe_secret(values);
    *values = fresh;
    Ok(())
}

fn enter(
    index: usize,
    program: &Program<'_>,
    stack: &mut Vec<u64>,
    calls: &mut Vec<Frame>,
    fuel: &mut Fuel<'_>,
) -> Result<(), Error> {
    if calls.len() == 1024 {
        return Err(Error::Capacity {
            resource: super::Resource::Work,
            requested: 1025,
        });
    }
    let function = &program.functions[index];
    let base = stack
        .len()
        .checked_sub(function.params)
        .ok_or(Error::Invalid)?;
    let extra = function.locals - function.params;
    fuel.reserve(Cost::Memory, calls, 1)?;
    let needed = (base as u64)
        .checked_add(function.locals as u64)
        .and_then(|n| n.checked_add(function.peak as u64))
        .ok_or(Error::Overflow)?;
    let capacity = stack.capacity() as u64;
    if needed > capacity {
        replace_plain(
            stack,
            needed.max(capacity.checked_mul(2).ok_or(Error::Overflow)?),
            fuel,
        )?;
    }
    fuel.meter.debit(super::Resource::Work, extra as u64)?;
    stack.resize(base + function.locals, 0);
    calls.push(Frame {
        function: index,
        base,
        pc: 0,
    });
    Ok(())
}

fn unwind(stack: &mut Vec<u64>, height: usize, keep: bool) -> Result<(), Error> {
    let result = keep.then(|| take(stack)).transpose()?;
    discard(stack, height)?;
    if let Some(value) = result {
        stack.push(value);
    }
    Ok(())
}

fn initialize(
    program: &Program<'_>,
    memory: &mut Plain,
    globals: &mut Words,
    fuel: &mut Fuel<'_>,
) -> Result<(), Error> {
    fuel.charge(Cost::Instructions, 1)?;
    fuel.charge(Cost::Memory, program.bytes)?;
    let length = usize::try_from(program.bytes).map_err(|_| Error::Unsupported)?;
    memory.0.try_reserve_exact(length)?;
    memory.0.resize(length, 0);
    fuel.reserve(Cost::Memory, &mut globals.0, program.globals.len())?;
    for global in &program.globals {
        fuel.charge(Cost::Instructions, 1)?;
        globals.0.push(global.value);
    }
    for &(offset, bytes) in &program.data {
        fuel.charge(Cost::Instructions, 1)?;
        let target = region(&mut memory.0, 0, offset, bytes.len())?;
        fuel.meter
            .debit(super::Resource::Work, bytes.len() as u64)?;
        target.copy_from_slice(bytes);
    }
    Ok(())
}

fn grow(memory: &mut Vec<u8>, pages: u64, limit: u64, fuel: &mut Fuel<'_>) -> Result<u64, Error> {
    let old = memory.len() as u64;
    // The operand is an i32 bit pattern. The resulting extent fits u64.
    let extra = pages * PAGE;
    if old + extra > limit {
        return Ok(u64::from(u32::MAX));
    }
    if extra != 0 {
        replace_plain(memory, old + extra, fuel)?;
        let length = usize::try_from(old + extra).map_err(|_| Error::Unsupported)?;
        memory.resize(length, 0);
    }
    Ok(old / PAGE)
}

pub(super) fn run(bytes: &[u8], handle: &mut Handle<'_, '_>) -> Result<i64, Error> {
    let program = compile(bytes, handle)?;
    let mut memory = Plain(Vec::new());
    let mut globals = Words(Vec::new());
    let mut words = Words(Vec::new());
    let stack = &mut words.0;
    let mut calls = Vec::new();
    initialize(&program, &mut memory, &mut globals, &mut handle.fuel)?;
    handle.fuel.reserve(Cost::Memory, stack, 1)?;
    stack.push(1);
    enter(program.entry, &program, stack, &mut calls, &mut handle.fuel)?;
    #[cfg(test)]
    super::ENTRY_CALLS.set(super::ENTRY_CALLS.get() + 1);
    while let Some(frame) = calls.last_mut() {
        let function = &program.functions[frame.function];
        let Some(&instruction) = function.code.get(frame.pc) else {
            unwind(stack, frame.base, function.result)?;
            calls.pop();
            continue;
        };
        handle.fuel.charge(Cost::Instructions, 1)?;
        frame.pc += 1;
        let base = frame.base;
        let jump = |frame: &mut Frame, stack: &mut Vec<u64>, index: usize| {
            let label = function.labels[index];
            frame.pc = label.target;
            unwind(
                stack,
                base + function.locals + label.height,
                label.value.is_some(),
            )
        };
        match instruction {
            Op::Nop => (),
            Op::If(other) => {
                if take(stack)? == 0 {
                    frame.pc = other;
                }
            }
            Op::Jump(label, conditional) => {
                if !conditional || take(stack)? != 0 {
                    jump(frame, stack, label)?;
                }
            }
            Op::Table(start, count) => {
                let index = usize::try_from(take(stack)?)
                    .map_err(|_| Error::Invalid)?
                    .min(count);
                jump(frame, stack, function.tables[start + index])?;
            }
            Op::Constant(n) => stack.push(n),
            Op::Get(index) => stack.push(stack[base + index]),
            Op::Set(index, tee) => {
                let value = take(stack)?;
                stack[base + index] = value;
                if tee {
                    stack.push(value);
                }
            }
            Op::Global(i, true) => globals.0[i] = take(stack)?,
            Op::Global(i, false) => stack.push(globals.0[i]),
            Op::Drop => {
                take(stack)?;
            }
            Op::Select => {
                let condition = take(stack)?;
                let right = take(stack)?;
                let left = take(stack)?;
                stack.push(if condition != 0 { left } else { right });
            }
            Op::Unary(op) => {
                let value = take(stack)?;
                stack.push(unary(op, value)?);
            }
            Op::Compare(op) => {
                let right = take(stack)?;
                let left = take(stack)?;
                stack.push(compare(op, left, right)?);
            }
            Op::Size => stack.push(memory.0.len() as u64 / PAGE),
            Op::Grow => {
                let pages = take(stack)?;
                stack.push(grow(&mut memory.0, pages, program.limit, &mut handle.fuel)?);
            }
            Op::Call(index) => enter(index, &program, stack, &mut calls, &mut handle.fuel)?,
            Op::Math(op) => {
                let right = take(stack)?;
                let left = take(stack)?;
                stack.push(arithmetic(op, left, right)?);
            }
            Op::Load {
                offset,
                width,
                signed,
                narrow,
            } => {
                let address = take(stack)?;
                let data = region(&mut memory.0, address, offset, width)?;
                let negative = signed && data[width - 1] & 0x80 != 0;
                let mut word = [if negative { 255 } else { 0 }; 8];
                word[..width].copy_from_slice(data);
                let value = u64::from_le_bytes(word);
                stack.push(if narrow {
                    value & u64::from(u32::MAX)
                } else {
                    value
                });
            }
            Op::Store { offset, width } => {
                let value = take(stack)?;
                let address = take(stack)?;
                region(&mut memory.0, address, offset, width)?
                    .copy_from_slice(&value.to_le_bytes()[..width]);
            }
            Op::Host(name, count) => {
                let start = stack.len().checked_sub(count).ok_or(Error::Invalid)?;
                let size = call(handle, name, &stack[start..], &mut memory.0)?;
                discard(stack, start)?;
                stack.push(size);
            }
            Op::Trap => return Err(Error::Trap),
        }
    }
    i64::try_from(take(stack)?).map_err(|_| Error::Invalid)
}

#[test]
fn core_integer_division_remainder_and_modulo_shifts() {
    let bits = i64::cast_unsigned;
    assert_eq!(arithmetic(0x7f, bits(-7), 3).unwrap(), bits(-2));
    assert_eq!(arithmetic(0x81, bits(-7), 3).unwrap(), bits(-1));
    assert!(matches!(
        arithmetic(0x7f, bits(i64::MIN), bits(-1)),
        Err(Error::Trap)
    ));
    assert_eq!(arithmetic(0x81, bits(i64::MIN), bits(-1)).unwrap(), 0);
    assert!(matches!(arithmetic(0x7f, 7, 0), Err(Error::Trap)));
    assert_eq!(arithmetic(0x86, 1, 64).unwrap(), 1);
    assert_eq!(arithmetic(0x86, 2, bits(-1)).unwrap(), 0);
    assert_eq!(arithmetic(0x7c, bits(i64::MAX), 1).unwrap(), bits(i64::MIN));
    assert_eq!(arithmetic(0x6a, u64::from(u32::MAX), 1).unwrap(), 0);
    assert_eq!(arithmetic(0x80, u64::MAX, 2).unwrap(), bits(i64::MAX));
}
